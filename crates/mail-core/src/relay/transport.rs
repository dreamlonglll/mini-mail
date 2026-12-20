//! 访问邮件中转服务（mail-server）的 HTTPS 传输层。
//!
//! - 基于内部 `http_client`（HTTP/1.1，遵守 `HTTPS_PROXY` 等环境变量与 Windows 系统代理，可按实例关闭代理）；
//! - 服务器只有 IP、使用自签名证书时，按配对链接里的指纹固定校验（[`pinned_tls_config`]），
//!   有域名时按公共 CA 正常校验；
//! - 统一附加 `Authorization: Bearer <设备令牌>` 与 `Accept`，把 HTTP 状态码和服务器错误体
//!   `{"error":{"code":"…","message":"…"}}` 映射为 [`RelayError`]，供同步引擎区分「退避重试」与「停下来等用户处理」。
//!
//! 这里只管传输，各接口的数据结构由调用方决定（本模块不依赖 `relay::proto`）。

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rustls::{CertificateError, ClientConfig};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::http_client::{self, HttpError, HttpRequest, HttpResponse};
use crate::relay::pair_link::normalize_base_url;
use crate::tls::{CertPin, find_cert_pin_mismatch, find_tls_error, pinned_tls_config};

/// JSON 响应的大小上限：变更流每页最多几百条信头，账户列表更小，远低于此值。
pub const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
/// 引用服务器错误信息时最多保留的字符数，防止异常响应撑爆界面提示。
const MAX_ERROR_MESSAGE_CHARS: usize = 300;

/// 访问邮件服务器的错误。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RelayError {
    /// 401：设备令牌无效或已被吊销，需要重新配对。
    #[error("设备令牌无效或已被吊销，请重新配对")]
    Unauthorized,
    /// 403：设备令牌没有执行该操作的权限。
    #[error("没有权限执行此操作")]
    Forbidden,
    /// 404：接口或对象在服务器上不存在。
    #[error("请求的内容在服务器上不存在")]
    NotFound,
    /// 410：资源已失效。注意变更流游标过期、epoch 不一致**不走 410**，而是 200 + `ChangeBatch.reset = true`；
    /// mail-server 当前不返回 410，这里只为兼容将来的接口保留。
    #[error("服务器上的数据已失效，需要重新同步")]
    Gone,
    /// 429：请求过于频繁；`retry_after` 取自 `Retry-After` 响应头（秒数形式）。
    #[error("请求过于频繁，请稍后再试")]
    RateLimited { retry_after: Option<Duration> },
    /// 其他非 2xx 状态。`code`、`message` 取自服务器错误体；错误体解析不出时 `code` 为空串。
    #[error("服务器返回错误（HTTP {status}）：{message}")]
    Server {
        status: u16,
        code: String,
        message: String,
    },
    /// 服务器证书指纹与配对时记录的不一致：服务器换了证书，或连接被中间人劫持。
    #[error("服务器证书已变化，与配对时记录的指纹不一致")]
    CertPinMismatch { expected: CertPin, actual: CertPin },
    /// 未固定指纹时，服务器证书没有通过公共 CA 校验（自签名、与地址不符、已过期等）。
    #[error("服务器证书校验失败：{0}")]
    CertUntrusted(String),
    /// 请求超过调用方给定的时限。
    #[error("连接邮件服务器超时")]
    Timeout,
    /// 响应体超过调用方给定的大小上限。
    #[error("服务器返回的数据超过大小上限（{limit} 字节）")]
    TooLarge { limit: usize },
    /// 连接失败、TLS 握手失败、连接中断等网络错误。`kind` 是细分类别（界面据此给出不同提示），
    /// `detail` 是底层原因（含 os error 等），只适合放进详情或日志。
    #[error("无法连接邮件服务器：{detail}")]
    Network {
        kind: NetworkErrorKind,
        detail: String,
    },
    /// 2xx 响应体不是预期的 JSON 结构。
    #[error("无法解析服务器响应：{0}")]
    Decode(String),
    /// 本地参数无效（服务器地址、接口路径、请求体序列化、令牌格式等），重试无用。
    #[error("{0}")]
    Invalid(String),
}

