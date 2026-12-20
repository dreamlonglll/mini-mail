//! 接入 mail-core 的同步引擎（直连模式，跑服务器上的全部账户）。
//!
//! - [`EngineHub`]：持有 `SyncEngine`、各账户的同步状态、变更通知（唤醒长轮询）和
//!   回填 / 搜索完成信号；
//! - 事件循环（[`spawn_event_loop`]）：引擎每产出事件就被唤醒，记录账户状态、把回写失败和
//!   账户状态变化写成变更流里的事件、新邮件到达时预取原文、通知长轮询；
//! - 后台核对（[`scan_accounts`]、[`sweep_folders`]）：发现命令行导入 / 移除的账户、凭据文件变化，
//!   定期同步收件箱以外的文件夹。
//!
//! `SyncEngine` 自带 tokio 运行时，析构时会阻塞等它关闭，所以不能在异步上下文里析构：
//! 停止时一律交给独立线程（[`drop_engine`]）。

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use mail_core::model::{AccountId, FolderId, FolderRole, MessageId};
use mail_core::relay::proto::{AccountSyncStatus, ServerEvent};
use mail_core::store::Store;
use mail_core::sync::{AccountSyncState, SyncEngine, SyncEvent};
use tokio::sync::{Notify, broadcast, watch};

use crate::api::AppState;
use crate::raw_cache::RawKey;

/// 同一个文件夹两次按需同步之间至少间隔多久（客户端频繁翻页时不重复触发）。
const FOLDER_SYNC_THROTTLE: Duration = Duration::from_secs(60);
/// 一次新邮件事件最多预取几封原文。
const PREFETCH_PER_EVENT: usize = 20;
/// 事件循环在没有被唤醒时多久自查一次。
const EVENT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// 回填、搜索完成的信号（同步引擎的 `OlderLoaded` / `RemoteSearchDone`）。
#[derive(Clone, Debug)]
pub enum EngineSignal {
    OlderLoaded {
        account: AccountId,
        folder: FolderId,
        added: usize,
        has_more: bool,
    },
    SearchDone {
        account: AccountId,
        folder: FolderId,
        query: String,
        matched_ids: Vec<MessageId>,
        error: Option<String>,
    },
}

/// 账户状态的大类：只有大类变化时才写进变更流，避免每次同步都产生事件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusClass {
    Healthy,
    AuthFailed,
    Error,
}

fn status_class(status: &AccountSyncStatus) -> StatusClass {
    match status {
        AccountSyncStatus::AuthFailed { .. } => StatusClass::AuthFailed,
        AccountSyncStatus::Error { .. } => StatusClass::Error,
        AccountSyncStatus::Idle
        | AccountSyncStatus::Syncing { .. }
        | AccountSyncStatus::Listening => StatusClass::Healthy,
    }
}

/// 同步引擎的账户状态 → 接口里的同步状态。
pub fn to_sync_status(state: AccountSyncState) -> AccountSyncStatus {
    match state {
        AccountSyncState::Idle => AccountSyncStatus::Idle,
        AccountSyncState::Syncing(message) => AccountSyncStatus::Syncing { message },
        AccountSyncState::Listening => AccountSyncStatus::Listening,
        AccountSyncState::AuthFailed(message) => AccountSyncStatus::AuthFailed { message },
        AccountSyncState::Error(message) => AccountSyncStatus::Error { message },
    }
}

/// 同步引擎与它周边的共享状态。
pub struct EngineHub {
    engine: Mutex<Option<SyncEngine>>,
    wake: Arc<Notify>,
    statuses: Mutex<HashMap<AccountId, AccountSyncStatus>>,
    changes: watch::Sender<u64>,
    signals: broadcast::Sender<EngineSignal>,
    shutting_down: AtomicBool,
    folder_sync_requests: Mutex<HashMap<FolderId, Instant>>,
    /// 回填已到头的文件夹：文件夹 → (当时的 UIDVALIDITY, 当时本地最小 UID)。
    older_exhausted: Mutex<HashMap<FolderId, (Option<u32>, u32)>>,
    /// 上次核对时各账户配置的指纹，以及凭据文件的修改时间；还没核对过时为 `None`。
    account_fingerprints: Mutex<Option<AccountSnapshot>>,
}

/// 一次账户核对的结果：各账户配置的指纹，以及凭据文件的修改时间。
type AccountSnapshot = (HashMap<AccountId, u64>, Option<SystemTime>);

impl Default for EngineHub {
    fn default() -> Self {
        EngineHub::new()
    }
}

