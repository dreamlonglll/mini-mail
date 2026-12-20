//! 经服务器（mail-server）收发的账户的同步任务：每台服务器一个 `server_worker`。
//!
//! 与直连账户的 `account_worker`（IMAP）相对，server_worker 通过服务器的 v1 接口收发，
//! 每台服务器只占一条长轮询：
//!
//! - **变更流**：长轮询 `GET /v1/changes`，每一批变更在一个事务里写进本地库并更新游标。
//!   游标为 0、epoch 变了、服务器要求 `reset`，或有账户的收件箱还没同步过时全量重同步：先应用文件夹快照，
//!   再拉各账户收件箱最新一页（其余已同步过的文件夹也刷新，最多 [`MAX_RESYNC_FOLDERS`] 个），完成后才保存游标；
//! - **写操作**：界面照旧改本地库并排进 `pending_ops`，这里映射成 `OpItem` 批量提交 `POST /v1/ops`。
//!   `op_id` 由设备 id 与 `pending_ops` 行 id 组成（见 [`relay_op_id`]），服务器按它去重；被拒绝的按直连模式的
//!   失败路径回滚并发 `OperationFailed`；经服务器账户的 `AppendSent` 直接丢弃（服务器发信时已追加到「已发送」）；
//! - **按需请求**：下载正文（与直连共用解析入库流程）、加载更早邮件、服务器端搜索、同步单个文件夹；
//! - **状态与错误**：长轮询时为 Listening，同步时为 Syncing；令牌失效、证书变化标为 AuthFailed 并停止重试，
//!   直到 ReloadAccounts 或 Reconnect；可重试的错误按 SyncConfig 的退避参数加抖动重试，429 按 Retry-After 等待；
//!   离线期间写操作一直留在 `pending_ops` 里，绝不丢弃；
//! - **账户核对**：每次连上先取 `/v1/accounts`，按 id **和邮箱**对照本地账户。服务器重建 `mail.db` 后账户
//!   可能被重新编号，同一 id 换成了别的邮箱的账户标为「服务器上的账户已变化」，不写入它的变更、不提交它的写操作、
//!   不为它请求正文和搜索，直到 id 与邮箱重新对上。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc as tokio_mpsc;

use super::{
    AccountCmd, AccountSyncState, AsyncStore, EventEmitter, SyncConfig, SyncEvent,
    jittered_duration, load_folder, otp_prefetch_hint, persist_write_cmd, pick_prefetch_candidates,
    store_raw_message,
};
use crate::model::{
    Account, AccountId, AccountSource, Folder, FolderId, FolderRole, MailServer, MailServerId,
    MessageId,
};
use crate::relay::client::{RelayClient, error_code_of};
use crate::relay::error_text::{RetryHint, relay_error_text};
use crate::relay::proto::{
    AccountInfo, AccountSyncStatus, ChangeBatch, ChangesQuery, DEFAULT_CHANGES_LIMIT,
    MAX_CHANGES_WAIT_SECS, MAX_OLDER_LIMIT, MAX_OPS_PER_REQUEST, MessageLocator, OlderRequest, Op,
    OpItem, OpStatus, OpsRequest, SearchRequest, Secret, error_code, make_op_id,
};
use crate::relay::transport::RelayError;
use crate::store::{
    PendingOp, PendingOpKind, RelayAccountRef, RelayApplied, RelayApplyOptions, RelayFolderOp,
    RelayNewMail, RelayPageApplied, RelayPageKind, Store,
};
use crate::vault::Vault;

/// 本地没有这台服务器的设备令牌。
fn token_missing(server_name: &str) -> String {
    format!("没有邮件服务器「{server_name}」的设备令牌（令牌已失效或被清除），请重新配对。")
}
/// 会话层面的 403：设备令牌没有 read 权限。
fn read_forbidden(server_name: &str) -> String {
    format!(
        "这台设备在邮件服务器「{server_name}」上没有读取邮件的权限（read），请在服务器上重新配对并授予 read 权限。"
    )
}
const WRITE_FORBIDDEN: &str =
    "这台设备没有修改邮件的权限（write），请在服务器上重新配对并授予 write 权限";
const ACCOUNT_MISSING: &str = "服务器上已没有这个账户，或这台设备无权访问它";
/// 服务器上同一 id 的账户已换成别的邮箱：服务器重建后重新导入的顺序变了，账户 id 被重新分配。
const ACCOUNT_CHANGED: &str = "服务器上的账户已变化（服务器可能重建过），为免收发错邮箱已停止同步这个账户，请移除后重新添加。";
const MISSING_UIDVALIDITY: &str = "本地缺少这封邮件的 UIDVALIDITY，无法提交到服务器，已恢复原状";

/// 全量重同步时，除收件箱外最多刷新多少个已同步过的文件夹。
const MAX_RESYNC_FOLDERS: usize = 20;
/// `/v1/folders/older` 的 `uidvalidity` 为 0：服务器还不知道这个文件夹的 UIDVALIDITY（还没能同步它）。
const UNKNOWN_UIDVALIDITY: u32 = 0;
/// 服务器端搜索最多取回的命中数（与直连一致）。
const SEARCH_LIMIT: u32 = 50;
/// 服务器限流（429）没给 `Retry-After` 时的等待。
const RATE_LIMIT_DEFAULT_WAIT: Duration = Duration::from_secs(30);
/// 服务器要求的等待上限。
const RATE_LIMIT_MAX_WAIT: Duration = Duration::from_secs(600);
/// 记住的「已受理的移动 / 删除」条数上限（只为回写失败时把占位行放回原处）。
const MAX_RELOCATIONS: usize = 1024;
/// 一次会话里连续多少次轮询都要求全量重同步就判定服务器异常，按最大退避间隔再试。
const MAX_RESETS_IN_ROW: u32 = 3;

fn reset_loop(server_name: &str) -> String {
    format!("邮件服务器「{server_name}」反复要求全量重同步，稍后会再试。")
}

/// 发给某台服务器的 server_worker 的指令。
#[derive(Debug)]
pub(super) enum ServerCmd {
    /// 发给名下某个账户的指令。
    Account {
        account_id: AccountId,
        cmd: AccountCmd,
    },
    /// 立即同步：马上发起一次不等待的轮询。
    SyncAll,
    /// 断开并重新连接（网络切换、系统唤醒）。
    Reconnect,
    /// 账户或凭据可能有变化（增删账户、重新配对）：重新读取服务器记录、名下账户和设备令牌。
    Reload,
}

/// 一次会话（连上服务器到断开）失败的原因。
#[derive(Clone, Debug)]
struct Failure {
    kind: FailureKind,
    /// 同步状态（错误条、侧栏）显示的文案。
    message: String,
    /// 失败期间打开邮件、搜索等一次性请求直接回报的文案（不说「会自动重试」）。
    request_message: String,
    /// 底层原因（os error、TLS 细节等），只写日志，不进界面文案。
    detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureKind {
    /// 令牌失效、证书变化、没有权限：标为授权失效，等 ReloadAccounts 或 Reconnect 再试。
    Auth,
    /// 网络、超时、5xx、429：按退避参数（或服务器给的 `Retry-After`）重试。
    Retry { after: Option<Duration> },
    /// 重试也不会好（接口不存在、响应解析失败等）：报错，按最大退避间隔再试。
    Fatal,
}

impl Failure {
    fn new(kind: FailureKind, message: impl Into<String>) -> Failure {
        let message = message.into();
        Failure {
            kind,
            request_message: message.clone(),
            message,
            detail: None,
        }
    }

    fn auth(message: impl Into<String>) -> Failure {
        Failure::new(FailureKind::Auth, message)
    }

    fn fatal(message: impl Into<String>) -> Failure {
        Failure::new(FailureKind::Fatal, message)
    }

    /// 访问服务器出错：按错误类别决定怎么等，文案用 [`relay_error_text`] 生成（写明是哪台服务器）。
    fn relay(err: RelayError, server_name: &str) -> Failure {
        let kind = match &err {
            // 本地参数无效（令牌、指纹格式不对）也只有重新配对才能好。
            RelayError::Unauthorized
            | RelayError::CertPinMismatch { .. }
            | RelayError::CertUntrusted(_)
            | RelayError::Forbidden
            | RelayError::Invalid(_) => FailureKind::Auth,
            RelayError::RateLimited { retry_after } => FailureKind::Retry {
                after: Some(
                    retry_after
                        .unwrap_or(RATE_LIMIT_DEFAULT_WAIT)
                        .min(RATE_LIMIT_MAX_WAIT),
                ),
            },
            other if other.is_retryable() => FailureKind::Retry { after: None },
            _ => FailureKind::Fatal,
        };
        let state = relay_error_text(&err, server_name, RetryHint::Automatic);
        let request = relay_error_text(&err, server_name, RetryHint::Manual);
        let message = match err {
            // 会话里的 403 只会是读取类接口：说清楚缺的是 read 权限。
            RelayError::Forbidden => read_forbidden(server_name),
            _ => state.message,
        };
        Failure {
            kind,
            request_message: match kind {
                FailureKind::Auth => message.clone(),
                _ => request.message,
            },
            message,
            detail: state.detail,
        }
    }

    fn local(err: anyhow::Error) -> Failure {
        Failure::new(
            FailureKind::Retry { after: None },
            format!("读写本地数据库失败：{err:#}"),
        )
    }

    /// 写日志用：文案加上底层原因。
    fn log_text(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{}（原因：{detail}）", self.message),
            None => self.message.clone(),
        }
    }
}

/// 单个请求出这些错时整次会话都要结束（令牌、证书问题或连不上），其余错误只影响这一个请求。
fn is_session_error(err: &RelayError) -> bool {
    err.is_retryable()
        || matches!(
            err,
            RelayError::Unauthorized
                | RelayError::CertPinMismatch { .. }
                | RelayError::CertUntrusted(_)
                | RelayError::Invalid(_)
        )
}

/// 写操作的 `op_id`：`make_op_id(设备 id, pending_ops 行 id)`。
///
/// 待提交的行在提交前后被界面合并改写过（`version > 1`，例如连续切换已读）时追加 `.v{version}`：
/// 服务器按 `op_id` 去重，沿用旧 id 会把新值当成重复而丢掉；同一版本重试时 id 不变，仍然幂等。
fn relay_op_id(device_id: &str, pending_id: i64, version: i64) -> String {
    let base = make_op_id(device_id, pending_id);
    if version > 1 {
        format!("{base}.v{version}")
    } else {
        base
    }
}

