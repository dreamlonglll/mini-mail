//! 鉴权：来源 IP、设备令牌校验、权限检查。
//!
//! handler 的参数里写 `auth: Authed<ReadScope>`（或 `WriteScope` / `SendScope` / `AdminScope`）即完成：
//! 解析 `Authorization: Bearer <令牌>` → 按哈希找未吊销的设备 → 更新 `last_seen_at` → 检查权限。
//! 只有令牌错误才按来源 IP 计入失败限流（有效令牌不受限流影响）；账户级的访问控制用
//! [`Authed::require_account`]。

use std::convert::Infallible;
use std::marker::PhantomData;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::serve::IncomingStream;
use mail_core::model::AccountId;
use mail_core::relay::proto::{DeviceInfo, Scope};
use tokio::net::TcpListener;

use super::{ApiError, ApiResult, AppState};
use crate::secret;
use crate::tls::TlsListener;

const INVALID_TOKEN_MESSAGE: &str = "设备令牌无效或已吊销，请重新配对";

/// TCP 连接的对端地址，经 `into_make_service_with_connect_info::<PeerAddr>()` 注入。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerAddr(pub SocketAddr);

impl Connected<IncomingStream<'_, TcpListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> PeerAddr {
        PeerAddr(*stream.remote_addr())
    }
}

impl Connected<IncomingStream<'_, TlsListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'_, TlsListener>) -> PeerAddr {
        PeerAddr(*stream.remote_addr())
    }
}

/// 请求的来源 IP（限流用）。
///
/// 直接对外时取 TCP 对端地址；`--plain-http` 放在反向代理后面时，取 `X-Forwarded-For`
/// 的最后一项（由紧邻的代理写入，前面的项客户端可以伪造），其次 `X-Real-IP`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientIp(pub IpAddr);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(ClientIp(client_ip(parts, state.trust_forwarded)))
    }
}

/// 计算请求的来源 IP，见 [`ClientIp`]。
pub fn client_ip(parts: &Parts, trust_forwarded: bool) -> IpAddr {
    if trust_forwarded && let Some(ip) = forwarded_ip(&parts.headers) {
        return ip;
    }
    match parts.extensions.get::<ConnectInfo<PeerAddr>>() {
        Some(ConnectInfo(PeerAddr(addr))) => addr.ip(),
        None => {
            log::debug!("请求缺少连接信息，来源 IP 记为 0.0.0.0");
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        }
    }
}

fn forwarded_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let last_forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .rfind(|item| !item.is_empty());
    last_forwarded
        .and_then(parse_ip)
        .or_else(|| headers.get("x-real-ip")?.to_str().ok().and_then(parse_ip))
}

/// 解析 `1.2.3.4`、`1.2.3.4:5678`、`::1`、`[::1]:5678` 几种写法。
fn parse_ip(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    text.parse::<IpAddr>()
        .ok()
        .or_else(|| text.parse::<SocketAddr>().ok().map(|addr| addr.ip()))
}

/// 某个接口要求的权限。
pub trait RequiredScope: Send + Sync + 'static {
    const SCOPE: Scope;
}

/// `read` 权限。
pub struct ReadScope;
/// `write` 权限。
pub struct WriteScope;
/// `send` 权限。
pub struct SendScope;
/// `admin` 权限。
pub struct AdminScope;

impl RequiredScope for ReadScope {
    const SCOPE: Scope = Scope::Read;
}
impl RequiredScope for WriteScope {
    const SCOPE: Scope = Scope::Write;
}
impl RequiredScope for SendScope {
    const SCOPE: Scope = Scope::Send;
}
impl RequiredScope for AdminScope {
    const SCOPE: Scope = Scope::Admin;
}

/// 通过鉴权且拥有权限 `S` 的设备。
pub struct Authed<S> {
    pub device: DeviceInfo,
    scope: PhantomData<fn() -> S>,
}

impl<S> Authed<S> {
    /// 设备无权访问该账户时返回 403。
    pub fn require_account(&self, account: AccountId) -> ApiResult<()> {
        if self.device.can_access_account(account) {
            Ok(())
        } else {
            Err(ApiError::forbidden(format!("该设备无权访问账户 {account}")))
        }
    }
}