impl EngineHub {
    pub fn new() -> EngineHub {
        let (changes, _) = watch::channel(0);
        let (signals, _) = broadcast::channel(256);
        EngineHub {
            engine: Mutex::new(None),
            wake: Arc::new(Notify::new()),
            statuses: Mutex::new(HashMap::new()),
            changes,
            signals,
            shutting_down: AtomicBool::new(false),
            folder_sync_requests: Mutex::new(HashMap::new()),
            older_exhausted: Mutex::new(HashMap::new()),
            account_fingerprints: Mutex::new(None),
        }
    }

    /// 同步引擎是否在运行。
    pub fn is_running(&self) -> bool {
        lock(&self.engine).is_some()
    }

    /// 对运行中的同步引擎发指令；引擎没在运行时返回 `false`（指令被忽略）。
    pub fn with_engine(&self, f: impl FnOnce(&SyncEngine)) -> bool {
        match lock(&self.engine).as_ref() {
            Some(engine) => {
                f(engine);
                true
            }
            None => false,
        }
    }

    pub(crate) fn install(&self, engine: SyncEngine) -> Option<SyncEngine> {
        lock(&self.engine).replace(engine)
    }

    pub(crate) fn take(&self) -> Option<SyncEngine> {
        lock(&self.engine).take()
    }

    pub(crate) fn wake_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    fn drain(&self) -> Vec<SyncEvent> {
        lock(&self.engine)
            .as_ref()
            .map(SyncEngine::drain_events)
            .unwrap_or_default()
    }

    /// 通知长轮询：数据可能变了，重新查一次。
    pub fn notify_changed(&self) {
        self.changes
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn subscribe_signals(&self) -> broadcast::Receiver<EngineSignal> {
        self.signals.subscribe()
    }

    /// 服务准备退出：挂着的长轮询立即返回。
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.notify_changed();
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// 账户当前的同步状态（还没收到过引擎的状态时为 `Idle`）。
    pub fn status(&self, account: AccountId) -> AccountSyncStatus {
        lock(&self.statuses)
            .get(&account)
            .cloned()
            .unwrap_or_default()
    }

    /// 记下账户的新状态；大类（正常 / 授权失效 / 出错）变了时返回要写进变更流的事件。
    pub fn update_status(
        &self,
        account: AccountId,
        status: AccountSyncStatus,
    ) -> Option<ServerEvent> {
        let previous = lock(&self.statuses).insert(account, status.clone());
        let before = previous.as_ref().map_or(StatusClass::Healthy, status_class);
        (status_class(&status) != before).then_some(ServerEvent::AccountState {
            account,
            state: status,
        })
    }

    /// 账户被移除后清掉它的状态。
    pub fn forget_account(&self, account: AccountId) {
        lock(&self.statuses).remove(&account);
    }

    /// 让引擎同步一个文件夹（同一文件夹一分钟内只触发一次）。返回是否真的发出了指令。
    pub fn request_folder_sync(&self, account: AccountId, folder: FolderId) -> bool {
        {
            let mut requests = lock(&self.folder_sync_requests);
            if requests
                .get(&folder)
                .is_some_and(|at| at.elapsed() < FOLDER_SYNC_THROTTLE)
            {
                return false;
            }
            requests.insert(folder, Instant::now());
        }
        self.with_engine(|engine| engine.sync_folder(account, folder))
    }

    /// 记下文件夹回填已到头（服务器上没有更早的邮件了）。
    pub fn mark_older_exhausted(&self, folder: FolderId, uidvalidity: Option<u32>, min_uid: u32) {
        lock(&self.older_exhausted).insert(folder, (uidvalidity, min_uid));
    }

    /// 文件夹在当前状态下是否已知回填到头。
    pub fn is_older_exhausted(
        &self,
        folder: FolderId,
        uidvalidity: Option<u32>,
        min_uid: u32,
    ) -> bool {
        lock(&self.older_exhausted).get(&folder) == Some(&(uidvalidity, min_uid))
    }

    fn publish(&self, signal: EngineSignal) {
        // 没有人在等时发送失败，忽略即可。
        let _ = self.signals.send(signal);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 在独立线程里析构同步引擎并等它结束：`SyncEngine` 析构时要关闭它自带的运行时，
/// 不能发生在异步上下文里。
pub fn drop_engine(engine: SyncEngine) {
    if tokio::runtime::Handle::try_current().is_err() {
        drop(engine);
        return;
    }
    let joined = std::thread::Builder::new()
        .name("mail-server-engine-stop".into())
        .spawn(move || drop(engine))
        .map(std::thread::JoinHandle::join);
    match joined {
        Ok(Ok(())) => {}
        Ok(Err(_)) => log::error!("停止同步引擎时线程异常退出"),
        Err(err) => log::error!("无法创建停止同步引擎的线程：{err}"),
    }
}

/// 启动事件循环：同步引擎产出事件时被唤醒，处理完通知长轮询。服务（`AppState`）销毁后自行结束。
pub(crate) fn spawn_event_loop(state: &AppState) {
    let weak = state.downgrade();
    let wake = state.hub.wake_handle();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = wake.notified() => {}
                () = tokio::time::sleep(EVENT_POLL_INTERVAL) => {}
            }
            let Some(state) = AppState::upgrade(&weak) else {
                break;
            };
            let events = state.hub.drain();
            if !events.is_empty() {
                handle_events(&state, events).await;
            }
        }
    });
}

