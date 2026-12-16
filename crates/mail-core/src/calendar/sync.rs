//! 后台日历同步与准点日程提醒调度引擎（无界面依赖，独立 Tokio 运行时）。
//!
//! 职责：
//! - 周期性同步所有远端日历（CalDAV / ICS 订阅 / Google Calendar API v3 / Microsoft Graph API）；
//! - 乐观回写 `calendar_pending_ops` 队列中的本地新建/编辑/删除变更；
//! - 定时扫描即将到达的日程提醒，即使主窗口关闭常驻托盘也能准时经 `wake` 通知 UI 弹提醒卡。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use tokio::sync::mpsc as tokio_mpsc;

use crate::model::OAuthProvider;
use crate::oauth::{
    OAuthConfig, is_oauth_reauth_required, is_token_expiring, refresh_access_token,
    refresh_microsoft_graph_token,
};
use crate::store::Store;
use crate::vault::{Credential, Vault};

use super::caldav::{self, CalDavAuth};
use super::google;
use super::ics_sub;
use super::microsoft;
use super::model::{Calendar, CalendarId, CalendarKind, CalendarPendingOpKind, DueReminder};

const DEFAULT_SYNC_INTERVAL: Duration = Duration::from_secs(10 * 60);
const REMINDER_TICK_INTERVAL: Duration = Duration::from_secs(20);

/// 单个日历的实时同步状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalendarSyncState {
    Idle,
    Syncing,
    /// OAuth2 缺少日历权限或令牌失效，需用户重新授权。
    AuthRequired(String),
    Error(String),
}

/// 后台日历引擎发给界面的事件。
#[derive(Clone, Debug)]
pub enum CalendarEngineEvent {
    SyncState {
        calendar_id: CalendarId,
        state: CalendarSyncState,
    },
    CalendarsUpdated,
    EventsUpdated {
        calendar_id: CalendarId,
    },
    /// 到达提醒时间的日程（已写入 `fired_at` 防重复弹出）。
    ReminderDue(DueReminder),
    /// 远端操作失败提示。
    SyncNotice {
        calendar_id: CalendarId,
        message: String,
    },
}

enum EngineCmd {
    SyncNow(Option<CalendarId>),
    FlushPending(CalendarId),
    CheckRemindersNow,
    Shutdown,
}