impl RelayError {
    /// 是否值得退避后自动重试。
    ///
    /// 网络错误、超时、限流和 5xx（以及 408）可以重试；令牌失效、权限不足、证书问题、
    /// 数据失效、解析失败等重试也不会好，同步引擎应停下来提示用户或走专门的恢复流程。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network { .. } | Self::Timeout | Self::RateLimited { .. } => true,
            Self::Server { status, .. } => *status >= 500 || *status == 408,
            Self::Unauthorized
            | Self::Forbidden
            | Self::NotFound
            | Self::Gone
            | Self::CertPinMismatch { .. }
            | Self::CertUntrusted(_)
            | Self::TooLarge { .. }
            | Self::Decode(_)
            | Self::Invalid(_) => false,
        }
    }

    /// 网络错误（[`RelayError::Network`]），测试和调用方构造错误时用。
    pub fn network(kind: NetworkErrorKind, detail: impl Into<String>) -> Self {
        Self::Network {
            kind,
            detail: detail.into(),
        }
    }
}

/// 网络错误的细分类别：连不上的原因不同，给用户的提示也不同（见 [`crate::relay::error_text`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkErrorKind {
    /// 连接被拒绝：服务器没有运行，或端口没有开放。
    Refused,
    /// 连接被重置或中途断开（含 TLS 握手时被断开）：服务器停了、正在重启，或中间的网络设备掐断了连接。
    Reset,
    /// 域名解析失败。
    Dns,
    /// 本机网络不通，或到服务器的路由不通。
    Unreachable,
    /// 其他网络错误（响应不完整、代理隧道失败等）。
    Other,
}

impl NetworkErrorKind {
    /// 按错误链里的 `std::io::Error` 归类；找不到能归类的就是 [`NetworkErrorKind::Other`]。
    pub(crate) fn classify(err: &anyhow::Error) -> NetworkErrorKind {
        use std::io::ErrorKind;
        for cause in err.chain() {
            let Some(io) = cause.downcast_ref::<std::io::Error>() else {
                continue;
            };
            if is_dns_failure(io) {
                return NetworkErrorKind::Dns;
            }
            match io.kind() {
                ErrorKind::ConnectionRefused => return NetworkErrorKind::Refused,
                ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                // TLS 握手时对方直接关掉连接（tokio-rustls 报 EOF）。
                | ErrorKind::UnexpectedEof => return NetworkErrorKind::Reset,
                ErrorKind::HostUnreachable
                | ErrorKind::NetworkUnreachable
                | ErrorKind::NetworkDown
                | ErrorKind::AddrNotAvailable => return NetworkErrorKind::Unreachable,
                _ => {}
            }
        }
        NetworkErrorKind::Other
    }
}

/// 域名解析失败：Windows 上 `getaddrinfo` 返回 WSAHOST_NOT_FOUND 等错误码（11001–11004）；
/// Unix（含 Android）上标准库把它报成「failed to lookup address information: …」，没有专门的 `ErrorKind`。
fn is_dns_failure(io: &std::io::Error) -> bool {
    if cfg!(windows) && matches!(io.raw_os_error(), Some(11001..=11004)) {
        return true;
    }
    io.to_string()
        .starts_with("failed to lookup address information")
}

/// 一台邮件服务器的传输层：服务器地址、可选的证书指纹和设备令牌。
///
/// 克隆开销很小（TLS 配置共享），可以在各个任务间按需克隆。
#[derive(Clone)]
pub struct RelayTransport {
    base_url: String,
    pin: Option<CertPin>,
    token: Option<String>,
    /// 按指纹生成的 TLS 配置；`None` 时走全局共享配置（公共 CA 校验）。构造时生成一次，
    /// 之后各请求共用，TLS 会话也能复用。
    tls: Option<Arc<ClientConfig>>,
    bypass_proxy: bool,
}

