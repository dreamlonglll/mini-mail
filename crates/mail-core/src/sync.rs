//! 后台 IMAP 同步引擎：文件夹同步、增量信头拉取（UID + UIDVALIDITY）、按需正文下载、
//! 持久化 `pending_ops` 远端回写与失败回滚、RFC 2177 IDLE 推送、轮询回退与带抖动指数退避重连。
//!
//! 本模块运行在 `mail-core` 自持的轻量 tokio 运行时上，不依赖任何界面库；
//! 所有 SQLite 访问经账户级长期连接与 `spawn_blocking` 执行，不阻塞异步工作线程；
//! 有状态变化时通过调用方传入的 `wake` 回调唤醒界面线程读取事件队列。
//!
//! 直连账户每个账户一个 `account_worker`（IMAP）；经服务器（mail-server）收发的账户每台服务器一个
//! `server_worker`（见 [`server_worker`] 子模块），界面发给账户的指令由 coordinator 按账户来源转发。

mod server_worker;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::{Notify, mpsc as tokio_mpsc};

use self::server_worker::{ServerCmd, server_worker};
use crate::imap::{self, IdleOutcome, ImapAuth, ImapClient};
use crate::mime;
use crate::model::{
    Account, AccountId, Address, Folder, FolderId, FolderRole, MailServerId, MessageId,
    MessageSummary,
};
use crate::oauth::{
    OAuthConfig, is_oauth_reauth_required, is_token_expiring, refresh_access_token,
};
use crate::security::evaluate_sender_auth;
use crate::store::{PendingOp, PendingOpKind, Store};
use crate::vault::{Credential, Vault};

/// 同步引擎参数（默认值面向真实邮箱；单元测试可缩短超时与轮询间隔）。
#[derive(Clone, Debug)]
pub struct SyncConfig {
    pub data_dir: PathBuf,
    /// 单次网络操作无进展超时。
    pub io_timeout: Duration,
    /// 不支持 IDLE 时的轮询间隔（默认 5 分钟）。
    pub poll_interval: Duration,
    /// RFC 2177 IDLE 自动重续与链路探活间隔（默认 5 分钟，显著缩短断线发现时间）。
    pub idle_renew: Duration,
    /// 断线重连初始退避（默认 2 秒）。
    pub backoff_initial: Duration,
    /// 断线重连最大退避（默认 120 秒）。
    pub backoff_max: Duration,
    /// 连接需稳定运行至少多久才重置退避（默认 60 秒，避免登录后立即失败引发 2 秒死循环重连）。
    pub backoff_reset_after: Duration,
    /// 首次同步一个大文件夹时最多拉取最近多少封信头（默认 100 封）。
    pub initial_fetch_limit: usize,
    /// 经服务器的账户长轮询变更流时，服务器最多挂住多久（默认 55 秒，按整秒取、截到 1～60 秒）。
    pub relay_poll_wait: Duration,
}

impl SyncConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> SyncConfig {
        SyncConfig {
            data_dir: data_dir.into(),
            io_timeout: Duration::from_secs(20),
            poll_interval: Duration::from_secs(300),
            idle_renew: Duration::from_secs(5 * 60),
            backoff_initial: Duration::from_secs(2),
            backoff_max: Duration::from_secs(120),
            backoff_reset_after: Duration::from_secs(60),
            initial_fetch_limit: 100,
            relay_poll_wait: Duration::from_secs(55),
        }
    }
}

/// 单个账户当前的同步状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountSyncState {
    Idle,
    Syncing(String),
    /// 已在收件箱进入 IMAP IDLE 实时监听。
    Listening,
    /// 认证失败或 OAuth2 授权失效，已停止自动重试，等待用户重新授权或修改密码。
    AuthFailed(String),
    Error(String),
}

/// 后台引擎发给界面的事件。
#[derive(Clone, Debug)]
pub enum SyncEvent {
    AccountState {
        account_id: AccountId,
        state: AccountSyncState,
    },
    FoldersUpdated {
        account_id: AccountId,
    },
    MessagesUpdated {
        account_id: AccountId,
        folder_id: FolderId,
    },
    BodyReady {
        message_id: MessageId,
    },
    BodyFailed {
        message_id: MessageId,
        error: String,
    },
    /// 收件箱增量同步到新的未读邮件（首次全量同步与垃圾箱不触发）。
    NewMail {
        account_id: AccountId,
        folder_id: FolderId,
        message_ids: Vec<MessageId>,
    },
    /// 某条远端回写操作被服务器明确拒绝（NO/BAD 或 UIDVALIDITY 变更），本地已回滚并通知界面。
    OperationFailed {
        account_id: AccountId,
        folder_id: Option<FolderId>,
        message: String,
    },
    /// 历史邮件分页回填完成。
    OlderLoaded {
        account_id: AccountId,
        folder_id: FolderId,
        added: usize,
        has_more: bool,
    },
    /// 服务端搜索完成（已将命中的远端信头写入本地库，并附上命中的本地 `MessageId` 便于展示尚未下载正文的命中项）。
    RemoteSearchDone {
        account_id: AccountId,
        folder_id: FolderId,
        query: String,
        matched: usize,
        matched_ids: Vec<MessageId>,
        error: Option<String>,
    },
}

/// 界面发给后台同步引擎的指令。
#[derive(Debug)]
enum EngineCommand {
    ReloadAccounts,
    ReconnectAll,
    ReconnectAccount {
        account_id: AccountId,
    },
    SyncNow {
        account_id: Option<AccountId>,
    },
    SyncFolder {
        account_id: AccountId,
        folder_id: FolderId,
    },
    FlushPendingOps {
        account_id: AccountId,
    },
    LoadOlder {
        account_id: AccountId,
        folder_id: FolderId,
        limit: usize,
    },
    SearchRemote {
        account_id: AccountId,
        folder_id: FolderId,
        query: String,
    },
    FetchBody {
        account_id: AccountId,
        folder_id: FolderId,
        message_id: MessageId,
        uid: u32,
    },
    SetSeen {
        account_id: AccountId,
        folder_id: FolderId,
        uid: u32,
        seen: bool,
    },
    SetFlagged {
        account_id: AccountId,
        folder_id: FolderId,
        uid: u32,
        flagged: bool,
    },
    SetAnswered {
        account_id: AccountId,
        folder_id: FolderId,
        uid: u32,
        answered: bool,
    },
    AppendSent {
        account_id: AccountId,
        raw_rfc5322: Vec<u8>,
    },
    MoveMessage {
        account_id: AccountId,
        from_folder_id: FolderId,
        to_folder_id: FolderId,
        uid: u32,
    },
    DeleteMessage {
        account_id: AccountId,
        folder_id: FolderId,
        uid: u32,
    },
    CreateFolder {
        account_id: AccountId,
        path: String,
    },
    RenameFolder {
        account_id: AccountId,
        old_path: String,
        new_path: String,
    },
    DeleteFolder {
        account_id: AccountId,
        path: String,
    },
    Shutdown,
}

impl EngineCommand {
    /// 指向单个账户的指令拆成 `(账户 id, 账户指令)`；广播类指令返回 `None`。
    fn into_account_cmd(self) -> Option<(AccountId, AccountCmd)> {
        let routed = match self {
            EngineCommand::ReloadAccounts
            | EngineCommand::ReconnectAll
            | EngineCommand::Shutdown
            | EngineCommand::SyncNow { account_id: None } => return None,
            EngineCommand::ReconnectAccount { account_id } => (account_id, AccountCmd::Reconnect),
            EngineCommand::SyncNow {
                account_id: Some(account_id),
            } => (account_id, AccountCmd::SyncAll),
            EngineCommand::SyncFolder {
                account_id,
                folder_id,
            } => (account_id, AccountCmd::SyncFolder(folder_id)),
            EngineCommand::FlushPendingOps { account_id } => {
                (account_id, AccountCmd::FlushPendingOps)
            }
            EngineCommand::LoadOlder {
                account_id,
                folder_id,
                limit,
            } => (account_id, AccountCmd::LoadOlder { folder_id, limit }),
            EngineCommand::SearchRemote {
                account_id,
                folder_id,
                query,
            } => (account_id, AccountCmd::SearchRemote { folder_id, query }),
            EngineCommand::FetchBody {
                account_id,
                folder_id,
                message_id,
                uid,
            } => (
                account_id,
                AccountCmd::FetchBody {
                    folder_id,
                    message_id,
                    uid,
                },
            ),
            EngineCommand::SetSeen {
                account_id,
                folder_id,
                uid,
                seen,
            } => (
                account_id,
                AccountCmd::SetSeen {
                    folder_id,
                    uid,
                    seen,
                },
            ),
            EngineCommand::SetFlagged {
                account_id,
                folder_id,
                uid,
                flagged,
            } => (
                account_id,
                AccountCmd::SetFlagged {
                    folder_id,
                    uid,
                    flagged,
                },
            ),
            EngineCommand::SetAnswered {
                account_id,
                folder_id,
                uid,
                answered,
            } => (
                account_id,
                AccountCmd::SetAnswered {
                    folder_id,
                    uid,
                    answered,
                },
            ),
            EngineCommand::AppendSent {
                account_id,
                raw_rfc5322,
            } => (account_id, AccountCmd::AppendSent { raw_rfc5322 }),
            EngineCommand::MoveMessage {
                account_id,
                from_folder_id,
                to_folder_id,
                uid,
            } => (
                account_id,
                AccountCmd::MoveMessage {
                    from_folder_id,
                    to_folder_id,
                    uid,
                },
            ),
            EngineCommand::DeleteMessage {
                account_id,
                folder_id,
                uid,
            } => (account_id, AccountCmd::DeleteMessage { folder_id, uid }),
            EngineCommand::CreateFolder { account_id, path } => {
                (account_id, AccountCmd::CreateFolder { path })
            }
            EngineCommand::RenameFolder {
                account_id,
                old_path,
                new_path,
            } => (account_id, AccountCmd::RenameFolder { old_path, new_path }),
            EngineCommand::DeleteFolder { account_id, path } => {
                (account_id, AccountCmd::DeleteFolder { path })
            }
        };
        Some(routed)
    }
}

#[derive(Debug)]
enum AccountCmd {
    SyncAll,
    Reconnect,
    SyncFolder(FolderId),
    FlushPendingOps,
    LoadOlder {
        folder_id: FolderId,
        limit: usize,
    },
    SearchRemote {
        folder_id: FolderId,
        query: String,
    },
    FetchBody {
        folder_id: FolderId,
        message_id: MessageId,
        uid: u32,
    },
    SetSeen {
        folder_id: FolderId,
        uid: u32,
        seen: bool,
    },
    SetFlagged {
        folder_id: FolderId,
        uid: u32,
        flagged: bool,
    },
    SetAnswered {
        folder_id: FolderId,
        uid: u32,
        answered: bool,
    },
    AppendSent {
        raw_rfc5322: Vec<u8>,
    },
    MoveMessage {
        from_folder_id: FolderId,
        to_folder_id: FolderId,
        uid: u32,
    },
    DeleteMessage {
        folder_id: FolderId,
        uid: u32,
    },
    CreateFolder {
        path: String,
    },
    RenameFolder {
        old_path: String,
        new_path: String,
    },
    DeleteFolder {
        path: String,
    },
}

struct WorkerHandle {
    tx: tokio_mpsc::UnboundedSender<AccountCmd>,
    wake: Arc<Notify>,
    abort: tokio::task::AbortHandle,
}