/// 后台日历同步与提醒调度句柄。
pub struct CalendarEngine {
    cmd_tx: tokio_mpsc::UnboundedSender<EngineCmd>,
    events_rx: Mutex<std_mpsc::Receiver<CalendarEngineEvent>>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl CalendarEngine {
    /// 启动后台日历同步与提醒引擎；`wake` 在发出界面事件时调用以唤醒 CPUI。
    pub fn start(data_dir: impl Into<PathBuf>, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        let data_dir = data_dir.into();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("mini-mail-cal")
            .build()
            .context("创建日历后台运行时失败")?;

        let (cmd_tx, mut cmd_rx) = tokio_mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = std_mpsc::channel();
        let emit = {
            let wake = Arc::clone(&wake);
            move |ev: CalendarEngineEvent| {
                let _ = ev_tx.send(ev);
                wake();
            }
        };

        let db_path = data_dir.join("mail.db");
        let vault_path = data_dir.join("vault.bin");

        runtime.spawn(async move {
            let mut sync_tick = tokio::time::interval(DEFAULT_SYNC_INTERVAL);
            sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut reminder_tick = tokio::time::interval(REMINDER_TICK_INTERVAL);
            reminder_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            // 启动后短延迟即做首轮提醒检查与同步。
            let mut last_sync_by_cal: HashMap<CalendarId, i64> = HashMap::new();

            loop {
                tokio::select! {
                    maybe_cmd = cmd_rx.recv() => {
                        match maybe_cmd {
                            Some(EngineCmd::Shutdown) | None => break,
                            Some(EngineCmd::CheckRemindersNow) => {
                                check_due_reminders(&db_path, &emit).await;
                            }
                            Some(EngineCmd::FlushPending(cal_id)) => {
                                sync_one_calendar(&db_path, &vault_path, cal_id, true, &emit).await;
                                last_sync_by_cal.insert(cal_id, Utc::now().timestamp());
                            }
                            Some(EngineCmd::SyncNow(target)) => {
                                match target {
                                    Some(cal_id) => {
                                        sync_one_calendar(&db_path, &vault_path, cal_id, false, &emit).await;
                                        last_sync_by_cal.insert(cal_id, Utc::now().timestamp());
                                    }
                                    None => {
                                        sync_all_remote_calendars(&db_path, &vault_path, &emit, &mut last_sync_by_cal).await;
                                    }
                                }
                            }
                        }
                    }
                    _ = reminder_tick.tick() => {
                        check_due_reminders(&db_path, &emit).await;
                    }
                    _ = sync_tick.tick() => {
                        sync_all_remote_calendars(&db_path, &vault_path, &emit, &mut last_sync_by_cal).await;
                    }
                }
            }
        });

        Ok(Self {
            cmd_tx,
            events_rx: Mutex::new(ev_rx),
            runtime: Some(runtime),
        })
    }

    /// 触发指定日历或全部远端日历的立即同步。
    pub fn sync_now(&self, calendar_id: Option<CalendarId>) {
        let _ = self.cmd_tx.send(EngineCmd::SyncNow(calendar_id));
    }

    /// 本地编辑远端日历日程后立即触发回写与增量刷新。
    pub fn flush_pending(&self, calendar_id: CalendarId) {
        let _ = self.cmd_tx.send(EngineCmd::FlushPending(calendar_id));
    }

    /// 立即扫描一次到期提醒（例如新建/修改了一个即将开始的日程）。
    pub fn check_reminders_now(&self) {
        let _ = self.cmd_tx.send(EngineCmd::CheckRemindersNow);
    }

    /// 非阻塞拉取全部已产生的日历事件。
    pub fn drain_events(&self) -> Vec<CalendarEngineEvent> {
        let Ok(rx) = self.events_rx.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

impl Drop for CalendarEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(EngineCmd::Shutdown);
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

async fn check_due_reminders(db_path: &Path, emit: &impl Fn(CalendarEngineEvent)) {
    let path = db_path.to_path_buf();
    let res = tokio::task::spawn_blocking(move || -> Result<Vec<DueReminder>> {
        let mut store = Store::open(&path)?;
        let now = Utc::now().timestamp();
        let due = store.list_due_reminders(now)?;
        for item in &due {
            let _ = store.mark_reminder_fired(item.event_id, item.occurrence_start, now);
        }
        Ok(due)
    })
    .await;

    if let Ok(Ok(due_list)) = res {
        for item in due_list {
            emit(CalendarEngineEvent::ReminderDue(item));
        }
    }
}

async fn sync_all_remote_calendars(
    db_path: &Path,
    vault_path: &Path,
    emit: &impl Fn(CalendarEngineEvent),
    last_sync_by_cal: &mut HashMap<CalendarId, i64>,
) {
    let path = db_path.to_path_buf();
    let cals = match tokio::task::spawn_blocking(move || -> Result<Vec<Calendar>> {
        let store = Store::open(&path)?;
        Ok(store
            .list_calendars()?
            .into_iter()
            .filter(|c| c.kind.supports_remote_sync())
            .collect())
    })
    .await
    {
        Ok(Ok(list)) => list,
        _ => return,
    };

    for cal in cals {
        sync_one_calendar(db_path, vault_path, cal.id, false, emit).await;
        last_sync_by_cal.insert(cal.id, Utc::now().timestamp());
    }
}

async fn sync_one_calendar(
    db_path: &Path,
    vault_path: &Path,
    calendar_id: CalendarId,
    pending_only_if_unchanged: bool,
    emit: &impl Fn(CalendarEngineEvent),
) {
    let db_clone = db_path.to_path_buf();
    let cal = match tokio::task::spawn_blocking(move || -> Result<Option<Calendar>> {
        let store = Store::open(&db_clone)?;
        store.calendar(calendar_id)
    })
    .await
    {
        Ok(Ok(Some(c))) => c,
        _ => return,
    };
    if !cal.kind.supports_remote_sync() {
        return;
    }

    emit(CalendarEngineEvent::SyncState {
        calendar_id,
        state: CalendarSyncState::Syncing,
    });

    let outcome = match cal.kind {
        CalendarKind::Local => Ok(()),
        CalendarKind::IcsSubscription => sync_ics_subscription_cal(db_path, &cal).await,
        CalendarKind::CalDav => {
            sync_caldav_cal(db_path, vault_path, &cal, pending_only_if_unchanged).await
        }
        CalendarKind::Google => {
            sync_google_cal(db_path, vault_path, &cal, pending_only_if_unchanged).await
        }
        CalendarKind::Microsoft => {
            sync_microsoft_cal(db_path, vault_path, &cal, pending_only_if_unchanged).await
        }
    };

    match outcome {
        Ok(()) => {
            let db_ok = db_path.to_path_buf();
            let now = Utc::now().timestamp();
            let _ = tokio::task::spawn_blocking(move || -> Result<()> {
                let mut store = Store::open(&db_ok)?;
                if let Some(latest) = store.calendar(calendar_id)? {
                    store.update_calendar_sync_meta(
                        calendar_id,
                        latest.sync_token.as_deref(),
                        latest.ctag.as_deref(),
                        Some(now),
                        None,
                    )?;
                }
                Ok(())
            })
            .await;
            emit(CalendarEngineEvent::SyncState {
                calendar_id,
                state: CalendarSyncState::Idle,
            });
            emit(CalendarEngineEvent::EventsUpdated { calendar_id });
            emit(CalendarEngineEvent::CalendarsUpdated);
        }
        Err(err) => {
            let msg = format!("{err:#}");
            let is_auth = is_oauth_reauth_required(&err)
                || err.chain().any(|c| {
                    c.downcast_ref::<google::GoogleCalendarAuthError>()
                        .is_some()
                        || c.downcast_ref::<microsoft::MicrosoftCalendarAuthError>()
                            .is_some()
                });
            let db_err = db_path.to_path_buf();
            let msg_save = msg.clone();
            let _ = tokio::task::spawn_blocking(move || -> Result<()> {
                let mut store = Store::open(&db_err)?;
                if let Some(latest) = store.calendar(calendar_id)? {
                    store.update_calendar_sync_meta(
                        calendar_id,
                        latest.sync_token.as_deref(),
                        latest.ctag.as_deref(),
                        None,
                        Some(&msg_save),
                    )?;
                }
                Ok(())
            })
            .await;
            emit(CalendarEngineEvent::SyncState {
                calendar_id,
                state: if is_auth {
                    CalendarSyncState::AuthRequired(msg.clone())
                } else {
                    CalendarSyncState::Error(msg.clone())
                },
            });
            emit(CalendarEngineEvent::CalendarsUpdated);
            log::warn!("日历 {} ({}) 同步失败：{msg}", cal.id, cal.name);
        }
    }
}

async fn sync_ics_subscription_cal(db_path: &Path, cal: &Calendar) -> Result<()> {
    let url = cal
        .remote_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("订阅日历缺少 URL"))?;
    let res = ics_sub::fetch_subscription(url, cal.ctag.as_deref()).await?;
    if res.not_modified {
        return Ok(());
    }
    let cal_id = cal.id;
    let db = db_path.to_path_buf();
    let new_etag = res.new_etag.clone();
    let events = res.events;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut store = Store::open(&db)?;
        let present: Vec<String> = events.iter().map(|e| e.uid.clone()).collect();
        store.apply_remote_calendar_batch(cal_id, &events, &[], Some(&present))?;
        store.update_calendar_sync_meta(
            cal_id,
            None,
            new_etag.as_deref(),
            Some(Utc::now().timestamp()),
            None,
        )?;
        Ok(())
    })
    .await
    .context("写入订阅日历数据任务异常")??;
    Ok(())
}