impl RelayTransport {
    /// 创建传输层。
    ///
    /// `base_url` 形如 `https://1.2.3.4:8443`，按 [`normalize_base_url`] 校验并规范化；
    /// `pin` 为 `Some` 时只认该指纹的证书，否则按公共 CA 校验；`token` 为设备令牌，配对前可以为 `None`。
    pub fn new(
        base_url: &str,
        pin: Option<CertPin>,
        token: Option<String>,
    ) -> Result<Self, RelayError> {
        let base_url =
            normalize_base_url(base_url).map_err(|e| RelayError::Invalid(e.to_string()))?;
        let tls = pin
            .as_ref()
            .map(pinned_tls_config)
            .transpose()
            .map_err(|e| RelayError::Invalid(format!("{e:#}")))?;
        Ok(Self {
            base_url,
            pin,
            token,
            tls,
            bypass_proxy: false,
        })
    }

    /// 设置是否绕过代理（忽略环境变量与系统代理，直接连服务器）。默认遵守代理设置；
    /// 回环地址本来就不走代理，本开关主要供测试和「服务器在局域网内」的场景使用。
    pub fn bypass_proxy(mut self, bypass: bool) -> Self {
        self.bypass_proxy = bypass;
        self
    }

    /// 规范化后的服务器地址（末尾不带 `/`）。
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 固定的证书指纹。
    pub fn pin(&self) -> Option<CertPin> {
        self.pin
    }

    /// 当前设备令牌。
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// 更换设备令牌（例如配对成功后写入，或令牌吊销后清空）。
    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    /// `GET` 一个 JSON 接口。`query` 按 URL 编码追加到路径后；长轮询把 `timeout` 设得比 `wait` 长十几秒即可。
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<T, RelayError> {
        self.request_json::<(), T>("GET", path, query, &[], None, timeout)
            .await
    }

    /// `POST` JSON 请求体并解析 JSON 响应。
    pub async fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        timeout: Duration,
    ) -> Result<T, RelayError> {
        self.request_json("POST", path, &[], &[], Some(body), timeout)
            .await
    }

    /// 通用 JSON 请求：可指定方法、查询参数、附加请求头（例如发信的 `Idempotency-Key`）和可选的 JSON 请求体。
    ///
    /// 2xx 的空响应体按 JSON `null` 解析，因此 `T` 可以是 `()` 或 `Option<_>`。
    pub async fn request_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Option<&B>,
        timeout: Duration,
    ) -> Result<T, RelayError> {
        let body = body.map(encode_json).transpose()?;
        let resp = self
            .execute(Call {
                method,
                path,
                query,
                headers,
                body,
                accept: "application/json",
                timeout,
                max_bytes: MAX_JSON_BYTES,
            })
            .await?;
        decode_json(&resp.body)
    }

    /// `POST` JSON 请求体，返回原始字节（下载原始邮件用）；响应体超过 `max_bytes` 时返回 [`RelayError::TooLarge`]。
    pub async fn post_json_for_bytes<B: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &B,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RelayError> {
        let body = encode_json(body)?;
        let resp = self
            .execute(Call {
                method: "POST",
                path,
                query: &[],
                headers: &[],
                body: Some(body),
                accept: "*/*",
                timeout,
                max_bytes,
            })
            .await?;
        Ok(resp.body)
    }

    /// `GET` 原始字节（图片代理用）；响应体超过 `max_bytes` 时返回 [`RelayError::TooLarge`]。
    pub async fn get_bytes(
        &self,
        path: &str,
        query: &[(&str, &str)],
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RelayError> {
        let resp = self
            .execute(Call {
                method: "GET",
                path,
                query,
                headers: &[],
                body: None,
                accept: "*/*",
                timeout,
                max_bytes,
            })
            .await?;
        Ok(resp.body)
    }

    /// 发出请求并检查状态码：2xx 返回响应，其余映射为 [`RelayError`]。
    async fn execute(&self, call: Call<'_>) -> Result<HttpResponse, RelayError> {
        let url = self.endpoint(call.path, call.query)?;
        let mut req = HttpRequest::new(call.method, url).header("Accept", call.accept);
        req.timeout = call.timeout;
        req.max_body_bytes = call.max_bytes;
        // 接口本身不会重定向；跟随重定向会把令牌带到别的地址，也绕开了指纹固定。
        req.follow_redirects = false;
        req.tls_config = self.tls.clone();
        req.bypass_proxy = self.bypass_proxy;
        if let Some(token) = self.token.as_deref() {
            if token.is_empty() || token.bytes().any(|b| b.is_ascii_control() || b == b' ') {
                return Err(RelayError::Invalid("设备令牌格式无效，请重新配对".into()));
            }
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        for (name, value) in call.headers {
            req = req.header(*name, *value);
        }
        if let Some(body) = call.body {
            req = req.header("Content-Type", "application/json").body(body);
        }

        let resp = http_client::send(req)
            .await
            .map_err(|err| map_send_error(&err, call.max_bytes))?;
        if (200..300).contains(&resp.status) {
            Ok(resp)
        } else {
            Err(status_error(&resp))
        }
    }

    /// 拼出完整地址：`base_url` + `path`，再追加 URL 编码后的查询参数。
    fn endpoint(&self, path: &str, query: &[(&str, &str)]) -> Result<String, RelayError> {
        if !path.starts_with('/') {
            return Err(RelayError::Invalid(format!(
                "接口路径必须以 / 开头：{path}"
            )));
        }
        let mut url = Url::parse(&format!("{}{path}", self.base_url))
            .map_err(|_| RelayError::Invalid(format!("接口地址无效：{path}")))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url.into())
    }
}

