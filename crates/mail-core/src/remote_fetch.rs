//! 轻量异步 HTTP/HTTPS 远程资源下载器（用于用户放行后的邮件远程图片加载）。
//!
//! 直接复用 workspace 已有的 `tokio` + `tokio-rustls` + `webpki-roots`，不额外引入 HTTP 客户端依赖；
//! 限制协议仅限 `http://`/`https://`、单文件上限 10 MiB、最多 5 次重定向与固定超时，防挂死与内存膨胀。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;

use crate::http_client::{MAX_CHUNK_LINE_BYTES, MAX_HEADER_BYTES, read_line_limited};
use crate::proxy::{HttpProxy, detect_http_proxy, establish_connect_tunnel};
use crate::relay::client::RelayClient;
use crate::tls::tls_connector;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const PER_ADDR_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
/// 远程图片并发下载上限，防止单封邮件数十张图片同时起任务撑爆连接与带宽。
const MAX_CONCURRENT_FETCHES: usize = 6;
const USER_AGENT: &str = concat!(
    "Mozilla/5.0 (compatible; mini-mail/",
    env!("CARGO_PKG_VERSION"),
    ")"
);
/// 明确声明 Blitz 支持的图片格式，避免图床/CDN 按 `image/*` 自动下发无法解码的 AVIF/HEIC。
const ACCEPT_HEADER: &str = "image/png,image/jpeg,image/webp,image/gif,image/svg+xml,*/*;q=0.5";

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

    /// 经邮件中转服务器的图片代理（`GET /v1/proxy/image`）下载远程图片，与 [`Self::fetch`]
    /// 共用并发上限；供经服务器收发的账户使用（国内网络直连不了的图床由服务器代取）。
    pub fn fetch_via_relay(
        self: &Arc<Self>,
        client: RelayClient,
        url: String,
        done: Box<dyn FnOnce(Result<Vec<u8>, String>) + Send>,
    ) {
        let sem = Arc::clone(&self.semaphore);
        self.runtime.spawn(async move {
            let _permit = match sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => {
                    done(Err("下载器已关闭".into()));
                    return;
                }
            };
            let result = client
                .image(&url)
                .await
                .map_err(|e| format!("经邮件服务器代理加载图片失败：{e}"));
            done(result);
        });
    }
}

/// 下载一个 `http://` 或 `https://` 远程公网资源（拒绝本机/私网/链路本地/云元数据地址，禁止 HTTPS 降级 HTTP）。
///
/// 桌面端、手机端（用户本机）用：按 [`Policy::Desktop`] 走系统代理，放行代理软件的 Fake-IP。
pub async fn fetch_url(url: &str, timeout: Duration, max_bytes: usize) -> Result<Vec<u8>> {
    fetch_url_with_policy(url, timeout, max_bytes, Policy::Desktop).await
}

/// 目标地址的安全策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    /// 桌面端、手机端（用户本机）：按环境变量 / 系统代理走代理（用户本机的代理软件）；经代理时只做一次
    /// DNS 预检，本机解析不了时交给代理解析；DNS 解析结果里代理软件 Fake-IP 用的 `198.18.0.0/15` 放行。
    Desktop,
    /// 服务器端（mail-server 的图片代理）：不走任何代理，只直连解析并校验过的地址；不豁免
    /// `198.18.0.0/15`；另外拦截能借道访问内网的 IPv6 网段（见 [`is_forbidden_ip_strict`]）；
    /// 解析失败或解析不出地址一律拒绝。
    Strict,
    /// 集成测试：允许本机和内网地址，不走代理。
    AllowPrivateNetForTests,
}

impl Policy {
    fn allows_private_net(self) -> bool {
        self == Policy::AllowPrivateNetForTests
    }

    /// 是否按系统代理设置走代理。
    fn uses_system_proxy(self) -> bool {
        self == Policy::Desktop
    }

    /// 这个地址是否被策略拒绝（不含 Fake-IP 豁免，豁免另见 [`filter_safe_addrs`]）。
    fn forbids(self, ip: IpAddr) -> bool {
        match self {
            Policy::Desktop => is_forbidden_ip(ip),
            Policy::Strict => is_forbidden_ip_strict(ip),
            Policy::AllowPrivateNetForTests => false,
        }
    }
}

/// 安全策略拒绝访问的目标：本机、内网、链路本地/云元数据地址，或 HTTPS 降级到 HTTP 的重定向。
///
/// 每一跳重定向都会重新检查，调用方可用 [`is_blocked_target`] 把它和普通的下载失败区分开
/// （例如 mail-server 的图片代理把它映射成 403）。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct BlockedTarget(pub String);

/// 错误链里是否有 [`BlockedTarget`]。
pub fn is_blocked_target(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<BlockedTarget>().is_some())
}

/// 下载结果：响应体和服务器声明的 `Content-Type`（原样保留，可能带参数）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedResource {
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// 服务器端严格模式（[`Policy::Strict`]）的静态检查，不发起连接：URL 是否为 `http://`/`https://`，
/// 主机名或字面量 IP 是否被拒绝。
///
/// URL 本身无效时返回普通错误；主机被拒绝时返回 [`BlockedTarget`]。域名解析后的地址检查
/// 在真正下载时进行（[`fetch_image_strict`]）。
pub fn check_remote_url_strict(url: &str) -> Result<()> {
    let parsed = ParsedUrl::parse(url)?;
    validate_host_before_connect(&parsed.host, Policy::Strict)
}