async fn handle_events(state: &AppState, events: Vec<SyncEvent>) {
    let mut changed = false;
    let mut account_events: Vec<(AccountId, ServerEvent)> = Vec::new();
    let mut failures: Vec<(AccountId, Option<FolderId>, String)> = Vec::new();
    let mut new_mail: Vec<(AccountId, Vec<MessageId>)> = Vec::new();

    for event in events {
        match event {
            SyncEvent::AccountState {
                account_id,
                state: engine_state,
            } => {
                let status = to_sync_status(engine_state);
                if let Some(event) = state.hub.update_status(account_id, status) {
                    account_events.push((account_id, event));
                }
            }
            SyncEvent::FoldersUpdated { .. }
            | SyncEvent::MessagesUpdated { .. }
            | SyncEvent::BodyReady { .. }
            | SyncEvent::BodyFailed { .. } => changed = true,
            SyncEvent::NewMail {
                account_id,
                message_ids,
                ..
            } => {
                changed = true;
                new_mail.push((account_id, message_ids));
            }
            SyncEvent::OperationFailed {
                account_id,
                folder_id,
                message,
            } => failures.push((account_id, folder_id, message)),
            SyncEvent::OlderLoaded {
                account_id,
                folder_id,
                added,
                has_more,
            } => {
                changed |= added > 0;
                state.hub.publish(EngineSignal::OlderLoaded {
                    account: account_id,
                    folder: folder_id,
                    added,
                    has_more,
                });
            }
            SyncEvent::RemoteSearchDone {
                account_id,
                folder_id,
                query,
                matched_ids,
                error,
                ..
            } => {
                changed |= !matched_ids.is_empty();
                state.hub.publish(EngineSignal::SearchDone {
                    account: account_id,
                    folder: folder_id,
                    query,
                    matched_ids,
                    error,
                });
            }
        }
    }

    if !failures.is_empty() || !account_events.is_empty() {
        changed = true;
        let tracker_state = state.clone();
        let recorded = state
            .with_mail_blocking(move |store| {
                for (account, folder, message) in failures {
                    log::warn!("账户 {account} 的回写操作失败：{message}");
                    let folder_path = match folder {
                        Some(id) => store.folder(id)?.map(|f| f.path),
                        None => None,
                    };
                    let op_id = tracker_state
                        .ops
                        .attribute_failure(store, account, folder, &message)
                        .unwrap_or_else(|err| {
                            log::warn!("推断回写失败对应的操作失败：{err:#}");
                            None
                        });
                    record_event(
                        store,
                        account,
                        &ServerEvent::OperationFailed {
                            account,
                            op_id,
                            folder: folder_path,
                            message,
                        },
                    )?;
                }
                for (account, event) in account_events {
                    record_event(store, account, &event)?;
                }
                Ok(())
            })
            .await;
        if let Err(err) = recorded {
            log::error!("记录服务器事件失败：{err:#}");
        }
    }

    for (account, ids) in new_mail {
        prefetch_new_mail(state, account, ids);
    }
    if changed {
        state.hub.notify_changed();
    }
}

/// 把一条事件写进变更流。
pub fn record_event(
    store: &mut Store,
    account: AccountId,
    event: &ServerEvent,
) -> anyhow::Result<i64> {
    let kind = match event {
        ServerEvent::OperationFailed { .. } => "operation_failed",
        ServerEvent::AccountState { .. } => "account_state",
        ServerEvent::Unknown => "unknown",
    };
    let payload = serde_json::to_string(event)?;
    store.append_server_event(account, kind, &payload)
}

