//! 把同步引擎报告的回写失败（`SyncEvent::OperationFailed`）对应回客户端的 `op_id`。
//!
//! 同步引擎的失败事件只带「账户 + 文件夹 + 原因」，不带是哪条 `pending_ops` 失败的，所以这里尽力推断：
//!
//! - 受理一条邮件类写操作时，记下它在服务器 `pending_ops` 里新增或合并（版本号递增）的行；
//! - 收到 `OperationFailed { folder_id: Some(..) }` 时，在该账户、该文件夹、行已经离开队列
//!   （完成或已回滚）的记录里，按行 id 从小到大找第一条「目标状态没有达成」的
//!   （例如标为已读后邮件仍是未读、移动后邮件仍不在目标文件夹）——回滚后的状态正是这样；
//! - 文件夹类操作（新建、改名、删除）失败时事件不带文件夹 id，按原因里「」中的路径和操作类型，
//!   取该账户最早一条未了结的同类操作。
//!
//! 推断不出来时事件照常下发，只是 `op_id` 为空。记录最多保留一天。

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use mail_core::model::{AccountId, FolderId};
use mail_core::store::{PendingOpBrief, Store};

/// 记录的最长保留时间。
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// 记录条数上限，超出时丢掉最旧的。
const MAX_ENTRIES: usize = 20_000;

/// 文件夹类操作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderOp {
    Create { path: String },
    Rename { old_path: String, new_path: String },
    Delete { path: String },
}

struct TrackedRow {
    account: AccountId,
    op_id: String,
    brief: PendingOpBrief,
    at: Instant,
}

struct TrackedFolderOp {
    account: AccountId,
    op_id: String,
    op: FolderOp,
    at: Instant,
}

#[derive(Default)]
struct Inner {
    /// `pending_ops` 行 id → 最近一次写进这行的操作。
    rows: HashMap<i64, TrackedRow>,
    folder_ops: VecDeque<TrackedFolderOp>,
}

/// 写操作跟踪器。
#[derive(Default)]
pub struct OpsTracker {
    inner: Mutex<Inner>,
}

impl OpsTracker {
    pub fn new() -> OpsTracker {
        OpsTracker::default()
    }

    /// 记下 `op_id` 执行前后回写队列的差异：新出现的行、版本号变了的行都算它的。
    pub fn track_rows(
        &self,
        account: AccountId,
        op_id: &str,
        before: &[PendingOpBrief],
        after: &[PendingOpBrief],
    ) {
        let previous: HashMap<i64, i64> = before.iter().map(|b| (b.id, b.version)).collect();
        let now = Instant::now();
        let mut inner = self.lock();
        for brief in after {
            if previous.get(&brief.id) == Some(&brief.version) || brief.kind == "append_sent" {
                continue;
            }
            inner.rows.insert(
                brief.id,
                TrackedRow {
                    account,
                    op_id: op_id.to_owned(),
                    brief: brief.clone(),
                    at: now,
                },
            );
        }
        Self::enforce_cap(&mut inner);
    }

    /// 记下一条文件夹类操作。
    pub fn track_folder_op(&self, account: AccountId, op_id: &str, op: FolderOp) {
        let mut inner = self.lock();
        inner.folder_ops.push_back(TrackedFolderOp {
            account,
            op_id: op_id.to_owned(),
            op,
            at: Instant::now(),
        });
        Self::enforce_cap(&mut inner);
    }

    /// 推断一次回写失败对应的 `op_id`（会查库，阻塞调用）。
    pub fn attribute_failure(
        &self,
        store: &Store,
        account: AccountId,
        folder: Option<FolderId>,
        message: &str,
    ) -> Result<Option<String>> {
        match folder {
            Some(folder) => self.attribute_row_failure(store, account, folder),
            None => Ok(self.attribute_folder_failure(account, message)),
        }
    }

    /// 丢掉过期的记录。
    pub fn prune(&self) {
        let mut inner = self.lock();
        inner.rows.retain(|_, row| row.at.elapsed() < MAX_AGE);
        inner.folder_ops.retain(|op| op.at.elapsed() < MAX_AGE);
    }

    /// 丢掉某个账户的全部记录（账户被移除时）。
    pub fn forget_account(&self, account: AccountId) {
        let mut inner = self.lock();
        inner.rows.retain(|_, row| row.account != account);
        inner.folder_ops.retain(|op| op.account != account);
    }

