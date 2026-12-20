//! 一轮同步与新邮件通知：后台收信（WorkManager 周期任务）用。
//!
//! 同步引擎没有「一轮同步完成」的事件（直连账户同步完进入 IDLE 报 Listening；经服务器的账户状态去重，
//! 立即同步后仍是 Listening 就不再报），所以这里按「各账户都报过、且都不在同步中，并且安静了一会儿」判断一轮结束，
//! 另有总时限兜底。期间旁听事件流（不影响 Dart 的事件订阅），收集 `NewMail` 里的邮件，最后读出发件人与主题。
//!
//! 两种用法：
//! - 界面不在（进程由后台任务拉起，或界面已经被划掉）：后台 isolate 调 `app::run_background_sync`，进程里还没打开内核时
//!   由它打开、等一轮、再关闭（见 `crate::state`）；
//! - 界面在、但不在前台：后台任务把活交给界面，界面调 `mailbox::sync_round`（立即同步后等一轮），
//!   新邮件照常经界面的事件流发通知，这里只是让后台任务等到这一轮结束。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use mail_core::model::{FolderRole, MessageId};

use crate::api::models::{MailEventKind, NewMailNotice, SyncRoundReport, SyncStateKind};
use crate::service::{MailService, text};

/// 判断一轮同步结束的时间参数。
#[derive(Clone, Copy, Debug)]
pub(crate) struct RoundTiming {
    /// 至少等这么久（经服务器的账户长轮询先报 Listening，变更稍后才到）
    pub min_wait: Duration,
    /// 最后一个事件之后安静了这么久才算结束
    pub quiet: Duration,
    /// 总时限
    pub timeout: Duration,
}

impl RoundTiming {
    pub(crate) fn with_timeout(timeout: Duration) -> RoundTiming {
        RoundTiming {
            min_wait: Duration::from_secs(4),
            quiet: Duration::from_secs(4),
            timeout,
        }
    }
}

/// 一轮同步是否结束：`Some(timed_out)` 表示结束。
pub(crate) fn round_finished(
    timing: &RoundTiming,
    elapsed: Duration,
    since_activity: Duration,
    all_settled: bool,
) -> Option<bool> {
    if elapsed >= timing.timeout {
        return Some(true);
    }
    (elapsed >= timing.min_wait && all_settled && since_activity >= timing.quiet).then_some(false)
}

/// 旁听到的事件：新邮件与最后一次活动的时刻。
struct Collected {
    new_mail: Vec<MessageId>,
    last_activity: Instant,
}

impl MailService {
    /// 等一轮同步（见模块说明）。`trigger` 时先立即同步全部账户（打断 IDLE 与长轮询）；刚打开的引擎本来就在做首轮同步，不必再触发。
    pub(crate) fn sync_round(&self, timing: RoundTiming, trigger: bool) -> SyncRoundReport {
        let accounts = match self.store().list_accounts() {
            Ok(accounts) => accounts,
            Err(err) => {
                log::warn!("读取账户失败，跳过这一轮同步：{err:#}");
                Vec::new()
            }
        };
        let mut report = SyncRoundReport {
            new_mail: Vec::new(),
            timed_out: false,
            account_count: u32::try_from(accounts.len()).unwrap_or(u32::MAX),
            opened_engine: false,
        };
        if accounts.is_empty() {
            return report;
        }
        let shared = Arc::new((
            Mutex::new(Collected {
                new_mail: Vec::new(),
                last_activity: Instant::now(),
            }),
            Condvar::new(),
        ));
        let observer_shared = Arc::clone(&shared);
        let observer = self.hub().add_observer(Arc::new(move |event| {
            let (lock, cvar) = &*observer_shared;
            let mut collected = lock.lock().unwrap_or_else(|e| e.into_inner());
            collected.last_activity = Instant::now();
            if event.kind == MailEventKind::NewMail {
                collected.new_mail.extend(event.message_ids.iter().copied());
            }
            cvar.notify_all();
        }));
        if trigger {
            self.engine().sync_now(None);
        }
        let started = Instant::now();
        let (lock, cvar) = &*shared;
        loop {
            let since_activity = {
                let collected = lock.lock().unwrap_or_else(|e| e.into_inner());
                let (collected, _) = cvar
                    .wait_timeout(collected, Duration::from_millis(100))
                    .unwrap_or_else(|e| e.into_inner());
                collected.last_activity.elapsed()
            };
            let all_settled = accounts.iter().all(|a| {
                self.hub()
                    .reported_status(a.id)
                    .is_some_and(|s| s.kind != SyncStateKind::Syncing)
            });
            if let Some(timed_out) =
                round_finished(&timing, started.elapsed(), since_activity, all_settled)
            {
                report.timed_out = timed_out;
                break;
            }
        }
        self.hub().remove_observer(observer);
        let ids = std::mem::take(&mut lock.lock().unwrap_or_else(|e| e.into_inner()).new_mail);
        report.new_mail = self.new_mail_notices(&ids).unwrap_or_else(|err| {
            log::warn!("读取新邮件失败：{err}");
            Vec::new()
        });
        log::info!(
            "一轮同步结束：{} 个账户，新邮件 {} 封{}，用时 {} ms",
            accounts.len(),
            report.new_mail.len(),
            if report.timed_out { "（超时）" } else { "" },
            started.elapsed().as_millis()
        );
        report
    }