/// 一台邮件服务器的 `server_worker` 句柄（名下全部经服务器的账户共用）。
struct ServerHandle {
    tx: tokio_mpsc::UnboundedSender<ServerCmd>,
    abort: tokio::task::AbortHandle,
}

/// 每个账户长期复用的线程安全 SQLite 包装：所有读写均通过 `spawn_blocking` 脱离异步工作线程。
#[derive(Clone)]
struct AsyncStore {
    inner: Arc<Mutex<Store>>,
}

impl AsyncStore {
    async fn open(db_path: PathBuf) -> Result<AsyncStore> {
        let store = tokio::task::spawn_blocking(move || Store::open(&db_path))
            .await
            .map_err(|e| anyhow!("数据库初始化任务异常：{e}"))??;
        Ok(AsyncStore {
            inner: Arc::new(Mutex::new(store)),
        })
    }

    async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> Result<T> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard)
        })
        .await
        .map_err(|e| anyhow!("数据库操作任务异常：{e}"))?
    }
}

/// 后台 IMAP 同步引擎句柄。
pub struct SyncEngine {
    runtime: Option<tokio::runtime::Runtime>,
    cmd_tx: tokio_mpsc::UnboundedSender<EngineCommand>,
    event_rx: std_mpsc::Receiver<SyncEvent>,
}

impl SyncEngine {
    /// 启动后台同步引擎。`wake` 在每次产出 [`SyncEvent`] 时被调用（界面侧传入 `cpui::Waker`）。
    pub fn start(
        data_dir: impl Into<PathBuf>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<SyncEngine> {
        Self::start_with_config(SyncConfig::new(data_dir), wake)
    }

    /// 按自定义配置启动后台同步引擎。
    pub fn start_with_config(
        config: SyncConfig,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<SyncEngine> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mini-mail-sync")
            .enable_all()
            .build()?;

        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = std_mpsc::channel();
        let emitter = EventEmitter { tx: event_tx, wake };

        runtime.spawn(coordinator(config, cmd_rx, emitter));
        let _ = cmd_tx.send(EngineCommand::ReloadAccounts);

        Ok(SyncEngine {
            runtime: Some(runtime),
            cmd_tx,
            event_rx,
        })
    }

    /// 非阻塞拉取全部待处理事件（界面每帧或 `App::update` 调用）。
    pub fn drain_events(&self) -> Vec<SyncEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// 账户增删或凭据更新后通知引擎重新核对后台任务（并唤醒等待重授权的账户）。
    pub fn reload_accounts(&self) {
        let _ = self.cmd_tx.send(EngineCommand::ReloadAccounts);
    }

    /// 强制断开并重建全部账户连接（网络切换或系统唤醒时调用）。
    pub fn reconnect_all(&self) {
        let _ = self.cmd_tx.send(EngineCommand::ReconnectAll);
    }

    /// 断开并重建指定账户的连接（例如修改 IMAP 服务器配置后立即生效）。
    pub fn reconnect_account(&self, account_id: AccountId) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::ReconnectAccount { account_id });
    }

    /// 立即同步指定账户或全部账户（会立刻打断 IDLE 或退避等待）。
    pub fn sync_now(&self, account_id: Option<AccountId>) {
        let _ = self.cmd_tx.send(EngineCommand::SyncNow { account_id });
    }

    /// 同步单个文件夹的最新信头与标记。
    pub fn sync_folder(&self, account_id: AccountId, folder_id: FolderId) {
        let _ = self.cmd_tx.send(EngineCommand::SyncFolder {
            account_id,
            folder_id,
        });
    }

    /// 通知指定账户的同步线程立即重放持久化在 `pending_ops` 表中的待办写操作。
    pub fn flush_pending_ops(&self, account_id: AccountId) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::FlushPendingOps { account_id });
    }

    /// 分页回填指定文件夹更早的历史邮件（最多加载 `limit` 封）。
    pub fn load_older(&self, account_id: AccountId, folder_id: FolderId, limit: usize) {
        let _ = self.cmd_tx.send(EngineCommand::LoadOlder {
            account_id,
            folder_id,
            limit,
        });
    }

    /// 在 IMAP 服务器端搜索当前文件夹并拉回未缓存的匹配信头。
    pub fn search_remote(&self, account_id: AccountId, folder_id: FolderId, query: String) {
        let _ = self.cmd_tx.send(EngineCommand::SearchRemote {
            account_id,
            folder_id,
            query,
        });
    }

    /// 按需下载单封邮件正文。
    pub fn fetch_body(
        &self,
        account_id: AccountId,
        folder_id: FolderId,
        message_id: MessageId,
        uid: u32,
    ) {
        let _ = self.cmd_tx.send(EngineCommand::FetchBody {
            account_id,
            folder_id,
            message_id,
            uid,
        });
    }

    /// 异步回写已读/未读标记到 IMAP 服务器（先持久化至 `pending_ops`）。
    pub fn set_seen(&self, account_id: AccountId, folder_id: FolderId, uid: u32, seen: bool) {
        let _ = self.cmd_tx.send(EngineCommand::SetSeen {
            account_id,
            folder_id,
            uid,
            seen,
        });
    }

    /// 异步回写星标标记到 IMAP 服务器（先持久化至 `pending_ops`）。
    pub fn set_flagged(&self, account_id: AccountId, folder_id: FolderId, uid: u32, flagged: bool) {
        let _ = self.cmd_tx.send(EngineCommand::SetFlagged {
            account_id,
            folder_id,
            uid,
            flagged,
        });
    }

    /// 异步回写已回复标记（`\Answered`）到 IMAP 服务器（先持久化至 `pending_ops`）。
    pub fn set_answered(
        &self,
        account_id: AccountId,
        folder_id: FolderId,
        uid: u32,
        answered: bool,
    ) {
        let _ = self.cmd_tx.send(EngineCommand::SetAnswered {
            account_id,
            folder_id,
            uid,
            answered,
        });
    }

    /// 异步通过 IMAP `APPEND` 将发出的邮件保存到服务器的“已发送”文件夹（持久化防丢）。
    pub fn append_sent(&self, account_id: AccountId, raw_rfc5322: Vec<u8>) {
        let _ = self.cmd_tx.send(EngineCommand::AppendSent {
            account_id,
            raw_rfc5322,
        });
    }

    /// 异步移动邮件到另一文件夹（先持久化至 `pending_ops`）。
    pub fn move_message(
        &self,
        account_id: AccountId,
        from_folder_id: FolderId,
        to_folder_id: FolderId,
        uid: u32,
    ) {
        let _ = self.cmd_tx.send(EngineCommand::MoveMessage {
            account_id,
            from_folder_id,
            to_folder_id,
            uid,
        });
    }

    /// 异步删除邮件（非垃圾箱移入垃圾箱，已在垃圾箱彻底删除；先持久化至 `pending_ops`）。
    pub fn delete_message(&self, account_id: AccountId, folder_id: FolderId, uid: u32) {
        let _ = self.cmd_tx.send(EngineCommand::DeleteMessage {
            account_id,
            folder_id,
            uid,
        });
    }

    /// 异步在 IMAP 服务器创建新文件夹并刷新文件夹列表。
    pub fn create_folder(&self, account_id: AccountId, path: String) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::CreateFolder { account_id, path });
    }

    /// 异步在 IMAP 服务器重命名文件夹并刷新文件夹列表。
    pub fn rename_folder(&self, account_id: AccountId, old_path: String, new_path: String) {
        let _ = self.cmd_tx.send(EngineCommand::RenameFolder {
            account_id,
            old_path,
            new_path,
        });
    }

    /// 异步在 IMAP 服务器删除自定义文件夹并刷新文件夹列表。
    pub fn delete_folder(&self, account_id: AccountId, path: String) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::DeleteFolder { account_id, path });
    }
}

impl Drop for SyncEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }
}

#[derive(Clone)]
struct EventEmitter {
    tx: std_mpsc::Sender<SyncEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl EventEmitter {
    fn send(&self, event: SyncEvent) {
        if self.tx.send(event).is_ok() {
            (self.wake)();
        }
    }
}

async fn coordinator(
    config: SyncConfig,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<EngineCommand>,
    emitter: EventEmitter,
) {
    let mut workers: HashMap<AccountId, WorkerHandle> = HashMap::new();
    // 经服务器收发的账户 → 所属服务器：它们不走 IMAP，指令转给该服务器的 server_worker。
    let mut relay_accounts: HashMap<AccountId, MailServerId> = HashMap::new();
    // 每台至少有一个经服务器账户的服务器一个 server_worker。
    let mut servers: HashMap<MailServerId, ServerHandle> = HashMap::new();

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            EngineCommand::Shutdown => {
                for (_, w) in workers.drain() {
                    w.abort.abort();
                }
                for (_, s) in servers.drain() {
                    s.abort.abort();
                }
                break;
            }
            EngineCommand::ReloadAccounts => {
                let db_path = config.data_dir.join("mail.db");
                let loaded = tokio::task::spawn_blocking(move || {
                    let store = Store::open(&db_path)?;
                    Ok::<_, anyhow::Error>((store.list_accounts()?, store.list_mail_servers()?))
                })
                .await;
                let (accounts, mail_servers) = match loaded {
                    Ok(Ok(loaded)) => loaded,
                    Ok(Err(err)) => {
                        log::warn!("同步引擎读取账户列表失败：{err:#}");
                        continue;
                    }
                    Err(err) => {
                        log::warn!("同步引擎读取账户任务失败：{err}");
                        continue;
                    }
                };
                // 直连账户各起一个 IMAP account_worker；经服务器的账户按服务器分组，交给 server_worker。
                let (direct, relay): (Vec<Account>, Vec<Account>) =
                    accounts.into_iter().partition(|a| a.source.is_direct());
                let known_servers: HashSet<MailServerId> =
                    mail_servers.iter().map(|s| s.id).collect();
                relay_accounts = relay
                    .iter()
                    .filter_map(|a| a.source.server_id().map(|sid| (a.id, sid)))
                    .filter(|(_, sid)| known_servers.contains(sid))
                    .collect();
                let live_ids: HashSet<AccountId> = direct.iter().map(|a| a.id).collect();
                workers.retain(|id, handle| {
                    if !live_ids.contains(id) {
                        handle.abort.abort();
                        false
                    } else {
                        true
                    }
                });
                for account in direct {
                    if let Some(existing) = workers.get(&account.id) {
                        // 已有账户可能是刚更新完密码/重新授权，唤醒它立即重连。
                        existing.wake.notify_one();
                        continue;
                    }
                    let (tx, rx) = tokio_mpsc::unbounded_channel();
                    let wake = Arc::new(Notify::new());
                    let handle = tokio::spawn(account_worker(
                        account.id,
                        config.clone(),
                        rx,
                        Arc::clone(&wake),
                        emitter.clone(),
                    ));
                    workers.insert(
                        account.id,
                        WorkerHandle {
                            tx,
                            wake,
                            abort: handle.abort_handle(),
                        },
                    );
                }

                let live_servers: HashSet<MailServerId> =
                    relay_accounts.values().copied().collect();
                servers.retain(|id, handle| {
                    if !live_servers.contains(id) {
                        handle.abort.abort();
                        false
                    } else {
                        true
                    }
                });
                for server_id in live_servers {
                    if let Some(existing) = servers.get(&server_id) {
                        // 名下账户或设备令牌可能刚变过（新增账户、重新配对），让它重新核对。
                        let _ = existing.tx.send(ServerCmd::Reload);
                        continue;
                    }
                    let (tx, rx) = tokio_mpsc::unbounded_channel();
                    let handle = tokio::spawn(server_worker(
                        server_id,
                        config.clone(),
                        rx,
                        emitter.clone(),
                    ));
                    servers.insert(
                        server_id,
                        ServerHandle {
                            tx,
                            abort: handle.abort_handle(),
                        },
                    );
                }
            }
            EngineCommand::ReconnectAll => {
                for id in workers.keys().copied().collect::<Vec<_>>() {
                    dispatch(&workers, id, AccountCmd::Reconnect);
                }
                for server in servers.values() {
                    let _ = server.tx.send(ServerCmd::Reconnect);
                }
            }
            EngineCommand::SyncNow { account_id: None } => {
                for id in workers.keys().copied().collect::<Vec<_>>() {
                    dispatch(&workers, id, AccountCmd::SyncAll);
                }
                for server in servers.values() {
                    let _ = server.tx.send(ServerCmd::SyncAll);
                }
            }
            other => {
                let Some((account_id, cmd)) = other.into_account_cmd() else {
                    continue;
                };
                match relay_accounts.get(&account_id) {
                    Some(server_id) => {
                        if let Some(server) = servers.get(server_id) {
                            let _ = server.tx.send(ServerCmd::Account { account_id, cmd });
                        }
                    }
                    None => dispatch(&workers, account_id, cmd),
                }
            }
        }
    }
}

