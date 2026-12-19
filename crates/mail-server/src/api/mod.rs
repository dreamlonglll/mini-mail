//! HTTP 接口（`/v1`）：路由表、共享状态、鉴权与统一错误。
//!
//! 每个接口一个 handler，按主题放在子模块里：
//!
//! | 方法与路径 | 权限 | handler |
//! |---|---|---|
//! | `POST /v1/pair` | 配对码 | `pair::pair` |
//! | `GET /v1/info` | read | `info::info` |
//! | `GET /v1/accounts` | read | `accounts::list` |
//! | `GET /v1/changes` | read | `changes::changes` |
//! | `POST /v1/messages/raw` | read | `messages::raw` |
//! | `POST /v1/folders/older` | read | `folders::older` |
//! | `POST /v1/search` | read | `search::search` |
//! | `GET /v1/proxy/image` | read | `proxy::image` |
//! | `POST /v1/ops` | write | `ops::ops` |
//! | `POST /v1/send` | send | `send::send` |
//! | `POST /v1/admin/accounts` | admin | `admin::import_accounts` |
//! | `DELETE /v1/admin/accounts/{id}` | admin | `admin::remove_account` |
//! | `GET /v1/admin/devices` | admin | `admin::list_devices` |
//! | `DELETE /v1/admin/devices/{id}` | admin | `admin::revoke_device` |

use std::future::Future;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, post};
use mail_core::relay::proto::{endpoint, error_code};
use mail_core::store::Store;
use mail_core::sync::{SyncConfig, SyncEngine};
use tokio::sync::{Semaphore, watch};

use crate::db::ServerDb;
use crate::engine::{self, EngineHub};
use crate::imap_pool::ImapPool;
use crate::maildb::MailDb;
use crate::ops_tracker::OpsTracker;
use crate::paths::ServerPaths;
use crate::rate_limit::{FailureBudget, FailureLimiter};
use crate::raw_cache::{RawCache, RawKey};

mod accounts;
mod admin;
pub mod auth;
mod changes;
pub mod error;
mod folders;
mod info;
pub mod limits;
mod locate;
mod messages;
mod ops;
mod pair;
mod proxy;
mod search;
mod send;

pub use auth::{AdminScope, Authed, ClientIp, PeerAddr, ReadScope, SendScope, WriteScope};
pub use error::{ApiError, ApiJson, ApiPath, ApiQuery, ApiResult};
pub use limits::{ConcurrencyCaps, Limits};

/// `POST /v1/send` 的请求体上限：原始邮件 Base64 后放在 JSON 里，按 25 MB 附件留足余量。
pub const MAX_SEND_BODY_BYTES: usize = 64 * 1024 * 1024;

/// 首次同步一个文件夹默认拉取的信头数。
///
/// 桌面端默认 100 封，照顾的是开机后尽快可用；服务器常驻、只在第一次同步时多花一点流量，
/// 多拉一些可以让手机首屏和往前翻的前几页（每页 50 封）直接从服务器本地库返回，
/// 不必每翻一页都现场回源 IMAP。
pub const DEFAULT_INITIAL_FETCH: usize = 500;

/// 构造 [`AppState`] 所需的配置。
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub paths: ServerPaths,
    /// 显示给客户端的服务器名称。
    pub server_name: String,
    /// 是否信任 `X-Forwarded-For` / `X-Real-IP`：只在 `--plain-http` 放在反向代理后面时为真。
    pub trust_forwarded: bool,
}