/// 新邮件到达后在后台预取原文（不超过 `prefetch_max_bytes` 的），手机打开就能读。
fn prefetch_new_mail(state: &AppState, account: AccountId, ids: Vec<MessageId>) {
    let max = u64::from(state.options.prefetch_max_bytes);
    if max == 0 || state.raw.max_bytes() == 0 || ids.is_empty() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let wanted = state
            .with_mail_blocking(move |store| {
                let Some(account) = store.account(account)? else {
                    return Ok(None);
                };
                let mut items = Vec::new();
                for id in ids.into_iter().take(PREFETCH_PER_EVENT) {
                    let Some(message) = store.message(id)? else {
                        continue;
                    };
                    if u64::from(message.size) > max {
                        continue;
                    }
                    let Some(folder) = store.folder(message.folder_id)? else {
                        continue;
                    };
                    let Some(uidvalidity) = store
                        .folder_sync_state(folder.id)?
                        .and_then(|s| s.uidvalidity)
                    else {
                        continue;
                    };
                    items.push(RawKey {
                        account: account.id,
                        folder: folder.path,
                        uidvalidity,
                        uid: message.uid,
                    });
                }
                Ok(Some((account, items)))
            })
            .await;
        let (account, keys) = match wanted {
            Ok(Some(found)) => found,
            Ok(None) => return,
            Err(err) => {
                log::warn!("准备预取新邮件失败：{err:#}");
                return;
            }
        };
        for key in keys {
            if state.raw_cache_get(&key).await.is_some() {
                continue;
            }
            match state
                .imap
                .fetch_raw(&account, &key.folder, key.uidvalidity, key.uid)
                .await
            {
                Ok(raw) => state.raw_cache_put(key, raw).await,
                Err(err) => {
                    log::debug!(
                        "预取新邮件原文失败（{} UID {}）：{err}",
                        key.folder,
                        key.uid
                    );
                    break;
                }
            }
        }
    });
}

/// 核对账户列表和凭据文件：发现命令行 `accounts import` / `accounts remove` 的改动后，
/// 让同步引擎重新加载账户、配置变了的账户重连，并清掉已移除账户的缓存和状态。
pub async fn scan_accounts(state: &AppState) {
    let vault_path = state.paths.vault();
    let scanned = state
        .with_mail_blocking_existing(|store| {
            let accounts = store.list_accounts()?;
            Ok(accounts
                .iter()
                .map(|account| {
                    // 只看影响收发信连接的字段；显示名、签名等变了不必重连。
                    let mut hasher = DefaultHasher::new();
                    format!(
                        "{:?}",
                        (
                            &account.email,
                            &account.login,
                            &account.imap,
                            &account.smtp,
                            &account.auth,
                            &account.source,
                        )
                    )
                    .hash(&mut hasher);
                    (account.id, hasher.finish())
                })
                .collect::<HashMap<AccountId, u64>>())
        })
        .await;
    let current = match scanned {
        Ok(Some(current)) => current,
        Ok(None) => HashMap::new(),
        Err(err) => {
            log::warn!("核对账户列表失败：{err:#}");
            return;
        }
    };
    let vault_modified = std::fs::metadata(&vault_path)
        .and_then(|meta| meta.modified())
        .ok();

    let previous = lock(&state.hub.account_fingerprints).replace((current.clone(), vault_modified));
    let Some((previous, previous_vault)) = previous else {
        // 第一次核对只记基线。引擎启动时已经加载过一次账户，但「引擎启动」到「记下基线」之间
        // 用命令行导入的账户会被算进基线、却没被引擎加载；这里补一次重新加载，关掉这个窗口。
        // 重新加载对已在运行的账户只是唤醒，不会断开重连。
        state.hub.with_engine(|engine| engine.reload_accounts());
        return;
    };
    let changed: Vec<AccountId> = current
        .iter()
        .filter(|(id, hash)| previous.get(id).is_some_and(|old| old != *hash))
        .map(|(id, _)| *id)
        .collect();
    let added = current
        .keys()
        .filter(|id| !previous.contains_key(id))
        .count();
    let removed: Vec<AccountId> = previous
        .keys()
        .filter(|id| !current.contains_key(id))
        .copied()
        .collect();
    let vault_changed = previous_vault != vault_modified;
    if changed.is_empty() && added == 0 && removed.is_empty() && !vault_changed {
        return;
    }

    log::info!(
        "发现账户变化（新增 {}、修改 {}、移除 {}、凭据文件{}），重新加载账户",
        added,
        changed.len(),
        removed.len(),
        if vault_changed {
            "有变化"
        } else {
            "无变化"
        }
    );
    for id in &removed {
        forget_account(state, *id).await;
    }
    for id in &changed {
        state.imap.forget(*id);
    }
    if vault_changed {
        // 凭据变了：下载原文的连接下次重新登录；引擎里等待重新授权的账户会被唤醒重试。
        for id in current.keys() {
            state.imap.forget(*id);
        }
    }
    state.hub.with_engine(|engine| {
        engine.reload_accounts();
        for id in &changed {
            engine.reconnect_account(*id);
        }
    });
    state.hub.notify_changed();
}