impl fmt::Debug for RelayTransport {
    /// 设备令牌是凭据，调试输出里隐去。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayTransport")
            .field("base_url", &self.base_url)
            .field("pin", &self.pin)
            .field("token", &self.token.as_ref().map(|_| "<已隐藏>"))
            .field("bypass_proxy", &self.bypass_proxy)
            .finish()
    }
}

/// 一次请求的参数。
struct Call<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a [(&'a str, &'a str)],
    headers: &'a [(&'a str, &'a str)],
    body: Option<Vec<u8>>,
    accept: &'a str,
    timeout: Duration,
    max_bytes: usize,
}

/// 服务器错误体 `{"error":{"code":"…","message":"…"}}`；只取本模块需要的字段，不依赖接口定义。
#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

fn encode_json<B: Serialize + ?Sized>(body: &B) -> Result<Vec<u8>, RelayError> {
    serde_json::to_vec(body)
        .map_err(|e| RelayError::Invalid(format!("请求内容无法编码为 JSON：{e}")))
}

fn decode_json<T: DeserializeOwned>(body: &[u8]) -> Result<T, RelayError> {
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        b"null".as_slice()
    } else {
        body
    };
    serde_json::from_slice(body).map_err(|e| RelayError::Decode(e.to_string()))
}

/// 把 `http_client` 的错误归类：指纹不符、超时、超出大小、证书不受信任，其余算网络错误（再按 io 错误细分）。
fn map_send_error(err: &anyhow::Error, max_bytes: usize) -> RelayError {
    if let Some(mismatch) = find_cert_pin_mismatch(err) {
        return RelayError::CertPinMismatch {
            expected: mismatch.expected,
            actual: mismatch.actual,
        };
    }
    match HttpError::find(err) {
        Some(HttpError::Timeout) => return RelayError::Timeout,
        Some(HttpError::BodyTooLarge(_)) => return RelayError::TooLarge { limit: max_bytes },
        None => {}
    }
    if let Some(rustls::Error::InvalidCertificate(cert_err)) = find_tls_error(err) {
        return RelayError::CertUntrusted(describe_cert_error(cert_err));
    }
    RelayError::Network {
        kind: NetworkErrorKind::classify(err),
        detail: format!("{err:#}"),
    }
}

fn describe_cert_error(err: &CertificateError) -> String {
    match err {
        CertificateError::UnknownIssuer => {
            "证书不是由受信任的机构签发；自签名证书请使用带指纹（pin）的配对链接".into()
        }
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "证书与服务器地址不符".into()
        }
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => "证书已过期".into(),
        other => other.to_string(),
    }
}

/// 非 2xx 状态映射为错误。
fn status_error(resp: &HttpResponse) -> RelayError {
    let status = resp.status;
    let detail = serde_json::from_slice::<ErrorEnvelope>(&resp.body)
        .ok()
        .map(|envelope| envelope.error);
    if let Some(detail) = &detail {
        log::debug!(
            "邮件服务器返回 HTTP {status}：{} {}",
            detail.code,
            detail.message
        );
    }
    match status {
        401 => RelayError::Unauthorized,
        403 => RelayError::Forbidden,
        404 => RelayError::NotFound,
        410 => RelayError::Gone,
        429 => RelayError::RateLimited {
            retry_after: resp
                .header("retry-after")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs),
        },
        _ => {
            let (code, message) = match detail {
                Some(detail) => (detail.code, truncate_chars(detail.message.trim())),
                None => (String::new(), String::new()),
            };
            let message = if message.is_empty() {
                format!("服务器返回 HTTP {status}")
            } else {
                message
            };
            RelayError::Server {
                status,
                code,
                message,
            }
        }
    }
}