fn dispatch(workers: &HashMap<AccountId, WorkerHandle>, account_id: AccountId, cmd: AccountCmd) {
    if let Some(w) = workers.get(&account_id) {
        let _ = w.tx.send(cmd);
        w.wake.notify_one();
    }
}

enum CredentialLoadOutcome {
    Ready(Box<(Account, Credential)>),
    AuthFailed(String),
    TransientError(String),
}

async fn account_worker(
    account_id: AccountId,
    config: SyncConfig,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<AccountCmd>,
    wake: Arc<Notify>,
    emitter: EventEmitter,
) {
    let mut backoff = config.backoff_initial;
    let mut active_folder: Option<FolderId> = None;
    let mut queued_cmds: VecDeque<AccountCmd> = VecDeque::new();
    let db_path = config.data_dir.join("mail.db");

    let store = loop {
        match AsyncStore::open(db_path.clone()).await {
            Ok(s) => break s,
            Err(err) => {
                emitter.send(SyncEvent::AccountState {
                    account_id,
                    state: AccountSyncState::Error(format!("打开本地数据库失败：{err:#}")),
                });
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(jittered_duration(backoff)) => {
                        backoff = (backoff * 2).min(config.backoff_max);
                    }
                }
            }
        }
    };

    loop {
        match load_account_credential(&store, &config.data_dir, account_id).await {
            CredentialLoadOutcome::Ready(ready) => {
                let (account, credential) = *ready;
                emitter.send(SyncEvent::AccountState {
                    account_id,
                    state: AccountSyncState::Syncing("正在连接…".into()),
                });

                let auth = match &credential {
                    Credential::Password { secret } => ImapAuth::Password(secret.as_str()),
                    Credential::OAuth2 { access_token, .. } => {
                        ImapAuth::XOAuth2(access_token.as_str())
                    }
                };

                let mut client = match ImapClient::connect_with_auth(
                    &account.imap,
                    &account.login,
                    auth,
                    config.io_timeout,
                )
                .await
                {
                    Ok(c) => c,
                    Err(err) => {
                        let msg = format!("{err:#}");
                        log::warn!("账户 {} 连接失败：{msg}", account.email);
                        let is_auth = imap::is_auth_failed(&err);
                        emitter.send(SyncEvent::AccountState {
                            account_id,
                            state: if is_auth {
                                AccountSyncState::AuthFailed(msg)
                            } else {
                                AccountSyncState::Error(msg)
                            },
                        });
                        // 断线期间：只回报正文下载失败；写操作全部落盘到 pending_ops 保留，绝不静默丢弃！
                        preserve_or_fail_offline_cmds(
                            account_id,
                            &store,
                            &mut cmd_rx,
                            &mut queued_cmds,
                            &emitter,
                            "当前未连接到邮件服务器",
                        )
                        .await;
                        if is_auth {
                            // 认证失败停止死循环自动重试，仅等待用户更新凭据或手动重试。
                            wake.notified().await;
                            backoff = config.backoff_initial;
                        } else {
                            let wait = jittered_duration(backoff);
                            tokio::select! {
                                _ = wake.notified() => {
                                    backoff = config.backoff_initial;
                                }
                                _ = tokio::time::sleep(wait) => {
                                    backoff = (backoff * 2).min(config.backoff_max);
                                }
                            }
                        }
                        continue;
                    }
                };

                // 连接建立后不立即重置退避；记录会话开始时间，只有稳定进入 IDLE/运行超过阈值才重置。
                let session_started = Instant::now();
                let mut became_stable = false;

                let session_result = run_connected_session(
                    &account,
                    &config,
                    &store,
                    &mut client,
                    &mut cmd_rx,
                    &mut queued_cmds,
                    &wake,
                    &emitter,
                    &mut active_folder,
                    session_started,
                    &mut became_stable,
                )
                .await;

                if became_stable || session_started.elapsed() >= config.backoff_reset_after {
                    backoff = config.backoff_initial;
                }

                let _ = client.logout().await;

                match session_result {
                    Ok(SessionExit::ReconnectNow) => {
                        backoff = config.backoff_initial;
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        log::warn!("账户 {} 同步连接中断：{msg}", account.email);
                        emitter.send(SyncEvent::AccountState {
                            account_id,
                            state: AccountSyncState::Error(msg),
                        });
                        preserve_or_fail_offline_cmds(
                            account_id,
                            &store,
                            &mut cmd_rx,
                            &mut queued_cmds,
                            &emitter,
                            "与邮件服务器的连接已中断",
                        )
                        .await;
                        let wait = jittered_duration(backoff);
                        tokio::select! {
                            _ = wake.notified() => {
                                backoff = config.backoff_initial;
                            }
                            _ = tokio::time::sleep(wait) => {
                                backoff = (backoff * 2).min(config.backoff_max);
                            }
                        }
                    }
                }
            }
            CredentialLoadOutcome::AuthFailed(reason) => {
                emitter.send(SyncEvent::AccountState {
                    account_id,
                    state: AccountSyncState::AuthFailed(reason),
                });
                preserve_or_fail_offline_cmds(
                    account_id,
                    &store,
                    &mut cmd_rx,
                    &mut queued_cmds,
                    &emitter,
                    "账户凭据无效或已过期，请重新授权",
                )
                .await;
                // 认证类失败停止自动重试，等待用户重新输入凭据/授权后通过 wake 唤醒。
                wake.notified().await;
                backoff = config.backoff_initial;
            }
            CredentialLoadOutcome::TransientError(reason) => {
                emitter.send(SyncEvent::AccountState {
                    account_id,
                    state: AccountSyncState::Error(reason),
                });
                preserve_or_fail_offline_cmds(
                    account_id,
                    &store,
                    &mut cmd_rx,
                    &mut queued_cmds,
                    &emitter,
                    "暂时无法刷新认证信息",
                )
                .await;
                let wait = jittered_duration(backoff);
                tokio::select! {
                    _ = wake.notified() => {
                        backoff = config.backoff_initial;
                    }
                    _ = tokio::time::sleep(wait) => {
                        backoff = (backoff * 2).min(config.backoff_max);
                    }
                }
            }
        }
    }
}

enum SessionExit {
    ReconnectNow,
}

#[allow(clippy::too_many_arguments)]
async fn run_connected_session(
    account: &Account,
    config: &SyncConfig,
    store: &AsyncStore,
    client: &mut ImapClient,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<AccountCmd>,
    queued_cmds: &mut VecDeque<AccountCmd>,
    wake: &Arc<Notify>,
    emitter: &EventEmitter,
    active_folder: &mut Option<FolderId>,
    session_started: Instant,
    became_stable: &mut bool,
) -> Result<SessionExit> {
    // 1. 先排空离线或之前尚未回写的持久化 pending_ops，确保用户操作优先于远端同步，避免旧标记覆盖本地操作。
    absorb_channel_cmds(account.id, store, cmd_rx, queued_cmds).await?;
    drain_pending_ops(account, config, store, client, emitter).await?;

    // 2. 同步文件夹与收件箱。
    sync_folders_and_inbox(account, config, store, client, emitter, *active_folder).await?;

    loop {
        // 3. 把通道里新到达的指令吸收进来（写操作统一先落盘 pending_ops），再依次重放与执行。
        absorb_channel_cmds(account.id, store, cmd_rx, queued_cmds).await?;
        drain_pending_ops(account, config, store, client, emitter).await?;

        while let Some(cmd) = queued_cmds.pop_front() {
            if matches!(cmd, AccountCmd::Reconnect) {
                return Ok(SessionExit::ReconnectNow);
            }
            handle_account_cmd(account, config, store, client, cmd, emitter, active_folder).await?;
            // 每条即时命令完成后再顺手吸收并刷一遍可能新产生的待办写操作。
            absorb_channel_cmds(account.id, store, cmd_rx, queued_cmds).await?;
            drain_pending_ops(account, config, store, client, emitter).await?;
        }

        // 4. 空闲时进入 IDLE（优先）或定时轮询。
        let inbox = find_inbox(store, account.id).await?;
        if client.supports_idle()
            && let Some(inbox_folder) = &inbox
        {
            let sel = client.select_folder(&inbox_folder.path).await?;
            if inbox_has_remote_changes(store, inbox_folder, sel).await? {
                sync_single_folder(account, config, store, client, inbox_folder, emitter, true)
                    .await?;
                continue;
            }
            emitter.send(SyncEvent::AccountState {
                account_id: account.id,
                state: AccountSyncState::Listening,
            });
            if session_started.elapsed() >= config.backoff_reset_after {
                *became_stable = true;
            }
            match client.idle(config.idle_renew, wake).await? {
                IdleOutcome::ServerEvent => {
                    *became_stable = true;
                    sync_single_folder(account, config, store, client, inbox_folder, emitter, true)
                        .await?;
                }
                IdleOutcome::Interrupted => {
                    if session_started.elapsed() >= config.backoff_reset_after {
                        *became_stable = true;
                    }
                }
                IdleOutcome::TimedOut => {
                    *became_stable = true;
                    sync_single_folder(account, config, store, client, inbox_folder, emitter, true)
                        .await?;
                    check_other_folders_status(
                        account,
                        config,
                        store,
                        client,
                        emitter,
                        *active_folder,
                    )
                    .await;
                }
                IdleOutcome::Disconnected => {
                    let reason = client
                        .last_bye_reason()
                        .map(|r| format!("IMAP IDLE 连接已断开：{r}"))
                        .unwrap_or_else(|| "IMAP IDLE 连接已断开".into());
                    return Err(anyhow!(reason));
                }
            }
        } else {
            emitter.send(SyncEvent::AccountState {
                account_id: account.id,
                state: AccountSyncState::Idle,
            });
            if session_started.elapsed() >= config.backoff_reset_after {
                *became_stable = true;
            }
            let timed_out = tokio::select! {
                _ = wake.notified() => false,
                _ = tokio::time::sleep(config.poll_interval) => true,
            };
            if timed_out {
                *became_stable = true;
                client.noop().await?;
                sync_folders_and_inbox(account, config, store, client, emitter, *active_folder)
                    .await?;
            }
        }
    }
}

