//! 内部轻量异步 HTTP/1.1 + HTTPS + 代理客户端（零新增外部依赖）。
//!
//! 供 CalDAV（WebDAV `PROPFIND` / `REPORT` / `PUT` / `DELETE`）、ICS 订阅、
//! Google Calendar API v3 与 Microsoft Graph API 共用：
//! - 自动复用 `proxy.rs`（环境变量与 Windows 系统代理）与 `tls.rs`（rustls + webpki-roots）；
//! - 精确按 `Content-Length` / `Transfer-Encoding: chunked` 读取响应体，避免 TLS 1.3 代理下的 `UnexpectedEof`；
//! - 支持最大字节上限与超时控制，防止大响应或慢连接挂死后台同步线程；
//! - 可按请求指定 TLS 配置（邮件中转服务器的证书指纹固定）与「不走代理」。

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::proxy::{detect_http_proxy, establish_connect_tunnel};
use crate::tls::tls_connector;

const USER_AGENT: &str = concat!("mini-mail/", env!("CARGO_PKG_VERSION"));
const MAX_HEADER_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_BODY_BYTES: usize = 20 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 5;

/// 通用异步 HTTP 请求参数。
#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// 整个请求（连接、TLS 握手、收发）的总时限；长轮询可设到 70 秒以上。
    pub timeout: Duration,
    pub max_body_bytes: usize,
    pub follow_redirects: bool,
    /// 本次请求使用的 TLS 配置；`None` 时沿用 [`crate::tls::shared_tls_config`]（按根证书校验）。
    /// 跨主机重定向时自动丢弃，避免把某台服务器的指纹固定用到别的主机上。
    pub tls_config: Option<Arc<ClientConfig>>,
    /// 为 `true` 时不走任何代理（忽略环境变量与系统代理），直接连目标主机。
    pub bypass_proxy: bool,
}

impl HttpRequest {
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            follow_redirects: true,
            tls_config: None,
            bypass_proxy: false,
        }
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }
}

/// 调用方需要按类型识别的传输错误；以 [`anyhow::Error`] 返回，可用 `downcast_ref` 取出，
/// 文字与原先的 `bail!` 一致，现有调用方看到的错误信息不变。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HttpError {
    /// 超过 [`HttpRequest::timeout`]。
    Timeout,
    /// 响应体超过 [`HttpRequest::max_body_bytes`]；响应头声明了长度时带上该长度。
    BodyTooLarge(Option<usize>),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("HTTP 请求超时"),
            Self::BodyTooLarge(Some(len)) => write!(f, "HTTP 响应体超出大小限制（{len} 字节）"),
            Self::BodyTooLarge(None) => f.write_str("HTTP 响应体超出大小限制"),
        }
    }
}

impl std::error::Error for HttpError {}

impl HttpError {
    /// 在错误链里查找本类型错误。
    pub(crate) fn find(err: &anyhow::Error) -> Option<&Self> {
        err.chain().find_map(|e| e.downcast_ref::<Self>())
    }
}

/// 通用异步 HTTP 响应。
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub final_url: String,
}

impl HttpResponse {
    /// 大小写不敏感读取首个同名响应头。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// 响应体按 UTF-8（有损兜底）转文本。
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// 执行异步 HTTP/HTTPS 请求（按需跟随 3xx 重定向，保护认证头不跨主机泄露）。
pub async fn send(req: HttpRequest) -> Result<HttpResponse> {
    let timeout = req.timeout;
    tokio::time::timeout(timeout, send_with_redirects(req))
        .await
        .map_err(|_| anyhow::Error::new(HttpError::Timeout))?
}

async fn send_with_redirects(mut req: HttpRequest) -> Result<HttpResponse> {
    let mut current_url = req.url.clone();
    let initial_host = Url::parse(&current_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase));