/// 服务运行参数（`serve` 的命令行可调；测试里可以缩短各种等待）。
#[derive(Clone, Debug)]
pub struct ServiceOptions {
    /// 同步引擎参数。`data_dir` 在启动引擎时按数据目录填写，这里的值不用。
    pub sync: SyncConfig,
    /// 原始邮件磁盘缓存上限（字节），0 表示不缓存。
    pub raw_cache_bytes: u64,
    /// 新邮件到达后预取原文的大小上限（字节），0 表示不预取。
    pub prefetch_max_bytes: u32,
    /// 下载原文用的 IMAP 连接空闲多久后关闭。
    pub imap_idle_timeout: Duration,
    /// SMTP 单次操作无进展超时。
    pub smtp_timeout: Duration,
    /// 回填时等同步引擎从 IMAP 拉取的上限。
    pub older_wait: Duration,
    /// 搜索时等服务器端搜索的上限。
    pub search_wait: Duration,
    /// 多久核对一次账户列表与凭据文件（发现命令行导入、移除的账户）。
    pub account_scan_interval: Duration,
    /// 多久同步一次收件箱以外的文件夹；`None` 表示不定期同步（只在客户端回填时按需同步）。
    pub folder_sweep_interval: Option<Duration>,
    /// 图片代理的超时与大小上限。
    pub image_proxy_timeout: Duration,
    pub image_proxy_max_bytes: usize,
    /// 图片代理允许访问本机和内网地址。**只给集成测试用**，正式运行必须为 `false`。
    #[doc(hidden)]
    pub image_proxy_allow_private_net: bool,
    /// 变更流长轮询同时进行的上限（每台设备 / 全服务器），见 [`limits`]。
    pub long_poll_caps: ConcurrencyCaps,
    /// 发信同时进行的上限。
    pub send_caps: ConcurrencyCaps,
    /// 下载原文同时进行的上限。
    pub raw_download_caps: ConcurrencyCaps,
}

impl Default for ServiceOptions {
    fn default() -> ServiceOptions {
        let mut sync = SyncConfig::new(PathBuf::new());
        sync.initial_fetch_limit = DEFAULT_INITIAL_FETCH;
        ServiceOptions {
            sync,
            raw_cache_bytes: 512 * 1024 * 1024,
            prefetch_max_bytes: 2 * 1024 * 1024,
            imap_idle_timeout: Duration::from_secs(5 * 60),
            smtp_timeout: Duration::from_secs(60),
            older_wait: Duration::from_secs(20),
            search_wait: Duration::from_secs(30),
            account_scan_interval: Duration::from_secs(30),
            folder_sweep_interval: Some(Duration::from_secs(30 * 60)),
            image_proxy_timeout: Duration::from_secs(15),
            image_proxy_max_bytes: 10 * 1024 * 1024,
            image_proxy_allow_private_net: false,
            long_poll_caps: ConcurrencyCaps::LONG_POLL,
            send_caps: ConcurrencyCaps::SEND,
            raw_download_caps: ConcurrencyCaps::RAW_DOWNLOAD,
        }
    }
}

/// 图片代理同时下载的上限。
const MAX_CONCURRENT_PROXY_FETCHES: usize = 8;

/// 全服务器（不分来源）每个窗口最多允许的配对失败次数。用满后作废全部未使用的配对码、在日志里告警，
/// 并暂停配对直到最早的失败滑出窗口：换着 IP（例如一整段 IPv6）猜也只有这么多次机会。
pub const PAIR_FAILURE_BUDGET: usize = 20;
/// 配对失败预算的统计窗口。
pub const PAIR_FAILURE_WINDOW: Duration = Duration::from_secs(60 * 60);

/// 各 handler 共享的状态。
#[derive(Clone)]
pub struct AppState(Arc<AppInner>);

