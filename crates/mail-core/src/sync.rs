//! 后台 IMAP 同步引擎：文件夹同步、增量信头拉取（UID + UIDVALIDITY）、按需正文下载、
//! 远端标记/移动/删除回写、RFC 2177 IDLE 推送、轮询回退与断线指数退避重连。
//!
//! 本模块运行在 `mail-core` 自持的轻量 tokio 运行时上，不依赖任何界面库；
//! 有状态变化时通过调用方传入的 `wake` 回调唤醒界面线程读取事件队列。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use tokio::sync::{Notify, mpsc as tokio_mpsc};

use crate::imap::{IdleOutcome, ImapAuth, ImapClient};
use crate::mime;
use crate::model::{Account, AccountId, Folder, FolderId, FolderRole, MessageId, MessageSummary};
use crate::oauth::{OAuthConfig, is_token_expiring, refresh_access_token};
use crate::store::Store;
use crate::vault::{Credential, Vault};

/// 同步引擎参数（默认值面向真实邮箱；单元测试可缩短超时与轮询间隔）。
#[derive(Clone, Debug)]
pub struct SyncConfig {
    pub data_dir: PathBuf,
    /// 单次网络操作超时。
    pub io_timeout: Duration,
    /// 不支持 IDLE 时的轮询间隔（默认 5 分钟）。
    pub poll_interval: Duration,
    /// RFC 2177 IDLE 自动重续间隔（默认 14 分钟）。
    pub idle_renew: Duration,
    /// 断线重连初始退避（默认 2 秒）。
    pub backoff_initial: Duration,
    /// 断线重连最大退避（默认 120 秒）。
    pub backoff_max: Duration,
    /// 首次同步一个大文件夹时最多拉取最近多少封信头（默认 100 封）。
    pub initial_fetch_limit: usize,
}

impl SyncConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> SyncConfig {
        SyncConfig {
            data_dir: data_dir.into(),
            io_timeout: Duration::from_secs(20),
            poll_interval: Duration::from_secs(300),
            idle_renew: Duration::from_secs(14 * 60),
            backoff_initial: Duration::from_secs(2),
            backoff_max: Duration::from_secs(120),
            initial_fetch_limit: 100,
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
}

/// 界面发给后台同步引擎的指令。
#[derive(Debug)]
enum EngineCommand {
    ReloadAccounts,
    SyncNow {
        account_id: Option<AccountId>,
    },
    SyncFolder {
        account_id: AccountId,
        folder_id: FolderId,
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
    Shutdown,
}

#[derive(Debug)]
enum AccountCmd {
    SyncAll,
    SyncFolder(FolderId),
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
}

struct WorkerHandle {
    tx: tokio_mpsc::UnboundedSender<AccountCmd>,
    wake: Arc<Notify>,
    abort: tokio::task::AbortHandle,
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

