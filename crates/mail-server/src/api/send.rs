//! `POST /v1/send`：经服务器发信（设计文档 6.4）。请求体上限见 `MAX_SEND_BODY_BYTES`。
//!
//! 待实现（后续任务）：
//! - 必须带 `Idempotency-Key`（`IDEMPOTENCY_KEY_HEADER`），缺少时返回 400；
//! - 先 `auth.require_account(request.account)`；
//! - 用 `ServerDb::idempotency_begin` 去重（请求哈希取请求体的 SHA-256）：`Done` 直接返回当时的响应
//!   并置 `duplicate`；`InProgress` 返回 409；`Mismatch` 返回 409；
//! - 走 SMTP 发送，成功后按 `provider_auto_saves_sent` 决定是否追加到「已发送」，
//!   再 `idempotency_finish`；SMTP 明确失败（未投递）时 `idempotency_abort`，返回 `ApiError::upstream`。

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use mail_core::relay::proto::{SendRequest, SendResponse};

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, SendScope};

pub(super) async fn send(
    State(_state): State<AppState>,
    _auth: Authed<SendScope>,
    _headers: HeaderMap,
    ApiJson(_request): ApiJson<SendRequest>,
) -> ApiResult<Json<SendResponse>> {
    Err(ApiError::not_implemented("发信"))
}
