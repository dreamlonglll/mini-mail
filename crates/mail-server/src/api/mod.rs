//! HTTP 接口（`/v1`）：路由表、共享状态、鉴权与统一错误。
//!
//! 每个接口一个 handler，按主题放在子模块里；路由、鉴权、权限检查已经接好，
//! 后续任务直接往对应 handler 里填实现：
//!
//! | 方法与路径 | 权限 | handler | 状态 |
//! |---|---|---|---|
//! | `POST /v1/pair` | 配对码 | `pair::pair` | 已实现 |
//! | `GET /v1/info` | read | `info::info` | 已实现 |
//! | `GET /v1/accounts` | read | `accounts::list` | 已实现（同步状态暂恒为 idle） |
//! | `GET /v1/changes` | read | `changes::changes` | 501 |
//! | `POST /v1/messages/raw` | read | `messages::raw` | 501 |
//! | `POST /v1/folders/older` | read | `folders::older` | 501 |
//! | `POST /v1/search` | read | `search::search` | 501 |
//! | `GET /v1/proxy/image` | read | `proxy::image` | 501 |
//! | `POST /v1/ops` | write | `ops::ops` | 501 |
//! | `POST /v1/send` | send | `send::send` | 501 |
//! | `POST /v1/admin/accounts` | admin | `admin::import_accounts` | 501 |
//! | `DELETE /v1/admin/accounts/{id}` | admin | `admin::remove_account` | 501 |
//! | `GET /v1/admin/devices` | admin | `admin::list_devices` | 已实现 |
//! | `DELETE /v1/admin/devices/{id}` | admin | `admin::revoke_device` | 已实现 |

use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, post};
use mail_core::relay::proto::{endpoint, error_code};
use mail_core::sync::SyncEngine;

use crate::db::ServerDb;
use crate::paths::ServerPaths;
use crate::rate_limit::FailureLimiter;

mod accounts;
mod admin;
pub mod auth;
mod changes;
pub mod error;
mod folders;
mod info;
mod messages;
mod ops;
mod pair;
mod proxy;
mod search;
mod send;

pub use auth::{AdminScope, Authed, ClientIp, PeerAddr, ReadScope, SendScope, WriteScope};
pub use error::{ApiError, ApiJson, ApiPath, ApiQuery, ApiResult};

/// `POST /v1/send` 的请求体上限：原始邮件 Base64 后放在 JSON 里，按 25 MB 附件留足余量。
pub const MAX_SEND_BODY_BYTES: usize = 64 * 1024 * 1024;

/// 构造 [`AppState`] 所需的配置。
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub paths: ServerPaths,
    /// 显示给客户端的服务器名称。
    pub server_name: String,
    /// 是否信任 `X-Forwarded-For` / `X-Real-IP`：只在 `--plain-http` 放在反向代理后面时为真。
    pub trust_forwarded: bool,
}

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
    /// 配对码错误的限流。
    pub pair_limiter: FailureLimiter,
    /// 设备令牌错误的限流。
    pub auth_limiter: FailureLimiter,
    /// mail-core 同步引擎：服务器自己跑直连同步。由后续任务接入，当前不启动（`None`）。
    ///
    /// 注意 `SyncEngine` 自带 tokio 运行时，不能在异步上下文里析构；停止时先在阻塞线程里 `take()` 掉。
    pub sync: Mutex<Option<SyncEngine>>,
    db: Mutex<ServerDb>,
}

impl Deref for AppState {
    type Target = AppInner;

    fn deref(&self) -> &AppInner {
        &self.0
    }
}

impl AppState {
    pub fn new(config: AppConfig, db: ServerDb) -> anyhow::Result<AppState> {
        let server_epoch = db.server_epoch()?;
        Ok(AppState(Arc::new(AppInner {
            paths: config.paths,
            server_name: config.server_name,
            server_epoch,
            trust_forwarded: config.trust_forwarded,
            pair_limiter: FailureLimiter::default(),
            auth_limiter: FailureLimiter::default(),
            sync: Mutex::new(None),
            db: Mutex::new(db),
        })))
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
}

/// 完整的路由表。
pub fn router(state: AppState) -> Router {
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
        .route("/v1/admin/devices/{id}", delete(admin::revoke_device))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(middleware::from_fn(common_headers))
        .with_state(state)
}

async fn not_found() -> ApiError {
    ApiError::not_found("接口不存在")
}

async fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        error_code::METHOD_NOT_ALLOWED,
        "该接口不支持这个请求方法",
    )
}

/// 所有响应都不许缓存（内容是私人邮件），并记一行访问日志（只记路径，不记查询参数）。
async fn common_headers(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let started = Instant::now();
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    log::debug!(
        "{method} {path} → {}（{} ms）",
        response.status().as_u16(),
        started.elapsed().as_millis()
    );
    response
}