/// 将通道里到达的指令归类吸收：
/// - 写操作（SetSeen/SetFlagged/SetAnswered/Move/Delete/AppendSent）立刻持久化到 `pending_ops`；
/// - 读/同步指令推入内存 `queued_cmds`，确保任何单条失败或断线都不会静默丢弃指令。
async fn absorb_channel_cmds(
    account_id: AccountId,
    store: &AsyncStore,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<AccountCmd>,
    queued_cmds: &mut VecDeque<AccountCmd>,
) -> Result<()> {
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let Some(other) = persist_write_cmd(account_id, store, cmd).await? {
            queued_cmds.push_back(other);
        }
    }
    Ok(())
}

/// 写操作（SetSeen/SetFlagged/SetAnswered/Move/Delete/AppendSent）立刻持久化到 `pending_ops` 并返回 `None`；
/// `FlushPendingOps` 只是提醒重放，同样返回 `None`；其余指令原样返回，由调用方排队执行。
///
/// 直连的 account_worker 与经服务器的 server_worker 共用（后者在调用前自行丢弃 `AppendSent`）。
async fn persist_write_cmd(
    account_id: AccountId,
    store: &AsyncStore,
    cmd: AccountCmd,
) -> Result<Option<AccountCmd>> {
    let kind = match cmd {
        AccountCmd::FlushPendingOps => return Ok(None),
        AccountCmd::SetSeen {
            folder_id,
            uid,
            seen,
        } => PendingOpKind::SetSeen {
            folder_id,
            uid,
            uidvalidity: None,
            seen,
            prev_seen: !seen,
        },
        AccountCmd::SetFlagged {
            folder_id,
            uid,
            flagged,
        } => PendingOpKind::SetFlagged {
            folder_id,
            uid,
            uidvalidity: None,
            flagged,
            prev_flagged: !flagged,
        },
        AccountCmd::SetAnswered {
            folder_id,
            uid,
            answered,
        } => PendingOpKind::SetAnswered {
            folder_id,
            uid,
            uidvalidity: None,
            answered,
            prev_answered: !answered,
        },
        AccountCmd::MoveMessage {
            from_folder_id,
            to_folder_id,
            uid,
        } => PendingOpKind::Move {
            from_folder_id,
            dest_folder_id: to_folder_id,
            uid,
            uidvalidity: None,
        },
        AccountCmd::DeleteMessage { folder_id, uid } => {
            let trash_id = find_role(store, account_id, FolderRole::Trash)
                .await?
                .filter(|t| t.id != folder_id)
                .map(|t| t.id);
            PendingOpKind::Delete {
                folder_id,
                dest_trash_id: trash_id,
                uid,
                uidvalidity: None,
            }
        }
        AccountCmd::AppendSent { raw_rfc5322 } => {
            let msg_id_hdr = mime::parse_headers(&raw_rfc5322).message_id;
            PendingOpKind::AppendSent {
                raw_rfc5322,
                message_id_hdr: msg_id_hdr,
            }
        }
        other => return Ok(Some(other)),
    };
    store
        .run(move |s| s.enqueue_remote_op(account_id, None, &kind).map(|_| ()))
        .await?;
    Ok(None)
}

/// 断线或连接失败时处理通道中积压的指令：
/// - `FetchBody` 立即回报失败（避免界面转圈卡住）；
/// - `SearchRemote` 立即回报失败；
/// - 所有写操作持久化写入 `pending_ops`，重连后自动重放；
/// - `SyncAll` / `SyncFolder` 等保留到重连后执行。
async fn preserve_or_fail_offline_cmds(
    account_id: AccountId,
    store: &AsyncStore,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<AccountCmd>,
    queued_cmds: &mut VecDeque<AccountCmd>,
    emitter: &EventEmitter,
    reason: &str,
) {
    let _ = absorb_channel_cmds(account_id, store, cmd_rx, queued_cmds).await;
    let mut kept = VecDeque::new();
    while let Some(cmd) = queued_cmds.pop_front() {
        match cmd {
            AccountCmd::FetchBody { message_id, .. } => {
                emitter.send(SyncEvent::BodyFailed {
                    message_id,
                    error: reason.to_owned(),
                });
            }
            AccountCmd::SearchRemote {
                folder_id, query, ..
            } => {
                emitter.send(SyncEvent::RemoteSearchDone {
                    account_id,
                    folder_id,
                    query,
                    matched: 0,
                    matched_ids: Vec::new(),
                    error: Some(reason.to_owned()),
                });
            }
            other => kept.push_back(other),
        }
    }
    *queued_cmds = kept;
}

/// 按入队顺序重放持久化在 `pending_ops` 里的全部远端写操作。
///
/// - 网络断线/超时/BYE：保留 `pending_ops` 记录，返回 `Err` 触发重连；
/// - 服务器明确返回 `NO`/`BAD` 或 `UIDVALIDITY` 失配：**不拆断连接**，回滚本地修改并通知界面。
async fn drain_pending_ops(
    account: &Account,
    config: &SyncConfig,
    store: &AsyncStore,
    client: &mut ImapClient,
    emitter: &EventEmitter,
) -> Result<()> {
    let account_id = account.id;
    for _pass in 0..8 {
        let ops = store.run(move |s| s.list_pending_ops(account_id)).await?;
        if ops.is_empty() {
            break;
        }
        let mut any_requeued = false;
        for op in ops {
            match execute_single_pending_op(account, config, store, client, emitter, &op).await {
                Ok(completed) => {
                    if !completed {
                        any_requeued = true;
                    }
                }
                Err(OpOutcome::PermanentReject(reason)) => {
                    log::warn!(
                        "账户 {} 回写操作 #{} 被拒绝，回滚本地：{reason}",
                        account.email,
                        op.id
                    );
                    let op_id = op.id;
                    let op_version = op.version;
                    let affected = store
                        .run(move |s| s.rollback_pending_op(op_id, op_version))
                        .await
                        .unwrap_or(None);
                    if let Some(fid) = affected {
                        emitter.send(SyncEvent::OperationFailed {
                            account_id: account.id,
                            folder_id: Some(fid),
                            message: reason,
                        });
                        emitter.send(SyncEvent::MessagesUpdated {
                            account_id: account.id,
                            folder_id: fid,
                        });
                    } else {
                        any_requeued = true;
                    }
                }
                Err(OpOutcome::TransportError(err)) => {
                    // 保留 pending_ops 行，等待重连后重放。
                    return Err(err);
                }
            }
        }
        if !any_requeued {
            break;
        }
    }
    Ok(())
}

enum OpOutcome {
    PermanentReject(String),
    TransportError(anyhow::Error),
}

fn classify_imap_err(err: anyhow::Error) -> OpOutcome {
    if imap::is_command_rejected(&err) {
        OpOutcome::PermanentReject(format!("{err:#}"))
    } else {
        OpOutcome::TransportError(err)
    }
}

async fn select_and_verify_uidvalidity(
    client: &mut ImapClient,
    folder_path: &str,
    expected_uv: Option<u32>,
) -> std::result::Result<(), OpOutcome> {
    let sel = client
        .select_folder(folder_path)
        .await
        .map_err(classify_imap_err)?;
    if let (Some(exp), Some(actual)) = (expected_uv, sel.uidvalidity)
        && exp != actual
    {
        return Err(OpOutcome::PermanentReject(format!(
            "文件夹「{folder_path}」的 UIDVALIDITY 已变更（本地 {exp} ≠ 远端 {actual}），取消旧操作并回滚"
        )));
    }
    Ok(())
}