/// 服务器端（mail-server 的图片代理）下载一张远程公网图片，按严格模式（[`Policy::Strict`]）：
/// 不走系统代理，只直连解析并校验过的地址，不豁免 Fake-IP 网段，解析失败一律拒绝；
/// 每一跳重定向都重新检查目标地址。另外要求最终响应的 `Content-Type` 是 `image/*`，
/// 不是图片时在读取响应体之前就放弃。
pub async fn fetch_image_strict(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<FetchedResource> {
    fetch_resource_with_policy(url, timeout, max_bytes, Policy::Strict, true).await
}

/// 与 [`fetch_image_strict`] 相同，但**允许访问本机和内网地址**。只给集成测试用本机模拟图床时使用，
/// 正式代码不要调用。
#[doc(hidden)]
pub async fn fetch_image_allowing_private_net_for_tests(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<FetchedResource> {
    fetch_resource_with_policy(
        url,
        timeout,
        max_bytes,
        Policy::AllowPrivateNetForTests,
        true,
    )
    .await
}

async fn fetch_url_with_policy(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    policy: Policy,
) -> Result<Vec<u8>> {
    fetch_resource_with_policy(url, timeout, max_bytes, policy, false)
        .await
        .map(|resource| resource.body)
}

async fn fetch_resource_with_policy(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    policy: Policy,
    image_only: bool,
) -> Result<FetchedResource> {
    tokio::time::timeout(
        timeout,
        fetch_with_redirects(url, max_bytes, policy, image_only),
    )
    .await
    .map_err(|_| anyhow!("下载远程资源超时"))?
}

async fn fetch_with_redirects(
    start_url: &str,
    max_bytes: usize,
    policy: Policy,
    image_only: bool,
) -> Result<FetchedResource> {
    let mut current = start_url.trim().to_owned();
    let mut ever_https = false;
    for _ in 0..=MAX_REDIRECTS {
        let parsed = ParsedUrl::parse(&current)?;
        if ever_https && !parsed.https {
            return Err(BlockedTarget(format!(
                "安全策略拒绝从 HTTPS 降级重定向到 HTTP：{current}"
            ))
            .into());
        }
        if parsed.https {
            ever_https = true;
        }
        let response = fetch_once(&parsed, max_bytes, policy, image_only).await?;
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = response.location else {
                bail!("服务器返回重定向（{}）但缺少 Location 头", response.status);
            };
            let next_url = resolve_redirect(&parsed, &location)?;
            if parsed.https && next_url.to_ascii_lowercase().starts_with("http://") {
                return Err(BlockedTarget("安全策略拒绝从 HTTPS 降级重定向到 HTTP".into()).into());
            }
            current = next_url;
            continue;
        }
        if !(200..300).contains(&response.status) {
            bail!("远程资源返回 HTTP {}", response.status);
        }
        return Ok(FetchedResource {
            content_type: response.content_type,
            body: response.body,
        });
    }
    bail!("远程资源重定向次数超过上限（{MAX_REDIRECTS}）")
}

/// `Content-Type` 是否为 `image/*`（忽略大小写和参数）。
fn is_image_content_type(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|value| value.split(';').next())
        .map(|mime| mime.trim().to_ascii_lowercase())
        .is_some_and(|mime| mime.starts_with("image/") && mime.len() > "image/".len())
}

struct HttpResponse {
    status: u16,
    location: Option<String>,
    content_type: Option<String>,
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
        let parsed = url::Url::parse(raw.trim()).context("无效的远程资源 URL")?;
        let https = match parsed.scheme() {
            "https" => true,
            "http" => false,
            _ => bail!("仅支持 http:// 与 https:// 远程资源"),
        };
        let host_raw = parsed.host_str().ok_or_else(|| anyhow!("URL 缺少主机名"))?;
        let host = host_raw
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host_raw)
            .to_owned();
        if host.is_empty() {
            bail!("URL 主机名为空");
        }
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| anyhow!("URL 端口无效"))?;
        let mut path_and_query = parsed.path().to_owned();
        if path_and_query.is_empty() {
            path_and_query.push('/');
        }
        if let Some(q) = parsed.query() {
            path_and_query.push('?');
            path_and_query.push_str(q);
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

    fn absolute_uri(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme(),
            self.host_header(),
            self.path_and_query
        )
    }
}

