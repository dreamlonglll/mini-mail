//! 轻量异步 HTTP/HTTPS 远程资源下载器（用于用户放行后的邮件远程图片加载）。
//!
//! 直接复用 workspace 已有的 `tokio` + `tokio-rustls` + `webpki-roots`，不额外引入 HTTP 客户端依赖；
//! 限制协议仅限 `http://`/`https://`、单文件上限 10 MiB、最多 5 次重定向与固定超时，防挂死与内存膨胀。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;

use crate::tls::tls_connector;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
/// 远程图片并发下载上限，防止单封邮件数十张图片同时起任务撑爆连接与带宽。
const MAX_CONCURRENT_FETCHES: usize = 6;

/// 后台共享的远程图片下载器（无界面依赖，可安全跨线程共享）。
pub struct RemoteImageLoader {
    runtime: Runtime,
    semaphore: Arc<Semaphore>,
    timeout: Duration,
    max_bytes: usize,
}

impl RemoteImageLoader {
    /// 创建一个带独立轻量 Tokio 运行时的下载器。
    pub fn new() -> Result<Arc<RemoteImageLoader>> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("mini-mail-img")
            .build()
            .context("创建远程图片下载运行时失败")?;
        Ok(Arc::new(RemoteImageLoader {
            runtime,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)),
            timeout: DEFAULT_TIMEOUT,
            max_bytes: DEFAULT_MAX_BYTES,
        }))
    }

    /// 异步下载指定 URL（受并发上限信号量约束），完成后在工作线程调用 `done`。
    pub fn fetch(
        self: &Arc<Self>,
        url: String,
        done: Box<dyn FnOnce(Result<Vec<u8>, String>) + Send>,
    ) {
        let timeout = self.timeout;
        let max_bytes = self.max_bytes;
        let sem = Arc::clone(&self.semaphore);
        self.runtime.spawn(async move {
            let _permit = match sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => {
                    done(Err("下载器已关闭".into()));
                    return;
                }
            };
            let result = fetch_url(&url, timeout, max_bytes)
                .await
                .map_err(|e| format!("{e:#}"));
            done(result);
        });
    }
}

/// 下载一个 `http://` 或 `https://` 远程公网资源（拒绝本机/私网/链路本地/云元数据地址，禁止 HTTPS 降级 HTTP）。
pub async fn fetch_url(url: &str, timeout: Duration, max_bytes: usize) -> Result<Vec<u8>> {
    fetch_url_with_policy(url, timeout, max_bytes, false).await
}

async fn fetch_url_with_policy(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    allow_private_net: bool,
) -> Result<Vec<u8>> {
    tokio::time::timeout(
        timeout,
        fetch_with_redirects(url, max_bytes, allow_private_net),
    )
    .await
    .map_err(|_| anyhow!("下载远程资源超时"))?
}

async fn fetch_with_redirects(
    start_url: &str,
    max_bytes: usize,
    allow_private_net: bool,
) -> Result<Vec<u8>> {
    let mut current = start_url.trim().to_owned();
    let mut ever_https = false;
    for _ in 0..=MAX_REDIRECTS {
        let parsed = ParsedUrl::parse(&current)?;
        if ever_https && !parsed.https {
            bail!("安全策略拒绝从 HTTPS 降级重定向到 HTTP：{current}");
        }
        if parsed.https {
            ever_https = true;
        }
        let response = fetch_once(&parsed, max_bytes, allow_private_net).await?;
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = response.location else {
                bail!("服务器返回重定向（{}）但缺少 Location 头", response.status);
            };
            let next_url = resolve_redirect(&parsed, &location)?;
            if parsed.https && next_url.to_ascii_lowercase().starts_with("http://") {
                bail!("安全策略拒绝从 HTTPS 降级重定向到 HTTP");
            }
            current = next_url;
            continue;
        }
        if !(200..300).contains(&response.status) {
            bail!("远程资源返回 HTTP {}", response.status);
        }
        return Ok(response.body);
    }
    bail!("远程资源重定向次数超过上限（{MAX_REDIRECTS}）")
}