/// [`AppState`] 的内容。
pub struct AppInner {
    /// 数据目录：`mail.db`、`vault.bin` 等的位置（`paths.mail_db()`、`paths.vault()`）。
    pub paths: ServerPaths,
    pub server_name: String,
    pub server_epoch: String,
    pub trust_forwarded: bool,
    /// 配对码错误的限流（按来源 IP）。
    pub pair_limiter: FailureLimiter,
    /// 配对失败的全局预算（不分来源），见 [`PAIR_FAILURE_BUDGET`]。
    pub pair_budget: FailureBudget,
    /// 设备令牌错误的限流（按来源 IP，只计令牌错误的请求，有效令牌不受影响）。
    pub auth_limiter: FailureLimiter,
    pub options: ServiceOptions,
    /// 邮件数据 `mail.db` 的连接池。
    pub mail: MailDb,
    /// mail-core 同步引擎及其事件、账户状态、变更通知。
    pub hub: EngineHub,
    /// 原始邮件磁盘缓存。
    pub raw: RawCache,
    /// 下载原文用的 IMAP 连接（每账户一条）。
    pub imap: ImapPool,
    /// 写操作 → 回写失败事件的对应关系。
    pub ops: OpsTracker,
    /// 图片代理的并发上限。
    pub proxy_permits: Semaphore,
    /// 长轮询、发信、下载原文的并发上限（每台设备 / 全服务器）。
    pub limits: Limits,
    /// 经接口吊销设备的次数，见 [`AppState::notify_revoked`]。
    revocations: watch::Sender<u64>,
    /// 正在运行的「不随请求取消」的任务数，见 [`AppState::spawn_detached`]。
    detached: Arc<watch::Sender<usize>>,
    event_loop_started: AtomicBool,
    db: Mutex<ServerDb>,
}

/// 服务退出前最多等多久，让发信、写操作这类不随请求取消的任务做完。
const DETACHED_TASKS_GRACE: Duration = Duration::from_secs(60);

/// [`AppState::spawn_detached`] 的任务结束（含 panic）时把计数减一。
struct DetachedGuard(Arc<watch::Sender<usize>>);

impl Drop for DetachedGuard {
    fn drop(&mut self) {
        self.0
            .send_modify(|running| *running = running.saturating_sub(1));
    }
}

impl Deref for AppState {
    type Target = AppInner;

    fn deref(&self) -> &AppInner {
        &self.0
    }
}

impl Drop for AppInner {
    fn drop(&mut self) {
        if let Some(engine) = self.hub.take() {
            engine::drop_engine(engine);
        }
    }
}

impl AppState {
    /// 用默认运行参数构造。不启动同步引擎（见 [`AppState::start_engine`]）。
    pub fn new(config: AppConfig, db: ServerDb) -> anyhow::Result<AppState> {
        AppState::with_options(config, db, ServiceOptions::default())
    }

    /// 用指定运行参数构造。不启动同步引擎，也不创建 `mail.db`（第一次用到时才创建）。
    pub fn with_options(
        config: AppConfig,
        db: ServerDb,
        options: ServiceOptions,
    ) -> anyhow::Result<AppState> {
        let server_epoch = db.server_epoch()?;
        let paths = config.paths;
        let limits = Limits::new(&options);
        Ok(AppState(Arc::new(AppInner {
            mail: MailDb::new(paths.mail_db()),
            raw: RawCache::new(paths.raw_cache_dir(), options.raw_cache_bytes),
            imap: ImapPool::new(
                paths.vault(),
                options.sync.io_timeout,
                options.imap_idle_timeout,
            ),
            hub: EngineHub::new(),
            ops: OpsTracker::new(),
            proxy_permits: Semaphore::new(MAX_CONCURRENT_PROXY_FETCHES),
            limits,
            revocations: watch::channel(0).0,
            detached: Arc::new(watch::channel(0).0),
            event_loop_started: AtomicBool::new(false),
            paths,
            server_name: config.server_name,
            server_epoch,
            trust_forwarded: config.trust_forwarded,
            pair_limiter: FailureLimiter::default(),
            pair_budget: FailureBudget::new(PAIR_FAILURE_BUDGET, PAIR_FAILURE_WINDOW),
            auth_limiter: FailureLimiter::default(),
            options,
            db: Mutex::new(db),
        })))
    }

    /// 启动同步引擎：先打开 `mail.db` 并启用变更日志，再启动引擎和事件循环。
    /// 必须在 tokio 运行时里调用；已在运行时什么都不做。
    pub fn start_engine(&self) -> anyhow::Result<()> {
        if self.hub.is_running() {
            return Ok(());
        }
        self.mail.init()?;
        let mut config = self.options.sync.clone();
        config.data_dir = self.paths.data_dir().to_path_buf();
        let wake = self.hub.wake_handle();
        let engine = SyncEngine::start_with_config(config, Arc::new(move || wake.notify_one()))
            .context("启动同步引擎失败")?;
        if let Some(previous) = self.hub.install(engine) {
            engine::drop_engine(previous);
        }
        if !self.event_loop_started.swap(true, Ordering::AcqRel) {
            engine::spawn_event_loop(self);
        }
        log::info!(
            "同步引擎已启动（首次同步每个文件夹最多 {} 封信头）",
            self.options.sync.initial_fetch_limit
        );
        Ok(())
    }

