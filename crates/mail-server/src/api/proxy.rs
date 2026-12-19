//! `GET /v1/proxy/image?url=…`：远程图片代理。
//!
//! 用 mail-core `remote_fetch` 的服务器端严格模式（[`remote_fetch::fetch_image_strict`]）：
//! - 只允许 `http://` / `https://`；
//! - 不走系统代理（服务器上设置的 `HTTPS_PROXY` / `ALL_PROXY` 等一概不用），只直连解析并校验过的地址
//!   （防 DNS rebinding）；解析失败或解析不出地址一律拒绝；
//! - 主机名、字面量 IP、DNS 解析结果是回环、内网、链路本地 / 云元数据、CGNAT、`198.18.0.0/15`
//!   （桌面端为代理软件的 Fake-IP 放行，服务器上不放行），以及能借道访问内网的 IPv6 网段
//!   （IPv4 兼容地址、内嵌内网地址的 NAT64 / 6to4、Teredo 等）时拒绝；每一跳重定向都重新检查，
//!   禁止 HTTPS 降级到 HTTP；
//! - 只转发 `image/*`，单张上限 10 MB，整体超时 15 秒。
//!
//! 被安全策略拒绝返回 403，URL 本身无效返回 400，上游失败（不是图片、太大、超时、HTTP 错误、连不上）返回 502。
//! 403 和 502 只给笼统原因，不带上游的状态码、`Content-Type`、解析出的地址等细节（否则可以拿图片代理当
//! 内网探针），细节只写服务器日志（只记主机名，不记完整地址）。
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
/// 被安全策略拒绝时给客户端的说明。
const BLOCKED_MESSAGE: &str = "安全策略不允许服务器访问这个图片地址";
/// 上游失败时给客户端的说明。
const UPSTREAM_MESSAGE: &str = "服务器没能取到这张图片";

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
    if !allow_private && let Err(err) = remote_fetch::check_remote_url_strict(url) {
        return Err(if remote_fetch::is_blocked_target(&err) {
            blocked(url, &err)
        } else {
            // 地址本身不对（不是 http / https、格式错）：说明只来自客户端自己给的地址，照常返回。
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
        remote_fetch::fetch_image_strict(url, timeout, max_bytes).await
    };
    match fetched {
        Ok(resource) => image_response(resource),
        Err(err) if remote_fetch::is_blocked_target(&err) => Err(blocked(url, &err)),
        Err(err) => {
            log::info!("图片代理下载 {} 失败：{err:#}", host_of(url));
            Err(ApiError::upstream(UPSTREAM_MESSAGE))
        }
    }
}

/// 被安全策略拒绝：细节（解析出的地址等）只写日志。
fn blocked(url: &str, err: &anyhow::Error) -> ApiError {
    log::warn!("图片代理拒绝访问 {}：{err:#}", host_of(url));
    ApiError::forbidden(BLOCKED_MESSAGE)
}

/// 日志里只记主机名，不记路径和查询参数（可能带邮件里的跟踪参数）。
fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_else(|| "（无效地址）".to_owned())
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