/// 一次会话用到的上下文：服务器记录、设备令牌与名下账户。
#[derive(Clone)]
struct ServerContext {
    server: MailServer,
    token: Secret,
    accounts: Vec<Account>,
    /// 服务器上同一 id 的账户已换成别的邮箱（服务器重建后账户 id 被重新分配）的本地账户。
    /// 与 [`ServerWorker::mismatched`] 共用；核对账户列表时更新，立即生效：这些账户的变更不写进本地、
    /// 写操作不提交、正文与搜索不请求。
    mismatched: Arc<Mutex<HashSet<AccountId>>>,
}

impl ServerContext {
    /// 服务器上这个 id 的账户已经不是本机记下的邮箱。
    fn is_mismatched(&self, account_id: AccountId) -> bool {
        lock_set(&self.mismatched).contains(&account_id)
    }

    /// 访问这台服务器出错结束会话：文案写明服务器名称。
    fn fail(&self, err: RelayError) -> Failure {
        Failure::relay(err, &self.server.name)
    }

    /// 一次性请求（打开邮件、搜索）出错时直接回报给界面的文案。
    fn request_error(&self, err: &RelayError) -> String {
        relay_error_text(err, &self.server.name, RetryHint::Manual).message
    }

    /// 本地账户与服务器账户的对照（不含 [`Self::is_mismatched`] 的账户）。
    fn links(&self) -> Vec<RelayAccountRef> {
        let mismatched = lock_set(&self.mismatched);
        self.accounts
            .iter()
            .filter(|a| !mismatched.contains(&a.id))
            .filter_map(|a| {
                relay_remote_id(a).map(|remote| RelayAccountRef {
                    local: a.id,
                    remote,
                })
            })
            .collect()
    }

    /// 名下可以收发的账户（服务器上邮箱对不上的不算）。
    fn account(&self, account_id: AccountId) -> Option<&Account> {
        if self.is_mismatched(account_id) {
            return None;
        }
        self.accounts.iter().find(|a| a.id == account_id)
    }

    fn remote_id(&self, account_id: AccountId) -> Option<AccountId> {
        relay_remote_id(self.account(account_id)?)
    }

    /// 连接参数、令牌与名下账户都没变时不必重连（游标、epoch、名称、签名等的变化不影响收发）。
    fn same_connection(&self, other: &ServerContext) -> bool {
        let key = |ctx: &ServerContext| -> Vec<(AccountId, AccountSource)> {
            ctx.accounts.iter().map(|a| (a.id, a.source)).collect()
        };
        self.server.base_url == other.server.base_url
            && self.server.tls_pin == other.server.tls_pin
            && self.server.device_id == other.server.device_id
            && self.token == other.token
            && key(self) == key(other)
    }
}

fn relay_remote_id(account: &Account) -> Option<AccountId> {
    match account.source {
        AccountSource::Relay {
            remote_account_id, ..
        } => Some(remote_account_id),
        AccountSource::Direct => None,
    }
}

fn lock_set(set: &Mutex<HashSet<AccountId>>) -> MutexGuard<'_, HashSet<AccountId>> {
    set.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 服务器上的账户与本机记下的是不是同一个邮箱（不分大小写）。
fn same_mailbox(local: &str, remote: &str) -> bool {
    local.trim().eq_ignore_ascii_case(remote.trim())
}

/// 已被服务器受理的移动 / 删除：本地占位行和它的原位置。服务器之后回写 IMAP 失败时据此放回原处。
#[derive(Clone, Debug)]
struct Relocation {
    account_id: AccountId,
    message_id: MessageId,
    origin_folder: FolderId,
    origin_uid: u32,
    origin_uidvalidity: Option<u32>,
}

/// 一次会话怎么结束的。
enum SessionEnd {
    /// 引擎关闭。
    Shutdown,
    /// 立即重连（Reconnect，或 Reload 发现令牌、账户变了）。
    Restart,
    /// 名下已没有账户（服务器被删除等），等 ReloadAccounts。
    Idle,
    Failed(Failure),
}

/// 出错后怎么等。
enum WaitMode {
    /// 令牌失效等：只有 Reload / Reconnect 才重试。
    UntilReload,
    /// 普通退避：到时间重试；期间来了任何指令都立即重试（与直连一致）。
    Backoff(Duration),
    /// 限流或不可重试的错误：到时间再试；期间只有 Reload / Reconnect
    /// （`sync_retries` 时还有「立即同步」）能打断。
    Strict { wait: Duration, sync_retries: bool },
}

impl WaitMode {
    fn duration(&self) -> Option<Duration> {
        match self {
            WaitMode::UntilReload => None,
            WaitMode::Backoff(wait) | WaitMode::Strict { wait, .. } => Some(*wait),
        }
    }

    fn interrupted_by(&self, cmd: &ServerCmd) -> bool {
        let reconnect = matches!(
            cmd,
            ServerCmd::Reload
                | ServerCmd::Reconnect
                | ServerCmd::Account {
                    cmd: AccountCmd::Reconnect,
                    ..
                }
        );
        let sync = matches!(
            cmd,
            ServerCmd::SyncAll
                | ServerCmd::Account {
                    cmd: AccountCmd::SyncAll | AccountCmd::SyncFolder(_),
                    ..
                }
        );
        match self {
            WaitMode::UntilReload => reconnect,
            WaitMode::Backoff(_) => true,
            WaitMode::Strict { sync_retries, .. } => reconnect || (*sync_retries && sync),
        }
    }
}

enum WaitEnd {
    Shutdown,
    /// 等到时间了。
    Elapsed,
    /// 被指令打断（立即重试，退避重置）。
    Interrupted,
}

/// 长轮询期间先到的是指令还是变更。
enum Polled {
    Command(Option<ServerCmd>),
    Batch(Result<ChangeBatch, RelayError>),
}

/// 下载正文的结果。
enum BodyFetch {
    /// 已写入本地，带所在文件夹。
    Saved(FolderId),
    /// 失败，提示用户，不影响会话。
    Failed(String),
    /// 文件夹在服务器上重建了（UIDVALIDITY 变了）：提示并同步该文件夹。
    Resync(String, FolderId),
    /// 令牌失效、断网等：提示并结束会话。
    Lost(String, Failure),
}

/// 一条准备提交的写操作。
struct PreparedOp {
    item: OpItem,
    pending_id: i64,
    version: i64,
    account_id: AccountId,
    /// 邮件操作所在的本地文件夹（UIDVALIDITY 变了时据此重新同步）。
    folder_id: Option<FolderId>,
    /// 文件夹操作的说明（如「新建文件夹「项目」」）；邮件操作为 `None`。
    folder_op: Option<String>,
    mark_all_seen: bool,
    relocation: Option<Relocation>,
}

#[derive(Default)]
struct PreparedOps {
    ops: Vec<PreparedOp>,
    /// 本地就判定提交不了、已回滚的操作：(账户, 受影响的文件夹, 原因)。
    local_failures: Vec<(AccountId, Option<FolderId>, String)>,
}

/// 单条待办在本地的处理结论。
enum Prepared {
    Send {
        op: Op,
        folder_id: Option<FolderId>,
        mark_all_seen: bool,
        relocation: Option<Relocation>,
    },
    /// 占位行还在等服务器下发新位置，先不提交。
    Wait,
    /// 已无意义（目标不存在、经服务器账户的 AppendSent），直接删掉。
    Drop,
    /// 本地就判定提交不了：回滚。
    Reject(String),
}

/// server_worker 入口：由 coordinator 为每台至少有一个经服务器账户的服务器启动一个。
pub(super) async fn server_worker(
    server_id: MailServerId,
    config: SyncConfig,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<ServerCmd>,
    emitter: EventEmitter,
) {
    let Some(store) = open_store(&config, &mut cmd_rx).await else {
        return;
    };
    let initial = config.backoff_initial;
    let max = config.backoff_max;
    let reset_after = config.backoff_reset_after;
    let mut worker = ServerWorker {
        server_id,
        config,
        store,
        emitter,
        accounts: Vec::new(),
        queued: VecDeque::new(),
        connection: AccountSyncState::Idle,
        states: HashMap::new(),
        remote_status: HashMap::new(),
        missing: HashSet::new(),
        mismatched: Arc::default(),
        relocations: HashMap::new(),
        refresh_folders: false,
        poll_now: false,
        ops_retry_at: None,
        ops_backoff: initial,
    };
    let mut backoff = initial;
    loop {
        let started = Instant::now();
        let end = worker.session(&mut cmd_rx).await;
        if started.elapsed() >= reset_after {
            backoff = initial;
        }
        let (mode, reason) = match end {
            SessionEnd::Shutdown => return,
            SessionEnd::Restart => {
                backoff = initial;
                continue;
            }
            SessionEnd::Idle => (
                WaitMode::UntilReload,
                "这台邮件服务器名下没有账户".to_owned(),
            ),
            SessionEnd::Failed(failure) => {
                log::warn!("邮件服务器 id={server_id} 同步中断：{}", failure.log_text());
                worker.set_connection(match failure.kind {
                    FailureKind::Auth => AccountSyncState::AuthFailed(failure.message.clone()),
                    _ => AccountSyncState::Error(failure.message.clone()),
                });
                let mode = match failure.kind {
                    FailureKind::Auth => WaitMode::UntilReload,
                    FailureKind::Retry { after: Some(after) } => WaitMode::Strict {
                        wait: after,
                        sync_retries: false,
                    },
                    FailureKind::Retry { after: None } => {
                        let wait = jittered_duration(backoff);
                        backoff = (backoff * 2).min(max);
                        WaitMode::Backoff(wait)
                    }
                    FailureKind::Fatal => WaitMode::Strict {
                        wait: jittered_duration(max),
                        sync_retries: true,
                    },
                };
                // 等待期间打开邮件、搜索直接回报这条（不说「会自动重试」）。
                (mode, failure.request_message)
            }
        };
        match worker.wait(&mut cmd_rx, mode, &reason).await {
            WaitEnd::Shutdown => return,
            WaitEnd::Elapsed => {}
            WaitEnd::Interrupted => backoff = initial,
        }
    }
}

/// 打开本地库；打不开时按退避重试（期间收到的指令无法落盘，只能记日志丢弃）。
async fn open_store(
    config: &SyncConfig,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<ServerCmd>,
) -> Option<AsyncStore> {
    let mut backoff = config.backoff_initial;
    loop {
        match AsyncStore::open(config.data_dir.join("mail.db")).await {
            Ok(store) => return Some(store),
            Err(err) => {
                log::warn!("邮件服务器同步任务打开本地数据库失败：{err:#}");
                tokio::select! {
                    cmd = cmd_rx.recv() => match cmd {
                        None => return None,
                        // 不打印指令内容（可能带邮件原文）。界面的写操作在发指令前已自行写进 pending_ops。
                        Some(_) => log::warn!("本地数据库不可用，丢弃一条发给邮件服务器同步任务的指令"),
                    },
                    _ = tokio::time::sleep(jittered_duration(backoff)) => {
                        backoff = (backoff * 2).min(config.backoff_max);
                    }
                }
            }
        }
    }
}