impl<S: RequiredScope> FromRequestParts<AppState> for Authed<S> {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let device = authenticate(parts, state).await?;
        if !device.has_scope(S::SCOPE) {
            return Err(ApiError::forbidden(format!(
                "该设备没有「{}」权限",
                S::SCOPE
            )));
        }
        Ok(Authed {
            device,
            scope: PhantomData,
        })
    }
}

/// 校验 `Authorization: Bearer <令牌>`，返回对应的设备。
///
/// 先校验令牌，只有令牌不对才计入来源 IP 的失败限流，有效令牌一律放行：同一个出口 IP
/// （运营商 CGNAT、公司或学校网络）后面的正常设备，不会因为别人拿错令牌而被连带锁住。
/// 令牌是 256 bit 随机数，猜中不现实，这里的限流是让反复拿错令牌的客户端退避（429 + `Retry-After`），
/// 也免得日志刷屏。
async fn authenticate(parts: &Parts, state: &AppState) -> ApiResult<DeviceInfo> {
    let ip = client_ip(parts, state.trust_forwarded);
    let Some(token) = bearer_token(&parts.headers) else {
        return Err(ApiError::unauthorized(
            "缺少设备令牌（Authorization: Bearer …）",
        ));
    };
    let Some(token_hash) = secret::hash_device_token(token) else {
        return Err(reject_invalid_token(state, ip));
    };
    let now = crate::now_unix();
    match state
        .with_db(move |db| db.authenticate_device(&token_hash, now))
        .await?
    {
        Some(device) => Ok(device),
        None => Err(reject_invalid_token(state, ip)),
    }
}

/// 重新核对设备还没被吊销（会查库）：鉴权只在请求开始时做一次，挂得久的请求（长轮询）
/// 在下发内容之前用它再确认一次。已吊销或已删除时回 401，与令牌失效相同。
pub(super) async fn ensure_not_revoked(state: &AppState, device_id: &str) -> ApiResult<()> {
    let id = device_id.to_owned();
    let active = state
        .with_db(move |db| Ok(db.device(&id)?.is_some_and(|d| d.revoked_at.is_none())))
        .await?;
    if active {
        return Ok(());
    }
    log::info!("设备 {device_id} 已被吊销，结束它挂着的请求");
    Err(ApiError::unauthorized(INVALID_TOKEN_MESSAGE))
}

/// 令牌无效：给来源记一次失败。窗口内的失败此前已经用满时回 429，否则回 401。
fn reject_invalid_token(state: &AppState, ip: IpAddr) -> ApiError {
    match state.auth_limiter.record_failure(ip) {
        Some(wait) => {
            log::debug!("来自 {ip} 的无效设备令牌过多，回复 429");
            ApiError::rate_limited(wait)
        }
        None => {
            log::info!("拒绝来自 {ip} 的无效设备令牌");
            ApiError::unauthorized(INVALID_TOKEN_MESSAGE)
        }
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use axum::http::Request;

    use super::*;

    fn parts(headers: &[(&str, &str)], peer: Option<&str>) -> Parts {
        let mut builder = Request::builder().uri("/");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut req = builder.body(()).unwrap();
        if let Some(peer) = peer {
            req.extensions_mut()
                .insert(ConnectInfo(PeerAddr(peer.parse().unwrap())));
        }
        req.into_parts().0
    }

    #[test]
    fn client_ip_trusts_forwarded_headers_only_behind_proxy() {
        let behind_proxy = parts(
            &[
                ("x-forwarded-for", "10.0.0.1, 198.51.100.7"),
                ("x-forwarded-for", "203.0.113.9"),
            ],
            Some("127.0.0.1:40000"),
        );
        assert_eq!(
            client_ip(&behind_proxy, true),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(&behind_proxy, false),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );

        let real_ip = parts(&[("x-real-ip", "[2001:db8::1]:443")], Some("127.0.0.1:1"));
        assert_eq!(
            client_ip(&real_ip, true),
            "2001:db8::1".parse::<IpAddr>().unwrap()
        );

        let garbage = parts(&[("x-forwarded-for", "unknown")], Some("127.0.0.1:1"));
        assert_eq!(
            client_ip(&garbage, true),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(&parts(&[], None), false),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
    }

    #[test]
    fn bearer_token_parsing() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer_token(&headers), None);
        headers.insert(AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("abc"));
        headers.insert(AUTHORIZATION, "bearer   abc  ".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("abc"));
        headers.insert(AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
        headers.insert(AUTHORIZATION, "Bearer ".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
    }
}