    for hop in 0..=MAX_REDIRECTS {
        let resp = send_once(&req, &current_url).await?;
        let is_redirect = matches!(resp.status, 301 | 302 | 303 | 307 | 308);
        if !req.follow_redirects || !is_redirect {
            return Ok(resp);
        }
        let Some(location) = resp.header("location") else {
            return Ok(resp);
        };
        if hop == MAX_REDIRECTS {
            bail!("HTTP 重定向次数过多");
        }
        let base = Url::parse(&current_url).context("解析重定向源 URL 失败")?;
        let next = base
            .join(location.trim())
            .with_context(|| format!("无效的重定向目标：{location}"))?;
        if base.scheme() == "https" && next.scheme() == "http" {
            bail!("拒绝从 HTTPS 降级重定向至 HTTP：{next}");
        }
        let next_host = next.host_str().map(str::to_ascii_lowercase);
        if next_host != initial_host {
            // 跨主机重定向时剥离敏感 Authorization 头，防凭据泄露；
            // 调用方指定的 TLS 配置（如证书指纹固定）只针对原主机，新主机改按根证书校验。
            req.headers
                .retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
            req.tls_config = None;
        }
        if resp.status == 303 && !matches!(req.method.as_str(), "GET" | "HEAD") {
            req.method = "GET".into();
            req.body.clear();
        }
        current_url = next.to_string();
    }
    bail!("HTTP 重定向次数过多")
}

async fn send_once(req: &HttpRequest, raw_url: &str) -> Result<HttpResponse> {
    let parsed = Url::parse(raw_url).with_context(|| format!("URL 格式无效：{raw_url}"))?;
    let https = match parsed.scheme() {
        "https" => true,
        "http" => false,
        other => bail!("不支持的协议：{other}"),
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("URL 缺少主机名：{raw_url}"))?;
    let default_port = if https { 443 } else { 80 };
    let port = parsed.port().unwrap_or(default_port);

    let host_for_header = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let host_header = if port == default_port {
        host_for_header.clone()
    } else {
        format!("{host_for_header}:{port}")
    };

    let mut path_and_query = parsed.path().to_owned();
    if path_and_query.is_empty() {
        path_and_query.push('/');
    }
    if let Some(q) = parsed.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }

    let connect_host = host.trim_start_matches('[').trim_end_matches(']');
    let proxy = if req.bypass_proxy {
        None
    } else {
        detect_http_proxy(connect_host, https)
    };
    let mut resp = match (&proxy, https) {
        (Some(p), true) => {
            let mut tcp = TcpStream::connect((p.host.as_str(), p.port))
                .await
                .with_context(|| format!("无法连接 HTTP 代理 {}:{}", p.host, p.port))?;
            establish_connect_tunnel(&mut tcp, connect_host, port, p, USER_AGENT)
                .await
                .context("通过 HTTP 代理建立隧道失败")?;
            let sni = server_name(connect_host)?;
            let connector = connector_for(req)?;
            let mut tls = connector.connect(sni, tcp).await.context("TLS 握手失败")?;
            exchange(&mut tls, req, &host_header, &path_and_query, None).await?
        }
        (Some(p), false) => {
            let mut tcp = TcpStream::connect((p.host.as_str(), p.port))
                .await
                .with_context(|| format!("无法连接 HTTP 代理 {}:{}", p.host, p.port))?;
            exchange(
                &mut tcp,
                req,
                &host_header,
                raw_url,
                p.basic_auth.as_deref(),
            )
            .await?
        }
        (None, true) => {
            let tcp = TcpStream::connect((connect_host, port))
                .await
                .with_context(|| format!("无法连接服务器 {connect_host}:{port}"))?;
            let sni = server_name(connect_host)?;
            let connector = connector_for(req)?;
            let mut tls = connector.connect(sni, tcp).await.context("TLS 握手失败")?;
            exchange(&mut tls, req, &host_header, &path_and_query, None).await?
        }
        (None, false) => {
            let mut plain = TcpStream::connect((connect_host, port))
                .await
                .with_context(|| format!("无法连接服务器 {connect_host}:{port}"))?;
            exchange(&mut plain, req, &host_header, &path_and_query, None).await?
        }
    };
    resp.final_url = raw_url.to_owned();
    Ok(resp)
}