/// 从 vault 读设备令牌。
async fn load_server_token(
    data_dir: &Path,
    server_id: MailServerId,
) -> Result<Option<String>, Failure> {
    let path = data_dir.join("vault.bin");
    let loaded = tokio::task::spawn_blocking(move || {
        Vault::open(&path).map(|vault| vault.server_token(server_id).map(str::to_owned))
    })
    .await;
    match loaded {
        Ok(Ok(token)) => Ok(token.filter(|t| !t.is_empty())),
        Ok(Err(err)) => Err(Failure::auth(format!("读取加密凭据失败：{err:#}"))),
        Err(err) => Err(Failure::new(
            FailureKind::Retry { after: None },
            format!("凭据读取任务失败：{err}"),
        )),
    }
}

struct ServerWorker {
    server_id: MailServerId,
    config: SyncConfig,
    store: AsyncStore,
    emitter: EventEmitter,
    /// 名下账户（最近一次读到的），出错时给它们报状态。
    accounts: Vec<AccountId>,
    /// 等连上后再执行的指令（下载正文、回填、搜索、同步文件夹）。
    queued: VecDeque<(AccountId, AccountCmd)>,
    /// 连接层面的状态（连接中、同步中、监听中、出错）。
    connection: AccountSyncState,
    /// 最近发给界面的各账户状态，避免重复发同样的事件。
    states: HashMap<AccountId, AccountSyncState>,
    /// 服务器报告的各账户同步状态（`/v1/accounts`、`account_state` 事件）。
    remote_status: HashMap<AccountId, AccountSyncStatus>,
    /// 服务器上已经没有、或本设备无权访问的账户。
    missing: HashSet<AccountId>,
    /// 服务器上同一 id 的账户已换成别的邮箱的账户（与会话的 [`ServerContext::mismatched`] 共用）。
    mismatched: Arc<Mutex<HashSet<AccountId>>>,
    /// 已被服务器受理的移动 / 删除：`op_id` → 占位行与原位置。
    relocations: HashMap<String, Relocation>,
    /// 下一轮按服务器的文件夹快照对齐本地文件夹（文件夹操作被拒绝后）。
    refresh_folders: bool,
    /// 下一次轮询不等待（`has_more`、立即同步）。
    poll_now: bool,
    /// 提交写操作失败后，下一次提交不早于这个时间。
    ops_retry_at: Option<Instant>,
    ops_backoff: Duration,
}

impl ServerWorker {
    fn emit(&self, event: SyncEvent) {
        self.emitter.send(event);
    }

    // -----------------------------------------------------------------------
    // 状态
    // -----------------------------------------------------------------------

    /// 连接层面的状态变了：按账户合并服务器报告的状态后发给界面。
    fn set_connection(&mut self, state: AccountSyncState) {
        self.connection = state;
        self.refresh_states();
    }

    fn refresh_states(&mut self) {
        for account_id in self.accounts.clone() {
            let state = self.effective_state(account_id);
            self.set_account_state(account_id, state);
        }
    }

    /// 界面要求「立即同步」：下一次轮询不等待。
    ///
    /// 正在长轮询时先把状态切到 Syncing，这一轮做完、回到长轮询时再切回 Listening，和直连账户一样。
    /// 界面据此知道这一轮同步结束了（手机端下拉刷新收起转圈、后台收信判断一轮结束）；
    /// 否则状态一直是 Listening，去重后一个事件也不发，只能等到超时。
    /// 连接不正常时状态不动：退避等待会被这条指令打断，重连时状态照常变化。
    fn request_sync_now(&mut self) {
        self.poll_now = true;
        if self.connection == AccountSyncState::Listening {
            self.set_connection(AccountSyncState::Syncing("正在检查新邮件…".into()));
        }
    }

    fn set_account_state(&mut self, account_id: AccountId, state: AccountSyncState) {
        if self.states.get(&account_id) != Some(&state) {
            self.states.insert(account_id, state.clone());
            self.emit(SyncEvent::AccountState { account_id, state });
        }
    }

    /// 连接正常时，服务器那边该账户的问题（邮箱授权失效、账户被移除）优先显示。
    fn effective_state(&self, account_id: AccountId) -> AccountSyncState {
        let healthy = matches!(
            self.connection,
            AccountSyncState::Idle | AccountSyncState::Syncing(_) | AccountSyncState::Listening
        );
        if !healthy {
            return self.connection.clone();
        }
        if lock_set(&self.mismatched).contains(&account_id) {
            return AccountSyncState::Error(ACCOUNT_CHANGED.to_owned());
        }
        if self.missing.contains(&account_id) {
            return AccountSyncState::Error(ACCOUNT_MISSING.to_owned());
        }
        match self.remote_status.get(&account_id) {
            Some(AccountSyncStatus::AuthFailed { message }) => {
                AccountSyncState::Error(with_detail(
                    "服务器上这个邮箱的授权已失效，请在桌面端重新授权后推送到服务器",
                    message,
                ))
            }
            Some(AccountSyncStatus::Error { message }) => {
                AccountSyncState::Error(with_detail("服务器同步这个邮箱出错", message))
            }
            _ => self.connection.clone(),
        }
    }

    fn set_accounts(&mut self, ids: Vec<AccountId>) {
        self.states.retain(|id, _| ids.contains(id));
        self.remote_status.retain(|id, _| ids.contains(id));
        self.missing.retain(|id| ids.contains(id));
        lock_set(&self.mismatched).retain(|id| ids.contains(id));
        self.accounts = ids;
    }

    /// 按服务器上的账户列表更新各账户的状态。账户按 id 对照，**还要核对邮箱**：服务器重建 `mail.db` 后
    /// 账户按导入顺序重新编号，同一个 id 可能已是别人的邮箱，这样的账户标为「账户已变化」，
    /// 之后不写入它的变更、不提交它的写操作，直到服务器上的 id 与邮箱重新对上（或用户移除后重新添加）。
    fn update_remote_accounts(&mut self, ctx: &ServerContext, remote: &[AccountInfo]) {
        for account in &ctx.accounts {
            let Some(remote_id) = relay_remote_id(account) else {
                continue;
            };
            let mut mismatched = lock_set(&self.mismatched);
            match remote.iter().find(|r| r.id == remote_id) {
                Some(info) if !same_mailbox(&account.email, &info.email) => {
                    if mismatched.insert(account.id) {
                        log::warn!(
                            "邮件服务器「{}」上 id={remote_id} 的账户是 {}，与本机的 {} 对不上（服务器可能重建过），停止同步这个账户",
                            ctx.server.name,
                            info.email,
                            account.email
                        );
                    }
                    self.missing.remove(&account.id);
                    self.remote_status.remove(&account.id);
                }
                Some(info) => {
                    mismatched.remove(&account.id);
                    self.missing.remove(&account.id);
                    self.remote_status.insert(account.id, info.sync.clone());
                }
                None => {
                    mismatched.remove(&account.id);
                    self.missing.insert(account.id);
                    self.remote_status.remove(&account.id);
                }
            }
        }
        self.refresh_states();
    }

    /// 重新取服务器上的账户列表（`GET /v1/accounts`），更新各账户的同步状态和「服务器上没有」；
    /// 返回之前没有、现在又有了的账户（例如服务器重建后运维重新导入了它）。
    async fn refresh_remote_accounts(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
    ) -> Result<Vec<AccountId>, Failure> {
        let before = self.missing.clone();
        let remote = client.accounts().await.map_err(|e| ctx.fail(e))?;
        self.update_remote_accounts(ctx, &remote.accounts);
        Ok(before
            .into_iter()
            .filter(|id| !self.missing.contains(id))
            .collect())
    }

    // -----------------------------------------------------------------------
    // 会话
    // -----------------------------------------------------------------------

    async fn session(
        &mut self,
        cmd_rx: &mut tokio_mpsc::UnboundedReceiver<ServerCmd>,
    ) -> SessionEnd {
        let ctx = match self.load_context().await {
            Ok(Some(ctx)) => ctx,
            Ok(None) => return SessionEnd::Idle,
            Err(failure) => return SessionEnd::Failed(failure),
        };
        match self.connected(&ctx, cmd_rx).await {
            Ok(end) => end,
            Err(failure) => SessionEnd::Failed(failure),
        }
    }

    async fn load_context(&mut self) -> Result<Option<ServerContext>, Failure> {
        let server_id = self.server_id;
        let (server, accounts) = self
            .store
            .run(move |s| Ok((s.mail_server(server_id)?, s.accounts_of_server(server_id)?)))
            .await
            .map_err(Failure::local)?;
        self.set_accounts(accounts.iter().map(|a| a.id).collect());
        let Some(server) = server else {
            return Ok(None);
        };
        if accounts.is_empty() {
            return Ok(None);
        }
        let Some(token) = load_server_token(&self.config.data_dir, server_id).await? else {
            return Err(Failure::auth(token_missing(&server.name)));
        };
        Ok(Some(ServerContext {
            server,
            token: Secret::new(token),
            accounts,
            mismatched: Arc::clone(&self.mismatched),
        }))
    }