    /// 账户增删后通知引擎重新核对后台任务。
    pub fn reload_accounts(&self) {
        let _ = self.cmd_tx.send(EngineCommand::ReloadAccounts);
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

    /// 异步回写已读/未读标记到 IMAP 服务器。
    pub fn set_seen(&self, account_id: AccountId, folder_id: FolderId, uid: u32, seen: bool) {
        let _ = self.cmd_tx.send(EngineCommand::SetSeen {
            account_id,
            folder_id,
            uid,
            seen,
        });
    }

    /// 异步回写星标标记到 IMAP 服务器。
    pub fn set_flagged(&self, account_id: AccountId, folder_id: FolderId, uid: u32, flagged: bool) {
        let _ = self.cmd_tx.send(EngineCommand::SetFlagged {
            account_id,
            folder_id,
            uid,
            flagged,
        });
    }

    /// 异步回写已回复标记（`\Answered`）到 IMAP 服务器。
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

    /// 异步通过 IMAP `APPEND` 将发出的邮件保存到服务器的“已发送”文件夹。
    pub fn append_sent(&self, account_id: AccountId, raw_rfc5322: Vec<u8>) {
        let _ = self.cmd_tx.send(EngineCommand::AppendSent {
            account_id,
            raw_rfc5322,
        });
    }

    /// 异步移动邮件到另一文件夹。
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

    /// 异步删除邮件（非垃圾箱移入垃圾箱，已在垃圾箱彻底删除）。
    pub fn delete_message(&self, account_id: AccountId, folder_id: FolderId, uid: u32) {
        let _ = self.cmd_tx.send(EngineCommand::DeleteMessage {
            account_id,
            folder_id,
            uid,
        });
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

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            EngineCommand::Shutdown => {
                for (_, w) in workers.drain() {
                    w.abort.abort();
                }
                break;
            }
            EngineCommand::ReloadAccounts => {
                let db_path = config.data_dir.join("mail.db");
                let accounts = match Store::open(&db_path).and_then(|s| s.list_accounts()) {
                    Ok(list) => list,
                    Err(err) => {
                        log::warn!("同步引擎读取账户列表失败：{err}");
                        continue;
                    }
                };
                let live_ids: std::collections::HashSet<AccountId> =
                    accounts.iter().map(|a| a.id).collect();
                workers.retain(|id, handle| {
                    if !live_ids.contains(id) {
                        handle.abort.abort();
                        false
                    } else {
                        true
                    }
                });
                for account in accounts {
                    if workers.contains_key(&account.id) {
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
            }
            EngineCommand::SyncNow { account_id } => match account_id {
                Some(id) => dispatch(&workers, id, AccountCmd::SyncAll),
                None => {
                    for id in workers.keys().copied().collect::<Vec<_>>() {
                        dispatch(&workers, id, AccountCmd::SyncAll);
                    }
                }
            },
            EngineCommand::SyncFolder {
                account_id,
                folder_id,
            } => dispatch(&workers, account_id, AccountCmd::SyncFolder(folder_id)),
            EngineCommand::FetchBody {
                account_id,
                folder_id,
                message_id,
                uid,
            } => dispatch(
                &workers,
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
            } => dispatch(
                &workers,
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
            } => dispatch(
                &workers,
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
            } => dispatch(
                &workers,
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
            } => dispatch(&workers, account_id, AccountCmd::AppendSent { raw_rfc5322 }),
            EngineCommand::MoveMessage {
                account_id,
                from_folder_id,
                to_folder_id,
                uid,
            } => dispatch(
                &workers,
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
            } => dispatch(
                &workers,
                account_id,
                AccountCmd::DeleteMessage { folder_id, uid },
            ),
        }
    }
}

fn dispatch(workers: &HashMap<AccountId, WorkerHandle>, account_id: AccountId, cmd: AccountCmd) {
    if let Some(w) = workers.get(&account_id) {
        let _ = w.tx.send(cmd);
        w.wake.notify_one();
    }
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

    loop {
        let Some((account, credential)) =
            load_account_credential(&config.data_dir, account_id).await
        else {
            emitter.send(SyncEvent::AccountState {
                account_id,
                state: AccountSyncState::Error("未找到该账户的凭据".into()),
            });
            // 等待用户重新添加/更新或点击重试。
            tokio::select! {
                _ = wake.notified() => {}
                _ = tokio::time::sleep(config.backoff_max) => {}
            }
            continue;
        };

        emitter.send(SyncEvent::AccountState {
            account_id,
            state: AccountSyncState::Syncing("正在连接…".into()),
        });

        let auth = match &credential {
            Credential::Password { secret } => ImapAuth::Password(secret.as_str()),
            Credential::OAuth2 { access_token, .. } => ImapAuth::XOAuth2(access_token.as_str()),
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
                let msg = err.to_string();
                log::warn!("账户 {} 连接失败：{msg}", account.email);
                emitter.send(SyncEvent::AccountState {
                    account_id,
                    state: AccountSyncState::Error(msg),
                });
                // 断线期间有正文下载请求直接回报失败，避免界面一直转圈。
                fail_pending_body_cmds(&mut cmd_rx, &emitter, "当前未连接到邮件服务器");
                tokio::select! {
                    _ = wake.notified() => {
                        backoff = config.backoff_initial;
                    }
                    _ = tokio::time::sleep(backoff) => {
                        backoff = (backoff * 2).min(config.backoff_max);
                    }
                }
                continue;
            }
        };

        // 连接成功，重置退避。
        backoff = config.backoff_initial;

        let session_result = run_connected_session(
            &account,
            &config,
            &mut client,
            &mut cmd_rx,
            &wake,
            &emitter,
            &mut active_folder,
        )
        .await;

        let _ = client.logout().await;

        if let Err(err) = session_result {
            let msg = err.to_string();
            log::warn!("账户 {} 同步连接中断：{msg}", account.email);
            emitter.send(SyncEvent::AccountState {
                account_id,
                state: AccountSyncState::Error(msg),
            });
            tokio::select! {
                _ = wake.notified() => {
                    backoff = config.backoff_initial;
                }
                _ = tokio::time::sleep(backoff) => {
                    backoff = (backoff * 2).min(config.backoff_max);
                }
            }
        }
    }
}

async fn run_connected_session(
    account: &Account,
    config: &SyncConfig,
    client: &mut ImapClient,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<AccountCmd>,
    wake: &Arc<Notify>,
    emitter: &EventEmitter,
    active_folder: &mut Option<FolderId>,
) -> Result<()> {
    // 1. 同步文件夹与收件箱。
    sync_folders_and_inbox(account, config, client, emitter, *active_folder).await?;

    loop {
        // 2. 先排空全部已到达的操作指令（按需取正文、标记/移动/删除、手动同步）。
        while let Ok(cmd) = cmd_rx.try_recv() {
            handle_account_cmd(account, config, client, cmd, emitter, active_folder).await?;
        }

        // 3. 空闲时进入 IDLE（优先）或定时轮询。
        let inbox = find_inbox(&config.data_dir, account.id)?;
        if client.supports_idle()
            && let Some(inbox_folder) = &inbox
        {
            let sel = client.select_folder(&inbox_folder.path).await?;
            // 若在执行其他指令（如 APPEND / FETCH / 切换文件夹）期间收件箱已有新邮件或状态变化，
            // Dovecot 等服务器在 SELECT 已回报最新 EXISTS 后不会在随后的 IDLE 里重推该事件，
            // 因此进入 IDLE 前必须先核对 SELECT 状态并立即同步。
            if inbox_has_remote_changes(&config.data_dir, inbox_folder, sel)? {
                sync_single_folder(account, config, client, inbox_folder, emitter, true).await?;
                continue;
            }
            emitter.send(SyncEvent::AccountState {
                account_id: account.id,
                state: AccountSyncState::Listening,
            });
            match client.idle(config.idle_renew, wake).await? {
                IdleOutcome::ServerEvent => {
                    sync_single_folder(account, config, client, inbox_folder, emitter, true)
                        .await?;
                }
                IdleOutcome::Interrupted => {
                    // 下轮 loop 立刻处理新指令。
                }
                IdleOutcome::TimedOut => {
                    sync_single_folder(account, config, client, inbox_folder, emitter, true)
                        .await?;
                }
                IdleOutcome::Disconnected => {
                    return Err(anyhow!("IMAP IDLE 连接已断开"));
                }
            }
        } else {
            emitter.send(SyncEvent::AccountState {
                account_id: account.id,
                state: AccountSyncState::Idle,
            });
            let timed_out = tokio::select! {
                _ = wake.notified() => false,
                _ = tokio::time::sleep(config.poll_interval) => true,
            };
            if timed_out {
                client.noop().await?;
                sync_folders_and_inbox(account, config, client, emitter, *active_folder).await?;
            }
        }
    }
}

async fn handle_account_cmd(
    account: &Account,
    config: &SyncConfig,
    client: &mut ImapClient,
    cmd: AccountCmd,
    emitter: &EventEmitter,
    active_folder: &mut Option<FolderId>,
) -> Result<()> {
    match cmd {
        AccountCmd::SyncAll => {
            sync_folders_and_inbox(account, config, client, emitter, *active_folder).await?;
        }
        AccountCmd::SyncFolder(folder_id) => {
            *active_folder = Some(folder_id);
            if let Some(folder) = load_folder(&config.data_dir, folder_id)?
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
                sync_single_folder(account, config, client, &folder, emitter, notify).await?;
            }
        }
        AccountCmd::FetchBody {
            folder_id,
            message_id,
            uid,
        } => {
            let already = open_store(&config.data_dir)
                .and_then(|s| s.has_body(message_id))
                .unwrap_or(false);
            if already {
                emitter.send(SyncEvent::BodyReady { message_id });
                return Ok(());
            }
            let Some(folder) = load_folder(&config.data_dir, folder_id)? else {
                emitter.send(SyncEvent::BodyFailed {
                    message_id,
                    error: "本地未找到所属文件夹".into(),
                });
                return Ok(());
            };
            if let Err(err) = client.select_folder(&folder.path).await {
                emitter.send(SyncEvent::BodyFailed {
                    message_id,
                    error: err.to_string(),
                });
                return Err(err);
            }
            match client.fetch_body(uid).await {
                Ok(Some((raw, _flags))) => {
                    let (_, body, attachments, preview) = mime::parse_message_full(&raw);
                    let mut store = open_store(&config.data_dir)?;
                    store.save_body(message_id, &body)?;
                    store.save_attachments(message_id, &attachments)?;
                    store.update_preview(message_id, &preview)?;
                    // 不在此处用 BODY.PEEK 返回的 FLAGS 覆盖本地标记：点击未读邮件时界面会乐观标记已读，
                    // 标记同步统一由 SetSeen/SetFlagged 回写与文件夹增量同步负责，避免覆盖竞态。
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
                        error: err.to_string(),
                    });
                    return Err(err);
                }
            }
        }
        AccountCmd::SetSeen {
            folder_id,
            uid,
            seen,
        } => {
            if let Some(folder) = load_folder(&config.data_dir, folder_id)? {
                client.select_folder(&folder.path).await?;
                client.store_flag(uid, r"\Seen", seen).await?;
            }
        }
        AccountCmd::SetFlagged {
            folder_id,
            uid,
            flagged,
        } => {
            if let Some(folder) = load_folder(&config.data_dir, folder_id)? {
                client.select_folder(&folder.path).await?;
                client.store_flag(uid, r"\Flagged", flagged).await?;
            }
        }
        AccountCmd::SetAnswered {
            folder_id,
            uid,
            answered,
        } => {
            if let Some(folder) = load_folder(&config.data_dir, folder_id)? {
                client.select_folder(&folder.path).await?;
                client.store_flag(uid, r"\Answered", answered).await?;
            }
        }
        AccountCmd::AppendSent { raw_rfc5322 } => {
            if let Some(sent) = find_role(&config.data_dir, account.id, FolderRole::Sent)? {
                // Gmail 的 SMTP 发信会自动在 [Gmail]/Sent Mail 留档，避免重复 APPEND。
                let auto_saved_by_provider = account
                    .imap
                    .host
                    .trim()
                    .to_ascii_lowercase()
                    .ends_with("gmail.com");
                if !auto_saved_by_provider
                    && let Err(err) = client.append(&sent.path, &[r"\Seen"], &raw_rfc5322).await
                {
                    log::warn!("IMAP APPEND 保存已发送邮件失败：{err}");
                    return Ok(());
                }
                let _ = sync_single_folder(account, config, client, &sent, emitter, false).await;
            }
        }
        AccountCmd::MoveMessage {
            from_folder_id,
            to_folder_id,
            uid,
        } => {
            if let (Some(from), Some(to)) = (
                load_folder(&config.data_dir, from_folder_id)?,
                load_folder(&config.data_dir, to_folder_id)?,
            ) {
                client.select_folder(&from.path).await?;
                client.move_uid(uid, &to.path).await?;
                // 同步目标文件夹以拿回服务器分配的新 UID。
                sync_single_folder(account, config, client, &to, emitter, false).await?;
            }
        }
        AccountCmd::DeleteMessage { folder_id, uid } => {
            if let Some(folder) = load_folder(&config.data_dir, folder_id)? {
                client.select_folder(&folder.path).await?;
                let trash = find_role(&config.data_dir, account.id, FolderRole::Trash)?;
                match trash {
                    Some(t) if t.id != folder.id => {
                        client.move_uid(uid, &t.path).await?;
                    }
                    _ => {
                        client.delete_uid(uid).await?;
                    }
                }
            }
        }
    }
    Ok(())
}