/// TLS 的 ServerName：域名照常发 SNI；IP 地址（如 `1.2.3.4`、`::1`）得到 `ServerName::IpAddress`，
/// rustls 按 RFC 6066 不发送 SNI，证书校验按 IP 匹配（指纹固定时不看主机名）。
fn server_name(host: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(host.to_owned()).map_err(|_| anyhow!("无效的 TLS 主机名：{host}"))
}

/// 本次请求的 TLS 连接器：调用方指定了配置就用它，否则沿用全局共享配置。
fn connector_for(req: &HttpRequest) -> Result<TlsConnector> {
    match &req.tls_config {
        Some(cfg) => Ok(TlsConnector::from(Arc::clone(cfg))),
        None => tls_connector(),
    }
}

async fn exchange<S>(
    stream: &mut S,
    req: &HttpRequest,
    host_header: &str,
    request_target: &str,
    proxy_auth: Option<&str>,
) -> Result<HttpResponse>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let method = req.method.trim();
    if method.is_empty()
        || method
            .bytes()
            .any(|b| b <= b' ' || b == b'\r' || b == b'\n')
    {
        bail!("无效的 HTTP 方法：{method}");
    }
    let mut head = format!(
        "{method} {request_target} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: {USER_AGENT}\r\n\
         Accept-Encoding: identity\r\n\
         Connection: close\r\n"
    );
    if let Some(auth) = proxy_auth {
        head.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    let mut has_content_len = false;
    for (k, v) in &req.headers {
        if k.bytes().any(|b| b == b'\r' || b == b'\n')
            || v.bytes().any(|b| b == b'\r' || b == b'\n')
        {
            bail!("HTTP 请求头包含非法换行字符：{k}");
        }
        if k.eq_ignore_ascii_case("content-length") {
            has_content_len = true;
        }
        if k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("user-agent")
            || k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("accept-encoding")
        {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_content_len
        && (!req.body.is_empty()
            || matches!(method, "POST" | "PUT" | "PATCH" | "PROPFIND" | "REPORT"))
    {
        head.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
    }
    head.push_str("\r\n");

    // 请求头与请求体合并成一次写出：分开写时，服务器若不等请求体就应答并关闭连接，迟到的请求体会触发
    // RST，把已经发来的应答一起丢掉；同时也避免小包分写带来的 Nagle 延迟。
    let mut request = head.into_bytes();
    request.extend_from_slice(&req.body);
    stream
        .write_all(&request)
        .await
        .context("发送 HTTP 请求失败")?;
    stream.flush().await.context("刷新 HTTP 请求失败")?;

    let mut reader = BufReader::new(stream);
    let mut header_bytes = 0usize;
    let mut status_code: Option<u16> = None;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;

    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .context("读取 HTTP 响应头失败")?;
        if n == 0 {
            bail!("服务器返回了不完整的 HTTP 响应");
        }
        header_bytes += n;
        if header_bytes > MAX_HEADER_BYTES {
            bail!("HTTP 响应头过大");
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if status_code.is_none() {
            if !trimmed.starts_with("HTTP/") {
                bail!("服务器返回了无效的 HTTP 响应：{trimmed}");
            }
            let code = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or_else(|| anyhow!("无法解析 HTTP 状态码：{trimmed}"))?;
            status_code = Some(code);
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
            headers.push((key.to_owned(), val.to_owned()));
        }
    }

    let status = status_code.unwrap_or(0);
    let no_body = method.eq_ignore_ascii_case("HEAD")
        || (100..200).contains(&status)
        || matches!(status, 204 | 304);

    let body = if no_body {
        Vec::new()
    } else if chunked {
        read_chunked(&mut reader, req.max_body_bytes).await?
    } else if let Some(len) = content_length {
        if len > req.max_body_bytes {
            return Err(HttpError::BodyTooLarge(Some(len)).into());
        }
        let mut out = vec![0u8; len];
        reader
            .read_exact(&mut out)
            .await
            .context("读取 HTTP 响应体失败")?;
        out
    } else {
        read_to_eof(&mut reader, req.max_body_bytes).await?
    };

    Ok(HttpResponse {
        status,
        headers,
        body,
        final_url: String::new(),
    })
}

async fn read_chunked<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .await
            .context("读取 HTTP chunk 长度失败")?;
        if n == 0 {
            bail!("HTTP chunked 响应截断");
        }
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .with_context(|| format!("HTTP chunk 长度无效：{size_hex}"))?;
        if size == 0 {
            loop {
                let mut trailer = String::new();
                let tn = reader
                    .read_line(&mut trailer)
                    .await
                    .context("读取 HTTP chunk 尾部失败")?;
                if tn == 0 || trailer.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(size) > max_bytes {
            return Err(HttpError::BodyTooLarge(None).into());
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader
            .read_exact(&mut out[start..])
            .await
            .context("读取 HTTP chunk 正文失败")?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .context("读取 HTTP chunk 结束符失败")?;
    }
    Ok(out)
}

async fn read_to_eof<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(HttpError::BodyTooLarge(None).into());
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => {
                break;
            }
            Err(err) => return Err(err).context("读取 HTTP 响应体失败"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn supports_custom_webdav_method_and_chunked_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]);
            assert!(req_text.starts_with("PROPFIND /cal/ HTTP/1.1"));
            assert!(req_text.contains("Depth: 1"));
            let resp = "HTTP/1.1 207 Multi-Status\r\n\
                        Content-Type: application/xml\r\n\
                        Transfer-Encoding: chunked\r\n\r\n\
                        5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let resp = send(
            HttpRequest::new("PROPFIND", format!("http://{addr}/cal/"))
                .header("Depth", "1")
                .body(b"<propfind/>".to_vec()),
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 207);
        assert_eq!(resp.text(), "hello world");
        server.await.unwrap();
    }

    #[test]
    fn server_name_accepts_ip_addresses() {
        assert!(matches!(
            server_name("1.2.3.4").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name("::1").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name("mail.example.com").unwrap(),
            ServerName::DnsName(_)
        ));
        assert!(server_name("bad host").is_err());
    }

    /// 起一个只应答一次的明文 HTTP 服务器：先等 `delay`，再原样写出 `response`。
    async fn one_shot_server(delay: Duration, response: &'static str) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(delay).await;
            let _ = sock.write_all(response.as_bytes()).await;
        });
        addr
    }

    #[tokio::test]
    async fn timeout_is_typed_and_keeps_message() {
        let addr = one_shot_server(
            Duration::from_secs(2),
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        let mut req = HttpRequest::new("GET", format!("http://{addr}/"));
        req.timeout = Duration::from_millis(200);
        req.bypass_proxy = true;
        let err = send(req).await.unwrap_err();
        assert_eq!(err.to_string(), "HTTP 请求超时");
        assert_eq!(HttpError::find(&err), Some(&HttpError::Timeout));
    }

    #[tokio::test]
    async fn body_limit_is_typed_and_keeps_message() {
        let addr = one_shot_server(
            Duration::ZERO,
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n",
        )
        .await;
        let mut req = HttpRequest::new("GET", format!("http://{addr}/"));
        req.max_body_bytes = 10;
        req.bypass_proxy = true;
        let err = send(req).await.unwrap_err();
        assert_eq!(err.to_string(), "HTTP 响应体超出大小限制（100 字节）");
        assert_eq!(
            HttpError::find(&err),
            Some(&HttpError::BodyTooLarge(Some(100)))
        );
    }
}
