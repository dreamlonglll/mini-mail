//! `GET /v1/proxy/image?url=…`：远程图片代理。
//!
//! 待实现（后续任务）：
//! - 只允许 http / https；解析出的地址是回环、内网、链路本地等非公网地址时拒绝（含重定向后的地址）；
//! - 只转发图片类型，限制大小与超时；可复用 mail-core 的 `remote_fetch`；
//! - 响应体是图片本身，`Content-Type` 取上游的图片类型。

use axum::extract::State;
use axum::response::Response;
use mail_core::relay::proto::ImageProxyQuery;

use super::{ApiError, ApiQuery, ApiResult, AppState, Authed, ReadScope};

pub(super) async fn image(
    State(_state): State<AppState>,
    _auth: Authed<ReadScope>,
    ApiQuery(_query): ApiQuery<ImageProxyQuery>,
) -> ApiResult<Response> {
    Err(ApiError::not_implemented("远程图片代理"))
}