async fn sync_folders_and_inbox(
    account: &Account,
    config: &SyncConfig,
    client: &mut ImapClient,
    emitter: &EventEmitter,
    active_folder: Option<FolderId>,
) -> Result<()> {
    emitter.send(SyncEvent::AccountState {
        account_id: account.id,
        state: AccountSyncState::Syncing("正在同步文件夹…".into()),
    });
    let remote_folders = client.list_folders().await?;
    let folders = {
        let mut store = open_store(&config.data_dir)?;
        store.reconcile_folders(account.id, &remote_folders)?
    };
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
        sync_single_folder(account, config, client, inbox, emitter, true).await?;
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
        sync_single_folder(account, config, client, folder, emitter, false).await?;
    }
    Ok(())
}

async fn sync_single_folder(
    account: &Account,
    config: &SyncConfig,
    client: &mut ImapClient,
    folder: &Folder,
    emitter: &EventEmitter,
    notify_new: bool,
) -> Result<()> {
    let selected = client.select_folder(&folder.path).await?;
    let prev = open_store(&config.data_dir)?
        .folder_sync_state(folder.id)?
        .unwrap_or_default();
    let invalidated = open_store(&config.data_dir)?.update_folder_sync_state(
        folder.id,
        selected.uidvalidity,
        selected.uidnext,
    )?;

    let is_initial = prev.uidvalidity.is_none() || invalidated;
    let mut updated_any = invalidated;
    let mut new_unseen_ids = Vec::new();

    if selected.exists == 0 {
        let removed = open_store(&config.data_dir)?.prune_missing_uids(folder.id, 1, None, &[])?;
        if removed > 0 || updated_any {
            emitter.send(SyncEvent::MessagesUpdated {
                account_id: account.id,
                folder_id: folder.id,
            });
        }
        return Ok(());
    }

    let local_max_uid = if invalidated { 0 } else { prev.max_uid };

    if local_max_uid == 0 {
        // 首次同步：取全部 UID 后仅拉最近 N 封，避免超大邮箱首登超时。
        let all_uids = client.uid_search_all().await?;
        let slice = if all_uids.len() > config.initial_fetch_limit {
            &all_uids[all_uids.len() - config.initial_fetch_limit..]
        } else {
            &all_uids[..]
        };
        if !slice.is_empty() {
            let uid_set = format!("{}:{}", slice[0], slice[slice.len() - 1]);
            let headers = client.fetch_headers(&uid_set).await?;
            let mut store = open_store(&config.data_dir)?;
            for item in headers {
                let summary = fetched_to_summary(account.id, folder.id, item);
                store.upsert_message(&summary, selected.uidvalidity)?;
                updated_any = true;
            }
        }
    } else {
        // 增量拉取新邮件：UID > local_max_uid。
        let range = format!("{}:*", local_max_uid.saturating_add(1));
        let headers = client.fetch_headers(&range).await?;
        {
            let mut store = open_store(&config.data_dir)?;
            for item in headers {
                // RFC 3501 `N:*` 在无新邮件时会把最后一封（UID == local_max_uid）回传一次，过滤掉。
                if item.uid <= local_max_uid {
                    continue;
                }
                let unseen = !item.flags.seen;
                let summary = fetched_to_summary(account.id, folder.id, item);
                let id = store.upsert_message(&summary, selected.uidvalidity)?;
                updated_any = true;
                if notify_new && !is_initial && unseen {
                    new_unseen_ids.push(id);
                }
            }
        }

        // 同步现有邮件的已读/星标变化以及他端删除。
        let existing_range = format!("1:{local_max_uid}");
        if let Ok(flag_list) = client.fetch_flags(&existing_range).await {
            let live_uids: Vec<u32> = flag_list.iter().map(|(u, _)| *u).collect();
            let mut store = open_store(&config.data_dir)?;
            if store.sync_flags_batch(folder.id, &flag_list)? {
                updated_any = true;
            }
            if store.prune_missing_uids(folder.id, 1, Some(local_max_uid), &live_uids)? > 0 {
                updated_any = true;
            }
        }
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

fn fetched_to_summary(
    account_id: AccountId,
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
    MessageSummary {
        id: 0,
        account_id,
        folder_id,
        uid: item.uid,
        message_id: item.headers.message_id,
        subject: item.headers.subject,
        from: item.headers.from,
        to: item.headers.to,
        cc: item.headers.cc,
        date,
        preview: String::new(),
        flags: item.flags,
        has_attachments,
        size: item.size,
    }
}

fn fail_pending_body_cmds(
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<AccountCmd>,
    emitter: &EventEmitter,
    reason: &str,
) {
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let AccountCmd::FetchBody { message_id, .. } = cmd {
            emitter.send(SyncEvent::BodyFailed {
                message_id,
                error: reason.to_owned(),
            });
        }
    }
}

fn open_store(data_dir: &Path) -> Result<Store> {
    Store::open(data_dir.join("mail.db"))
}

fn load_folder(data_dir: &Path, folder_id: FolderId) -> Result<Option<Folder>> {
    open_store(data_dir)?.folder(folder_id)
}

fn inbox_has_remote_changes(
    data_dir: &Path,
    inbox: &Folder,
    sel: crate::imap::SelectedFolder,
) -> Result<bool> {
    let store = open_store(data_dir)?;
    let state = store.folder_sync_state(inbox.id)?.unwrap_or_default();
    let local_total = store.folder(inbox.id)?.map_or(0, |f| f.total);
    if sel.uidvalidity.is_some() && sel.uidvalidity != state.uidvalidity {
        return Ok(true);
    }
    if let Some(remote_next) = sel.uidnext {
        if state.uidnext != Some(remote_next) {
            return Ok(true);
        }
        // 大邮箱受 initial_fetch_limit 限制时 sel.exists 可大于 local_total，故只在变少（远端删除）时补同步。
        return Ok(sel.exists < local_total);
    }
    Ok(sel.exists != local_total)
}

fn find_inbox(data_dir: &Path, account_id: AccountId) -> Result<Option<Folder>> {
    find_role(data_dir, account_id, FolderRole::Inbox)
}

fn find_role(data_dir: &Path, account_id: AccountId, role: FolderRole) -> Result<Option<Folder>> {
    let folders = open_store(data_dir)?.folders_of(account_id)?;
    Ok(folders.into_iter().find(|f| f.role == role && f.selectable))
}

async fn load_account_credential(
    data_dir: &Path,
    account_id: AccountId,
) -> Option<(Account, Credential)> {
    let store = Store::open(data_dir.join("mail.db")).ok()?;
    let account = store.account(account_id).ok()??;
    let vault_path = data_dir.join("vault.bin");
    let mut vault = Vault::open(&vault_path).ok()?;
    let cred = vault.get(account_id)?.clone();

    if let Credential::OAuth2 {
        provider,
        client_id,
        refresh_token,
        expires_at: Some(exp),
        ..
    } = &cred
        && is_token_expiring(*exp)
        && !refresh_token.is_empty()
    {
        let cid = if !client_id.trim().is_empty() {
            client_id.clone()
        } else {
            OAuthConfig::env_client_id(*provider)
        };
        if !cid.is_empty() {
            let cfg = OAuthConfig::for_provider(*provider, &cid);
            match refresh_access_token(&cfg, refresh_token).await {
                Ok(new_tok) => {
                    let updated = new_tok.into_credential(cid);
                    let _ = vault.set(account_id, updated.clone());
                    return Some((account, updated));
                }
                Err(err) => {
                    log::warn!("刷新账户 {} 的 OAuth2 令牌失败：{err}", account.email);
                }
            }
        }
    }

    Some((account, cred))
}