    /// 在独立任务里执行 `work`，handler 只 await 返回的 `JoinHandle`。
    ///
    /// 客户端断开连接时 axum / hyper 会丢弃 handler 的 future；有副作用、做到一半不能停的流程
    /// （发信：登记幂等键 → SMTP 投递 → 记结果 → 记「已发送」→ 回写；写操作：登记 → 改库 → 记结果 → 回写）
    /// 放在这里跑，handler 被丢弃时任务照样做完，同一个幂等键重试拿到的是任务记下的结果。
    /// 服务退出时 [`AppState::stop_engine`] 先等这些任务做完。
    pub fn spawn_detached<F>(&self, work: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.detached.send_modify(|running| *running += 1);
        let guard = DetachedGuard(Arc::clone(&self.detached));
        tokio::spawn(async move {
            let _guard = guard;
            work.await
        })
    }

    /// 等 [`AppState::spawn_detached`] 起的任务全部做完，最多等 `timeout`；返回是否都做完了。
    pub async fn wait_detached_tasks(&self, timeout: Duration) -> bool {
        let mut running = self.detached.subscribe();
        matches!(
            tokio::time::timeout(timeout, running.wait_for(|n| *n == 0)).await,
            Ok(Ok(_))
        )
    }

    /// 停止同步引擎（在阻塞线程里等它关闭）。先等还在做的发信、写操作（最多 60 秒），
    /// 它们最后要通知同步引擎回写。
    pub async fn stop_engine(&self) {
        if !self.wait_detached_tasks(DETACHED_TASKS_GRACE).await {
            log::warn!(
                "还有发信或写操作没做完（已等 {} 秒），继续退出；没做完的写操作留在回写队列里，下次启动后继续",
                DETACHED_TASKS_GRACE.as_secs()
            );
        }
        if let Some(engine) = self.hub.take() {
            let stopped = tokio::task::spawn_blocking(move || engine::drop_engine(engine)).await;
            if let Err(err) = stopped {
                log::error!("停止同步引擎失败：{err}");
            }
        }
    }

    /// 服务准备退出：让挂着的长轮询立即返回，优雅退出不必等满 60 秒。
    pub fn begin_shutdown(&self) {
        self.hub.begin_shutdown();
    }