async fn sync_caldav_cal(
    db_path: &Path,
    vault_path: &Path,
    cal: &Calendar,
    _pending_only: bool,
) -> Result<()> {
    let collection_url = cal
        .remote_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("CalDAV 日历缺少集合 URL"))?
        .to_owned();
    let auth = load_caldav_auth(db_path, vault_path, cal).await?;

    // 1. 先回写本地挂起的创建/更新/删除操作。
    let db_ops = db_path.to_path_buf();
    let cal_id = cal.id;
    let ops = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = Store::open(&db_ops)?;
        store.list_calendar_pending_ops(cal_id)
    })
    .await??;

    for op in ops {
        match op.kind {
            CalendarPendingOpKind::UpsertEvent { event_id } => {
                let db_r = db_path.to_path_buf();
                let maybe_ev = tokio::task::spawn_blocking(move || -> Result<_> {
                    let store = Store::open(&db_r)?;
                    store.calendar_event(event_id)
                })
                .await??;
                if let Some(ev) = maybe_ev {
                    let (href, etag) = caldav::put_event(&collection_url, &auth, &ev).await?;
                    let db_w = db_path.to_path_buf();
                    tokio::task::spawn_blocking(move || -> Result<()> {
                        let mut store = Store::open(&db_w)?;
                        store.update_event_remote_meta(event_id, &href, etag.as_deref())?;
                        store.complete_calendar_pending_op(op.id)?;
                        Ok(())
                    })
                    .await??;
                } else {
                    let db_w = db_path.to_path_buf();
                    let _ = tokio::task::spawn_blocking(move || -> Result<()> {
                        let mut store = Store::open(&db_w)?;
                        store.complete_calendar_pending_op(op.id)
                    })
                    .await;
                }
            }
            CalendarPendingOpKind::DeleteEvent {
                remote_href,
                remote_etag,
                ..
            } => {
                if let Some(href) = remote_href.as_deref() {
                    caldav::delete_event(&collection_url, &auth, href, remote_etag.as_deref())
                        .await?;
                }
                let db_w = db_path.to_path_buf();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut store = Store::open(&db_w)?;
                    store.complete_calendar_pending_op(op.id)
                })
                .await??;
            }
        }
    }

    // 2. 拉取远端增量或全量更新。
    let batch = caldav::sync_collection(
        &collection_url,
        &auth,
        cal.ctag.as_deref(),
        cal.sync_token.as_deref(),
    )
    .await?;

    let db_w = db_path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut store = Store::open(&db_w)?;
        let present = batch
            .full_snapshot
            .then_some(batch.present_hrefs.as_slice());
        store.apply_remote_calendar_batch(
            cal_id,
            &batch.upserted,
            &batch.deleted_hrefs,
            present,
        )?;
        store.update_calendar_sync_meta(
            cal_id,
            batch.new_sync_token.as_deref(),
            batch.new_ctag.as_deref(),
            Some(Utc::now().timestamp()),
            None,
        )?;
        Ok(())
    })
    .await??;
    Ok(())
}