async fn execute_single_pending_op(
    account: &Account,
    config: &SyncConfig,
    store: &AsyncStore,
    client: &mut ImapClient,
    emitter: &EventEmitter,
    op: &PendingOp,
) -> std::result::Result<bool, OpOutcome> {
    let op_id = op.id;
    let op_version = op.version;
    let completed = match &op.kind {
        PendingOpKind::SetSeen {
            folder_id,
            uid,
            uidvalidity,
            seen,
            ..
        } => {
            let (folder_id, uid, uidvalidity) = if uidvalidity.is_none() && *uid == 0 {
                match store
                    .run(move |s| s.resolve_pending_op_target(op_id))
                    .await
                    .map_err(OpOutcome::TransportError)?
                {
                    Some(target) => target,
                    None => {
                        let _ = store
                            .run(move |s| s.complete_pending_op(op_id, op_version))
                            .await;
                        return Ok(true);
                    }
                }
            } else {
                (*folder_id, *uid, *uidvalidity)
            };
            let Some(folder) = load_folder(store, folder_id)
                .await
                .map_err(OpOutcome::TransportError)?
            else {
                return Ok(store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .unwrap_or(true));
            };
            select_and_verify_uidvalidity(client, &folder.path, uidvalidity).await?;
            client
                .store_flag(uid, r"\Seen", *seen)
                .await
                .map_err(classify_imap_err)?;
            store
                .run(move |s| s.complete_pending_op(op_id, op_version))
                .await
                .map_err(OpOutcome::TransportError)?
        }
        PendingOpKind::MarkFolderAllSeen { folder_id, .. } => {
            let fid = *folder_id;
            let Some(folder) = load_folder(store, fid)
                .await
                .map_err(OpOutcome::TransportError)?
            else {
                return Ok(store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .unwrap_or(true));
            };
            if folder.selectable {
                client
                    .select_folder(&folder.path)
                    .await
                    .map_err(classify_imap_err)?;
                client.mark_all_seen().await.map_err(classify_imap_err)?;
            }
            let done = store
                .run(move |s| s.complete_pending_op(op_id, op_version))
                .await
                .map_err(OpOutcome::TransportError)?;
            if done {
                emitter.send(SyncEvent::FoldersUpdated {
                    account_id: account.id,
                });
            }
            done
        }
        PendingOpKind::SetFlagged {
            folder_id,
            uid,
            uidvalidity,
            flagged,
            ..
        } => {
            let (folder_id, uid, uidvalidity) = if uidvalidity.is_none() && *uid == 0 {
                match store
                    .run(move |s| s.resolve_pending_op_target(op_id))
                    .await
                    .map_err(OpOutcome::TransportError)?
                {
                    Some(target) => target,
                    None => {
                        let _ = store
                            .run(move |s| s.complete_pending_op(op_id, op_version))
                            .await;
                        return Ok(true);
                    }
                }
            } else {
                (*folder_id, *uid, *uidvalidity)
            };
            let Some(folder) = load_folder(store, folder_id)
                .await
                .map_err(OpOutcome::TransportError)?
            else {
                return Ok(store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .unwrap_or(true));
            };
            select_and_verify_uidvalidity(client, &folder.path, uidvalidity).await?;
            client
                .store_flag(uid, r"\Flagged", *flagged)
                .await
                .map_err(classify_imap_err)?;
            store
                .run(move |s| s.complete_pending_op(op_id, op_version))
                .await
                .map_err(OpOutcome::TransportError)?
        }
        PendingOpKind::SetAnswered {
            folder_id,
            uid,
            uidvalidity,
            answered,
            ..
        } => {
            let (folder_id, uid, uidvalidity) = if uidvalidity.is_none() && *uid == 0 {
                match store
                    .run(move |s| s.resolve_pending_op_target(op_id))
                    .await
                    .map_err(OpOutcome::TransportError)?
                {
                    Some(target) => target,
                    None => {
                        let _ = store
                            .run(move |s| s.complete_pending_op(op_id, op_version))
                            .await;
                        return Ok(true);
                    }
                }
            } else {
                (*folder_id, *uid, *uidvalidity)
            };
            let Some(folder) = load_folder(store, folder_id)
                .await
                .map_err(OpOutcome::TransportError)?
            else {
                return Ok(store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .unwrap_or(true));
            };
            select_and_verify_uidvalidity(client, &folder.path, uidvalidity).await?;
            client
                .store_flag(uid, r"\Answered", *answered)
                .await
                .map_err(classify_imap_err)?;
            store
                .run(move |s| s.complete_pending_op(op_id, op_version))
                .await
                .map_err(OpOutcome::TransportError)?
        }
        PendingOpKind::Move {
            from_folder_id,
            dest_folder_id,
            uid,
            uidvalidity,
        } => {
            let (Some(from), Some(to)) = (
                load_folder(store, *from_folder_id)
                    .await
                    .map_err(OpOutcome::TransportError)?,
                load_folder(store, *dest_folder_id)
                    .await
                    .map_err(OpOutcome::TransportError)?,
            ) else {
                return Ok(store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .unwrap_or(true));
            };
            select_and_verify_uidvalidity(client, &from.path, *uidvalidity).await?;
            let copyuid = client
                .move_uid(*uid, &to.path)
                .await
                .map_err(classify_imap_err)?;
            if let Some((dest_uv, dest_uid)) = copyuid {
                let mid = op.message_id;
                let dest_fid = to.id;
                let done = store
                    .run(move |s| {
                        s.bind_remote_uid_and_complete_op(
                            op_id, op_version, mid, dest_fid, dest_uid, dest_uv,
                        )
                    })
                    .await
                    .map_err(OpOutcome::TransportError)?;
                emitter.send(SyncEvent::MessagesUpdated {
                    account_id: account.id,
                    folder_id: to.id,
                });
                done
            } else {
                let done = store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .map_err(OpOutcome::TransportError)?;
                // 无 COPYUID 时同步目标文件夹，通过 Message-ID 就地升级占位行并清理无法匹配的孤立占位行。
                let _ =
                    sync_single_folder(account, config, store, client, &to, emitter, false).await;
                let to_id = to.id;
                let _ = store
                    .run(move |s| s.cleanup_orphaned_placeholders(to_id))
                    .await;
                done
            }
        }
        PendingOpKind::Delete {
            folder_id,
            dest_trash_id,
            uid,
            uidvalidity,
        } => {
            let Some(from) = load_folder(store, *folder_id)
                .await
                .map_err(OpOutcome::TransportError)?
            else {
                return Ok(store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .unwrap_or(true));
            };
            select_and_verify_uidvalidity(client, &from.path, *uidvalidity).await?;
            let target_trash = match dest_trash_id {
                Some(tid) => load_folder(store, *tid)
                    .await
                    .map_err(OpOutcome::TransportError)?,
                None => None,
            };
            match target_trash {
                Some(trash) if trash.id != from.id => {
                    let copyuid = client
                        .move_uid(*uid, &trash.path)
                        .await
                        .map_err(classify_imap_err)?;
                    if let Some((dest_uv, dest_uid)) = copyuid {
                        let mid = op.message_id;
                        let trash_fid = trash.id;
                        let done = store
                            .run(move |s| {
                                s.bind_remote_uid_and_complete_op(
                                    op_id, op_version, mid, trash_fid, dest_uid, dest_uv,
                                )
                            })
                            .await
                            .map_err(OpOutcome::TransportError)?;
                        emitter.send(SyncEvent::MessagesUpdated {
                            account_id: account.id,
                            folder_id: trash.id,
                        });
                        done
                    } else {
                        let done = store
                            .run(move |s| s.complete_pending_op(op_id, op_version))
                            .await
                            .map_err(OpOutcome::TransportError)?;
                        let _ = sync_single_folder(
                            account, config, store, client, &trash, emitter, false,
                        )
                        .await;
                        let trash_id = trash.id;
                        let _ = store
                            .run(move |s| s.cleanup_orphaned_placeholders(trash_id))
                            .await;
                        done
                    }
                }
                _ => {
                    client.delete_uid(*uid).await.map_err(classify_imap_err)?;
                    store
                        .run(move |s| s.complete_pending_op(op_id, op_version))
                        .await
                        .map_err(OpOutcome::TransportError)?
                }
            }
        }
        PendingOpKind::AppendSent {
            raw_rfc5322,
            message_id_hdr,
        } => {
            let Some(sent) = find_role(store, account.id, FolderRole::Sent)
                .await
                .map_err(OpOutcome::TransportError)?
            else {
                return Ok(store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .unwrap_or(true));
            };

            let mut already_exists_remotely = provider_auto_saves_sent(&account.imap.host);
            if !already_exists_remotely
                && let Some(mid) = message_id_hdr.as_deref().filter(|s| !s.is_empty())
            {
                // 通用协议级防重复：APPEND 前按 Message-ID 查远端“已发送”，避免任何服务商自动保存导致出现两份。
                if client.select_folder(&sent.path).await.is_ok()
                    && let Ok(found) = client.uid_search_header_message_id(mid).await
                    && !found.is_empty()
                {
                    already_exists_remotely = true;
                }
            }

            let done = if !already_exists_remotely {
                let appenduid = client
                    .append(&sent.path, &[r"\Seen"], raw_rfc5322)
                    .await
                    .map_err(classify_imap_err)?;
                if let Some((dest_uv, dest_uid)) = appenduid {
                    let mid = op.message_id;
                    let sent_fid = sent.id;
                    store
                        .run(move |s| {
                            s.bind_remote_uid_and_complete_op(
                                op_id, op_version, mid, sent_fid, dest_uid, dest_uv,
                            )
                        })
                        .await
                        .map_err(OpOutcome::TransportError)?
                } else {
                    store
                        .run(move |s| s.complete_pending_op(op_id, op_version))
                        .await
                        .map_err(OpOutcome::TransportError)?
                }
            } else {
                store
                    .run(move |s| s.complete_pending_op(op_id, op_version))
                    .await
                    .map_err(OpOutcome::TransportError)?
            };
            let _ = sync_single_folder(account, config, store, client, &sent, emitter, false).await;
            done
        }
    };
    Ok(completed)
}

/// 识别 SMTP 发信后服务端会自动在“已发送”文件夹留档的主流邮箱服务商。
fn provider_auto_saves_sent(imap_host: &str) -> bool {
    let host = imap_host.trim().to_ascii_lowercase();
    host.ends_with("gmail.com")
        || host.ends_with("googlemail.com")
        || host.ends_with("office365.com")
        || host.ends_with("outlook.com")
        || host.ends_with("hotmail.com")
        || host.ends_with("live.com")
        || host.ends_with("qq.com")
}