fn resolve_redirect(base: &ParsedUrl, location: &str) -> Result<String> {
    let base_url = url::Url::parse(&base.absolute_uri()).context("构造重定向基准 URL 失败")?;
    let next = base_url
        .join(location.trim())
        .with_context(|| format!("无效的重定向地址：{location}"))?;
    Ok(next.to_string())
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

/// 服务器端严格模式（[`Policy::Strict`]）拒绝的地址：[`is_forbidden_ip`] 之外，再拦能借道访问内网、
/// 或本不该出现在公网目标上的 IPv6 网段：
/// - `::/96`：已废弃的 IPv4 兼容地址（如 `::127.0.0.1`、`::169.254.169.254`），一律拒绝；
/// - NAT64 `64:ff9b::/96`、6to4 `2002::/16`：按内嵌的 IPv4 地址判断，内嵌的是内网、回环、云元数据等地址时拒绝；
///   内嵌公网地址照常放行（只有 IPv6、靠 DNS64/NAT64 上网的 VPS 访问 IPv4 图床时就是这种地址）；
/// - 本地用的 NAT64 前缀 `64:ff9b:1::/48`、丢弃前缀 `100::/64`、Teredo `2001::/32`、基准测试 `2001:2::/48`、
///   ORCHID `2001:10::/28` 与 `2001:20::/28`、文档段 `3fff::/20`、SRv6 `5f00::/16`：一律拒绝。
pub fn is_forbidden_ip_strict(ip: IpAddr) -> bool {
    if is_forbidden_ip(ip) {
        return true;
    }
    let IpAddr::V6(v6) = ip else {
        return false;
    };
    let segs = v6.segments();
    let embedded_ipv4 = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    if segs[..6].iter().all(|seg| *seg == 0) {
        return true;
    }
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6].iter().all(|seg| *seg == 0) {
        return is_forbidden_ipv4(embedded_ipv4(segs[6], segs[7]));
    }
    if segs[0] == 0x2002 {
        return is_forbidden_ipv4(embedded_ipv4(segs[1], segs[2]));
    }
    (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001) // 64:ff9b:1::/48
        || (segs[0] == 0x0100 && segs[1..4].iter().all(|seg| *seg == 0)) // 100::/64
        || (segs[0] == 0x2001 && segs[1] == 0x0000) // Teredo 2001::/32
        || (segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0x0000) // 2001:2::/48
        || (segs[0] == 0x2001 && matches!(segs[1] & 0xfff0, 0x0010 | 0x0020)) // ORCHID
        || (segs[0] == 0x3fff && segs[1] & 0xf000 == 0) // 文档段 3fff::/20
        || segs[0] == 0x5f00 // SRv6 5f00::/16
}

/// FlClash / Clash / Mihomo / Sing-box / Surge 等常见 TUN 代理在 Fake-IP 模式下
/// 会把所有外网域名解析到 RFC 2544 的 `198.18.0.0/15` 网段，并非本机或内网地址。
fn is_tun_fake_ip(ip: IpAddr) -> bool {
    let v4 = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4,
            None => return false,
        },
    };
    let o = v4.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

fn is_forbidden_hostname(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".lan")
        || lower.ends_with(".home.arpa")
        || lower.ends_with(".localdomain")
        || lower == "localtest.me"
        || lower.ends_with(".localtest.me")
        || lower == "lvh.me"
        || lower.ends_with(".lvh.me")
    {
        return true;
    }
    embeds_forbidden_ipv4(&lower)
}

/// 拦截把内网/回环/元数据 IPv4 嵌进通配解析域名（如 `127.0.0.1.nip.io`、`127-0-0-1.sslip.io`、
/// `169.254.169.254.xip.io`）的常见 SSRF 绕过形态，即使在走代理且本机无直连 DNS 时也能静态阻断。
fn embeds_forbidden_ipv4(lower_host: &str) -> bool {
    const WILDCARD_DNS_SUFFIXES: &[&str] =
        &[".nip.io", ".sslip.io", ".xip.io", ".traefik.me", ".nip.sh"];
    let Some(prefix) = WILDCARD_DNS_SUFFIXES
        .iter()
        .find_map(|suffix| lower_host.strip_suffix(suffix))
    else {
        return false;
    };
    let labels: Vec<&str> = prefix.split('.').collect();
    // 形式 1：点分四段，如 `127.0.0.1` 或 `app.127.0.0.1`。
    if labels.len() >= 4 {
        let tail = &labels[labels.len() - 4..];
        if let (Ok(a), Ok(b), Ok(c), Ok(d)) = (
            tail[0].parse::<u8>(),
            tail[1].parse::<u8>(),
            tail[2].parse::<u8>(),
            tail[3].parse::<u8>(),
        ) && is_forbidden_ipv4(Ipv4Addr::new(a, b, c, d))
        {
            return true;
        }
    }
    // 形式 2：短横线分四段，如 `127-0-0-1` 或 `app-10-0-0-1`。
    if let Some(last) = labels.last() {
        let segs: Vec<&str> = last.split('-').collect();
        if segs.len() >= 4 {
            let tail = &segs[segs.len() - 4..];
            if let (Ok(a), Ok(b), Ok(c), Ok(d)) = (
                tail[0].parse::<u8>(),
                tail[1].parse::<u8>(),
                tail[2].parse::<u8>(),
                tail[3].parse::<u8>(),
            ) && is_forbidden_ipv4(Ipv4Addr::new(a, b, c, d))
            {
                return true;
            }
        }
        // 形式 3：8 位十六进制 IPv4，如 `7f000001.nip.io`。
        if last.len() == 8
            && let Ok(bits) = u32::from_str_radix(last, 16)
            && is_forbidden_ipv4(Ipv4Addr::from(bits))
        {
            return true;
        }
    }
    false
}

fn parse_literal_ip(host: &str) -> Option<IpAddr> {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    trimmed.parse::<IpAddr>().ok()
}

fn validate_host_before_connect(host: &str, policy: Policy) -> Result<()> {
    if policy.allows_private_net() {
        return Ok(());
    }
    if is_forbidden_hostname(host) {
        return Err(BlockedTarget(format!("安全策略拒绝远程图片访问本机地址：{host}")).into());
    }
    if let Some(ip) = parse_literal_ip(host)
        && policy.forbids(ip)
    {
        return Err(BlockedTarget(format!(
            "安全策略拒绝远程图片访问本机或内网地址：{host} ({ip})"
        ))
        .into());
    }
    Ok(())
}