    async fn connected(
        &mut self,
        ctx: &ServerContext,
        cmd_rx: &mut tokio_mpsc::UnboundedReceiver<ServerCmd>,
    ) -> Result<SessionEnd, Failure> {
        self.set_connection(AccountSyncState::Syncing("正在连接邮件服务器…".into()));
        let client =
            RelayClient::for_server(&ctx.server, ctx.token.expose()).map_err(|e| ctx.fail(e))?;
        self.ops_retry_at = None;

        // 1. 先核对服务器上的账户（id 与邮箱，设计文档 6.2）：服务器重建后 id 可能错位，
        //    邮箱对不上的账户不能提交写操作，也不能写入它的变更。
        self.refresh_remote_accounts(ctx, &client).await?;
        // 账户列表是刚取的：开始长轮询之前的全量重同步不必再取一次。
        let mut accounts_fresh = true;

        // 2. 用户的写操作优先：离线期间排下的 pending_ops 先提交。
        if let Some(end) = self.absorb(ctx, cmd_rx).await? {
            return Ok(end);
        }
        self.flush_ops(ctx, &client).await?;

        // 3. 服务器信息（epoch）。
        let info = client.info().await.map_err(|e| ctx.fail(e))?;

        let mut cursor = ctx.server.change_cursor;
        let mut epoch = ctx.server.server_epoch.trim().to_owned();
        let mut need_reset = cursor <= 0
            || info.server_epoch.trim() != epoch
            || self.has_unsynced_inbox(ctx).await?;
        // 连续几次轮询都要求全量重同步（服务器异常）时停下来，免得空转。
        let mut resets_in_row = 0u32;

        loop {
            // 4. 吸收新指令、提交写操作、执行排队的指令。
            if let Some(end) = self.absorb(ctx, cmd_rx).await? {
                return Ok(end);
            }
            self.flush_ops(ctx, &client).await?;
            while let Some((account_id, cmd)) = self.queued.pop_front() {
                if let Some(end) = self.handle_cmd(ctx, &client, account_id, cmd).await? {
                    return Ok(end);
                }
                if let Some(end) = self.absorb(ctx, cmd_rx).await? {
                    return Ok(end);
                }
                self.flush_ops(ctx, &client).await?;
            }

            // 5. 初始同步 / 全量重同步；文件夹操作被拒绝后只对齐文件夹。
            if need_reset {
                let batch = client
                    .changes(ChangesQuery {
                        since: 0,
                        wait: 0,
                        limit: DEFAULT_CHANGES_LIMIT,
                    })
                    .await
                    .map_err(|e| ctx.fail(e))?;
                let refresh_accounts = !std::mem::take(&mut accounts_fresh);
                (cursor, epoch) = self
                    .full_resync(ctx, &client, batch, refresh_accounts)
                    .await?;
                need_reset = false;
                continue;
            }
            if self.refresh_folders {
                self.reconcile_folders(ctx, &client).await?;
                continue;
            }

            // 6. 服务器的变更日志还是空的（新装、账户还没同步完）：`since=0` 总会置 reset，
            //    不能拿它长轮询，隔一个轮询周期（或收到「立即同步」时）再全量核对一次。
            if cursor <= 0 {
                if !self.poll_now {
                    self.set_connection(AccountSyncState::Listening);
                    let woke = tokio::select! {
                        biased;
                        cmd = cmd_rx.recv() => Some(cmd),
                        _ = tokio::time::sleep(self.config.relay_poll_wait) => None,
                    };
                    match woke {
                        Some(None) => return Ok(SessionEnd::Shutdown),
                        Some(Some(cmd)) => {
                            if let Some(end) = self.accept(Some(ctx), cmd, None).await? {
                                return Ok(end);
                            }
                            continue;
                        }
                        None => {}
                    }
                }
                self.poll_now = false;
                need_reset = true;
                continue;
            }

            // 7. 长轮询：等变更或界面的指令，谁先到先处理。
            accounts_fresh = false;
            let wait = if self.poll_now {
                0
            } else {
                self.poll_wait_secs()
            };
            if wait > 0 {
                self.set_connection(AccountSyncState::Listening);
            }
            let query = ChangesQuery {
                since: cursor,
                wait,
                limit: DEFAULT_CHANGES_LIMIT,
            };
            let polled = tokio::select! {
                biased;
                cmd = cmd_rx.recv() => Polled::Command(cmd),
                result = client.changes(query) => Polled::Batch(result),
            };
            let batch = match polled {
                Polled::Command(None) => return Ok(SessionEnd::Shutdown),
                Polled::Command(Some(cmd)) => {
                    if let Some(end) = self.accept(Some(ctx), cmd, None).await? {
                        return Ok(end);
                    }
                    continue;
                }
                // 兼容将来用 410 表示游标失效的服务器。
                Polled::Batch(Err(RelayError::Gone)) => {
                    resets_in_row += 1;
                    if resets_in_row > MAX_RESETS_IN_ROW {
                        return Err(Failure::fatal(reset_loop(&ctx.server.name)));
                    }
                    need_reset = true;
                    continue;
                }
                Polled::Batch(result) => result.map_err(|e| ctx.fail(e))?,
            };
            self.poll_now = batch.has_more;
            if batch.reset {
                resets_in_row += 1;
                if resets_in_row > MAX_RESETS_IN_ROW {
                    return Err(Failure::fatal(reset_loop(&ctx.server.name)));
                }
                (cursor, epoch) = self.full_resync(ctx, &client, batch, true).await?;
            } else if batch.epoch.trim() != epoch {
                log::info!(
                    "邮件服务器 {} 的 epoch 变了（服务器重装过），全量重同步",
                    ctx.server.base_url
                );
                resets_in_row += 1;
                if resets_in_row > MAX_RESETS_IN_ROW {
                    return Err(Failure::fatal(reset_loop(&ctx.server.name)));
                }
                need_reset = true;
            } else {
                resets_in_row = 0;
                cursor = self.apply_incremental(ctx, &client, batch).await?;
            }
        }
    }

    fn poll_wait_secs(&self) -> u32 {
        u32::try_from(self.config.relay_poll_wait.as_secs())
            .unwrap_or(MAX_CHANGES_WAIT_SECS)
            .clamp(1, MAX_CHANGES_WAIT_SECS)
    }

    fn page_limit(&self) -> u32 {
        u32::try_from(self.config.initial_fetch_limit)
            .unwrap_or(MAX_OLDER_LIMIT)
            .clamp(1, MAX_OLDER_LIMIT)
    }

    // -----------------------------------------------------------------------
    // 指令
    // -----------------------------------------------------------------------