#[allow(clippy::too_many_arguments)]
async fn handle_account_cmd(
    account: &Account,
    config: &SyncConfig,
    store: &AsyncStore,
    client: &mut ImapClient,
    cmd: AccountCmd,
    emitter: &EventEmitter,
    active_folder: &mut Option<FolderId>,
) -> Result<()> {
    match cmd {
        AccountCmd::SyncAll => {
            sync_folders_and_inbox(account, config, store, client, emitter, *active_folder).await?;
        }
        AccountCmd::SyncFolder(folder_id) => {
            *active_folder = Some(folder_id);
            if let Some(folder) = load_folder(store, folder_id).await?
                && folder.selectable
            {
                emitter.send(SyncEvent::AccountState {
                    account_id: account.id,
                    state: AccountSyncState::Syncing(format!(
                        "正在同步 {}…",
                        folder.display_name()
                    )),
                });
                let notify = folder.role == FolderRole::Inbox;
                if let Err(err) =
                    sync_single_folder(account, config, store, client, &folder, emitter, notify)
                        .await
                {
                    if imap::is_command_rejected(&err) {
                        log::warn!("同步文件夹 {} 被拒绝：{err:#}", folder.path);
                    } else {
                        return Err(err);
                    }
                }
            }
        }
        AccountCmd::LoadOlder { folder_id, limit } => {
            if let Some(folder) = load_folder(store, folder_id).await?
                && folder.selectable
            {
                match load_older_messages(account, store, client, &folder, limit).await {
                    Ok((added, has_more)) => {
                        if added > 0 {
                            emitter.send(SyncEvent::MessagesUpdated {
                                account_id: account.id,
                                folder_id,
                            });
                        }
                        emitter.send(SyncEvent::OlderLoaded {
                            account_id: account.id,
                            folder_id,
                            added,
                            has_more,
                        });
                    }
                    Err(err) if imap::is_command_rejected(&err) => {
                        emitter.send(SyncEvent::OlderLoaded {
                            account_id: account.id,
                            folder_id,
                            added: 0,
                            has_more: false,
                        });
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        AccountCmd::SearchRemote { folder_id, query } => {
            if let Some(folder) = load_folder(store, folder_id).await?
                && folder.selectable
            {
                match search_remote_folder(account, store, client, &folder, &query).await {
                    Ok(matched_ids) => {
                        let matched = matched_ids.len();
                        if matched > 0 {
                            emitter.send(SyncEvent::MessagesUpdated {
                                account_id: account.id,
                                folder_id,
                            });
                        }
                        emitter.send(SyncEvent::RemoteSearchDone {
                            account_id: account.id,
                            folder_id,
                            query,
                            matched,
                            matched_ids,
                            error: None,
                        });
                    }
                    Err(err) if imap::is_command_rejected(&err) => {
                        emitter.send(SyncEvent::RemoteSearchDone {
                            account_id: account.id,
                            folder_id,
                            query,
                            matched: 0,
                            matched_ids: Vec::new(),
                            error: Some(format!("{err:#}")),
                        });
                    }
                    Err(err) => {
                        emitter.send(SyncEvent::RemoteSearchDone {
                            account_id: account.id,
                            folder_id,
                            query,
                            matched: 0,
                            matched_ids: Vec::new(),
                            error: Some(format!("{err:#}")),
                        });
                        return Err(err);
                    }
                }
            }
        }
        AccountCmd::FetchBody {
            folder_id,
            message_id,
            uid,
        } => {
            let already = store
                .run(move |s| s.has_body(message_id))
                .await
                .unwrap_or(false);
            if already {
                emitter.send(SyncEvent::BodyReady { message_id });
                return Ok(());
            }
            let Some(folder) = load_folder(store, folder_id).await? else {
                emitter.send(SyncEvent::BodyFailed {
                    message_id,
                    error: "本地未找到所属文件夹".into(),
                });
                return Ok(());
            };
            if let Err(err) = client.select_folder(&folder.path).await {
                emitter.send(SyncEvent::BodyFailed {
                    message_id,
                    error: format!("{err:#}"),
                });
                if imap::is_command_rejected(&err) {
                    return Ok(());
                }
                return Err(err);
            }
            match client.fetch_body(uid).await {
                Ok(Some((raw, _flags))) => {
                    store_raw_message(store, account, message_id, raw).await?;
                    emitter.send(SyncEvent::BodyReady { message_id });
                    emitter.send(SyncEvent::MessagesUpdated {
                        account_id: account.id,
                        folder_id,
                    });
                }
                Ok(None) => {
                    emitter.send(SyncEvent::BodyFailed {
                        message_id,
                        error: "服务器上已找不到该邮件（可能已被删除或移动）".into(),
                    });
                }
                Err(err) => {
                    emitter.send(SyncEvent::BodyFailed {
                        message_id,
                        error: format!("{err:#}"),
                    });
                    if imap::is_command_rejected(&err) {
                        return Ok(());
                    }
                    return Err(err);
                }
            }
        }
        AccountCmd::CreateFolder { path } => match client.create_folder(&path).await {
            Ok(()) => {
                let remote_folders = client.list_folders().await?;
                let acc_id = account.id;
                store
                    .run(move |s| s.reconcile_folders(acc_id, &remote_folders).map(|_| ()))
                    .await?;
                emitter.send(SyncEvent::FoldersUpdated {
                    account_id: account.id,
                });
            }
            Err(err) if imap::is_command_rejected(&err) => {
                if let Ok(remote_folders) = client.list_folders().await {
                    let acc_id = account.id;
                    let _ = store
                        .run(move |s| s.reconcile_folders(acc_id, &remote_folders).map(|_| ()))
                        .await;
                }
                emitter.send(SyncEvent::FoldersUpdated {
                    account_id: account.id,
                });
                emitter.send(SyncEvent::OperationFailed {
                    account_id: account.id,
                    folder_id: None,
                    message: format!("创建文件夹「{path}」失败：{err}"),
                });
            }
            Err(err) => return Err(err),
        },
        AccountCmd::RenameFolder { old_path, new_path } => {
            match client.rename_folder(&old_path, &new_path).await {
                Ok(()) => {
                    let remote_folders = client.list_folders().await?;
                    let acc_id = account.id;
                    store
                        .run(move |s| s.reconcile_folders(acc_id, &remote_folders).map(|_| ()))
                        .await?;
                    emitter.send(SyncEvent::FoldersUpdated {
                        account_id: account.id,
                    });
                }
                Err(err) if imap::is_command_rejected(&err) => {
                    if let Ok(remote_folders) = client.list_folders().await {
                        let acc_id = account.id;
                        let _ = store
                            .run(move |s| s.reconcile_folders(acc_id, &remote_folders).map(|_| ()))
                            .await;
                    }
                    emitter.send(SyncEvent::FoldersUpdated {
                        account_id: account.id,
                    });
                    emitter.send(SyncEvent::OperationFailed {
                        account_id: account.id,
                        folder_id: None,
                        message: format!("重命名文件夹失败：{err}"),
                    });
                }
                Err(err) => return Err(err),
            }
        }
        AccountCmd::DeleteFolder { path } => match client.delete_folder(&path).await {
            Ok(()) => {
                let remote_folders = client.list_folders().await?;
                let acc_id = account.id;
                store
                    .run(move |s| s.reconcile_folders(acc_id, &remote_folders).map(|_| ()))
                    .await?;
                emitter.send(SyncEvent::FoldersUpdated {
                    account_id: account.id,
                });
            }
            Err(err) if imap::is_command_rejected(&err) => {
                if let Ok(remote_folders) = client.list_folders().await {
                    let acc_id = account.id;
                    let _ = store
                        .run(move |s| s.reconcile_folders(acc_id, &remote_folders).map(|_| ()))
                        .await;
                }
                emitter.send(SyncEvent::FoldersUpdated {
                    account_id: account.id,
                });
                emitter.send(SyncEvent::OperationFailed {
                    account_id: account.id,
                    folder_id: None,
                    message: format!("删除文件夹「{path}」失败：{err}"),
                });
            }
            Err(err) => return Err(err),
        },
        AccountCmd::Reconnect
        | AccountCmd::FlushPendingOps
        | AccountCmd::SetSeen { .. }
        | AccountCmd::SetFlagged { .. }
        | AccountCmd::SetAnswered { .. }
        | AccountCmd::AppendSent { .. }
        | AccountCmd::MoveMessage { .. }
        | AccountCmd::DeleteMessage { .. } => {}
    }
    Ok(())
}

async fn sync_folders_and_inbox(
    account: &Account,
    config: &SyncConfig,
    store: &AsyncStore,
    client: &mut ImapClient,
    emitter: &EventEmitter,
    active_folder: Option<FolderId>,
) -> Result<()> {
    emitter.send(SyncEvent::AccountState {
        account_id: account.id,
        state: AccountSyncState::Syncing("正在同步文件夹…".into()),
    });
    let remote_folders = client.list_folders().await?;
    let account_id = account.id;
    let folders = store
        .run(move |s| s.reconcile_folders(account_id, &remote_folders))
        .await?;
    emitter.send(SyncEvent::FoldersUpdated {
        account_id: account.id,
    });

    if let Some(inbox) = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox && f.selectable)
    {
        emitter.send(SyncEvent::AccountState {
            account_id: account.id,
            state: AccountSyncState::Syncing("正在同步收件箱…".into()),
        });
        sync_single_folder(account, config, store, client, inbox, emitter, true).await?;
    }

    if let Some(active_id) = active_folder
        && let Some(folder) = folders
            .iter()
            .find(|f| f.id == active_id && f.role != FolderRole::Inbox && f.selectable)
    {
        emitter.send(SyncEvent::AccountState {
            account_id: account.id,
            state: AccountSyncState::Syncing(format!("正在同步 {}…", folder.display_name())),
        });
        sync_single_folder(account, config, store, client, folder, emitter, false).await?;
    }

    check_other_folders_status(account, config, store, client, emitter, active_folder).await;
    Ok(())
}

/// 用轻量 IMAP `STATUS` 检查收件箱以外其他文件夹的未读数与总数变化（如自定义过滤文件夹新信，
/// 或其他端对已同步文件夹执行已读/删除操作后的角标同步）。
async fn check_other_folders_status(
    account: &Account,
    config: &SyncConfig,
    store: &AsyncStore,
    client: &mut ImapClient,
    emitter: &EventEmitter,
    active_folder: Option<FolderId>,
) {
    let account_id = account.id;
    let Ok(folders) = store.run(move |s| s.folders_of(account_id)).await else {
        return;
    };
    // 优先检查计入账户未读角标的自定义文件夹，避免被系统/虚拟目录挤出 20 个配额。
    let mut candidates: Vec<Folder> = folders
        .into_iter()
        .filter(|f| {
            f.selectable
                && !matches!(
                    f.role,
                    FolderRole::Inbox
                        | FolderRole::Trash
                        | FolderRole::Drafts
                        | FolderRole::All
                        | FolderRole::Important
                )
                && Some(f.id) != active_folder
        })
        .collect();
    candidates.sort_by_key(|f| !f.role.counts_toward_account_unread());

    let mut any_changed = false;
    for folder in candidates.into_iter().take(20) {
        let fid = folder.id;
        if store
            .run(move |s| s.folder_has_pending_ops(fid))
            .await
            .unwrap_or(false)
        {
            continue;
        }
        match client.folder_status(&folder.path).await {
            Ok(status) => {
                let state = store
                    .run(move |s| s.folder_sync_state(fid))
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                if state.uidvalidity.is_none() {
                    // 从未同步过的文件夹：直接用远端 STATUS 更新摘要计数。
                    if let Ok(true) = store
                        .run(move |s| {
                            s.update_folder_remote_counts(fid, status.messages, status.unseen)
                        })
                        .await
                    {
                        any_changed = true;
                    }
                } else {
                    // 已同步过的文件夹：不再用远端全量 unseen 覆写本地计数（避免 100 封窗口外的旧未读
                    // 污染或造成计数卡死）；只要检测到新信、远端已读/删信、或全量缓存与远端不一致，
                    // 就增量同步该文件夹，使本地消息标志与未读角标保持单一事实来源。
                    let need_sync = (status.uidvalidity.is_some()
                        && state.uidvalidity != status.uidvalidity)
                        || (status.uidnext.is_some() && state.uidnext != status.uidnext)
                        || (status.uidnext.is_none() && status.messages != folder.total)
                        || status.unseen < folder.unread
                        || status.messages < folder.total
                        || (folder.total >= status.messages && status.unseen != folder.unread);
                    if need_sync
                        && let Err(err) = sync_single_folder(
                            account, config, store, client, &folder, emitter, false,
                        )
                        .await
                    {
                        log::debug!("后台增量同步文件夹 {} 失败（忽略）：{err:#}", folder.path);
                        if !imap::is_command_rejected(&err) {
                            break;
                        }
                    }
                }
            }
            Err(err) => {
                log::debug!("查询文件夹 {} STATUS 失败（忽略）：{err:#}", folder.path);
                if !imap::is_command_rejected(&err) {
                    break;
                }
            }
        }
    }
    if any_changed {
        emitter.send(SyncEvent::FoldersUpdated {
            account_id: account.id,
        });
    }
}

async fn sync_single_folder(
    account: &Account,
    config: &SyncConfig,
    store: &AsyncStore,
    client: &mut ImapClient,
    folder: &Folder,
    emitter: &EventEmitter,
    notify_new: bool,
) -> Result<()> {
    let selected = client.select_folder(&folder.path).await?;
    let fid = folder.id;
    let (prev, invalidated) = store
        .run(move |s| {
            let prev = s.folder_sync_state(fid)?.unwrap_or_default();
            let inv = s.update_folder_sync_state(fid, selected.uidvalidity, selected.uidnext)?;
            Ok((prev, inv))
        })
        .await?;

    let is_initial = prev.uidvalidity.is_none() || invalidated;
    let mut updated_any = invalidated;
    let mut new_unseen_ids = Vec::new();
    let mut new_unseen_prefetch: Vec<(MessageId, u32, u32, bool)> = Vec::new();

    if selected.exists == 0 {
        let changed = store
            .run(move |s| {
                let removed = s.prune_missing_uids(fid, 1, None, &[])?;
                let recounted = s.reconcile_folder_counts(fid)?;
                Ok(removed > 0 || recounted)
            })
            .await?;
        if changed || updated_any {
            emitter.send(SyncEvent::MessagesUpdated {
                account_id: account.id,
                folder_id: folder.id,
            });
        }
        return Ok(());
    }

    let local_max_uid = if invalidated { 0 } else { prev.max_uid };

    if is_initial || local_max_uid == 0 {
        // 首次同步：优先按序列号范围直接 `FETCH <start>:<exists>` 取最近 N 封，避免对 5 万封大邮箱发 `UID SEARCH ALL`；
        // 若服务器拒绝序列号 FETCH 或无结果，优雅回退 `UID SEARCH ALL`。
        let limit = config.initial_fetch_limit.max(1) as u32;
        let seq_start = selected.exists.saturating_sub(limit - 1).max(1);
        let seq_range = format!("{seq_start}:{}", selected.exists);
        let headers = match client.fetch_headers_by_seq(&seq_range).await {
            Ok(list) if !list.is_empty() => list,
            Ok(_) | Err(_) => {
                let all_uids = client.uid_search_all().await?;
                let slice = if all_uids.len() > config.initial_fetch_limit {
                    &all_uids[all_uids.len() - config.initial_fetch_limit..]
                } else {
                    &all_uids[..]
                };
                if slice.is_empty() {
                    Vec::new()
                } else {
                    let uid_set = format!("{}:{}", slice[0], slice[slice.len() - 1]);
                    client.fetch_headers(&uid_set).await?
                }
            }
        };
        if !headers.is_empty() {
            let summaries: Vec<MessageSummary> = headers
                .into_iter()
                .map(|item| fetched_to_summary(account, folder.id, item))
                .collect();
            let uv = selected.uidvalidity;
            store
                .run(move |s| s.upsert_messages_batch(&summaries, uv))
                .await?;
            updated_any = true;
        }
    } else {
        // 增量拉取新邮件：UID > local_max_uid。
        let range = format!("{}:*", local_max_uid.saturating_add(1));
        let headers = client.fetch_headers(&range).await?;
        let mut new_summaries = Vec::new();
        let mut unseen_flags = Vec::new();
        for item in headers {
            // RFC 3501 `N:*` 在无新邮件时会把最后一封（UID == local_max_uid）回传一次，过滤掉。
            if item.uid <= local_max_uid {
                continue;
            }
            unseen_flags.push(!item.flags.seen);
            new_summaries.push(fetched_to_summary(account, folder.id, item));
        }
        if !new_summaries.is_empty() {
            let prefetch_meta: Vec<(u32, u32, bool)> = new_summaries
                .iter()
                .map(|s| {
                    (
                        s.uid,
                        s.size,
                        otp_prefetch_hint(&s.subject, s.from.as_ref()),
                    )
                })
                .collect();
            let uv = selected.uidvalidity;
            let saved = store
                .run(move |s| s.upsert_messages_batch(&new_summaries, uv))
                .await?;
            updated_any = true;
            if notify_new && !is_initial {
                for (((id, is_new), unseen), (uid, size, otp_hint)) in
                    saved.into_iter().zip(unseen_flags).zip(prefetch_meta)
                {
                    if is_new && unseen {
                        new_unseen_ids.push(id);
                        new_unseen_prefetch.push((id, uid, size, otp_hint));
                    }
                }
            }
        }

        // 只同步本地缓存窗口 `[min_uid, local_max_uid]` 的标记与远端删除，
        // 避免大邮箱每次全量拉取 `1:{max}` 数万条 FLAGS。
        let window_min = prev.min_uid.max(1);
        let existing_range = format!("{window_min}:{local_max_uid}");
        if let Ok(flag_list) = client.fetch_flags(&existing_range).await {
            let live_uids: Vec<u32> = flag_list.iter().map(|(u, _)| *u).collect();
            let changed = store
                .run(move |s| {
                    let f_changed = s.sync_flags_batch(fid, &flag_list)?;
                    let pruned =
                        s.prune_missing_uids(fid, window_min, Some(local_max_uid), &live_uids)?;
                    Ok(f_changed || pruned > 0)
                })
                .await?;
            if changed {
                updated_any = true;
            }
        }

        // 对刚到达收件箱的少量未读新邮件（或疑似验证码邮件）使用 `BODY.PEEK[]` 静默预取正文，
        // 既不改动 `\Seen` 状态，又能立刻填充通知预览并识别只出现在正文里的验证码。
        if !new_unseen_prefetch.is_empty() {
            prefetch_new_mail_bodies(account, store, client, &new_unseen_prefetch).await;
        }
    }

    if store.run(move |s| s.reconcile_folder_counts(fid)).await? {
        updated_any = true;
    }

    if updated_any {
        emitter.send(SyncEvent::MessagesUpdated {
            account_id: account.id,
            folder_id: folder.id,
        });
    }
    if !new_unseen_ids.is_empty() {
        emitter.send(SyncEvent::NewMail {
            account_id: account.id,
            folder_id: folder.id,
            message_ids: new_unseen_ids,
        });
    }
    Ok(())
}

/// 增量同步单次最多静默预取正文的未读新邮件封数。
const MAX_NEW_MAIL_PREFETCH: usize = 3;
/// 疑似验证码邮件静默预取体积上限（256 KiB）。
const MAX_OTP_PREFETCH_BYTES: u32 = 256 * 1024;
/// 普通少量未读新邮件静默预取体积上限（128 KiB）。
const MAX_GENERAL_PREFETCH_BYTES: u32 = 128 * 1024;

/// 静默预取刚到达收件箱的少量未读新邮件正文（`BODY.PEEK[]`，绝不标记 `\Seen`），
/// 以便通知弹窗即时显示正文预览并识别仅位于正文中的验证码。
/// 任何单封失败都仅记 debug 日志，不阻断正常文件夹同步与 `NewMail` 事件投递。
async fn prefetch_new_mail_bodies(
    account: &Account,
    store: &AsyncStore,
    client: &mut ImapClient,
    candidates: &[(MessageId, u32, u32, bool)],
) {
    for (message_id, uid) in pick_prefetch_candidates(candidates) {
        if store
            .run(move |s| s.has_body(message_id))
            .await
            .unwrap_or(false)
        {
            continue;
        }
        match client.fetch_body(uid).await {
            Ok(Some((raw, _flags))) => {
                if let Err(err) = store_raw_message(store, account, message_id, raw).await {
                    log::debug!("静默预取正文解析或落库失败（id={message_id}）：{err:#}");
                }
            }
            Ok(None) => {}
            Err(err) => {
                log::debug!("静默预取新邮件正文失败（uid={uid}）：{err:#}");
                if !imap::is_command_rejected(&err) {
                    // 传输层错误不再继续预取，留待下次重连或按需下载。
                    break;
                }
            }
        }
    }
}

/// 从新到的未读邮件 `(本地 id, UID, 大小, 疑似验证码)` 里挑出要静默预取正文的（直连与经服务器共用）：
/// 优先主题/发件人疑似验证码的，再在新邮件不多时补充少量小体积邮件，最多 [`MAX_NEW_MAIL_PREFETCH`] 封。
fn pick_prefetch_candidates(candidates: &[(MessageId, u32, u32, bool)]) -> Vec<(MessageId, u32)> {
    let small_batch = candidates.len() <= MAX_NEW_MAIL_PREFETCH;
    let mut picked: Vec<(MessageId, u32)> = Vec::new();
    for &(id, uid, size, otp_hint) in candidates {
        if otp_hint && size <= MAX_OTP_PREFETCH_BYTES {
            picked.push((id, uid));
            if picked.len() >= MAX_NEW_MAIL_PREFETCH {
                break;
            }
        }
    }
    if small_batch && picked.len() < MAX_NEW_MAIL_PREFETCH {
        for &(id, uid, size, _) in candidates {
            if size <= MAX_GENERAL_PREFETCH_BYTES && !picked.iter().any(|&(pid, _)| pid == id) {
                picked.push((id, uid));
                if picked.len() >= MAX_NEW_MAIL_PREFETCH {
                    break;
                }
            }
        }
    }
    picked
}

/// 主题里没有现成验证码、但主题或发件人看起来像验证码邮件：值得预取正文找验证码。
fn otp_prefetch_hint(subject: &str, from: Option<&Address>) -> bool {
    crate::otp::extract_from_subject(subject).is_none()
        && crate::otp::looks_like_otp_header(
            subject,
            from.map(|a| a.email.as_str()),
            from.and_then(|a| a.name.as_deref()),
        )
}

/// 解析一封原始邮件，在同一事务里写入正文、附件与内嵌资源、发件人认证结果，并记下密送
/// （直连与经服务器的按需下载、静默预取共用）。
async fn store_raw_message(
    store: &AsyncStore,
    account: &Account,
    message_id: MessageId,
    raw: Vec<u8>,
) -> Result<()> {
    // MIME 解析与完整单事务写库全部在 blocking 线程池完成，不阻塞异步 worker。
    let (headers, body, attachments, preview) =
        tokio::task::spawn_blocking(move || mime::parse_message_full(&raw))
            .await
            .map_err(|e| anyhow!("解析邮件正文任务异常：{e}"))?;
    let auth_status = headers
        .from
        .as_ref()
        .map(|a| evaluate_sender_auth(&headers.auth_results, &a.email, Some(&account.imap.host)));
    let bcc = headers.bcc;
    store
        .run(move |s| {
            s.save_message_content(message_id, &body, &attachments, &preview, auth_status)?;
            s.save_message_bcc(message_id, &bcc)
        })
        .await
}

/// 分页加载早于当前本地最小 UID 的历史邮件。
async fn load_older_messages(
    account: &Account,
    store: &AsyncStore,
    client: &mut ImapClient,
    folder: &Folder,
    limit: usize,
) -> Result<(usize, bool)> {
    let fid = folder.id;
    let state = store
        .run(move |s| s.folder_sync_state(fid))
        .await?
        .unwrap_or_default();
    if state.min_uid <= 1 {
        return Ok((0, false));
    }
    let selected = client.select_folder(&folder.path).await?;
    let older_uids = client.uid_search_older(state.min_uid).await?;
    if older_uids.is_empty() {
        return Ok((0, false));
    }
    let take_n = limit.max(1).min(older_uids.len());
    let has_more = older_uids.len() > take_n;
    let slice = &older_uids[older_uids.len() - take_n..];
    let uid_set = format!("{}:{}", slice[0], slice[slice.len() - 1]);
    let headers = client.fetch_headers(&uid_set).await?;
    let summaries: Vec<MessageSummary> = headers
        .into_iter()
        .filter(|h| h.uid < state.min_uid)
        .map(|item| fetched_to_summary(account, folder.id, item))
        .collect();
    let added = summaries.len();
    if !summaries.is_empty() {
        let uv = selected.uidvalidity;
        store
            .run(move |s| s.upsert_messages_batch(&summaries, uv))
            .await?;
    }
    Ok((added, has_more))
}

/// 在服务端搜索当前文件夹并拉回尚未缓存的匹配邮件信头（最多 50 封），返回命中的本地 `MessageId`。
async fn search_remote_folder(
    account: &Account,
    store: &AsyncStore,
    client: &mut ImapClient,
    folder: &Folder,
    query: &str,
) -> Result<Vec<MessageId>> {
    let selected = client.select_folder(&folder.path).await?;
    let uids = client.uid_search_text(query).await?;
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let slice = if uids.len() > 50 {
        &uids[uids.len() - 50..]
    } else {
        &uids[..]
    };
    let uid_set: String = slice
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let headers = client.fetch_headers(&uid_set).await?;
    let summaries: Vec<MessageSummary> = headers
        .into_iter()
        .map(|item| fetched_to_summary(account, folder.id, item))
        .collect();
    if summaries.is_empty() {
        return Ok(Vec::new());
    }
    let uv = selected.uidvalidity;
    let rows = store
        .run(move |s| s.upsert_messages_batch(&summaries, uv))
        .await?;
    Ok(rows.into_iter().map(|(id, _)| id).collect())
}

fn fetched_to_summary(
    account: &Account,
    folder_id: FolderId,
    item: crate::imap::FetchedHeader,
) -> MessageSummary {
    let date = if item.headers.date != 0 {
        item.headers.date
    } else if item.internal_date != 0 {
        item.internal_date
    } else {
        chrono::Utc::now().timestamp()
    };
    let has_attachments = item
        .headers
        .content_type
        .mime_type
        .eq_ignore_ascii_case("multipart/mixed");
    let auth_status = item
        .headers
        .from
        .as_ref()
        .map(|from| {
            evaluate_sender_auth(
                &item.headers.auth_results,
                &from.email,
                Some(&account.imap.host),
            )
        })
        .unwrap_or_default();
    MessageSummary {
        id: 0,
        account_id: account.id,
        folder_id,
        uid: item.uid,
        message_id: item.headers.message_id,
        subject: item.headers.subject,
        from: item.headers.from,
        reply_to: item.headers.reply_to,
        to: item.headers.to,
        cc: item.headers.cc,
        date,
        preview: String::new(),
        flags: item.flags,
        has_attachments,
        size: item.size,
        in_reply_to: item.headers.in_reply_to,
        references: item.headers.references,
        sender_auth_aligned: auth_status.is_passed(),
        sender_auth_failed: auth_status.is_failed(),
    }
}

/// 给退避等待添加 ±25% 随机抖动，避免多账户或服务端故障恢复时同时惊群重连。
fn jittered_duration(base: Duration) -> Duration {
    let base_ms = base.as_millis() as u64;
    if base_ms < 20 {
        return base;
    }
    let mut byte = [0u8; 1];
    let _ = SystemRandom::new().fill(&mut byte);
    // 映射到 75% ~ 125%
    let pct = 75u64 + (u64::from(byte[0]) * 50) / 255;
    Duration::from_millis((base_ms * pct) / 100)
}

async fn load_folder(store: &AsyncStore, folder_id: FolderId) -> Result<Option<Folder>> {
    store.run(move |s| s.folder(folder_id)).await
}

async fn inbox_has_remote_changes(
    store: &AsyncStore,
    inbox: &Folder,
    sel: crate::imap::SelectedFolder,
) -> Result<bool> {
    let fid = inbox.id;
    store
        .run(move |s| {
            let state = s.folder_sync_state(fid)?.unwrap_or_default();
            let local_total = s.folder(fid)?.map_or(0, |f| f.total);
            if sel.uidvalidity.is_some() && sel.uidvalidity != state.uidvalidity {
                return Ok(true);
            }
            if let Some(remote_next) = sel.uidnext {
                if state.uidnext != Some(remote_next) {
                    return Ok(true);
                }
                return Ok(sel.exists < local_total);
            }
            Ok(sel.exists != local_total)
        })
        .await
}

async fn find_inbox(store: &AsyncStore, account_id: AccountId) -> Result<Option<Folder>> {
    find_role(store, account_id, FolderRole::Inbox).await
}

async fn find_role(
    store: &AsyncStore,
    account_id: AccountId,
    role: FolderRole,
) -> Result<Option<Folder>> {
    store
        .run(move |s| {
            let folders = s.folders_of(account_id)?;
            Ok(folders.into_iter().find(|f| f.role == role && f.selectable))
        })
        .await
}

async fn load_account_credential(
    store: &AsyncStore,
    data_dir: &Path,
    account_id: AccountId,
) -> CredentialLoadOutcome {
    let account = match store.run(move |s| s.account(account_id)).await {
        Ok(Some(acc)) => acc,
        Ok(None) => return CredentialLoadOutcome::AuthFailed("本地未找到该账户配置".into()),
        Err(err) => {
            return CredentialLoadOutcome::TransientError(format!("读取账户配置失败：{err:#}"));
        }
    };

    let vault_path = data_dir.join("vault.bin");
    let vault_path_open = vault_path.clone();
    let cred_res = tokio::task::spawn_blocking(move || {
        let vault = Vault::open(&vault_path_open)?;
        Ok::<Option<Credential>, anyhow::Error>(vault.get(account_id).cloned())
    })
    .await;

    let cred = match cred_res {
        Ok(Ok(Some(c))) => c,
        Ok(Ok(None)) => {
            return CredentialLoadOutcome::AuthFailed(
                "未找到该账户的凭据，请重新输入密码或授权".into(),
            );
        }
        Ok(Err(err)) => {
            return CredentialLoadOutcome::AuthFailed(format!("读取加密凭据失败：{err:#}"));
        }
        Err(err) => {
            return CredentialLoadOutcome::TransientError(format!("凭据读取任务失败：{err}"));
        }
    };

    if let Credential::OAuth2 {
        provider,
        client_id,
        client_secret,
        refresh_token,
        expires_at: Some(exp),
        graph_access_token,
        graph_expires_at,
        ..
    } = &cred
        && is_token_expiring(*exp)
    {
        let cid = if !client_id.trim().is_empty() {
            client_id.clone()
        } else {
            OAuthConfig::env_client_id(*provider)
        };
        let cfg = OAuthConfig::for_provider_with_secret(*provider, &cid, client_secret.as_deref());
        let effective_secret = cfg.client_secret.clone();
        match refresh_access_token(&cfg, refresh_token).await {
            Ok(new_tok) => {
                let mut updated = new_tok.into_credential_with_secret(cid, effective_secret);
                if let Credential::OAuth2 {
                    graph_access_token: dst_gt,
                    graph_expires_at: dst_ge,
                    ..
                } = &mut updated
                {
                    *dst_gt = graph_access_token.clone();
                    *dst_ge = *graph_expires_at;
                }
                let updated_save = updated.clone();
                let save_res = tokio::task::spawn_blocking(move || {
                    let mut vault = Vault::open(&vault_path)?;
                    vault.set(account_id, updated_save)
                })
                .await;
                match save_res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        log::error!("保存刷新后的 OAuth2 令牌到 vault 失败：{err:#}");
                    }
                    Err(err) => {
                        log::error!("保存 OAuth2 令牌任务异常：{err}");
                    }
                }
                return CredentialLoadOutcome::Ready(Box::new((account, updated)));
            }
            Err(err) => {
                let detail = format!("刷新账户 {} 的 OAuth2 令牌失败：{err:#}", account.email);
                log::warn!("{detail}");
                if is_oauth_reauth_required(&err) {
                    return CredentialLoadOutcome::AuthFailed(detail);
                }
                return CredentialLoadOutcome::TransientError(detail);
            }
        }
    }

    CredentialLoadOutcome::Ready(Box::new((account, cred)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_auto_save_detection_covers_gmail_outlook_and_qq() {
        assert!(provider_auto_saves_sent("imap.gmail.com"));
        assert!(provider_auto_saves_sent("outlook.office365.com"));
        assert!(provider_auto_saves_sent("imap.qq.com"));
        assert!(provider_auto_saves_sent("imap.exmail.qq.com"));
        assert!(!provider_auto_saves_sent("imap.163.com"));
        assert!(!provider_auto_saves_sent("127.0.0.1"));
    }

    #[test]
    fn jittered_duration_stays_within_expected_bounds() {
        let base = Duration::from_secs(10);
        for _ in 0..32 {
            let j = jittered_duration(base);
            assert!(j >= Duration::from_millis(7500));
            assert!(j <= Duration::from_millis(12500));
        }
    }

    #[test]
    fn relay_accounts_go_to_server_worker_and_writes_survive_missing_token() {
        use crate::model::{AccountSource, AuthMethod, MailServer, Security, ServerConfig};

        let account = |email: &str, source: AccountSource| Account {
            id: 0,
            display_name: "测试".into(),
            email: email.into(),
            login: email.into(),
            imap: ServerConfig {
                host: "127.0.0.1".into(),
                port: 1,
                security: Security::None,
            },
            smtp: ServerConfig {
                host: "127.0.0.1".into(),
                port: 1,
                security: Security::None,
            },
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source,
        };
        let dir = tempfile::tempdir().unwrap();
        let (direct_id, relay_id, inbox, trash) = {
            let mut store = Store::open(dir.path().join("mail.db")).unwrap();
            let server = store
                .add_mail_server(&MailServer {
                    id: 0,
                    name: "中转".into(),
                    base_url: "https://relay.example.com".into(),
                    tls_pin: None,
                    device_id: "dev".into(),
                    server_epoch: "epoch".into(),
                    change_cursor: 0,
                    sort_order: 0,
                    created_at: 0,
                })
                .unwrap();
            let direct = store
                .add_account(&account("direct@ex.com", AccountSource::Direct))
                .unwrap();
            let relay = store
                .add_account(&account(
                    "relay@ex.com",
                    AccountSource::Relay {
                        server_id: server.id,
                        remote_account_id: 1,
                    },
                ))
                .unwrap();
            let folders = store.folders_of(relay.id).unwrap();
            let role = |role: FolderRole| folders.iter().find(|f| f.role == role).unwrap().id;
            (
                direct.id,
                relay.id,
                role(FolderRole::Inbox),
                role(FolderRole::Trash),
            )
        };

        let engine =
            SyncEngine::start_with_config(SyncConfig::new(dir.path()), Arc::new(|| {})).unwrap();
        // 本地没有这台服务器的设备令牌：server_worker 报授权失效、不再重试，
        // 但写操作照样落进 pending_ops，下载正文立即回报失败，界面不会一直转圈。
        engine.reconnect_account(relay_id);
        engine.sync_now(Some(relay_id));
        engine.fetch_body(relay_id, inbox, 1, 1);
        engine.set_seen(relay_id, inbox, 1, true);
        engine.append_sent(relay_id, b"Subject: x\r\n\r\nbody".to_vec());
        engine.move_message(relay_id, inbox, trash, 2);
        engine.create_folder(relay_id, "新文件夹".into());
        engine.sync_now(None);

        let state_of = |events: &[SyncEvent], id: AccountId| {
            events.iter().rev().find_map(|ev| match ev {
                SyncEvent::AccountState { account_id, state } if *account_id == id => {
                    Some(state.clone())
                }
                _ => None,
            })
        };
        let body_failed = |events: &[SyncEvent]| {
            events
                .iter()
                .any(|ev| matches!(ev, SyncEvent::BodyFailed { message_id: 1, .. }))
        };
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline
            && !(state_of(&events, direct_id).is_some()
                && state_of(&events, relay_id).is_some()
                && body_failed(&events))
        {
            events.extend(engine.drain_events());
            std::thread::sleep(Duration::from_millis(20));
        }
        // 直连账户照常起 IMAP account_worker（本地没有凭据，很快报出账户状态）。
        assert!(
            state_of(&events, direct_id).is_some(),
            "直连账户应启动 worker"
        );
        assert_eq!(
            state_of(&events, relay_id),
            Some(AccountSyncState::AuthFailed(
                server_worker::TOKEN_INVALID.to_owned()
            ))
        );
        assert!(body_failed(&events), "下载正文应立即回报失败");

        let store = Store::open(dir.path().join("mail.db")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ops = store.list_pending_ops(relay_id).unwrap();
            let folder_ops = store.list_relay_folder_ops(relay_id).unwrap();
            if (ops.len() >= 2 && !folder_ops.is_empty()) || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let ops = store.list_pending_ops(relay_id).unwrap();
        assert!(
            ops.iter()
                .any(|op| matches!(op.kind, PendingOpKind::SetSeen { seen: true, .. })),
            "{ops:?}"
        );
        assert!(
            ops.iter()
                .any(|op| matches!(op.kind, PendingOpKind::Move { .. })),
            "{ops:?}"
        );
        // 服务器发信时已追加到「已发送」，经服务器账户的 AppendSent 直接丢弃。
        assert!(
            !ops.iter()
                .any(|op| matches!(op.kind, PendingOpKind::AppendSent { .. })),
            "{ops:?}"
        );
        let folder_ops = store.list_relay_folder_ops(relay_id).unwrap();
        assert_eq!(folder_ops.len(), 1);
        assert_eq!(
            folder_ops[0].op,
            crate::store::RelayFolderOp::Create {
                path: "新文件夹".into()
            }
        );
        drop(engine);
    }
}