fn truncate_chars(text: &str) -> String {
    match text.char_indices().nth(MAX_ERROR_MESSAGE_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Mutex;

    use rustls::ServerConfig;
    use rustls_pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use serde_json::json;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(10);

    /// 测试服务器收到的请求。
    #[derive(Clone, Debug)]
    struct Received {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Received {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    /// 测试服务器的应答。
    struct Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        delay: Duration,
    }

    impl Reply {
        fn json(status: u16, value: serde_json::Value) -> Self {
            Self::bytes(status, serde_json::to_vec(&value).unwrap())
                .header("Content-Type", "application/json")
        }

        fn bytes(status: u16, body: Vec<u8>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body,
                delay: Duration::ZERO,
            }
        }

        fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_owned(), value.to_owned()));
            self
        }

        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn encode(&self) -> Vec<u8> {
            let mut head = format!(
                "HTTP/1.1 {} Test\r\nContent-Length: {}\r\nConnection: close\r\n",
                self.status,
                self.body.len()
            );
            for (k, v) in &self.headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            let mut out = head.into_bytes();
            out.extend_from_slice(&self.body);
            out
        }
    }

    /// 在 127.0.0.1 上起的 TLS 测试服务器：证书由 rcgen 现场生成（自签名，SAN 含 127.0.0.1）。
    struct TestServer {
        addr: SocketAddr,
        pin: CertPin,
        received: Arc<Mutex<Vec<Received>>>,
    }

    impl TestServer {
        async fn start<F>(handler: F) -> Self
        where
            F: Fn(&Received) -> Reply + Send + Sync + 'static,
        {
            let certified = rcgen::generate_simple_self_signed(vec![
                "127.0.0.1".to_owned(),
                "localhost".to_owned(),
            ])
            .unwrap();
            let cert = certified.cert.der().clone();
            let pin = CertPin::of_der(cert.as_ref());
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                certified.signing_key.serialize_der(),
            ));
            let config = ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
            let acceptor = TlsAcceptor::from(Arc::new(config));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handler = Arc::new(handler);
            let received = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&received);
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let acceptor = acceptor.clone();
                    let handler = Arc::clone(&handler);
                    let log = Arc::clone(&log);
                    tokio::spawn(async move {
                        // 指纹不符或 CA 校验失败时客户端会中止握手，直接放弃这条连接。
                        let Ok(mut tls) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let Some(req) = read_request(&mut tls).await else {
                            return;
                        };
                        log.lock().unwrap().push(req.clone());
                        let reply = handler(&req);
                        tokio::time::sleep(reply.delay).await;
                        let _ = tls.write_all(&reply.encode()).await;
                        let _ = tls.shutdown().await;
                    });
                }
            });
            Self {
                addr,
                pin,
                received,
            }
        }

        fn url(&self) -> String {
            format!("https://{}", self.addr)
        }

        /// 固定正确指纹、带令牌、不走代理的传输层。
        fn transport(&self) -> RelayTransport {
            RelayTransport::new(&self.url(), Some(self.pin), Some("tok-123".into()))
                .unwrap()
                .bypass_proxy(true)
        }

        fn last_request(&self) -> Received {
            self.received.lock().unwrap().last().cloned().unwrap()
        }
    }

    async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Received> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut request_line = lines.next()?.split(' ');
        let method = request_line.next()?.to_owned();
        let target = request_line.next()?.to_owned();
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect();
        let len = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = buf[head_end..].to_vec();
        while body.len() < len {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(len);
        Some(Received {
            method,
            target,
            headers,
            body,
        })
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Info {
        name: String,
        version: u32,
    }

    #[tokio::test]
    async fn pinned_get_json_sends_bearer_and_headers() {
        let server =
            TestServer::start(|_| Reply::json(200, json!({"name": "我的服务器", "version": 3})))
                .await;
        let info: Info = server
            .transport()
            .get_json("/v1/changes", &[("since", "5"), ("wait", "55")], TIMEOUT)
            .await
            .unwrap();
        assert_eq!(
            info,
            Info {
                name: "我的服务器".into(),
                version: 3
            }
        );

        let req = server.last_request();
        assert_eq!(req.method, "GET");
        assert_eq!(req.target, "/v1/changes?since=5&wait=55");
        assert_eq!(req.header("authorization"), Some("Bearer tok-123"));
        assert_eq!(req.header("accept"), Some("application/json"));
        assert_eq!(
            req.header("user-agent"),
            Some(concat!("mini-mail/", env!("CARGO_PKG_VERSION")))
        );
    }

    #[tokio::test]
    async fn post_json_round_trip_and_no_token() {
        // 原样回显请求体
        let server = TestServer::start(|req| {
            Reply::bytes(200, req.body.clone()).header("Content-Type", "application/json")
        })
        .await;
        let sent = Info {
            name: "带 \"引号\" 与中文".into(),
            version: 7,
        };
        let mut transport = server.transport();
        transport.set_token(None);
        let echoed: Info = transport
            .post_json("/v1/echo", &sent, TIMEOUT)
            .await
            .unwrap();
        assert_eq!(echoed, sent);

        let req = server.last_request();
        assert_eq!(req.method, "POST");
        assert_eq!(req.header("content-type"), Some("application/json"));
        assert_eq!(req.header("authorization"), None);
        assert_eq!(serde_json::from_slice::<Info>(&req.body).unwrap(), sent);

        // 附加请求头、空响应体按 null 解析为 ()
        let server = TestServer::start(|_| Reply::bytes(204, Vec::new())).await;
        server
            .transport()
            .request_json::<_, ()>(
                "POST",
                "/v1/send",
                &[],
                &[("Idempotency-Key", "key-1")],
                Some(&json!({"raw": "x"})),
                TIMEOUT,
            )
            .await
            .unwrap();
        assert_eq!(
            server.last_request().header("idempotency-key"),
            Some("key-1")
        );
    }

    #[tokio::test]
    async fn wrong_pin_reports_mismatch() {
        let server = TestServer::start(|_| Reply::json(200, json!({}))).await;
        let wrong = CertPin::from_sha256([0xAB; 32]);
        let transport = RelayTransport::new(&server.url(), Some(wrong), None)
            .unwrap()
            .bypass_proxy(true);
        let err = transport
            .get_json::<serde_json::Value>("/v1/info", &[], TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            RelayError::CertPinMismatch {
                expected: wrong,
                actual: server.pin,
            }
        );
        assert!(!err.is_retryable());
        assert!(server.received.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unpinned_self_signed_fails_ca_validation() {
        let server = TestServer::start(|_| Reply::json(200, json!({}))).await;
        let transport = RelayTransport::new(&server.url(), None, None)
            .unwrap()
            .bypass_proxy(true);
        let err = transport
            .get_json::<serde_json::Value>("/v1/info", &[], TIMEOUT)
            .await
            .unwrap_err();
        assert!(matches!(err, RelayError::CertUntrusted(_)), "{err:?}");
        assert!(!err.is_retryable());
        assert!(server.received.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn status_codes_map_to_errors() {
        let server = TestServer::start(|req| {
            let status = req.target.trim_start_matches('/').parse::<u16>().unwrap();
            match status {
                502 => Reply::bytes(502, b"<html>Bad Gateway</html>".to_vec()),
                _ => {
                    let reply = Reply::json(
                        status,
                        json!({"error": {"code": format!("e{status}"), "message": format!("错误 {status}")}}),
                    );
                    if status == 429 {
                        reply.header("Retry-After", "7")
                    } else {
                        reply
                    }
                }
            }
        })
        .await;
        let transport = server.transport();
        let call = |path: &'static str| {
            let transport = transport.clone();
            async move {
                transport
                    .get_json::<serde_json::Value>(path, &[], TIMEOUT)
                    .await
                    .unwrap_err()
            }
        };

        assert_eq!(call("/401").await, RelayError::Unauthorized);
        assert_eq!(call("/403").await, RelayError::Forbidden);
        assert_eq!(call("/404").await, RelayError::NotFound);
        assert_eq!(call("/410").await, RelayError::Gone);
        let limited = call("/429").await;
        assert_eq!(
            limited,
            RelayError::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            }
        );
        let server_err = call("/500").await;
        assert_eq!(
            server_err,
            RelayError::Server {
                status: 500,
                code: "e500".into(),
                message: "错误 500".into(),
            }
        );
        assert_eq!(
            server_err.to_string(),
            "服务器返回错误（HTTP 500）：错误 500"
        );
        let bad_request = call("/400").await;
        assert_eq!(
            bad_request,
            RelayError::Server {
                status: 400,
                code: "e400".into(),
                message: "错误 400".into(),
            }
        );
        let gateway = call("/502").await;
        assert_eq!(
            gateway,
            RelayError::Server {
                status: 502,
                code: String::new(),
                message: "服务器返回 HTTP 502".into(),
            }
        );

        assert!(limited.is_retryable());
        assert!(server_err.is_retryable());
        assert!(gateway.is_retryable());
        assert!(!bad_request.is_retryable());
        for stop in [
            RelayError::Unauthorized,
            RelayError::Forbidden,
            RelayError::NotFound,
            RelayError::Gone,
        ] {
            assert!(!stop.is_retryable(), "{stop:?}");
        }
    }

    #[tokio::test]
    async fn decode_error_for_unexpected_body() {
        let server = TestServer::start(|_| Reply::bytes(200, b"not json".to_vec())).await;
        let err = server
            .transport()
            .get_json::<Info>("/v1/info", &[], TIMEOUT)
            .await
            .unwrap_err();
        assert!(matches!(err, RelayError::Decode(_)), "{err:?}");
        assert!(!err.is_retryable());
    }

    #[tokio::test]
    async fn timeout_applies() {
        let server = TestServer::start(|_| {
            Reply::json(200, json!({"name": "慢", "version": 1})).delayed(Duration::from_secs(2))
        })
        .await;
        let transport = server.transport();
        let err = transport
            .get_json::<Info>("/v1/changes", &[], Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err, RelayError::Timeout);
        assert!(err.is_retryable());

        let info: Info = transport
            .get_json("/v1/changes", &[], Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(info.name, "慢");
    }

    #[tokio::test]
    async fn byte_downloads_respect_limit() {
        let payload: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let body = payload.clone();
        let server = TestServer::start(move |_| Reply::bytes(200, body.clone())).await;
        let transport = server.transport();

        let raw = transport
            .post_json_for_bytes("/v1/messages/raw", &json!({"uid": 1}), TIMEOUT, 2000)
            .await
            .unwrap();
        assert_eq!(raw, payload);
        let req = server.last_request();
        assert_eq!(req.method, "POST");
        assert_eq!(req.header("authorization"), Some("Bearer tok-123"));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&req.body).unwrap(),
            json!({"uid": 1})
        );

        let err = transport
            .post_json_for_bytes("/v1/messages/raw", &json!({"uid": 1}), TIMEOUT, 100)
            .await
            .unwrap_err();
        assert_eq!(err, RelayError::TooLarge { limit: 100 });
        assert!(!err.is_retryable());

        let image = transport
            .get_bytes(
                "/v1/proxy/image",
                &[("url", "https://img.example.com/a b.png?x=1&y=2")],
                TIMEOUT,
                1000,
            )
            .await
            .unwrap();
        assert_eq!(image, payload);
        assert_eq!(
            server.last_request().target,
            "/v1/proxy/image?url=https%3A%2F%2Fimg.example.com%2Fa+b.png%3Fx%3D1%26y%3D2"
        );
        let err = transport
            .get_bytes("/v1/proxy/image", &[], TIMEOUT, 999)
            .await
            .unwrap_err();
        assert_eq!(err, RelayError::TooLarge { limit: 999 });
    }

    #[tokio::test]
    async fn connection_refused_is_retryable_network_error() {
        // 先占一个端口再释放，确保没有服务在听
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let transport = RelayTransport::new(&format!("https://127.0.0.1:{port}"), None, None)
            .unwrap()
            .bypass_proxy(true);
        let err = transport
            .get_json::<serde_json::Value>("/v1/info", &[], TIMEOUT)
            .await
            .unwrap_err();
        // 多数环境下连没人监听的端口会被直接拒绝（Refused）；但 WSL 的 consomme / 镜像网络模式下，
        // TCP 会先被本机网络栈接受、随即关闭，表现为连接被重置（Reset）。两种都是「连不上」，都应可重试。
        assert!(
            matches!(
                err,
                RelayError::Network {
                    kind: NetworkErrorKind::Refused | NetworkErrorKind::Reset,
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(err.is_retryable());
    }

    /// e2e 里停掉服务器后的情形：端口还有人接（例如 WSL 的端口转发），但握手时连接被关掉或重置。
    #[tokio::test]
    async fn connection_dropped_during_handshake_is_reset() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                drop(tcp);
            }
        });
        let transport = RelayTransport::new(&format!("https://{addr}"), None, None)
            .unwrap()
            .bypass_proxy(true);
        let err = transport
            .get_json::<serde_json::Value>("/v1/info", &[], TIMEOUT)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                RelayError::Network {
                    kind: NetworkErrorKind::Reset,
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(err.is_retryable());
    }

    #[test]
    fn network_errors_are_classified_by_io_kind() {
        use std::io::{Error, ErrorKind};
        let classify = |io: Error, context: &'static str| {
            NetworkErrorKind::classify(&anyhow::Error::new(io).context(context))
        };
        assert_eq!(
            classify(
                Error::from(ErrorKind::ConnectionRefused),
                "无法连接服务器 a:1"
            ),
            NetworkErrorKind::Refused
        );
        assert_eq!(
            classify(Error::from(ErrorKind::ConnectionReset), "TLS 握手失败"),
            NetworkErrorKind::Reset
        );
        assert_eq!(
            classify(Error::from(ErrorKind::UnexpectedEof), "TLS 握手失败"),
            NetworkErrorKind::Reset
        );
        assert_eq!(
            classify(
                Error::from(ErrorKind::NetworkUnreachable),
                "无法连接服务器 a:1"
            ),
            NetworkErrorKind::Unreachable
        );
        assert_eq!(
            classify(
                Error::other("failed to lookup address information: Name or service not known"),
                "无法连接服务器 nowhere.invalid:443"
            ),
            NetworkErrorKind::Dns
        );
        if cfg!(windows) {
            // WSAHOST_NOT_FOUND：「不知道这样的主机。」
            assert_eq!(
                classify(Error::from_raw_os_error(11001), "无法连接服务器 a:1"),
                NetworkErrorKind::Dns
            );
        }
        assert_eq!(
            NetworkErrorKind::classify(&anyhow::anyhow!("服务器返回了不完整的 HTTP 响应")),
            NetworkErrorKind::Other
        );
    }

    #[test]
    fn new_validates_url_and_debug_hides_token() {
        let transport = RelayTransport::new(
            "https://Mail.Example.com/",
            None,
            Some("secret-token".into()),
        )
        .unwrap();
        assert_eq!(transport.base_url(), "https://mail.example.com");
        assert_eq!(transport.token(), Some("secret-token"));
        let debug = format!("{transport:?}");
        assert!(!debug.contains("secret-token"), "{debug}");

        let err = RelayTransport::new("http://1.2.3.4:8443", None, None).unwrap_err();
        assert!(matches!(err, RelayError::Invalid(_)), "{err:?}");
        assert!(RelayTransport::new("http://127.0.0.1:8080", None, None).is_ok());
    }

    #[tokio::test]
    async fn invalid_path_and_token_are_rejected_locally() {
        let transport = RelayTransport::new("https://127.0.0.1:1", None, Some("bad token".into()))
            .unwrap()
            .bypass_proxy(true);
        let err = transport
            .get_json::<serde_json::Value>("v1/info", &[], TIMEOUT)
            .await
            .unwrap_err();
        assert!(matches!(err, RelayError::Invalid(_)), "{err:?}");
        let err = transport
            .get_json::<serde_json::Value>("/v1/info", &[], TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            RelayError::Invalid("设备令牌格式无效，请重新配对".into())
        );
    }
}