    /// 新邮件 → 通知内容：去重，只留还在收件箱里、仍未读的，按账户、时间（新的在前）排序。
    pub(crate) fn new_mail_notices(
        &self,
        message_ids: &[MessageId],
    ) -> Result<Vec<NewMailNotice>, String> {
        let store = self.store();
        let accounts: HashMap<_, _> = store
            .list_accounts()
            .map_err(text)?
            .into_iter()
            .map(|a| (a.id, a))
            .collect();
        let mut inbox_of = HashMap::new();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for &id in message_ids {
            if !seen.insert(id) {
                continue;
            }
            let Some(msg) = store.message(id).map_err(text)? else {
                continue;
            };
            if msg.flags.seen {
                continue;
            }
            let Some(account) = accounts.get(&msg.account_id) else {
                continue;
            };
            let inbox = match inbox_of.get(&msg.account_id) {
                Some(inbox) => *inbox,
                None => {
                    let inbox = store
                        .folders_of(msg.account_id)
                        .map_err(text)?
                        .into_iter()
                        .find(|f| f.role == FolderRole::Inbox)
                        .map(|f| f.id);
                    inbox_of.insert(msg.account_id, inbox);
                    inbox
                }
            };
            if inbox != Some(msg.folder_id) {
                continue;
            }
            let from_name = msg
                .from
                .as_ref()
                .and_then(|a| a.name.as_deref())
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_owned);
            let from_email = msg
                .from
                .as_ref()
                .map(|a| a.email.trim().to_owned())
                .filter(|e| !e.is_empty());
            out.push(NewMailNotice {
                message_id: msg.id,
                account_id: msg.account_id,
                account_label: account.short_label().to_owned(),
                folder_id: msg.folder_id,
                from_name,
                from_email,
                subject: msg.subject.trim().to_owned(),
                date: msg.date,
            });
        }
        out.sort_by(|a, b| {
            a.account_id
                .cmp(&b.account_id)
                .then(b.date.cmp(&a.date))
                .then(b.message_id.cmp(&a.message_id))
        });
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_ends_after_settled_and_quiet_or_on_timeout() {
        let timing = RoundTiming {
            min_wait: Duration::from_secs(4),
            quiet: Duration::from_secs(3),
            timeout: Duration::from_secs(60),
        };
        let s = Duration::from_secs;
        // 太早：哪怕都已安静
        assert_eq!(round_finished(&timing, s(2), s(5), true), None);
        // 还有账户在同步
        assert_eq!(round_finished(&timing, s(10), s(5), false), None);
        // 刚有事件
        assert_eq!(round_finished(&timing, s(10), s(1), true), None);
        assert_eq!(round_finished(&timing, s(10), s(3), true), Some(false));
        // 到时限：无论状态如何都结束，并标记超时
        assert_eq!(round_finished(&timing, s(60), s(0), false), Some(true));
        assert_eq!(
            RoundTiming::with_timeout(s(60)).timeout,
            s(60),
            "默认时限由调用方给"
        );
    }
}
