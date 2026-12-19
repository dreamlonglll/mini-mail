//! `POST /v1/messages/raw`：下载原始邮件（RFC822）。
//!
//! 待实现（后续任务）：
//! - 先 `auth.require_account(request.message.account)`；按账户 + 文件夹路径 + UIDVALIDITY + UID
//!   在服务器 `mail.db` 里找到邮件，UIDVALIDITY 不一致返回 `ApiError::uidvalidity_changed`，
//!   找不到返回 `ApiError::not_found`；
//! - 服务器有缓存直接返回，没有则现场从 IMAP 拉取；
//! - 响应体是原始邮件，`Content-Type: message/rfc822`（`RFC822_CONTENT_TYPE`），
//!   客户端声明 `Accept-Encoding: gzip` 时压缩。

use axum::extract::State;
use axum::response::Response;
use mail_core::relay::proto::RawMessageRequest;

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, ReadScope};

pub(super) async fn raw(
    State(_state): State<AppState>,
    _auth: Authed<ReadScope>,
    ApiJson(_request): ApiJson<RawMessageRequest>,
) -> ApiResult<Response> {
    Err(ApiError::not_implemented("原始邮件下载"))
}
