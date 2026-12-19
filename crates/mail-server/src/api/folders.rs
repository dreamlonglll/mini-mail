//! `POST /v1/folders/older`：回填更早的信头；不带 `before_uid` 时取最新的一页（首次同步用）。
//!
//! 待实现（后续任务）：
//! - 先 `auth.require_account(request.account)`；按文件夹路径找到文件夹；
//! - 带了 `uidvalidity` 且与服务器当前值不一致时返回 `ApiError::uidvalidity_changed`；
//! - 先查服务器本地库，不够再让同步引擎从 IMAP 回填；按 UID 从大到小返回
//!   不超过 `min(limit, MAX_OLDER_LIMIT)` 封，转成 `MessageSnapshot::from_summary`。

use axum::Json;
use axum::extract::State;
use mail_core::relay::proto::{OlderRequest, OlderResponse};

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, ReadScope};

pub(super) async fn older(
    State(_state): State<AppState>,
    _auth: Authed<ReadScope>,
    ApiJson(_request): ApiJson<OlderRequest>,
) -> ApiResult<Json<OlderResponse>> {
    Err(ApiError::not_implemented("回填信头"))
}