struct HttpResponse {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedUrl {
    fn parse(raw: &str) -> Result<ParsedUrl> {
        let (https, rest) = if let Some(r) = raw.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = raw.strip_prefix("http://") {
            (false, r)
        } else {
            bail!("仅支持 http:// 与 https:// 远程资源");
        };
        let without_frag = rest.split('#').next().unwrap_or(rest);
        let (authority, path_and_query) = match without_frag.find(['/', '?']) {
            Some(idx) => {
                let tail = &without_frag[idx..];
                let pq = if tail.starts_with('/') {
                    tail.to_owned()
                } else {
                    format!("/{tail}")
                };
                (&without_frag[..idx], pq)
            }
            None => (without_frag, "/".to_owned()),
        };
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host_port)| host_port);
        if authority.is_empty() {
            bail!("URL 缺少主机名");
        }
        let default_port = if https { 443 } else { 80 };
        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            let Some((h, tail)) = rest.split_once(']') else {
                bail!("IPv6 主机格式无效");
            };
            let port = if let Some(p) = tail.strip_prefix(':') {
                p.parse::<u16>().context("URL 端口无效")?
            } else {
                default_port
            };
            (h.to_owned(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            (h.to_owned(), p.parse::<u16>().context("URL 端口无效")?)
        } else {
            (authority.to_owned(), default_port)
        };
        if host.is_empty() {
            bail!("URL 主机名为空");
        }
        Ok(ParsedUrl {
            https,
            host,
            port,
            path_and_query,
        })
    }

    fn host_header(&self) -> String {
        let default_port = if self.https { 443 } else { 80 };
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default_port {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    fn scheme(&self) -> &'static str {
        if self.https { "https" } else { "http" }
    }
}

fn resolve_redirect(base: &ParsedUrl, location: &str) -> Result<String> {
    let loc = location.trim();
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return Ok(loc.to_owned());
    }
    if let Some(rest) = loc.strip_prefix("//") {
        return Ok(format!("{}://{rest}", base.scheme()));
    }
    let origin = format!("{}://{}", base.scheme(), base.host_header());
    if loc.starts_with('/') {
        return Ok(format!("{origin}{loc}"));
    }
    let dir = base
        .path_and_query
        .split('?')
        .next()
        .unwrap_or("/")
        .rsplit_once('/')
        .map_or("/", |(d, _)| d);
    Ok(format!("{origin}{dir}/{loc}"))
}

/// 判断 IP 地址是否属于禁止远程图片访问的非公网地址（回环、私网、链路本地/云元数据、CGNAT、未指定、保留段等）。
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local() // 覆盖 169.254.0.0/16（含云元数据 169.254.169.254）
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || o[0] == 0 // 0.0.0.0/8
        || (o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF 协议保留 192.0.0.0/24
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 基准测试 198.18.0.0/15
        || o[0] >= 240 // 保留段 240.0.0.0/4
}

fn is_forbidden_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4);
    }
    let segs = v6.segments();
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
        || (segs[0] & 0xffc0) == 0xfe80 // 链路本地 fe80::/10
        || (segs[0] & 0xffc0) == 0xfec0 // 站点本地 fec0::/10
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // 文档段 2001:db8::/32
}

async fn resolve_safe_addrs(
    host: &str,
    port: u16,
    allow_private_net: bool,
) -> Result<Vec<SocketAddr>> {
    if !allow_private_net && host.eq_ignore_ascii_case("localhost") {
        bail!("安全策略拒绝远程图片访问本机地址：{host}");
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("解析远程主机 {host}:{port} 失败"))?
        .collect();
    if addrs.is_empty() {
        bail!("无法解析远程主机 {host}");
    }
    if !allow_private_net {
        for addr in &addrs {
            if is_forbidden_ip(addr.ip()) {
                bail!(
                    "安全策略拒绝远程图片访问本机或内网地址：{host} ({})",
                    addr.ip()
                );
            }
        }
    }
    Ok(addrs)
}

async fn fetch_once(
    url: &ParsedUrl,
    max_bytes: usize,
    allow_private_net: bool,
) -> Result<HttpResponse> {
    // 先解析并校验 DNS 结果，然后直接连接已校验的 SocketAddr，防止 DNS Rebinding 绕过。
    let addrs = resolve_safe_addrs(&url.host, url.port, allow_private_net).await?;
    let mut last_err = None;
    let mut connected = None;
    for addr in addrs {
        match TcpStream::connect(addr).await {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }
    let tcp = connected.ok_or_else(|| {
        anyhow!(
            "连接 {}:{} 失败：{}",
            url.host,
            url.port,
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "无可用地址".into())
        )
    })?;
    if url.https {
        let server_name =
            ServerName::try_from(url.host.clone()).map_err(|_| anyhow!("无效的 TLS 主机名"))?;
        let connector = tls_connector()?;
        let mut tls = connector
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("与 {} 建立 TLS 失败", url.host))?;
        exchange_http(&mut tls, url, max_bytes).await
    } else {
        let mut plain = tcp;
        exchange_http(&mut plain, url, max_bytes).await
    }
}

