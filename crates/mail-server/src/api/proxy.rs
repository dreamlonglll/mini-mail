//! `GET /v1/proxy/image?url=…`：远程图片代理。
//!
//! 复用 mail-core `remote_fetch` 的安全策略（与桌面端加载远程图片同一套）：
//! - 只允许 `http://` / `https://`；
//! - 主机名、字面量 IP、DNS 解析结果是回环、内网、链路本地 / 云元数据、CGNAT 等非公网地址时拒绝，
//!   连接直接用校验过的地址（防 DNS rebinding）；每一跳重定向都重新检查，禁止 HTTPS 降级到 HTTP；
//! - 只转发 `image/*`，单张上限 10 MB，整体超时 15 秒。
//!
//! 被安全策略拒绝返回 403，URL 本身无效返回 400，上游失败（不是图片、太大、超时、HTTP 错误）返回 502。
//! 成功时原样带上上游的 `Content-Type`，并声明 `Cache-Control: private`（只许客户端自己缓存）、
//! `X-Content-Type-Options: nosniff` 与禁止执行任何内容的 CSP。

use axum::body::Body;
use axum::extract::State;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use mail_core::relay::proto::ImageProxyQuery;
use mail_core::remote_fetch::{self, FetchedResource};

use super::{ApiError, ApiQuery, ApiResult, AppState, Authed, ReadScope};

/// URL 长度上限。
const MAX_URL_LEN: usize = 8 * 1024;
/// 客户端可以把图片缓存一天。
const CACHE_POLICY: &str = "private, max-age=86400";

pub(super) async fn image(
    State(state): State<AppState>,
    _auth: Authed<ReadScope>,
    ApiQuery(query): ApiQuery<ImageProxyQuery>,
) -> ApiResult<Response> {
    let url = query.url.trim();
    if url.is_empty() {
        return Err(ApiError::bad_request("缺少图片地址"));
    }
    if url.len() > MAX_URL_LEN {
        return Err(ApiError::bad_request("图片地址太长"));
    }
    let allow_private = state.options.image_proxy_allow_private_net;
    if !allow_private && let Err(err) = remote_fetch::check_remote_url(url) {
        return Err(if remote_fetch::is_blocked_target(&err) {
            ApiError::forbidden(format!("{err:#}"))
        } else {
            ApiError::bad_request(format!("{err:#}"))
        });
    }

    let _permit = state
        .proxy_permits
        .acquire()
        .await
        .map_err(ApiError::internal)?;
    let timeout = state.options.image_proxy_timeout;
    let max_bytes = state.options.image_proxy_max_bytes;
    let fetched = if allow_private {
        remote_fetch::fetch_image_allowing_private_net_for_tests(url, timeout, max_bytes).await
    } else {
        remote_fetch::fetch_image(url, timeout, max_bytes).await
    };
    match fetched {
        Ok(resource) => image_response(resource),
        Err(err) if remote_fetch::is_blocked_target(&err) => {
            Err(ApiError::forbidden(format!("{err:#}")))
        }
        Err(err) => Err(ApiError::upstream(format!("下载远程图片失败：{err:#}"))),
    }
}

fn image_response(resource: FetchedResource) -> ApiResult<Response> {
    let content_type = resource
        .content_type
        .as_deref()
        .and_then(|value| HeaderValue::from_str(value).ok())
        .unwrap_or_else(|| HeaderValue::from_static("application/octet-stream"));
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(CACHE_CONTROL, CACHE_POLICY)
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox")
        .body(Body::from(resource.body))
        .map_err(ApiError::internal)
}