async fn sync_google_cal(
    db_path: &Path,
    vault_path: &Path,
    cal: &Calendar,
    _pending_only: bool,
) -> Result<()> {
    let account_id = cal
        .account_id
        .ok_or_else(|| anyhow!("Google 日历未关联 Gmail 账户"))?;
    let remote_cal_id = cal
        .remote_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("primary")
        .to_owned();
    let api_base = cal.remote_url.clone();
    let access_token = resolve_google_access_token(vault_path, account_id).await?;

    let db_ops = db_path.to_path_buf();
    let cal_id = cal.id;
    let ops = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = Store::open(&db_ops)?;
        store.list_calendar_pending_ops(cal_id)
    })
    .await??;

    for op in ops {
        match op.kind {
            CalendarPendingOpKind::UpsertEvent { event_id } => {
                let db_r = db_path.to_path_buf();
                let maybe_ev = tokio::task::spawn_blocking(move || -> Result<_> {
                    let store = Store::open(&db_r)?;
                    store.calendar_event(event_id)
                })
                .await??;
                if let Some(ev) = maybe_ev {
                    let (rid, etag) = google::upsert_event(
                        &access_token,
                        &remote_cal_id,
                        &ev,
                        api_base.as_deref(),
                    )
                    .await?;
                    let db_w = db_path.to_path_buf();
                    tokio::task::spawn_blocking(move || -> Result<()> {
                        let mut store = Store::open(&db_w)?;
                        store.update_event_remote_meta(event_id, &rid, etag.as_deref())?;
                        store.complete_calendar_pending_op(op.id)?;
                        Ok(())
                    })
                    .await??;
                } else {
                    let db_w = db_path.to_path_buf();
                    let _ = tokio::task::spawn_blocking(move || -> Result<()> {
                        let mut store = Store::open(&db_w)?;
                        store.complete_calendar_pending_op(op.id)
                    })
                    .await;
                }
            }
            CalendarPendingOpKind::DeleteEvent { remote_href, .. } => {
                if let Some(rid) = remote_href.as_deref() {
                    google::delete_event(&access_token, &remote_cal_id, rid, api_base.as_deref())
                        .await?;
                }
                let db_w = db_path.to_path_buf();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut store = Store::open(&db_w)?;
                    store.complete_calendar_pending_op(op.id)
                })
                .await??;
            }
        }
    }

    let batch = google::sync_events(
        &access_token,
        &remote_cal_id,
        cal.sync_token.as_deref(),
        api_base.as_deref(),
    )
    .await?;

    let db_w = db_path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut store = Store::open(&db_w)?;
        let present: Vec<String> = batch
            .upserted
            .iter()
            .filter_map(|e| e.remote_href.clone())
            .collect();
        let present_opt = batch.full_snapshot.then_some(present.as_slice());
        store.apply_remote_calendar_batch(
            cal_id,
            &batch.upserted,
            &batch.deleted_remote_ids,
            present_opt,
        )?;
        store.update_calendar_sync_meta(
            cal_id,
            batch.next_sync_token.as_deref(),
            None,
            Some(Utc::now().timestamp()),
            None,
        )?;
        Ok(())
    })
    .await??;
    Ok(())
}