    /// 当前记录条数（测试用）。
    pub fn len(&self) -> usize {
        let inner = self.lock();
        inner.rows.len() + inner.folder_ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn attribute_row_failure(
        &self,
        store: &Store,
        account: AccountId,
        folder: FolderId,
    ) -> Result<Option<String>> {
        let pending: HashMap<i64, i64> = store
            .pending_op_briefs(account)?
            .into_iter()
            .map(|b| (b.id, b.version))
            .collect();
        let mut inner = self.lock();
        // 已经离开队列的行：完成了，或者回滚了。
        let mut gone: Vec<i64> = inner
            .rows
            .iter()
            .filter(|(id, row)| row.account == account && !pending.contains_key(id))
            .map(|(id, _)| *id)
            .collect();
        gone.sort_unstable();

        let mut chosen = None;
        let mut completed = Vec::new();
        for id in gone {
            let Some(row) = inner.rows.get(&id) else {
                continue;
            };
            let met = expectation_met(store, &row.brief)?;
            if met {
                completed.push(id);
            } else if chosen.is_none() && row.brief.folder_id == Some(folder) {
                chosen = Some(id);
            }
        }
        for id in completed {
            inner.rows.remove(&id);
        }
        Ok(chosen
            .and_then(|id| inner.rows.remove(&id))
            .map(|row| row.op_id))
    }

    fn attribute_folder_failure(&self, account: AccountId, message: &str) -> Option<String> {
        let path = quoted_path(message);
        let kind = if message.starts_with("创建文件夹") {
            FolderOpKind::Create
        } else if message.starts_with("重命名文件夹") {
            FolderOpKind::Rename
        } else if message.starts_with("删除文件夹") {
            FolderOpKind::Delete
        } else {
            return None;
        };
        let mut inner = self.lock();
        let index = inner.folder_ops.iter().position(|tracked| {
            tracked.account == account
                && match (&tracked.op, kind) {
                    (FolderOp::Create { path: p }, FolderOpKind::Create)
                    | (FolderOp::Delete { path: p }, FolderOpKind::Delete) => {
                        path.is_none_or(|quoted| quoted == p)
                    }
                    (FolderOp::Rename { .. }, FolderOpKind::Rename) => true,
                    _ => false,
                }
        })?;
        inner.folder_ops.remove(index).map(|tracked| tracked.op_id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enforce_cap(inner: &mut Inner) {
        while inner.folder_ops.len() > MAX_ENTRIES {
            inner.folder_ops.pop_front();
        }
        if inner.rows.len() > MAX_ENTRIES {
            let mut ids: Vec<(Instant, i64)> =
                inner.rows.iter().map(|(id, row)| (row.at, *id)).collect();
            ids.sort_unstable();
            let excess = inner.rows.len() - MAX_ENTRIES;
            for (_, id) in ids.into_iter().take(excess) {
                inner.rows.remove(&id);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FolderOpKind {
    Create,
    Rename,
    Delete,
}

/// 取出原因里第一对「」之间的文件夹路径。
fn quoted_path(message: &str) -> Option<&str> {
    let start = message.find('「')? + '「'.len_utf8();
    let end = message[start..].find('」')? + start;
    Some(&message[start..end])
}

/// 回写队列里这一行想达成的状态，现在是否已经达成。查不到邮件或文件夹时当作已达成（无从判断）。
fn expectation_met(store: &Store, brief: &PendingOpBrief) -> Result<bool> {
    let message = match brief.message_id {
        Some(id) => store.message(id)?,
        None => None,
    };
    Ok(match brief.kind.as_str() {
        "set_seen" => message.is_none_or(|m| m.flags.seen == brief.flag_value),
        "set_flagged" => message.is_none_or(|m| m.flags.flagged == brief.flag_value),
        "set_answered" => message.is_none_or(|m| m.flags.answered == brief.flag_value),
        "move" => message.is_none_or(|m| Some(m.folder_id) == brief.dest_folder_id),
        "delete" => message.is_none_or(|m| Some(m.folder_id) != brief.folder_id),
        "mark_folder_all_seen" => match brief.folder_id {
            Some(folder) => store.folder(folder)?.is_none_or(|f| f.unread == 0),
            None => true,
        },
        _ => true,
    })
}

#[cfg(test)]
mod tests {
    use mail_core::model::{
        Account, AccountSource, Address, AuthMethod, Flags, FolderRole, MessageSummary, Security,
        ServerConfig,
    };

    use super::*;

    fn setup() -> (Store, AccountId, FolderId, FolderId) {
        let mut store = Store::open_in_memory().unwrap();
        let server = ServerConfig {
            host: "imap.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        let account = store
            .add_account(&Account {
                id: 0,
                display_name: String::new(),
                email: "me@example.com".into(),
                login: "me@example.com".into(),
                imap: server.clone(),
                smtp: server,
                auth: AuthMethod::Password,
                signature: String::new(),
                note: String::new(),
                group_id: None,
                sort_order: 0,
                source: AccountSource::Direct,
            })
            .unwrap();
        let folders = store.folders_of(account.id).unwrap();
        let inbox = folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap();
        let junk = folders.iter().find(|f| f.role == FolderRole::Junk).unwrap();
        store
            .update_folder_sync_state(inbox.id, Some(3), None)
            .unwrap();
        let messages: Vec<MessageSummary> = (1..=3)
            .map(|uid| MessageSummary {
                id: 0,
                account_id: account.id,
                folder_id: inbox.id,
                uid,
                message_id: Some(format!("{uid}@example.com")),
                subject: format!("第 {uid} 封"),
                from: Some(Address::new("", "a@example.com")),
                reply_to: Vec::new(),
                to: Vec::new(),
                cc: Vec::new(),
                date: 1_700_000_000,
                preview: String::new(),
                flags: Flags::default(),
                has_attachments: false,
                size: 10,
                in_reply_to: None,
                references: None,
                sender_auth_aligned: false,
                sender_auth_failed: false,
            })
            .collect();
        store.upsert_messages_batch(&messages, Some(3)).unwrap();
        (store, account.id, inbox.id, junk.id)
    }

    fn message_id(store: &Store, account: AccountId, uid: u32) -> i64 {
        store
            .message_by_location(account, "INBOX", uid)
            .unwrap()
            .unwrap()
            .id
    }

    #[test]
    fn failed_flag_op_is_found_among_completed_ones() {
        let (mut store, account, inbox, _) = setup();
        let tracker = OpsTracker::new();
        let m1 = message_id(&store, account, 1);
        let m2 = message_id(&store, account, 2);

        for (op_id, id) in [("d:1", m1), ("d:2", m2)] {
            let before = store.pending_op_briefs(account).unwrap();
            assert!(store.queue_set_seen(id, true).unwrap());
            let after = store.pending_op_briefs(account).unwrap();
            tracker.track_rows(account, op_id, &before, &after);
        }
        assert_eq!(tracker.len(), 2);

        // 模拟同步引擎：第一条成功（行删除），第二条被拒绝后回滚（行删除、恢复未读）。
        let rows = store.pending_op_briefs(account).unwrap();
        store
            .complete_pending_op(rows[0].id, rows[0].version)
            .unwrap();
        store
            .rollback_pending_op(rows[1].id, rows[1].version)
            .unwrap();

        let op = tracker
            .attribute_failure(&store, account, Some(inbox), "NO 拒绝")
            .unwrap();
        assert_eq!(op.as_deref(), Some("d:2"));
        // 成功的那条已经确认完成，一并清掉。
        assert!(tracker.is_empty());
        // 同一个失败不会再归到别的操作上。
        assert_eq!(
            tracker
                .attribute_failure(&store, account, Some(inbox), "NO")
                .unwrap(),
            None
        );
    }

    #[test]
    fn failed_move_is_attributed_and_pending_rows_are_ignored() {
        let (mut store, account, inbox, junk) = setup();
        let tracker = OpsTracker::new();
        let m1 = message_id(&store, account, 1);
        let m3 = message_id(&store, account, 3);

        let before = store.pending_op_briefs(account).unwrap();
        assert!(store.queue_move_message(m1, junk).unwrap());
        let after = store.pending_op_briefs(account).unwrap();
        tracker.track_rows(account, "d:move", &before, &after);

        let before = after;
        assert!(store.queue_set_seen(m3, true).unwrap());
        let after = store.pending_op_briefs(account).unwrap();
        tracker.track_rows(account, "d:seen", &before, &after);

        // 移动被拒绝并回滚；标记已读还在队列里，不应被认领。
        let move_row = after.iter().find(|b| b.kind == "move").unwrap();
        store
            .rollback_pending_op(move_row.id, move_row.version)
            .unwrap();
        let op = tracker
            .attribute_failure(&store, account, Some(inbox), "移动失败")
            .unwrap();
        assert_eq!(op.as_deref(), Some("d:move"));
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn folder_failures_match_kind_and_path() {
        let tracker = OpsTracker::new();
        tracker.track_folder_op(
            1,
            "d:create-a",
            FolderOp::Create {
                path: "项目/A".into(),
            },
        );
        tracker.track_folder_op(
            1,
            "d:create-b",
            FolderOp::Create {
                path: "项目/B".into(),
            },
        );
        tracker.track_folder_op(
            1,
            "d:rename",
            FolderOp::Rename {
                old_path: "旧".into(),
                new_path: "新".into(),
            },
        );
        let store = Store::open_in_memory().unwrap();
        let attribute =
            |message: &str| tracker.attribute_failure(&store, 1, None, message).unwrap();
        assert_eq!(
            attribute("创建文件夹「项目/B」失败：NO 已存在").as_deref(),
            Some("d:create-b")
        );
        assert_eq!(
            attribute("重命名文件夹失败：NO").as_deref(),
            Some("d:rename")
        );
        assert_eq!(attribute("删除文件夹「项目/A」失败：NO"), None);
        assert_eq!(attribute("别的错误"), None);
        assert_eq!(tracker.len(), 1);
        tracker.forget_account(1);
        assert!(tracker.is_empty());
        assert_eq!(quoted_path("创建文件夹「a」失败"), Some("a"));
        assert_eq!(quoted_path("没有路径"), None);
    }
}