async fn exchange_http<S>(stream: &mut S, url: &ParsedUrl, max_bytes: usize) -> Result<HttpResponse>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let req = format!(
        "GET {} HTTP/1.1\r\n\
         Host: {}\r\n\
         User-Agent: mini-mail/0.1\r\n\
         Accept: image/*,*/*;q=0.8\r\n\
         Accept-Encoding: identity\r\n\
         Connection: close\r\n\r\n",
        url.path_and_query,
        url.host_header()
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    // 先读出响应头（上限 64 KiB）。
    let mut raw = Vec::with_capacity(4096);
    let mut buf = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&raw) {
            break pos;
        }
        if raw.len() > 64 * 1024 {
            bail!("HTTP 响应头过大");
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            bail!("服务器提前关闭连接");
        }
        raw.extend_from_slice(&buf[..n]);
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().ok_or_else(|| anyhow!("缺少 HTTP 状态行"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("无效的 HTTP 状态行：{status_line}"))?;

    let mut location = None;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("location") {
                location = Some(val.to_owned());
            } else if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let mut tail = raw.split_off(header_end + 4);
    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        return Ok(HttpResponse {
            status,
            location,
            body: Vec::new(),
        });
    }

    if let Some(len) = content_length
        && len > max_bytes
    {
        bail!("远程资源体积超过限制（{len} > {max_bytes}）");
    }

    while tail.len() <= max_bytes {
        if let Some(len) = content_length
            && tail.len() >= len
        {
            tail.truncate(len);
            break;
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
    }
    if tail.len() > max_bytes {
        bail!("远程资源体积超过限制（>{max_bytes} 字节）");
    }

    let body = if chunked {
        decode_chunked(&tail, max_bytes)?
    } else {
        tail
    };
    Ok(HttpResponse {
        status,
        location,
        body,
    })
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_chunked(input: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < input.len() {
        let Some(rel_crlf) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&input[pos..pos + rel_crlf])
            .context("chunk 大小行编码无效")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_line, 16).context("chunk 十六进制长度无效")?;
        pos += rel_crlf + 2;
        if size == 0 {
            break;
        }
        if out.len().saturating_add(size) > max_bytes {
            bail!("chunked 远程资源超过体积上限");
        }
        if pos + size > input.len() {
            bail!("chunked 响应被截断");
        }
        out.extend_from_slice(&input[pos..pos + size]);
        pos += size;
        if input[pos..].starts_with(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn fetches_redirect_and_chunked_and_rejects_oversize() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /old ") {
                    let resp =
                        "HTTP/1.1 302 Found\r\nLocation: /img.png\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if req.starts_with("GET /img.png ") {
                    let resp: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\n\x89PNG\r\n4\r\nDATA\r\n0\r\n\r\n";
                    let _ = sock.write_all(resp).await;
                } else if req.starts_with("GET /huge ") {
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 9999\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let bytes = fetch_url_with_policy(
            &format!("http://127.0.0.1:{port}/old"),
            Duration::from_secs(5),
            1024,
            true,
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"\x89PNGDATA");

        let err = fetch_url_with_policy(
            &format!("http://127.0.0.1:{port}/huge"),
            Duration::from_secs(5),
            1024,
            true,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("超过限制"));

        assert!(
            fetch_url("file:///C:/Windows/win.ini", Duration::from_secs(2), 1024)
                .await
                .is_err()
        );

        server.abort();
    }

    #[tokio::test]
    async fn blocks_ssrf_loopback_private_metadata_and_https_downgrade() {
        for blocked in [
            "http://127.0.0.1:8080/a.png",
            "http://[::1]:8080/a.png",
            "http://localhost/a.png",
            "http://10.0.0.1/a.png",
            "http://172.16.0.1/a.png",
            "http://192.168.1.1/a.png",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:127.0.0.1]/a.png",
        ] {
            let err = fetch_url(blocked, Duration::from_secs(2), 1024)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("拒绝"),
                "URL {blocked} 应被拒绝，实际错误：{err:#}"
            );
        }

        // 公网 IP 判定放行，内网/元数据判定拦截。
        assert!(!is_forbidden_ip("93.184.216.34".parse().unwrap()));
        assert!(is_forbidden_ip("169.254.169.254".parse().unwrap()));
        assert!(is_forbidden_ip("100.64.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("fc00::1".parse().unwrap()));
        assert!(is_forbidden_ip("fe80::1".parse().unwrap()));

        // HTTPS 降级 HTTP 拦截。
        let parsed = ParsedUrl::parse("https://example.com/a").unwrap();
        let next = resolve_redirect(&parsed, "http://example.com/b").unwrap();
        assert!(parsed.https && next.starts_with("http://"));
    }
}