async fn sync_microsoft_cal(
    db_path: &Path,
    vault_path: &Path,
    cal: &Calendar,
    _pending_only: bool,
) -> Result<()> {
    let account_id = cal
        .account_id
        .ok_or_else(|| anyhow!("Outlook 日历未关联 Microsoft 账户"))?;
    let remote_cal_id = cal
        .remote_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("Outlook 日历缺少远端 ID"))?
        .to_owned();
    let api_base = cal.remote_url.clone();
    let graph_token = resolve_microsoft_graph_token(vault_path, account_id).await?;

    let db_ops = db_path.to_path_buf();
    let cal_id = cal.id;
    let ops = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = Store::open(&db_ops)?;
        store.list_calendar_pending_ops(cal_id)
    })
    .await??;

    for op in ops {
        match op.kind {
            CalendarPendingOpKind::UpsertEvent { event_id } => {
                let db_r = db_path.to_path_buf();
                let maybe_ev = tokio::task::spawn_blocking(move || -> Result<_> {
                    let store = Store::open(&db_r)?;
                    store.calendar_event(event_id)
                })
                .await??;
                if let Some(ev) = maybe_ev {
                    let (rid, ck) = microsoft::upsert_event(
                        &graph_token,
                        &remote_cal_id,
                        &ev,
                        api_base.as_deref(),
                    )
                    .await?;
                    let db_w = db_path.to_path_buf();
                    tokio::task::spawn_blocking(move || -> Result<()> {
                        let mut store = Store::open(&db_w)?;
                        store.update_event_remote_meta(event_id, &rid, ck.as_deref())?;
                        store.complete_calendar_pending_op(op.id)?;
                        Ok(())
                    })
                    .await??;
                } else {
                    let db_w = db_path.to_path_buf();
                    let _ = tokio::task::spawn_blocking(move || -> Result<()> {
                        let mut store = Store::open(&db_w)?;
                        store.complete_calendar_pending_op(op.id)
                    })
                    .await;
                }
            }
            CalendarPendingOpKind::DeleteEvent { remote_href, .. } => {
                if let Some(rid) = remote_href.as_deref() {
                    microsoft::delete_event(&graph_token, rid, api_base.as_deref()).await?;
                }
                let db_w = db_path.to_path_buf();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut store = Store::open(&db_w)?;
                    store.complete_calendar_pending_op(op.id)
                })
                .await??;
            }
        }
    }

    let batch = microsoft::sync_events(
        &graph_token,
        &remote_cal_id,
        cal.sync_token.as_deref(),
        api_base.as_deref(),
    )
    .await?;

    let db_w = db_path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut store = Store::open(&db_w)?;
        let present: Vec<String> = batch
            .upserted
            .iter()
            .filter_map(|e| e.remote_href.clone())
            .collect();
        let present_opt = batch.full_snapshot.then_some(present.as_slice());
        store.apply_remote_calendar_batch(
            cal_id,
            &batch.upserted,
            &batch.deleted_remote_ids,
            present_opt,
        )?;
        store.update_calendar_sync_meta(
            cal_id,
            batch.next_delta_link.as_deref(),
            None,
            Some(Utc::now().timestamp()),
            None,
        )?;
        Ok(())
    })
    .await??;
    Ok(())
}