    /// 有设备刚被吊销：叫醒挂着的长轮询重新核对自己的设备，被吊销的立即收到 401。
    ///
    /// 经 `DELETE /v1/admin/devices/{id}` 吊销时由路由自动调用；命令行在另一个进程里吊销时
    /// 本进程收不到通知，长轮询每 5 秒自查时发现。
    pub fn notify_revoked(&self) {
        self.revocations
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// 订阅 [`AppState::notify_revoked`] 的通知。
    pub fn subscribe_revocations(&self) -> watch::Receiver<u64> {
        self.revocations.subscribe()
    }

    pub(crate) fn downgrade(&self) -> Weak<AppInner> {
        Arc::downgrade(&self.0)
    }

    pub(crate) fn upgrade(weak: &Weak<AppInner>) -> Option<AppState> {
        weak.upgrade().map(AppState)
    }

    /// 在阻塞线程池里访问 `server.db`，不占用异步工作线程。
    pub async fn with_db<T, F>(&self, f: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut ServerDb) -> anyhow::Result<T> + Send + 'static,
    {
        let state = self.clone();
        tokio::task::spawn_blocking(move || f(&mut state.lock_db()))
            .await
            .map_err(ApiError::internal)?
            .map_err(ApiError::from)
    }

    /// 直接锁住 `server.db`。会阻塞，只在同步代码或测试里用；handler 里用 [`AppState::with_db`]。
    pub fn lock_db(&self) -> MutexGuard<'_, ServerDb> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 在阻塞线程池里访问 `mail.db`（不存在时创建），错误转成 500。
    pub async fn with_mail<T, F>(&self, f: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
    {
        self.with_mail_blocking(f).await.map_err(ApiError::from)
    }

    /// 在阻塞线程池里访问 `mail.db`（不存在时创建）。
    pub async fn with_mail_blocking<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
    {
        let state = self.clone();
        tokio::task::spawn_blocking(move || state.mail.with(f))
            .await
            .context("邮件数据库任务异常")?
    }

    /// 与 [`AppState::with_mail_blocking`] 相同，但 `mail.db` 还不存在时不创建，返回 `None`。
    pub async fn with_mail_blocking_existing<T, F>(&self, f: F) -> anyhow::Result<Option<T>>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
    {
        let state = self.clone();
        tokio::task::spawn_blocking(move || state.mail.with_existing(f))
            .await
            .context("邮件数据库任务异常")?
    }

    /// 读原始邮件缓存。
    pub async fn raw_cache_get(&self, key: &RawKey) -> Option<Vec<u8>> {
        let state = self.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || state.raw.get(&key))
            .await
            .ok()
            .flatten()
    }

    /// 写原始邮件缓存。
    pub async fn raw_cache_put(&self, key: RawKey, raw: Vec<u8>) {
        let state = self.clone();
        let _ = tokio::task::spawn_blocking(move || state.raw.put(&key, &raw)).await;
    }
}

/// 完整的路由表。
pub fn router(state: AppState) -> Router {
    let wake_after_revoke = middleware::from_fn_with_state(state.clone(), wake_after_revoke);
    Router::new()
        .route(endpoint::PAIR, post(pair::pair))
        .route(endpoint::INFO, get(info::info))
        .route(endpoint::ACCOUNTS, get(accounts::list))
        .route(endpoint::CHANGES, get(changes::changes))
        .route(endpoint::MESSAGES_RAW, post(messages::raw))
        .route(endpoint::FOLDERS_OLDER, post(folders::older))
        .route(endpoint::SEARCH, post(search::search))
        .route(endpoint::PROXY_IMAGE, get(proxy::image))
        .route(endpoint::OPS, post(ops::ops))
        .route(
            endpoint::SEND,
            post(send::send).layer(DefaultBodyLimit::max(MAX_SEND_BODY_BYTES)),
        )
        .route(endpoint::ADMIN_ACCOUNTS, post(admin::import_accounts))
        .route("/v1/admin/accounts/{id}", delete(admin::remove_account))
        .route(endpoint::ADMIN_DEVICES, get(admin::list_devices))
        .route(
            "/v1/admin/devices/{id}",
            delete(admin::revoke_device).route_layer(wake_after_revoke),
        )
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(middleware::from_fn(common_headers))
        .with_state(state)
}

async fn not_found() -> ApiError {
    ApiError::not_found("接口不存在")
}

/// `DELETE /v1/admin/devices/{id}` 成功后叫醒挂着的长轮询（[`AppState::notify_revoked`]），
/// 被吊销的设备立即收到 401，不用等到长轮询超时。
async fn wake_after_revoke(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let response = next.run(req).await;
    if response.status().is_success() {
        state.notify_revoked();
    }
    response
}

async fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        error_code::METHOD_NOT_ALLOWED,
        "该接口不支持这个请求方法",
    )
}

/// 响应默认不许缓存（内容是私人邮件）；handler 自己声明了缓存策略的（图片代理的 `private`）保留。
/// 另记一行访问日志（只记路径，不记查询参数）。
async fn common_headers(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let started = Instant::now();
    let mut response = next.run(req).await;
    if !response.headers().contains_key(CACHE_CONTROL) {
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    log::debug!(
        "{method} {path} → {}（{} ms）",
        response.status().as_u16(),
        started.elapsed().as_millis()
    );
    response
}