fn filter_safe_addrs(
    host: &str,
    addrs: Vec<SocketAddr>,
    policy: Policy,
) -> Result<Vec<SocketAddr>> {
    if addrs.is_empty() {
        bail!("无法解析远程主机 {host}");
    }
    let mut safe = match policy {
        Policy::AllowPrivateNetForTests => addrs,
        // 严格模式没有任何豁免：解析结果里只要有一个地址被拒绝就整批拒绝。
        Policy::Strict => {
            validate_host_before_connect(host, policy)?;
            if let Some(bad) = addrs
                .iter()
                .map(SocketAddr::ip)
                .find(|&ip| policy.forbids(ip))
            {
                return Err(BlockedTarget(format!(
                    "安全策略拒绝远程图片访问本机或内网地址：{host} ({bad})"
                ))
                .into());
            }
            addrs
        }
        Policy::Desktop => {
            validate_host_before_connect(host, policy)?;
            let is_domain = parse_literal_ip(host).is_none();
            let first_ip = addrs[0].ip();
            // 若解析结果中直接出现回环、RFC1918 私网、云元数据或 IPv6 回环地址，一律整批拒绝，
            // 防止攻击者把 198.18.x.x Fake-IP 或公网地址与内网地址混绑绕过。
            if let Some(bad) = addrs
                .iter()
                .map(SocketAddr::ip)
                .find(|&ip| is_forbidden_ip(ip) && !is_tun_fake_ip(ip) && !is_tun_ula_ipv6(ip))
            {
                return Err(BlockedTarget(format!(
                    "安全策略拒绝远程图片访问本机或内网地址：{host} ({bad})"
                ))
                .into());
            }
            let has_fake_ipv4 = is_domain && addrs.iter().any(|a| is_tun_fake_ip(a.ip()));
            let kept: Vec<SocketAddr> = addrs
                .into_iter()
                .filter(|addr| {
                    let ip = addr.ip();
                    !is_forbidden_ip(ip) || (has_fake_ipv4 && is_tun_fake_ip(ip))
                })
                .collect();
            if kept.is_empty() {
                return Err(BlockedTarget(format!(
                    "安全策略拒绝远程图片访问本机或内网地址：{host} ({first_ip})"
                ))
                .into());
            }
            kept
        }
    };
    // IPv4 优先，避免宽带或代理环境下失效 IPv6 路由卡死连接超时。
    safe.sort_by_key(|a| a.is_ipv6());
    Ok(safe)
}

/// Clash/Mihomo TUN 双栈环境下伴随 Fake-IP (`198.18.0.0/15`) 返回的 ULA IPv6 (`fc00::/7`)，
/// 仅用于识别并过滤掉该 ULA 项本身（绝不放行 ULA 连接）。
fn is_tun_ula_ipv6(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
        IpAddr::V4(_) => false,
    }
}

/// 经 HTTP 代理发起请求前的 DNS 预检（只有桌面端走代理）：
/// 若本机 DNS 能够解析目标域名且命中的是本机/内网/云元数据地址，立即拒绝；
/// 若本机无直连 DNS（解析失败，由内网代理代解析），则依赖静态域名策略放行公网域名。
/// 这次预检与代理实际连接的地址可能不同（DNS rebinding），所以服务器端的严格模式从不走代理。
async fn validate_proxy_target(host: &str, port: u16, policy: Policy) -> Result<()> {
    validate_host_before_connect(host, policy)?;
    if policy.allows_private_net() || parse_literal_ip(host).is_some() {
        return Ok(());
    }
    if let Ok(resolved) = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::lookup_host((host, port)),
    )
    .await
        && let Ok(iter) = resolved
    {
        let addrs: Vec<SocketAddr> = iter.collect();
        if !addrs.is_empty() {
            let _ = filter_safe_addrs(host, addrs, policy)?;
        }
    }
    Ok(())
}

/// 解析域名并按策略过滤地址；解析失败或解析不出地址时报错（拒绝），之后只连接这里返回的地址。
async fn resolve_safe_addrs(host: &str, port: u16, policy: Policy) -> Result<Vec<SocketAddr>> {
    validate_host_before_connect(host, policy)?;
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("解析远程主机 {host}:{port} 失败"))?
        .collect();
    filter_safe_addrs(host, addrs, policy)
}

async fn fetch_once(
    url: &ParsedUrl,
    max_bytes: usize,
    policy: Policy,
    image_only: bool,
) -> Result<HttpResponse> {
    validate_host_before_connect(&url.host, policy)?;
    let proxy = if policy.uses_system_proxy() {
        detect_http_proxy(&url.host, url.https)
    } else {
        None
    };
    fetch_once_with_proxy(url, max_bytes, policy, image_only, proxy.as_ref()).await
}