async fn load_caldav_auth(db_path: &Path, vault_path: &Path, cal: &Calendar) -> Result<CalDavAuth> {
    let db = db_path.to_path_buf();
    let vp = vault_path.to_path_buf();
    let cal_id = cal.id;
    let cal_user = cal.username.clone();
    let acc_id = cal.account_id;

    let (username, secret_opt, cred_opt) = tokio::task::spawn_blocking(move || -> Result<_> {
        let vault = Vault::open(&vp)?;
        let standalone = vault.get_caldav_secret(cal_id).map(str::to_owned);
        let (acc_login, acc_cred) = if let Some(aid) = acc_id {
            let store = Store::open(&db)?;
            let login = store.account(aid)?.map(|a| a.login);
            (login, vault.get(aid).cloned())
        } else {
            (None, None)
        };
        let user = cal_user
            .filter(|s| !s.trim().is_empty())
            .or(acc_login)
            .unwrap_or_default();
        Ok((user, standalone, acc_cred))
    })
    .await??;

    if let Some(sec) = secret_opt.filter(|s| !s.is_empty()) {
        return Ok(CalDavAuth::Basic {
            username,
            password: sec,
        });
    }
    if let Some(cred) = cred_opt.as_ref() {
        match cred {
            Credential::Password { secret } => {
                return Ok(CalDavAuth::Basic {
                    username,
                    password: secret.clone(),
                });
            }
            Credential::OAuth2 { access_token, .. } => {
                return Ok(CalDavAuth::Bearer(access_token.clone()));
            }
        }
    }
    bail!("未找到该 CalDAV 日历的登录凭据，请在日历设置中补充授权码或密码")
}

/// 获取指定 Gmail 账户有效的 Google OAuth2 Access Token（到期自动刷新并写回 Vault）。
pub async fn resolve_google_access_token(vault_path: &Path, account_id: i64) -> Result<String> {
    let vp = vault_path.to_path_buf();
    let cred = tokio::task::spawn_blocking(move || -> Result<Option<Credential>> {
        let vault = Vault::open(&vp)?;
        Ok(vault.get(account_id).cloned())
    })
    .await??
    .ok_or_else(|| anyhow!("未找到该 Google 账户的 OAuth2 凭据"))?;

    let Credential::OAuth2 {
        provider: OAuthProvider::Google,
        client_id,
        client_secret,
        access_token,
        refresh_token,
        expires_at,
        graph_access_token,
        graph_expires_at,
    } = &cred
    else {
        bail!("该账户未采用 Google OAuth2 登录，无法同步 Google 日历");
    };

    if expires_at.is_none_or(|exp| !is_token_expiring(exp)) {
        return Ok(access_token.clone());
    }
    let cid = if !client_id.trim().is_empty() {
        client_id.clone()
    } else {
        OAuthConfig::env_client_id(OAuthProvider::Google)
    };
    let cfg = OAuthConfig::for_provider_with_secret(
        OAuthProvider::Google,
        &cid,
        client_secret.as_deref(),
    );
    let eff_secret = cfg.client_secret.clone();
    let refreshed = refresh_access_token(&cfg, refresh_token).await?;
    let next_token = refreshed.access_token.clone();
    let mut updated = refreshed.into_credential_with_secret(cid, eff_secret);
    if let Credential::OAuth2 {
        graph_access_token: dst_gt,
        graph_expires_at: dst_ge,
        ..
    } = &mut updated
    {
        *dst_gt = graph_access_token.clone();
        *dst_ge = *graph_expires_at;
    }
    let vp_w = vault_path.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut vault = Vault::open(&vp_w)?;
        vault.set(account_id, updated)
    })
    .await;
    Ok(next_token)
}