    /// 把通道里已到的指令都收下。
    async fn absorb(
        &mut self,
        ctx: &ServerContext,
        cmd_rx: &mut tokio_mpsc::UnboundedReceiver<ServerCmd>,
    ) -> Result<Option<SessionEnd>, Failure> {
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let Some(end) = self.accept(Some(ctx), cmd, None).await? {
                return Ok(Some(end));
            }
        }
        Ok(None)
    }

    /// 收下一条指令：写操作与文件夹操作立刻落盘到 `pending_ops`；下载正文、回填、搜索、同步文件夹排队等执行。
    ///
    /// `offline` 有值表示当前连不上服务器：下载正文、搜索立刻按失败回报，免得界面一直转圈。
    async fn accept(
        &mut self,
        ctx: Option<&ServerContext>,
        cmd: ServerCmd,
        offline: Option<&str>,
    ) -> Result<Option<SessionEnd>, Failure> {
        let (account_id, cmd) = match cmd {
            ServerCmd::Account { account_id, cmd } => (account_id, cmd),
            ServerCmd::SyncAll => {
                self.request_sync_now();
                return Ok(None);
            }
            ServerCmd::Reconnect => return Ok(Some(SessionEnd::Restart)),
            ServerCmd::Reload => return Ok(self.on_reload(ctx).await),
        };
        match cmd {
            AccountCmd::Reconnect => return Ok(Some(SessionEnd::Restart)),
            AccountCmd::SyncAll => self.request_sync_now(),
            AccountCmd::FlushPendingOps => {}
            AccountCmd::AppendSent { .. } => {
                log::debug!(
                    "经服务器账户 id={account_id} 的 AppendSent 已丢弃：服务器发信时已追加到「已发送」"
                );
            }
            AccountCmd::CreateFolder { path } => {
                self.queue_folder_op(account_id, RelayFolderOp::Create { path })
                    .await?;
            }
            AccountCmd::RenameFolder { old_path, new_path } => {
                self.queue_folder_op(account_id, RelayFolderOp::Rename { old_path, new_path })
                    .await?;
            }
            AccountCmd::DeleteFolder { path } => {
                self.queue_folder_op(account_id, RelayFolderOp::Delete { path })
                    .await?;
            }
            AccountCmd::FetchBody { message_id, .. } if offline.is_some() => {
                self.emit(SyncEvent::BodyFailed {
                    message_id,
                    error: offline.unwrap_or_default().to_owned(),
                });
            }
            AccountCmd::SearchRemote { folder_id, query } if offline.is_some() => {
                self.emit(SyncEvent::RemoteSearchDone {
                    account_id,
                    folder_id,
                    query,
                    matched: 0,
                    matched_ids: Vec::new(),
                    error: Some(offline.unwrap_or_default().to_owned()),
                });
            }
            other => {
                if let Some(cmd) = persist_write_cmd(account_id, &self.store, other)
                    .await
                    .map_err(Failure::local)?
                {
                    self.queued.push_back((account_id, cmd));
                }
            }
        }
        Ok(None)
    }

    /// ReloadAccounts：令牌、连接参数或名下账户变了才重连，否则继续当前会话。
    async fn on_reload(&mut self, ctx: Option<&ServerContext>) -> Option<SessionEnd> {
        let current = ctx?;
        match self.load_context().await {
            Ok(Some(fresh)) if fresh.same_connection(current) => None,
            _ => Some(SessionEnd::Restart),
        }
    }

    async fn queue_folder_op(
        &self,
        account_id: AccountId,
        op: RelayFolderOp,
    ) -> Result<(), Failure> {
        self.store
            .run(move |s| s.queue_relay_folder_op(account_id, &op).map(|_| ()))
            .await
            .map_err(Failure::local)
    }

    /// 执行一条排队的指令。
    async fn handle_cmd(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
        account_id: AccountId,
        cmd: AccountCmd,
    ) -> Result<Option<SessionEnd>, Failure> {
        match cmd {
            AccountCmd::FetchBody { message_id, .. } => {
                self.fetch_body(ctx, client, account_id, message_id).await?;
            }
            AccountCmd::SyncFolder(folder_id) => {
                self.sync_folder(ctx, client, account_id, folder_id).await?;
            }
            AccountCmd::LoadOlder { folder_id, limit } => {
                self.load_older(ctx, client, account_id, folder_id, limit)
                    .await?;
            }
            AccountCmd::SearchRemote { folder_id, query } => {
                self.search_remote(ctx, client, account_id, folder_id, query)
                    .await?;
            }
            AccountCmd::Reconnect => return Ok(Some(SessionEnd::Restart)),
            AccountCmd::SyncAll => self.request_sync_now(),
            // 写操作和文件夹操作在收下时已落盘，不会进队列。
            _ => {}
        }
        Ok(None)
    }

    /// 出错后等待重试；期间收到的指令照常收下（写操作落盘，下载正文、搜索按失败回报）。
    async fn wait(
        &mut self,
        cmd_rx: &mut tokio_mpsc::UnboundedReceiver<ServerCmd>,
        mode: WaitMode,
        reason: &str,
    ) -> WaitEnd {
        self.fail_queued_interactive(reason);
        let deadline = mode.duration().map(|d| tokio::time::Instant::now() + d);
        loop {
            let cmd = match deadline {
                None => cmd_rx.recv().await,
                Some(at) => tokio::select! {
                    _ = tokio::time::sleep_until(at) => return WaitEnd::Elapsed,
                    cmd = cmd_rx.recv() => cmd,
                },
            };
            let Some(cmd) = cmd else {
                return WaitEnd::Shutdown;
            };
            if mode.interrupted_by(&cmd) {
                // 打断等待的指令留到重连后执行（写操作先落盘）。
                if !matches!(cmd, ServerCmd::Reload | ServerCmd::Reconnect)
                    && let Err(failure) = self.accept(None, cmd, None).await
                {
                    log::warn!("收下指令失败：{}", failure.log_text());
                }
                return WaitEnd::Interrupted;
            }
            if let Err(failure) = self.accept(None, cmd, Some(reason)).await {
                log::warn!("收下指令失败：{}", failure.log_text());
            }
        }
    }

    /// 连不上服务器时，排队中的下载正文、搜索立刻回报失败；回填、同步文件夹留到重连后执行。
    fn fail_queued_interactive(&mut self, reason: &str) {
        let mut kept = VecDeque::new();
        while let Some((account_id, cmd)) = self.queued.pop_front() {
            match cmd {
                AccountCmd::FetchBody { message_id, .. } => self.emit(SyncEvent::BodyFailed {
                    message_id,
                    error: reason.to_owned(),
                }),
                AccountCmd::SearchRemote { folder_id, query } => {
                    self.emit(SyncEvent::RemoteSearchDone {
                        account_id,
                        folder_id,
                        query,
                        matched: 0,
                        matched_ids: Vec::new(),
                        error: Some(reason.to_owned()),
                    });
                }
                other => kept.push_back((account_id, other)),
            }
        }
        self.queued = kept;
    }

    // -----------------------------------------------------------------------
    // 变更流
    // -----------------------------------------------------------------------

    /// 有账户的收件箱还没同步过（新添加的账户）：需要一次全量同步。
    async fn has_unsynced_inbox(&self, ctx: &ServerContext) -> Result<bool, Failure> {
        let ids: Vec<AccountId> = ctx
            .accounts
            .iter()
            .map(|a| a.id)
            .filter(|id| !self.missing.contains(id) && !ctx.is_mismatched(*id))
            .collect();
        self.store
            .run(move |s| {
                for id in ids {
                    if unsynced_inbox(s, id)?.is_some() {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .await
            .map_err(Failure::local)
    }

    /// 全量重同步：应用文件夹快照，拉各账户收件箱（及已同步过的文件夹）最新一页，完成后保存游标与 epoch。
    ///
    /// `refresh_accounts`：先重新取一次服务器上的账户列表。会话中途的重同步（服务器重建、
    /// 游标过期）都要取：账户可能已被移除或重新导入，只靠会话开始时取的那份，找不到的账户
    /// 会一直显示「服务器上已没有这个账户」，收件箱也不会被刷新。会话开始时刚取过就不必再取。
    async fn full_resync(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
        batch: ChangeBatch,
        refresh_accounts: bool,
    ) -> Result<(i64, String), Failure> {
        self.set_connection(AccountSyncState::Syncing("正在同步文件夹…".into()));
        if refresh_accounts {
            self.refresh_remote_accounts(ctx, client).await?;
        }
        let next = batch.next;
        let epoch = batch.epoch.trim().to_owned();
        let has_more = batch.has_more;
        let server_id = self.server_id;
        let links = ctx.links();
        let applied = self
            .store
            .run(move |s| {
                s.apply_relay_changes(
                    server_id,
                    &links,
                    &batch,
                    RelayApplyOptions {
                        full_snapshot: true,
                        notify_new: false,
                        save_cursor: false,
                    },
                )
            })
            .await
            .map_err(Failure::local)?;
        self.emit_applied(&applied);
        self.restore_failed_relocations(&applied).await;

        self.set_connection(AccountSyncState::Syncing("正在同步收件箱…".into()));
        for account in &ctx.accounts {
            if self.missing.contains(&account.id) || ctx.is_mismatched(account.id) {
                continue;
            }
            let account_id = account.id;
            let folders = self
                .store
                .run(move |s| folders_with_uidvalidity(s, account_id))
                .await
                .map_err(Failure::local)?;
            if let Some((inbox, _)) = folders
                .iter()
                .find(|(f, _)| f.role == FolderRole::Inbox && f.selectable)
            {
                self.refresh_folder(ctx, client, account_id, inbox, false)
                    .await?;
            }
            let synced_others = folders
                .iter()
                .filter(|(f, uv)| f.role != FolderRole::Inbox && f.selectable && uv.is_some())
                .take(MAX_RESYNC_FOLDERS);
            for (folder, _) in synced_others {
                self.refresh_folder(ctx, client, account_id, folder, false)
                    .await?;
            }
        }
        let saved_epoch = epoch.clone();
        self.store
            .run(move |s| s.set_relay_sync_point(server_id, &saved_epoch, next))
            .await
            .map_err(Failure::local)?;
        self.refresh_folders = false;
        self.poll_now = has_more;
        Ok((next, epoch))
    }

    /// 只按服务器的文件夹快照对齐本地文件夹，游标不动（之后的变更照常重放，按标识覆盖）。
    async fn reconcile_folders(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
    ) -> Result<(), Failure> {
        let batch = client
            .changes(ChangesQuery {
                since: 0,
                wait: 0,
                limit: DEFAULT_CHANGES_LIMIT,
            })
            .await
            .map_err(|e| ctx.fail(e))?;
        let server_id = self.server_id;
        let links = ctx.links();
        let applied = self
            .store
            .run(move |s| {
                s.apply_relay_changes(
                    server_id,
                    &links,
                    &batch,
                    RelayApplyOptions {
                        full_snapshot: true,
                        notify_new: false,
                        save_cursor: false,
                    },
                )
            })
            .await
            .map_err(Failure::local)?;
        self.emit_applied(&applied);
        self.refresh_folders = false;
        Ok(())
    }

    /// 应用一批增量变更（单个事务，含游标），返回新游标。
    async fn apply_incremental(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
        batch: ChangeBatch,
    ) -> Result<i64, Failure> {
        let next = batch.next;
        let server_id = self.server_id;
        let links = ctx.links();
        let applied = self
            .store
            .run(move |s| {
                s.apply_relay_changes(
                    server_id,
                    &links,
                    &batch,
                    RelayApplyOptions {
                        full_snapshot: false,
                        notify_new: true,
                        save_cursor: true,
                    },
                )
            })
            .await
            .map_err(Failure::local)?;
        self.emit_applied(&applied);
        self.restore_failed_relocations(&applied).await;
        // 之前在服务器上找不到的账户又有了动静（服务器重建后被重新导入）：重新核对账户列表，
        // 恢复它的状态，并刷新它的收件箱，补上找不到它期间服务器上的变化。
        let stirred = applied
            .folders_changed
            .iter()
            .chain(applied.account_states.iter().map(|(id, _)| id))
            .any(|id| self.missing.contains(id));
        if stirred {
            for account_id in self.refresh_remote_accounts(ctx, client).await? {
                let inbox = self
                    .store
                    .run(move |s| inbox_of(s, account_id))
                    .await
                    .map_err(Failure::local)?;
                if let Some(inbox) = inbox {
                    self.refresh_folder(ctx, client, account_id, &inbox, false)
                        .await?;
                }
            }
        }
        // 服务器刚建好某个账户的文件夹（例如新导入的账户首次同步完）：补拉它的收件箱。
        for &account_id in &applied.folders_changed {
            let inbox = self
                .store
                .run(move |s| unsynced_inbox(s, account_id))
                .await
                .map_err(Failure::local)?;
            if let Some(inbox) = inbox {
                self.refresh_folder(ctx, client, account_id, &inbox, false)
                    .await?;
            }
        }
        self.announce_new_mail(ctx, client, applied.new_mail).await;
        Ok(next)
    }

    /// 把写库结果转成界面事件（新邮件另由 [`Self::announce_new_mail`] 处理）。
    fn emit_applied(&mut self, applied: &RelayApplied) {
        for &account_id in &applied.folders_changed {
            self.emit(SyncEvent::FoldersUpdated { account_id });
        }
        for &(account_id, folder_id) in &applied.messages_changed {
            self.emit(SyncEvent::MessagesUpdated {
                account_id,
                folder_id,
            });
        }
        for failure in &applied.failures {
            self.emit(SyncEvent::OperationFailed {
                account_id: failure.account_id,
                folder_id: failure.folder_id,
                message: format!("服务器回写邮箱失败，已恢复原状：{}", failure.message),
            });
        }
        if !applied.account_states.is_empty() {
            for (account_id, status) in &applied.account_states {
                self.remote_status.insert(*account_id, status.clone());
            }
            self.refresh_states();
        }
    }

    /// 服务器回写失败的移动 / 删除：把本地占位行放回原位置。
    async fn restore_failed_relocations(&mut self, applied: &RelayApplied) {
        for failure in &applied.failures {
            let Some(relocation) = failure
                .op_id
                .as_ref()
                .and_then(|op_id| self.relocations.remove(op_id))
            else {
                continue;
            };
            let r = relocation.clone();
            let restored = self
                .store
                .run(move |s| {
                    s.restore_relay_relocation(
                        r.message_id,
                        r.origin_folder,
                        r.origin_uid,
                        r.origin_uidvalidity,
                    )
                })
                .await;
            match restored {
                Ok(folders) => {
                    for folder_id in folders {
                        self.emit(SyncEvent::MessagesUpdated {
                            account_id: relocation.account_id,
                            folder_id,
                        });
                    }
                }
                Err(err) => log::warn!("把占位行放回原位置失败：{err:#}"),
            }
        }
    }

    /// 拉一个文件夹最新的一页信头写进本地（初始同步、全量重同步、同步单个文件夹）。
    ///
    /// 返回写库结果与服务器上是否还有更早的邮件；文件夹在服务器上不存在等只影响它自己的错误返回 `None`。
    async fn refresh_folder(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
        account_id: AccountId,
        folder: &Folder,
        notify_new: bool,
    ) -> Result<Option<(RelayPageApplied, bool)>, Failure> {
        let Some(remote) = ctx.remote_id(account_id) else {
            return Ok(None);
        };
        let request = OlderRequest {
            account: remote,
            folder: folder.path.clone(),
            before_uid: None,
            uidvalidity: None,
            limit: self.page_limit(),
        };
        let response = match client.older(&request).await {
            Ok(response) => response,
            Err(err) if is_session_error(&err) => return Err(ctx.fail(err)),
            Err(err) => {
                log::warn!("同步文件夹「{}」失败：{err}", folder.path);
                return Ok(None);
            }
        };
        if response.uidvalidity == UNKNOWN_UIDVALIDITY {
            // 服务器还没能同步这个文件夹（等同步超时、服务器上这个邮箱登录不了等），UIDVALIDITY 未知：
            // 这一页不能用来对齐本地——既不能把 0 记成 UIDVALIDITY，也不能据此清掉本地邮件。
            // 服务器同步好以后会下发这个文件夹的变化，到时再刷新。
            log::info!(
                "服务器还没同步好文件夹「{}」（UIDVALIDITY 未知），稍后再刷新",
                folder.path
            );
            return Ok(None);
        }
        let folder_id = folder.id;
        let has_more = response.has_more;
        let applied = self
            .store
            .run(move |s| {
                s.apply_relay_page(
                    folder_id,
                    RelayPageKind::Latest {
                        has_more: response.has_more,
                    },
                    Some(response.uidvalidity),
                    &response.messages,
                    notify_new,
                )
            })
            .await
            .map_err(Failure::local)?;
        if applied.changed() {
            self.emit(SyncEvent::MessagesUpdated {
                account_id,
                folder_id,
            });
        }
        Ok(Some((applied, has_more)))
    }

    /// 收件箱新到的未读邮件：先静默预取少量正文（通知预览、验证码识别），再发 `NewMail`。
    async fn announce_new_mail(
        &self,
        ctx: &ServerContext,
        client: &RelayClient,
        new_mail: Vec<RelayNewMail>,
    ) {
        if new_mail.is_empty() {
            return;
        }
        self.prefetch_new_mail(ctx, client, &new_mail).await;
        let mut groups: Vec<(AccountId, FolderId, Vec<MessageId>)> = Vec::new();
        for mail in &new_mail {
            match groups
                .iter_mut()
                .find(|(a, f, _)| *a == mail.account_id && *f == mail.folder_id)
            {
                Some((_, _, ids)) => ids.push(mail.message_id),
                None => groups.push((mail.account_id, mail.folder_id, vec![mail.message_id])),
            }
        }
        for (account_id, folder_id, message_ids) in groups {
            self.emit(SyncEvent::NewMail {
                account_id,
                folder_id,
                message_ids,
            });
        }
    }

    /// 与直连相同的挑选规则：优先疑似验证码的，再补少量小邮件。失败只记日志。
    async fn prefetch_new_mail(
        &self,
        ctx: &ServerContext,
        client: &RelayClient,
        new_mail: &[RelayNewMail],
    ) {
        let candidates: Vec<(MessageId, u32, u32, bool)> = new_mail
            .iter()
            .map(|m| {
                (
                    m.message_id,
                    m.uid,
                    m.size,
                    otp_prefetch_hint(&m.subject, m.from.as_ref()),
                )
            })
            .collect();
        for (message_id, _) in pick_prefetch_candidates(&candidates) {
            if self
                .store
                .run(move |s| s.has_body(message_id))
                .await
                .unwrap_or(false)
            {
                continue;
            }
            match self.download_body(ctx, client, message_id).await {
                BodyFetch::Saved(_) => {}
                BodyFetch::Lost(error, _) => {
                    log::debug!("静默预取新邮件正文失败（id={message_id}）：{error}");
                    break;
                }
                BodyFetch::Failed(error) | BodyFetch::Resync(error, _) => {
                    log::debug!("静默预取新邮件正文失败（id={message_id}）：{error}");
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 按需请求
    // -----------------------------------------------------------------------

    /// 下载原始邮件，走与直连完全相同的解析入库流程。
    async fn download_body(
        &self,
        ctx: &ServerContext,
        client: &RelayClient,
        message_id: MessageId,
    ) -> BodyFetch {
        let target = match self
            .store
            .run(move |s| s.relay_message_target(message_id))
            .await
        {
            Ok(Some(target)) => target,
            Ok(None) => return BodyFetch::Failed("本地未找到这封邮件".into()),
            Err(err) => return BodyFetch::Failed(format!("读取本地数据失败：{err:#}")),
        };
        let Some(uidvalidity) = target.uidvalidity else {
            return BodyFetch::Failed("这封邮件还在等服务器确认新的位置，请稍后再打开".into());
        };
        if ctx.is_mismatched(target.account_id) {
            return BodyFetch::Failed(ACCOUNT_CHANGED.into());
        }
        let (Some(account), Some(remote)) = (
            ctx.account(target.account_id),
            ctx.remote_id(target.account_id),
        ) else {
            return BodyFetch::Failed("这封邮件所属的账户不在这台邮件服务器上".into());
        };
        let locator = MessageLocator {
            account: remote,
            folder: target.folder_path.clone(),
            uidvalidity,
            uid: target.uid,
        };
        match client.raw(&locator).await {
            Ok(raw) if raw.is_empty() => BodyFetch::Failed("服务器返回的邮件内容为空".into()),
            Ok(raw) => match store_raw_message(&self.store, account, message_id, raw).await {
                Ok(()) => BodyFetch::Saved(target.folder_id),
                Err(err) => BodyFetch::Failed(format!("保存邮件正文失败：{err:#}")),
            },
            Err(RelayError::NotFound) => {
                BodyFetch::Failed("服务器上已找不到该邮件（可能已被删除或移动）".into())
            }
            Err(err) if error_code_of(&err) == Some(error_code::UIDVALIDITY_CHANGED) => {
                BodyFetch::Resync(
                    "文件夹已在服务器上重建，正在重新同步，请稍后再打开".into(),
                    target.folder_id,
                )
            }
            Err(err) if is_session_error(&err) => {
                let failure = ctx.fail(err);
                BodyFetch::Lost(failure.request_message.clone(), failure)
            }
            Err(err) => {
                log::warn!("下载邮件正文失败（id={message_id}）：{err}");
                BodyFetch::Failed(ctx.request_error(&err))
            }
        }
    }

    async fn fetch_body(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
        account_id: AccountId,
        message_id: MessageId,
    ) -> Result<(), Failure> {
        if self
            .store
            .run(move |s| s.has_body(message_id))
            .await
            .unwrap_or(false)
        {
            self.emit(SyncEvent::BodyReady { message_id });
            return Ok(());
        }
        match self.download_body(ctx, client, message_id).await {
            BodyFetch::Saved(folder_id) => {
                self.emit(SyncEvent::BodyReady { message_id });
                self.emit(SyncEvent::MessagesUpdated {
                    account_id,
                    folder_id,
                });
            }
            BodyFetch::Failed(error) => self.emit(SyncEvent::BodyFailed { message_id, error }),
            BodyFetch::Resync(error, folder_id) => {
                self.emit(SyncEvent::BodyFailed { message_id, error });
                self.queued
                    .push_back((account_id, AccountCmd::SyncFolder(folder_id)));
            }
            BodyFetch::Lost(error, failure) => {
                self.emit(SyncEvent::BodyFailed { message_id, error });
                return Err(failure);
            }
        }
        Ok(())
    }

    /// 同步单个文件夹：拉它最新的一页。
    async fn sync_folder(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
        account_id: AccountId,
        folder_id: FolderId,
    ) -> Result<(), Failure> {
        let Some(folder) = load_folder(&self.store, folder_id)
            .await
            .map_err(Failure::local)?
        else {
            return Ok(());
        };
        if !folder.selectable || folder.account_id != account_id {
            return Ok(());
        }
        self.set_account_state(
            account_id,
            AccountSyncState::Syncing(format!("正在同步 {}…", folder.display_name())),
        );
        let notify = folder.role == FolderRole::Inbox;
        let refreshed = self
            .refresh_folder(ctx, client, account_id, &folder, notify)
            .await?;
        if let Some((applied, _)) = refreshed {
            self.announce_new_mail(ctx, client, applied.new_mail).await;
        }
        self.refresh_states();
        Ok(())
    }

    /// 加载更早的邮件：本地最早一封之前的一页；文件夹还没同步过时取最新一页。
    async fn load_older(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
        account_id: AccountId,
        folder_id: FolderId,
        limit: usize,
    ) -> Result<(), Failure> {
        let Some(folder) = load_folder(&self.store, folder_id)
            .await
            .map_err(Failure::local)?
        else {
            return Ok(());
        };
        let Some(remote) = ctx.remote_id(account_id) else {
            return Ok(());
        };
        if !folder.selectable {
            return Ok(());
        }
        let state = self
            .store
            .run(move |s| s.folder_sync_state(folder_id))
            .await
            .map_err(Failure::local)?
            .unwrap_or_default();
        let page = u32::try_from(limit.max(1))
            .unwrap_or(MAX_OLDER_LIMIT)
            .min(MAX_OLDER_LIMIT);
        let older = state.uidvalidity.is_some() && state.min_uid > 0;
        if older && state.min_uid <= 1 {
            self.emit(SyncEvent::OlderLoaded {
                account_id,
                folder_id,
                added: 0,
                has_more: false,
            });
            return Ok(());
        }
        let request = OlderRequest {
            account: remote,
            folder: folder.path.clone(),
            before_uid: older.then_some(state.min_uid),
            uidvalidity: if older { state.uidvalidity } else { None },
            limit: page,
        };
        let (added, has_more) = match client.older(&request).await {
            // 服务器还不知道这个文件夹的 UIDVALIDITY（还没能同步它）：这一页不可用，留给界面稍后再翻。
            Ok(response) if response.uidvalidity == UNKNOWN_UIDVALIDITY => (0, response.has_more),
            Ok(response) => {
                let kind = if older {
                    RelayPageKind::Older
                } else {
                    RelayPageKind::Latest {
                        has_more: response.has_more,
                    }
                };
                let has_more = response.has_more;
                let applied = self
                    .store
                    .run(move |s| {
                        s.apply_relay_page(
                            folder_id,
                            kind,
                            Some(response.uidvalidity),
                            &response.messages,
                            false,
                        )
                    })
                    .await
                    .map_err(Failure::local)?;
                if applied.changed() {
                    self.emit(SyncEvent::MessagesUpdated {
                        account_id,
                        folder_id,
                    });
                }
                (applied.inserted, has_more)
            }
            Err(err) if error_code_of(&err) == Some(error_code::UIDVALIDITY_CHANGED) => {
                // 文件夹在服务器上重建了：改拉最新一页（会清掉旧邮件）。
                match self
                    .refresh_folder(ctx, client, account_id, &folder, false)
                    .await?
                {
                    Some((applied, has_more)) => (applied.inserted, has_more),
                    None => (0, false),
                }
            }
            Err(err) if is_session_error(&err) => {
                // 连不上：留到重连后再加载，界面不会收到「没有更多」的误报。
                self.queued
                    .push_front((account_id, AccountCmd::LoadOlder { folder_id, limit }));
                return Err(ctx.fail(err));
            }
            Err(err) => {
                log::warn!("加载「{}」更早的邮件失败：{err}", folder.path);
                (0, false)
            }
        };
        self.emit(SyncEvent::OlderLoaded {
            account_id,
            folder_id,
            added,
            has_more,
        });
        Ok(())
    }

    /// 服务器端搜索：命中的信头写进本地，回报命中的本地 id。
    async fn search_remote(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
        account_id: AccountId,
        folder_id: FolderId,
        query: String,
    ) -> Result<(), Failure> {
        let Some(folder) = load_folder(&self.store, folder_id)
            .await
            .map_err(Failure::local)?
        else {
            return Ok(());
        };
        if !folder.selectable {
            return Ok(());
        }
        let done =
            |matched_ids: Vec<MessageId>, error: Option<String>| SyncEvent::RemoteSearchDone {
                account_id,
                folder_id,
                query: query.clone(),
                matched: matched_ids.len(),
                matched_ids,
                error,
            };
        let Some(remote) = ctx.remote_id(account_id) else {
            let reason = if ctx.is_mismatched(account_id) {
                ACCOUNT_CHANGED
            } else {
                "该账户不在这台邮件服务器上"
            };
            self.emit(done(Vec::new(), Some(reason.into())));
            return Ok(());
        };
        let request = SearchRequest {
            account: remote,
            folder: folder.path.clone(),
            query: query.clone(),
            limit: Some(SEARCH_LIMIT),
        };
        match client.search(&request).await {
            Ok(response) => {
                let applied = self
                    .store
                    .run(move |s| {
                        s.apply_relay_page(
                            folder_id,
                            RelayPageKind::Search,
                            None,
                            &response.messages,
                            false,
                        )
                    })
                    .await
                    .map_err(Failure::local)?;
                if !applied.ids.is_empty() {
                    self.emit(SyncEvent::MessagesUpdated {
                        account_id,
                        folder_id,
                    });
                }
                self.emit(done(applied.ids, None));
            }
            Err(err) if is_session_error(&err) => {
                self.emit(done(Vec::new(), Some(ctx.request_error(&err))));
                return Err(ctx.fail(err));
            }
            Err(err) => {
                log::warn!("服务器端搜索「{}」失败：{err}", folder.path);
                self.emit(done(Vec::new(), Some(ctx.request_error(&err))));
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 写操作
    // -----------------------------------------------------------------------

    /// 把名下账户的 `pending_ops` 映射成 `OpItem` 批量提交 `POST /v1/ops`。
    ///
    /// accepted / duplicate 删除对应的待办；rejected 按直连模式的失败路径回滚并发 `OperationFailed`。
    /// 网络等错误时待办留在 `pending_ops` 里，按退避间隔再提交，不影响收信；只有令牌失效、证书变化结束会话。
    async fn flush_ops(
        &mut self,
        ctx: &ServerContext,
        client: &RelayClient,
    ) -> Result<(), Failure> {
        if self.ops_retry_at.is_some_and(|at| Instant::now() < at) {
            return Ok(());
        }
        for _pass in 0..4 {
            let links = ctx.links();
            let device_id = ctx.server.device_id.clone();
            let prepared = self
                .store
                .run(move |s| prepare_ops(s, &links, &device_id))
                .await
                .map_err(Failure::local)?;
            for (account_id, folder_id, message) in prepared.local_failures {
                self.emit(SyncEvent::OperationFailed {
                    account_id,
                    folder_id,
                    message,
                });
                if let Some(folder_id) = folder_id {
                    self.emit(SyncEvent::MessagesUpdated {
                        account_id,
                        folder_id,
                    });
                }
            }
            if prepared.ops.is_empty() {
                break;
            }
            let mut again = false;
            for chunk in prepared.ops.chunks(MAX_OPS_PER_REQUEST) {
                let request = OpsRequest {
                    ops: chunk.iter().map(|op| op.item.clone()).collect(),
                };
                let results = match client.ops(&request).await {
                    Ok(response) => response.results,
                    Err(RelayError::Forbidden) => {
                        // 设备令牌没有 write 权限：这些修改永远提交不上去，回滚并提示重新配对。
                        for op in chunk {
                            self.reject_op(op, WRITE_FORBIDDEN, None).await?;
                        }
                        continue;
                    }
                    Err(err) if is_session_error(&err) && !err.is_retryable() => {
                        return Err(ctx.fail(err));
                    }
                    // 其余错误（断网、5xx、整批被拒等）：操作留在 pending_ops 里，退避后整批重提，
                    // 用户的修改不会丢；收信不受影响。
                    Err(err) => {
                        let wait = jittered_duration(self.ops_backoff);
                        log::warn!(
                            "提交写操作失败，{} 秒后再试（操作保留在本地队列）：{err}",
                            wait.as_secs()
                        );
                        self.ops_retry_at = Some(Instant::now() + wait);
                        self.ops_backoff = (self.ops_backoff * 2).min(self.config.backoff_max);
                        return Ok(());
                    }
                };
                let by_id: HashMap<&str, _> = results
                    .iter()
                    .map(|result| (result.op_id.as_str(), result))
                    .collect();
                for op in chunk {
                    let Some(result) = by_id.get(op.item.op_id.as_str()) else {
                        log::warn!("服务器没有返回操作 {} 的结果，下次再提交", op.item.op_id);
                        continue;
                    };
                    let settled = match result.status {
                        OpStatus::Accepted | OpStatus::Duplicate => self.complete_op(op).await?,
                        OpStatus::Rejected => {
                            let message = result
                                .error
                                .as_ref()
                                .map(|e| e.message.trim())
                                .filter(|m| !m.is_empty())
                                .unwrap_or("服务器拒绝了这个操作")
                                .to_owned();
                            let code = result.error.as_ref().map(|e| e.code.as_str());
                            self.reject_op(op, &message, code).await?
                        }
                    };
                    // 提交期间界面又改写了这条待办（版本变了）：下一轮按新版本再提交。
                    again |= !settled;
                }
            }
            self.ops_backoff = self.config.backoff_initial;
            if !again {
                break;
            }
        }
        Ok(())
    }

    /// 服务器已受理：删掉待办。返回 `false` 表示待办在提交期间被改写成了新版本，要再提交一次。
    async fn complete_op(&mut self, op: &PreparedOp) -> Result<bool, Failure> {
        let (id, version) = (op.pending_id, op.version);
        let done = self
            .store
            .run(move |s| s.complete_pending_op(id, version))
            .await
            .map_err(Failure::local)?;
        if done {
            if let Some(relocation) = &op.relocation {
                if self.relocations.len() >= MAX_RELOCATIONS {
                    self.relocations.clear();
                }
                self.relocations
                    .insert(op.item.op_id.clone(), relocation.clone());
            }
            if op.mark_all_seen {
                self.emit(SyncEvent::FoldersUpdated {
                    account_id: op.account_id,
                });
            }
        }
        Ok(done)
    }

    /// 服务器拒绝：邮件操作按直连模式回滚并发 `OperationFailed`；文件夹操作删掉待办，并按服务器的文件夹列表对齐。
    async fn reject_op(
        &mut self,
        op: &PreparedOp,
        message: &str,
        code: Option<&str>,
    ) -> Result<bool, Failure> {
        let (id, version, account_id) = (op.pending_id, op.version, op.account_id);
        if let Some(description) = &op.folder_op {
            let done = self
                .store
                .run(move |s| s.complete_pending_op(id, version))
                .await
                .map_err(Failure::local)?;
            self.emit(SyncEvent::OperationFailed {
                account_id,
                folder_id: None,
                message: format!("{description}失败：{message}"),
            });
            self.emit(SyncEvent::FoldersUpdated { account_id });
            self.refresh_folders = true;
            return Ok(done);
        }
        log::warn!(
            "经服务器的写操作 {} 被拒绝，回滚本地：{message}",
            op.item.op_id
        );
        let affected = self
            .store
            .run(move |s| s.rollback_pending_op(id, version))
            .await
            .map_err(Failure::local)?;
        let Some(folder_id) = affected else {
            return Ok(false);
        };
        self.emit(SyncEvent::OperationFailed {
            account_id,
            folder_id: Some(folder_id),
            message: message.to_owned(),
        });
        self.emit(SyncEvent::MessagesUpdated {
            account_id,
            folder_id,
        });
        if code == Some(error_code::UIDVALIDITY_CHANGED)
            && let Some(source) = op.folder_id
        {
            self.queued
                .push_back((account_id, AccountCmd::SyncFolder(source)));
        }
        Ok(true)
    }
}

/// 有内容的错误详情拼在说明后面。
fn with_detail(head: &str, detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        head.to_owned()
    } else {
        format!("{head}：{detail}")
    }
}

fn inbox_of(s: &Store, account_id: AccountId) -> Result<Option<Folder>> {
    Ok(s.folders_of(account_id)?
        .into_iter()
        .find(|f| f.role == FolderRole::Inbox && f.selectable))
}

/// 还没同步过（没有 UIDVALIDITY）的收件箱。
fn unsynced_inbox(s: &Store, account_id: AccountId) -> Result<Option<Folder>> {
    let Some(inbox) = inbox_of(s, account_id)? else {
        return Ok(None);
    };
    let synced = s
        .folder_sync_state(inbox.id)?
        .and_then(|state| state.uidvalidity)
        .is_some();
    Ok((!synced).then_some(inbox))
}

fn folders_with_uidvalidity(
    s: &Store,
    account_id: AccountId,
) -> Result<Vec<(Folder, Option<u32>)>> {
    s.folders_of(account_id)?
        .into_iter()
        .map(|folder| {
            let uidvalidity = s
                .folder_sync_state(folder.id)?
                .and_then(|st| st.uidvalidity);
            Ok((folder, uidvalidity))
        })
        .collect()
}

/// 读出名下账户全部待提交的写操作：文件夹操作在前、邮件操作在后（邮件操作按提交时的本地文件夹路径定位，
/// 先新建、改名文件夹，移到新文件夹的操作才能找到目标）。本地就判定提交不了的当场回滚，已无意义的当场删掉。
fn prepare_ops(s: &mut Store, links: &[RelayAccountRef], device_id: &str) -> Result<PreparedOps> {
    let mut out = PreparedOps::default();
    for link in links {
        for queued in s.list_relay_folder_ops(link.local)? {
            let (op, description) = match queued.op {
                RelayFolderOp::Create { path } => (
                    Op::CreateFolder {
                        account: link.remote,
                        path: path.clone(),
                    },
                    format!("新建文件夹「{path}」"),
                ),
                RelayFolderOp::Rename { old_path, new_path } => (
                    Op::RenameFolder {
                        account: link.remote,
                        old_path: old_path.clone(),
                        new_path: new_path.clone(),
                    },
                    format!("把文件夹「{old_path}」重命名为「{new_path}」"),
                ),
                RelayFolderOp::Delete { path } => (
                    Op::DeleteFolder {
                        account: link.remote,
                        path: path.clone(),
                    },
                    format!("删除文件夹「{path}」"),
                ),
            };
            out.ops.push(PreparedOp {
                item: OpItem {
                    op_id: relay_op_id(device_id, queued.id, queued.version),
                    op,
                },
                pending_id: queued.id,
                version: queued.version,
                account_id: link.local,
                folder_id: None,
                folder_op: Some(description),
                mark_all_seen: false,
                relocation: None,
            });
        }
    }
    for link in links {
        for pending in s.list_pending_ops(link.local)? {
            match prepare_message_op(s, *link, &pending)? {
                Prepared::Send {
                    op,
                    folder_id,
                    mark_all_seen,
                    relocation,
                } => out.ops.push(PreparedOp {
                    item: OpItem {
                        op_id: relay_op_id(device_id, pending.id, pending.version),
                        op,
                    },
                    pending_id: pending.id,
                    version: pending.version,
                    account_id: link.local,
                    folder_id,
                    folder_op: None,
                    mark_all_seen,
                    relocation,
                }),
                Prepared::Wait => {}
                Prepared::Drop => {
                    s.complete_pending_op(pending.id, pending.version)?;
                }
                Prepared::Reject(message) => {
                    let folder_id = s.rollback_pending_op(pending.id, pending.version)?;
                    out.local_failures.push((link.local, folder_id, message));
                }
            }
        }
    }
    Ok(out)
}

fn prepare_message_op(s: &Store, link: RelayAccountRef, pending: &PendingOp) -> Result<Prepared> {
    let remote = link.remote;
    match &pending.kind {
        PendingOpKind::SetSeen {
            folder_id,
            uid,
            uidvalidity,
            seen,
            ..
        } => prepare_flag_op(
            s,
            remote,
            pending,
            *folder_id,
            *uid,
            *uidvalidity,
            |message| Op::SetSeen {
                message,
                seen: *seen,
            },
        ),
        PendingOpKind::SetFlagged {
            folder_id,
            uid,
            uidvalidity,
            flagged,
            ..
        } => prepare_flag_op(
            s,
            remote,
            pending,
            *folder_id,
            *uid,
            *uidvalidity,
            |message| Op::SetFlagged {
                message,
                flagged: *flagged,
            },
        ),
        PendingOpKind::SetAnswered {
            folder_id,
            uid,
            uidvalidity,
            answered,
            ..
        } => prepare_flag_op(
            s,
            remote,
            pending,
            *folder_id,
            *uid,
            *uidvalidity,
            |message| Op::SetAnswered {
                message,
                answered: *answered,
            },
        ),
        PendingOpKind::MarkFolderAllSeen { folder_id, .. } => Ok(match s.folder(*folder_id)? {
            Some(folder) => Prepared::Send {
                op: Op::MarkFolderAllSeen {
                    account: remote,
                    folder: folder.path,
                },
                folder_id: Some(folder.id),
                mark_all_seen: true,
                relocation: None,
            },
            None => Prepared::Drop,
        }),
        PendingOpKind::Move {
            from_folder_id,
            dest_folder_id,
            uid,
            uidvalidity,
        } => {
            let (Some(from), Some(dest)) = (s.folder(*from_folder_id)?, s.folder(*dest_folder_id)?)
            else {
                return Ok(Prepared::Drop);
            };
            let Some(uidvalidity) = uidvalidity.or(folder_uidvalidity(s, from.id)?) else {
                return Ok(Prepared::Reject(MISSING_UIDVALIDITY.to_owned()));
            };
            Ok(Prepared::Send {
                op: Op::Move {
                    message: MessageLocator {
                        account: remote,
                        folder: from.path,
                        uidvalidity,
                        uid: *uid,
                    },
                    to_folder: dest.path,
                },
                folder_id: Some(from.id),
                mark_all_seen: false,
                relocation: pending.message_id.map(|message_id| Relocation {
                    account_id: link.local,
                    message_id,
                    origin_folder: from.id,
                    origin_uid: *uid,
                    origin_uidvalidity: Some(uidvalidity),
                }),
            })
        }
        PendingOpKind::Delete {
            folder_id,
            dest_trash_id,
            uid,
            uidvalidity,
        } => {
            let Some(from) = s.folder(*folder_id)? else {
                return Ok(Prepared::Drop);
            };
            let Some(uidvalidity) = uidvalidity.or(folder_uidvalidity(s, from.id)?) else {
                return Ok(Prepared::Reject(MISSING_UIDVALIDITY.to_owned()));
            };
            // 移进「已删除」的在本地留有占位行，服务器回写失败时要放回原处；彻底删除没有占位行。
            let relocation = dest_trash_id
                .and(pending.message_id)
                .map(|message_id| Relocation {
                    account_id: link.local,
                    message_id,
                    origin_folder: from.id,
                    origin_uid: *uid,
                    origin_uidvalidity: Some(uidvalidity),
                });
            Ok(Prepared::Send {
                op: Op::Delete {
                    message: MessageLocator {
                        account: remote,
                        folder: from.path,
                        uidvalidity,
                        uid: *uid,
                    },
                },
                folder_id: Some(from.id),
                mark_all_seen: false,
                relocation,
            })
        }
        // 服务器发信时已按服务商规则追加到「已发送」，不再提交。
        PendingOpKind::AppendSent { .. } => Ok(Prepared::Drop),
    }
}

/// 标记类操作：目标是占位行（还在等服务器下发新位置）时先不提交，邮件已经没了就丢弃。
fn prepare_flag_op(
    s: &Store,
    remote: AccountId,
    pending: &PendingOp,
    folder_id: FolderId,
    uid: u32,
    uidvalidity: Option<u32>,
    make: impl FnOnce(MessageLocator) -> Op,
) -> Result<Prepared> {
    let (folder_id, uid, uidvalidity) = if uidvalidity.is_none() && uid == 0 {
        match s.resolve_pending_op_target(pending.id)? {
            Some(target) => target,
            None => {
                let alive = match pending.message_id {
                    Some(message_id) => s.message(message_id)?.is_some(),
                    None => false,
                };
                return Ok(if alive {
                    Prepared::Wait
                } else {
                    Prepared::Drop
                });
            }
        }
    } else {
        (folder_id, uid, uidvalidity)
    };
    let Some(folder) = s.folder(folder_id)? else {
        return Ok(Prepared::Drop);
    };
    let Some(uidvalidity) = uidvalidity.or(folder_uidvalidity(s, folder_id)?) else {
        return Ok(Prepared::Reject(MISSING_UIDVALIDITY.to_owned()));
    };
    Ok(Prepared::Send {
        op: make(MessageLocator {
            account: remote,
            folder: folder.path,
            uidvalidity,
            uid,
        }),
        folder_id: Some(folder.id),
        mark_all_seen: false,
        relocation: None,
    })
}

fn folder_uidvalidity(s: &Store, folder_id: FolderId) -> Result<Option<u32>> {
    Ok(s.folder_sync_state(folder_id)?
        .and_then(|st| st.uidvalidity))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_id_keeps_make_op_id_format_and_adds_version_after_merge() {
        assert_eq!(relay_op_id("dev1", 42, 1), "dev1:42");
        assert_eq!(relay_op_id("dev1", 42, 3), "dev1:42.v3");
    }

    #[test]
    fn failures_map_relay_errors() {
        let name = "我的 VPS";
        let token = Failure::relay(RelayError::Unauthorized, name);
        assert_eq!(token.kind, FailureKind::Auth);
        assert!(token.message.contains("「我的 VPS」"), "{}", token.message);
        assert!(token.message.contains("令牌已失效"), "{}", token.message);
        let pin = Failure::relay(
            RelayError::CertPinMismatch {
                expected: crate::tls::CertPin::from_sha256([1; 32]),
                actual: crate::tls::CertPin::from_sha256([2; 32]),
            },
            name,
        );
        assert_eq!(pin.kind, FailureKind::Auth);
        assert!(pin.message.contains("证书变了"), "{}", pin.message);
        assert!(pin.detail.as_deref().unwrap().contains("sha256:"));
        let read = Failure::relay(RelayError::Forbidden, name);
        assert_eq!(read.kind, FailureKind::Auth);
        assert!(read.message.contains("（read）"), "{}", read.message);
        assert_eq!(
            Failure::relay(RelayError::Timeout, name).kind,
            FailureKind::Retry { after: None }
        );
        assert_eq!(
            Failure::relay(
                RelayError::RateLimited {
                    retry_after: Some(Duration::from_secs(3))
                },
                name
            )
            .kind,
            FailureKind::Retry {
                after: Some(Duration::from_secs(3))
            }
        );
        assert_eq!(
            Failure::relay(RelayError::Decode("x".into()), name).kind,
            FailureKind::Fatal
        );
        assert!(is_session_error(&RelayError::network(
            crate::relay::transport::NetworkErrorKind::Other,
            "x"
        )));
        assert!(!is_session_error(&RelayError::NotFound));
        assert!(!is_session_error(&RelayError::Forbidden));
    }

    /// 连不上服务器：同步状态写明服务器、会自动重试；同期的一次性请求说「请稍后再试」；os error 只进日志。
    #[test]
    fn network_failure_texts_name_server_and_keep_detail_for_logs() {
        let raw = "TLS 握手失败: 远程主机强迫关闭了一个现有的连接。 (os error 10054)";
        let failure = Failure::relay(
            RelayError::network(crate::relay::transport::NetworkErrorKind::Reset, raw),
            "e2e 服务器 B",
        );
        assert_eq!(failure.kind, FailureKind::Retry { after: None });
        assert_eq!(
            failure.message,
            "连不上邮件服务器「e2e 服务器 B」：服务器可能已停止，或网络不通。稍后会自动重试。"
        );
        assert_eq!(
            failure.request_message,
            "连不上邮件服务器「e2e 服务器 B」：服务器可能已停止，或网络不通。请稍后再试。"
        );
        assert!(!failure.message.contains("os error"));
        assert!(failure.log_text().contains("(os error 10054)"));
    }

    #[test]
    fn wait_modes_decide_what_interrupts() {
        let sync = ServerCmd::SyncAll;
        let fetch = ServerCmd::Account {
            account_id: 1,
            cmd: AccountCmd::FetchBody {
                folder_id: 1,
                message_id: 1,
                uid: 1,
            },
        };
        assert!(!WaitMode::UntilReload.interrupted_by(&sync));
        assert!(WaitMode::UntilReload.interrupted_by(&ServerCmd::Reload));
        assert!(WaitMode::Backoff(Duration::ZERO).interrupted_by(&fetch));
        let strict = WaitMode::Strict {
            wait: Duration::ZERO,
            sync_retries: true,
        };
        assert!(strict.interrupted_by(&sync));
        assert!(!strict.interrupted_by(&fetch));
        let limited = WaitMode::Strict {
            wait: Duration::ZERO,
            sync_retries: false,
        };
        assert!(!limited.interrupted_by(&sync));
        assert!(limited.interrupted_by(&ServerCmd::Reconnect));
    }
}