async fn fetch_once_with_proxy(
    url: &ParsedUrl,
    max_bytes: usize,
    policy: Policy,
    image_only: bool,
    proxy: Option<&HttpProxy>,
) -> Result<HttpResponse> {
    validate_host_before_connect(&url.host, policy)?;
    if let Some(proxy) = proxy {
        if !policy.uses_system_proxy() {
            return Err(BlockedTarget("安全策略不允许经代理访问远程资源".into()).into());
        }
        validate_proxy_target(&url.host, url.port, policy).await?;
        let mut tcp = TcpStream::connect((proxy.host.as_str(), proxy.port))
            .await
            .with_context(|| format!("连接 HTTP 代理 {}:{} 失败", proxy.host, proxy.port))?;
        if url.https {
            establish_connect_tunnel(&mut tcp, &url.host, url.port, proxy, USER_AGENT).await?;
            let server_name =
                ServerName::try_from(url.host.clone()).map_err(|_| anyhow!("无效的 TLS 主机名"))?;
            let connector = tls_connector()?;
            let mut tls = connector
                .connect(server_name, tcp)
                .await
                .with_context(|| format!("与 {} 建立 TLS 失败", url.host))?;
            return exchange_http(&mut tls, url, None, max_bytes, image_only).await;
        }
        return exchange_http(&mut tcp, url, Some(proxy), max_bytes, image_only).await;
    }

    // 先解析并校验 DNS 结果，然后直接连接已校验的 SocketAddr，防止 DNS Rebinding 绕过。
    let addrs = resolve_safe_addrs(&url.host, url.port, policy).await?;
    let multi = addrs.len() > 1;
    let mut last_err: Option<String> = None;
    let mut connected = None;
    for addr in addrs {
        let attempt = if multi {
            match tokio::time::timeout(PER_ADDR_CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                Ok(res) => res.map_err(|e| e.to_string()),
                Err(_) => Err(format!("连接 {addr} 超时")),
            }
        } else {
            TcpStream::connect(addr).await.map_err(|e| e.to_string())
        };
        match attempt {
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
            last_err.unwrap_or_else(|| "无可用地址".into())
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
        exchange_http(&mut tls, url, None, max_bytes, image_only).await
    } else {
        let mut plain = tcp;
        exchange_http(&mut plain, url, None, max_bytes, image_only).await
    }
}

async fn exchange_http<S>(
    stream: &mut S,
    url: &ParsedUrl,
    http_proxy: Option<&HttpProxy>,
    max_bytes: usize,
    image_only: bool,
) -> Result<HttpResponse>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // 使用 HTTP/1.1 默认长连接，按 Content-Length / chunked 读完即停并由客户端关闭，
    // 避免服务端立即关连接时在某些 TLS 1.3 代理下混入外层 close_notify，或无 close_notify 时报 UnexpectedEof。
    let request_target = if http_proxy.is_some() && !url.https {
        url.absolute_uri()
    } else {
        url.path_and_query.clone()
    };
    let mut req = format!(
        "GET {request_target} HTTP/1.1\r\n\
         Host: {}\r\n\
         User-Agent: {USER_AGENT}\r\n\
         Accept: {ACCEPT_HEADER}\r\n\
         Accept-Encoding: identity\r\n",
        url.host_header()
    );
    if !url.https
        && let Some(auth) = http_proxy.and_then(|p| p.basic_auth.as_deref())
    {
        req.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    // 先逐行读出响应头（合计上限 64 KiB，含 1xx 临时响应），自动跳过 1xx 临时响应（如 100 Continue）。
    // 每行都按剩余额度读：一行再长也只读到额度为止，不会为了找换行把整行读进内存。
    let mut reader = BufReader::new(stream);
    let mut header_bytes = 0usize;
    let mut line_buf = Vec::new();
    let (status, location, content_type, content_length, chunked) = loop {
        let mut status: Option<u16> = None;
        let mut location = None;
        let mut content_type: Option<String> = None;
        let mut content_length: Option<usize> = None;
        let mut chunked = false;

        loop {
            let Some(n) = read_line_limited(
                &mut reader,
                &mut line_buf,
                MAX_HEADER_BYTES.saturating_sub(header_bytes),
            )
            .await?
            else {
                bail!("HTTP 响应头过大");
            };
            if n == 0 {
                bail!("服务器提前关闭连接");
            }
            header_bytes += n;
            let line = String::from_utf8_lossy(&line_buf);
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if status.is_none() {
                if trimmed.is_empty() {
                    continue;
                }
                let parsed_status: u16 = trimmed
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| anyhow!("无效的 HTTP 状态行：{trimmed}"))?;
                status = Some(parsed_status);
                continue;
            }
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if key.eq_ignore_ascii_case("location") {
                    location = Some(val.to_owned());
                } else if key.eq_ignore_ascii_case("content-type") {
                    content_type = Some(val.to_owned());
                } else if key.eq_ignore_ascii_case("content-length") {
                    content_length = val.parse::<usize>().ok();
                } else if key.eq_ignore_ascii_case("transfer-encoding")
                    && val.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }

        let status = status.ok_or_else(|| anyhow!("缺少 HTTP 状态行"))?;
        if (100..200).contains(&status) {
            continue;
        }
        break (status, location, content_type, content_length, chunked);
    };

    // 重定向和错误响应的正文用不上，不读，调用方据状态码处理。
    if !(200..300).contains(&status) {
        return Ok(HttpResponse {
            status,
            location,
            content_type,
            body: Vec::new(),
        });
    }

    if image_only && !is_image_content_type(content_type.as_deref()) {
        bail!(
            "远程资源不是图片（Content-Type：{}）",
            content_type.as_deref().unwrap_or("未声明")
        );
    }

    if let Some(len) = content_length
        && len > max_bytes
    {
        bail!("远程资源体积超过限制（{len} > {max_bytes}）");
    }

    let body = if chunked {
        let mut out = Vec::new();
        loop {
            let Some(n) =
                read_line_limited(&mut reader, &mut line_buf, MAX_CHUNK_LINE_BYTES).await?
            else {
                bail!("chunk 长度行过长");
            };
            if n == 0 {
                bail!("chunked 响应被截断");
            }
            let size_line = String::from_utf8_lossy(&line_buf);
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_hex, 16).context("chunk 十六进制长度无效")?;
            if size == 0 {
                // 尾部字段与响应头共用同样的合计上限。
                let mut trailer_bytes = 0usize;
                loop {
                    match read_line_limited(
                        &mut reader,
                        &mut line_buf,
                        MAX_HEADER_BYTES.saturating_sub(trailer_bytes),
                    )
                    .await
                    {
                        Ok(None) => bail!("chunked 尾部字段过大"),
                        Ok(Some(0)) => break,
                        Ok(Some(n)) => {
                            trailer_bytes += n;
                            if line_buf.iter().all(|b| matches!(b, b'\r' | b'\n')) {
                                break;
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
                        Err(err) => return Err(err.into()),
                    }
                }
                break;
            }
            if out.len().saturating_add(size) > max_bytes {
                bail!("chunked 远程资源超过体积上限");
            }
            let start = out.len();
            out.resize(start + size, 0);
            reader.read_exact(&mut out[start..]).await?;
            // 数据块后面紧跟 CRLF（宽容只有 LF 的写法），不接受别的内容。
            if read_line_limited(&mut reader, &mut line_buf, 2)
                .await?
                .is_none()
            {
                bail!("chunk 数据块后缺少换行");
            }
        }
        out
    } else if let Some(len) = content_length {
        let mut out = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut out).await?;
        }
        out
    } else {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if out.len().saturating_add(n) > max_bytes {
                        bail!("远程资源体积超过限制（>{max_bytes} 字节）");
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => {
                    break;
                }
                Err(err) => return Err(err.into()),
            }
        }
        out
    };

    Ok(HttpResponse {
        status,
        location,
        content_type,
        body,
    })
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
            Policy::AllowPrivateNetForTests,
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"\x89PNGDATA");

        let err = fetch_url_with_policy(
            &format!("http://127.0.0.1:{port}/huge"),
            Duration::from_secs(5),
            1024,
            Policy::AllowPrivateNetForTests,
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

        // 字面量 198.18.x.x、*.localhost 与尾点 localhost 仍被 SSRF 策略拒绝。
        for blocked in [
            "http://198.18.0.1/a.png",
            "http://sub.localhost/a.png",
            "http://localhost./a.png",
        ] {
            let err = fetch_url(blocked, Duration::from_secs(2), 1024)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("拒绝"),
                "URL {blocked} 应被拒绝，实际错误：{err:#}"
            );
        }
    }

    #[test]
    fn allows_tun_fake_ip_for_domains_and_prefers_ipv4() {
        // 域名经 FlClash / Clash TUN Fake-IP 解析到 198.18.x.x（即使双栈混带 ULA IPv6）应保留 198.18.x.x。
        let mixed = vec![
            "[fc00::1234]:443".parse::<SocketAddr>().unwrap(),
            "198.18.0.42:443".parse::<SocketAddr>().unwrap(),
        ];
        let safe = filter_safe_addrs("cdn.example.com", mixed, Policy::Desktop).unwrap();
        assert_eq!(safe, vec!["198.18.0.42:443".parse().unwrap()]);

        // 双栈公网地址按 IPv4 优先排序。
        let dual = vec![
            "[2606:2800:220:1:248:1893:25c8:1946]:443"
                .parse::<SocketAddr>()
                .unwrap(),
            "93.184.216.34:443".parse::<SocketAddr>().unwrap(),
        ];
        let ordered = filter_safe_addrs("example.com", dual, Policy::Desktop).unwrap();
        assert!(ordered[0].is_ipv4());
        assert!(ordered[1].is_ipv6());

        // 字面量 198.18.0.42 不按域名 Fake-IP 放行。
        let lit = vec!["198.18.0.42:443".parse::<SocketAddr>().unwrap()];
        assert!(filter_safe_addrs("198.18.0.42", lit, Policy::Desktop).is_err());

        // 域名若全部解析到私网/回环仍被拒绝。
        let priv_only = vec![
            "127.0.0.1:443".parse::<SocketAddr>().unwrap(),
            "192.168.1.1:443".parse::<SocketAddr>().unwrap(),
        ];
        assert!(filter_safe_addrs("evil.example", priv_only, Policy::Desktop).is_err());
    }

    #[tokio::test]
    async fn fetches_via_http_proxy_and_skips_interim_100_continue() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let proxy_server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req.starts_with("GET http://img.example.com/pic.png?w=200 HTTP/1.1\r\n"),
                "代理 HTTP 请求行应使用绝对 URI，实际：{req}"
            );
            assert!(req.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
            assert!(
                req.contains("Accept: image/png,image/jpeg,image/webp,image/gif,image/svg+xml")
            );
            let resp =
                b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n\x89PNG";
            sock.write_all(resp).await.unwrap();
        });

        let proxy = HttpProxy {
            host: "127.0.0.1".into(),
            port: addr.port(),
            basic_auth: Some("dXNlcjpwYXNz".into()),
        };
        let target = ParsedUrl::parse("HTTP://img.example.com/pic.png?w=200#top").unwrap();
        let resp = fetch_once_with_proxy(&target, 1024, Policy::Desktop, false, Some(&proxy))
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"\x89PNG");

        // 即使配置了代理，本地/私网目标以及内嵌内网 IP 的通配域名也必须在连代理前被拦截。
        for blocked in [
            "http://127.0.0.1:8080/secret",
            "http://127.0.0.1.nip.io/secret",
            "http://127-0-0-1.sslip.io/secret",
            "http://169.254.169.254.nip.io/latest/meta-data/",
            "http://10.0.0.1.xip.io/internal",
            "http://7f000001.nip.io/admin",
            "http://sub.localtest.me/secret",
            "http://printer.local/status",
            "http://metadata.internal/token",
        ] {
            let ssrf = ParsedUrl::parse(blocked).unwrap();
            let err = fetch_once_with_proxy(&ssrf, 1024, Policy::Desktop, false, Some(&proxy))
                .await
                .err()
                .unwrap_or_else(|| panic!("走代理时必须拦截 SSRF 目标：{blocked}"));
            assert!(
                is_blocked_target(&err),
                "SSRF 拦截应返回 BlockedTarget：{blocked} → {err:#}"
            );
        }

        // 混绑 127.0.0.1 与 Fake-IP 198.18.0.1 的 DNS 响应不得放行。
        let poisoned = vec![
            "127.0.0.1:443".parse::<SocketAddr>().unwrap(),
            "198.18.0.1:443".parse::<SocketAddr>().unwrap(),
        ];
        assert!(filter_safe_addrs("evil.example", poisoned, Policy::Desktop).is_err());

        proxy_server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_image_keeps_content_type_and_rejects_non_images() {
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
                let resp: &[u8] = if req.starts_with("GET /a.png ") {
                    b"HTTP/1.1 200 OK\r\nContent-Type: Image/PNG; foo=bar\r\nContent-Length: 4\r\n\r\n\x89PNG"
                } else if req.starts_with("GET /page ") {
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\n\r\n<b>x"
                } else if req.starts_with("GET /untyped ") {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n\x89PNG"
                } else {
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
                };
                let _ = sock.write_all(resp).await;
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        let img = fetch_resource_with_policy(
            &format!("{base}/a.png"),
            Duration::from_secs(5),
            1024,
            Policy::AllowPrivateNetForTests,
            true,
        )
        .await
        .unwrap();
        assert_eq!(img.body, b"\x89PNG");
        assert_eq!(img.content_type.as_deref(), Some("Image/PNG; foo=bar"));

        for path in ["/page", "/untyped"] {
            let err = fetch_resource_with_policy(
                &format!("{base}{path}"),
                Duration::from_secs(5),
                1024,
                Policy::AllowPrivateNetForTests,
                true,
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("不是图片"), "{path}: {err:#}");
            assert!(!is_blocked_target(&err));
        }

        let err = fetch_resource_with_policy(
            &format!("{base}/missing"),
            Duration::from_secs(5),
            1024,
            Policy::AllowPrivateNetForTests,
            true,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
        server.abort();

        // 不允许内网时，本机地址在连接前就以 BlockedTarget 拒绝。
        let err = fetch_image_strict(&format!("{base}/a.png"), Duration::from_secs(2), 1024)
            .await
            .unwrap_err();
        assert!(is_blocked_target(&err), "{err:#}");
    }

    fn addrs(list: &[&str]) -> Vec<SocketAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    /// 回归（低危 6）：服务器端严格模式不豁免代理软件的 Fake-IP 网段，解析结果里只要有一个被拒绝的地址
    /// 就整批拒绝；桌面端照旧放行 Fake-IP。
    #[test]
    fn strict_policy_has_no_fake_ip_exemption() {
        let fake = addrs(&["198.18.0.42:443"]);
        assert_eq!(
            filter_safe_addrs("cdn.example.com", fake.clone(), Policy::Desktop).unwrap(),
            fake
        );
        let err = filter_safe_addrs("cdn.example.com", fake, Policy::Strict).unwrap_err();
        assert!(is_blocked_target(&err), "{err:#}");
        for poisoned in [
            addrs(&["[fc00::1234]:443", "198.18.0.42:443"]),
            addrs(&["93.184.216.34:443", "[64:ff9b::a9fe:a9fe]:443"]),
            addrs(&["93.184.216.34:443", "[::a00:1]:443"]),
        ] {
            let err = filter_safe_addrs("evil.example", poisoned, Policy::Strict).unwrap_err();
            assert!(is_blocked_target(&err), "{err:#}");
        }
        // 纯公网地址照常放行，IPv4 优先。
        let ordered = filter_safe_addrs(
            "example.com",
            addrs(&[
                "[2606:2800:220:1:248:1893:25c8:1946]:443",
                "93.184.216.34:443",
            ]),
            Policy::Strict,
        )
        .unwrap();
        assert!(ordered[0].is_ipv4() && ordered[1].is_ipv6());
    }

    /// 回归（低危 6）：严格模式补齐 IPv6 网段：IPv4 兼容地址、内嵌内网 IPv4 的 NAT64 / 6to4 地址、
    /// 本地用 NAT64 前缀、Teredo 等一律拒绝；内嵌公网 IPv4 的 NAT64 / 6to4 地址照常放行。
    #[test]
    fn strict_policy_blocks_ipv6_ranges_that_reach_internal_hosts() {
        for blocked in [
            "::7f00:1",
            "::a9fe:a9fe",
            "::a00:1",
            "::5db8:d822",
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::c0a8:101",
            "64:ff9b::c612:1",
            "64:ff9b:1::5db8:d822",
            "2002:7f00:1::1",
            "2002:a9fe:a9fe::",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "100::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "3fff::1",
            "5f00::1",
            "::ffff:198.18.0.1",
            "fd00::1",
            "::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_forbidden_ip_strict(ip), "{blocked} 应被严格模式拒绝");
            let err = check_remote_url_strict(&format!("http://[{blocked}]/a.png")).unwrap_err();
            assert!(is_blocked_target(&err), "{blocked}：{err:#}");
        }
        for allowed in [
            "64:ff9b::5db8:d822",
            "2002:5db8:d822::1",
            "2606:2800:220:1:248:1893:25c8:1946",
            "93.184.216.34",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_forbidden_ip_strict(ip), "{allowed} 应放行");
        }
    }

    /// 回归（低危 6）：严格模式从不经代理访问（经代理时只能做一次可被 DNS rebinding 绕过的预检）：
    /// 给了代理也直接拒绝，代理收不到任何连接。
    #[tokio::test]
    async fn strict_policy_never_goes_through_a_proxy() {
        assert!(!Policy::Strict.uses_system_proxy());
        assert!(Policy::Desktop.uses_system_proxy());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = HttpProxy {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            basic_auth: None,
        };
        let target = ParsedUrl::parse("http://img.example.com/a.png").unwrap();
        let err = fetch_once_with_proxy(&target, 1024, Policy::Strict, true, Some(&proxy))
            .await
            .err()
            .expect("严格模式不应经代理访问");
        assert!(is_blocked_target(&err), "{err:#}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "代理不应收到连接"
        );
    }

    #[test]
    fn check_remote_url_separates_invalid_urls_from_blocked_hosts() {
        assert!(check_remote_url_strict("https://example.com/a.png").is_ok());
        assert!(check_remote_url_strict("http://93.184.216.34/a.png").is_ok());

        for invalid in ["ftp://example.com/a.png", "not a url", "file:///etc/passwd"] {
            let err = check_remote_url_strict(invalid).unwrap_err();
            assert!(!is_blocked_target(&err), "{invalid} 应是无效 URL：{err:#}");
        }
        for blocked in [
            "http://127.0.0.1/a.png",
            "http://localhost/a.png",
            "http://[::1]/a.png",
            "http://169.254.169.254/latest",
            "http://10.1.2.3/x",
            "http://127.0.0.1.nip.io/x",
        ] {
            let err = check_remote_url_strict(blocked).unwrap_err();
            assert!(is_blocked_target(&err), "{blocked} 应被拦截：{err:#}");
        }
        assert!(is_image_content_type(Some("image/webp")));
        assert!(!is_image_content_type(Some("image/")));
        assert!(!is_image_content_type(Some("text/plain")));
        assert!(!is_image_content_type(None));
    }

    /// 回归（中危 3）：上游发一行没有换行的超长响应头、超长 chunk 长度行或超长尾部字段时，
    /// 在额度内就失败，不会把 48 MiB 读进内存。
    #[tokio::test]
    async fn endless_header_and_chunk_lines_fail_within_budget() {
        use std::sync::atomic::Ordering;

        use crate::http_client::test_io::EndlessResponse;

        const ENDLESS: usize = 48 * 1024 * 1024;
        let url = ParsedUrl::parse("http://img.example.com/a.png").unwrap();
        let head =
            b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut with_trailer = head.to_vec();
        with_trailer.extend_from_slice(b"4\r\n\x89PNG\r\n0\r\nX-Trailer: ");
        let cases: [(&[u8], u8, &str, usize); 4] = [
            (
                b"HTTP/1.1 200 OK\r\nX-Big: ",
                b'a',
                "响应头过大",
                MAX_HEADER_BYTES,
            ),
            (
                b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nX-Big: ",
                b'a',
                "响应头过大",
                MAX_HEADER_BYTES,
            ),
            (head, b'f', "chunk 长度行过长", MAX_CHUNK_LINE_BYTES),
            (&with_trailer, b'a', "尾部字段过大", MAX_HEADER_BYTES),
        ];
        for (prefix, filler, expected, budget) in cases {
            let (mut stream, served) = EndlessResponse::new(prefix, filler, ENDLESS);
            let err = exchange_http(&mut stream, &url, None, 1024 * 1024, true)
                .await
                .err()
                .unwrap_or_else(|| panic!("应当失败：{expected}"));
            assert!(format!("{err:#}").contains(expected), "{err:#}");
            let read = served.load(Ordering::Relaxed);
            assert!(
                read <= prefix.len() + budget + 32 * 1024,
                "{expected}：读了 {read} 字节"
            );
        }

        // 数据块后面跟的不是换行：拒绝，不去读后面的内容。
        let mut bad_crlf = head.to_vec();
        bad_crlf.extend_from_slice(b"4\r\n\x89PNGxx");
        let (mut stream, _) = EndlessResponse::new(&bad_crlf, b'x', ENDLESS);
        let err = exchange_http(&mut stream, &url, None, 1024 * 1024, true)
            .await
            .err()
            .expect("应当失败");
        assert!(format!("{err:#}").contains("缺少换行"), "{err:#}");

        // 额度内的正常 chunked 响应照常读完。
        let mut ok = head.to_vec();
        ok.extend_from_slice(b"4;ext=1\r\n\x89PNG\r\n0\r\nX-Trailer: 1\r\n\r\n");
        let (mut stream, _) = EndlessResponse::new(&ok, b'z', 0);
        let resp = exchange_http(&mut stream, &url, None, 1024, true)
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"\x89PNG");
    }

    #[test]
    fn resolves_relative_and_query_redirects() {
        let base = ParsedUrl::parse("HTTPS://cdn.example.com/dir/a.png?old=1").unwrap();
        assert_eq!(
            resolve_redirect(&base, "?new=2").unwrap(),
            "https://cdn.example.com/dir/a.png?new=2"
        );
        assert_eq!(
            resolve_redirect(&base, "../b.png").unwrap(),
            "https://cdn.example.com/b.png"
        );
        assert_eq!(
            resolve_redirect(&base, "//other.example.com/c.png").unwrap(),
            "https://other.example.com/c.png"
        );
    }
}