/// 获取指定 Outlook 账户面向 Microsoft Graph 的专属 Access Token（到期用 refresh_token 单独刷新并缓存）。
pub async fn resolve_microsoft_graph_token(vault_path: &Path, account_id: i64) -> Result<String> {
    let vp = vault_path.to_path_buf();
    let cred = tokio::task::spawn_blocking(move || -> Result<Option<Credential>> {
        let vault = Vault::open(&vp)?;
        Ok(vault.get(account_id).cloned())
    })
    .await??
    .ok_or_else(|| anyhow!("未找到该 Outlook 账户的 OAuth2 凭据"))?;

    let Credential::OAuth2 {
        provider: OAuthProvider::Microsoft,
        client_id,
        client_secret,
        access_token,
        refresh_token,
        expires_at,
        graph_access_token,
        graph_expires_at,
    } = &cred
    else {
        bail!("该账户未采用 Microsoft OAuth2 登录，无法同步 Outlook 日历");
    };

    if let Some(gt) = graph_access_token.as_deref().filter(|s| !s.is_empty())
        && graph_expires_at.is_some_and(|exp| !is_token_expiring(exp))
    {
        return Ok(gt.to_owned());
    }

    let cid = if !client_id.trim().is_empty() {
        client_id.clone()
    } else {
        OAuthConfig::env_client_id(OAuthProvider::Microsoft)
    };
    let cfg = OAuthConfig::for_provider_with_secret(
        OAuthProvider::Microsoft,
        &cid,
        client_secret.as_deref(),
    );
    let eff_secret = cfg.client_secret.clone();
    let refreshed = refresh_microsoft_graph_token(&cfg, refresh_token).await?;
    let next_graph = refreshed.access_token.clone();
    let next_refresh = if refreshed.refresh_token.is_empty() {
        refresh_token.clone()
    } else {
        refreshed.refresh_token
    };
    let updated = Credential::OAuth2 {
        provider: OAuthProvider::Microsoft,
        client_id: cid,
        client_secret: eff_secret,
        access_token: access_token.clone(),
        refresh_token: next_refresh,
        expires_at: *expires_at,
        graph_access_token: Some(next_graph.clone()),
        graph_expires_at: Some(refreshed.expires_at),
    };
    let vp_w = vault_path.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut vault = Vault::open(&vp_w)?;
        vault.set(account_id, updated)
    })
    .await;
    Ok(next_graph)
}

/// 阻塞辅助：探测 CalDAV 远端日历列表（供 UI 添加日历向导在后台线程调用，避免 UI crate 直接依赖 tokio）。
pub fn discover_caldav_blocking(
    base_url: &str,
    auth: &CalDavAuth,
) -> Result<Vec<caldav::DiscoveredCalDavCalendar>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 CalDAV 探测运行时失败")?;
    rt.block_on(caldav::discover_calendars(base_url, auth))
}

/// 阻塞辅助：测试并拉取一次 ICS 网络订阅（供 UI 订阅向导验证链接）。
pub fn probe_ics_subscription_blocking(raw_url: &str) -> Result<ics_sub::IcsSubscriptionResult> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 ICS 订阅测试运行时失败")?;
    rt.block_on(ics_sub::fetch_subscription(raw_url, None))
}

/// 阻塞辅助：列出指定 Gmail 账户的 Google Calendar 日历列表。
pub fn discover_google_calendars_blocking(
    vault_path: &Path,
    account_id: i64,
    base_url: Option<&str>,
) -> Result<Vec<google::GoogleCalendarInfo>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 Google 日历探测运行时失败")?;
    rt.block_on(async {
        let token = resolve_google_access_token(vault_path, account_id).await?;
        google::list_calendars(&token, base_url).await
    })
}

/// 阻塞辅助：列出指定 Outlook 账户的 Microsoft Graph 日历列表。
pub fn discover_microsoft_calendars_blocking(
    vault_path: &Path,
    account_id: i64,
    base_url: Option<&str>,
) -> Result<Vec<microsoft::MicrosoftCalendarInfo>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 Outlook 日历探测运行时失败")?;
    rt.block_on(async {
        let token = resolve_microsoft_graph_token(vault_path, account_id).await?;
        microsoft::list_calendars(&token, base_url).await
    })
}