/// 账户被移除后清掉它在本进程里的缓存与状态。
pub async fn forget_account(state: &AppState, account: AccountId) {
    state.imap.forget(account);
    state.hub.forget_account(account);
    state.ops.forget_account(account);
    let raw = state.clone();
    let _ = tokio::task::spawn_blocking(move || raw.raw.remove_account(account)).await;
}

/// 定期同步收件箱以外、已经同步过的文件夹（收件箱由 IDLE 实时推送）。
pub async fn sweep_folders(state: &AppState) {
    if !state.hub.is_running() {
        return;
    }
    let folders = state
        .with_mail_blocking_existing(|store| {
            Ok(store
                .folders_with_uidvalidity()?
                .into_iter()
                .filter(|(folder, uidvalidity)| {
                    folder.selectable && uidvalidity.is_some() && folder.role != FolderRole::Inbox
                })
                .map(|(folder, _)| (folder.account_id, folder.id))
                .collect::<Vec<_>>())
        })
        .await;
    let folders = match folders {
        Ok(Some(folders)) => folders,
        Ok(None) => return,
        Err(err) => {
            log::warn!("读取待同步文件夹失败：{err:#}");
            return;
        }
    };
    let accounts: HashSet<AccountId> = folders.iter().map(|(account, _)| *account).collect();
    log::debug!(
        "定期同步 {} 个账户的 {} 个文件夹",
        accounts.len(),
        folders.len()
    );
    for (account, folder) in folders {
        state.hub.request_folder_sync(account, folder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_state_events_only_on_class_change() {
        let hub = EngineHub::new();
        assert_eq!(hub.status(1), AccountSyncStatus::Idle);
        assert!(
            hub.update_status(
                1,
                AccountSyncStatus::Syncing {
                    message: "同步中".into()
                }
            )
            .is_none()
        );
        assert!(hub.update_status(1, AccountSyncStatus::Listening).is_none());
        let failed = hub
            .update_status(
                1,
                AccountSyncStatus::AuthFailed {
                    message: "密码错误".into(),
                },
            )
            .unwrap();
        assert!(matches!(
            failed,
            ServerEvent::AccountState {
                account: 1,
                state: AccountSyncStatus::AuthFailed { .. }
            }
        ));
        // 同一类里换了说明不再重复下发。
        assert!(
            hub.update_status(
                1,
                AccountSyncStatus::AuthFailed {
                    message: "还是密码错误".into(),
                }
            )
            .is_none()
        );
        assert!(hub.update_status(1, AccountSyncStatus::Listening).is_some());
        assert_eq!(hub.status(1), AccountSyncStatus::Listening);
        hub.forget_account(1);
        assert_eq!(hub.status(1), AccountSyncStatus::Idle);
    }

    #[test]
    fn folder_sync_requests_are_throttled_and_need_engine() {
        let hub = EngineHub::new();
        // 引擎没在运行：记下请求，但返回 false。
        assert!(!hub.request_folder_sync(1, 10));
        assert!(!hub.request_folder_sync(1, 10));
        assert!(!hub.is_running());

        hub.mark_older_exhausted(10, Some(3), 1);
        assert!(hub.is_older_exhausted(10, Some(3), 1));
        assert!(!hub.is_older_exhausted(10, Some(4), 1));
        assert!(!hub.is_older_exhausted(10, Some(3), 2));
    }

    #[tokio::test]
    async fn change_notifications_wake_subscribers() {
        let hub = EngineHub::new();
        let mut rx = hub.subscribe_changes();
        rx.borrow_and_update();
        hub.notify_changed();
        tokio::time::timeout(Duration::from_secs(1), rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(!hub.is_shutting_down());
        hub.begin_shutdown();
        assert!(hub.is_shutting_down());
    }
}
