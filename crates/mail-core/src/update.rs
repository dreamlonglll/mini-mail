//! 版本自检、GitHub Release 查询、流式下载与 fail-closed SHA256 校验（无界面依赖）。
//!
//! 设计对齐 `mini-term` 的更新检查与在线更新体系，直接复用工作区已有的
//! `tokio` + `tokio-rustls` + `ring`（零新增网络/哈希依赖）：
//! - 拉取 GitHub `/releases?per_page=30` 列表而不是 `/releases/latest`（后者永不含预览版），
//!   在本地按 SemVer §11.4 与用户的预览版偏好决定最新可用版本；
//! - 期望 SHA256 **绝不经由自定义镜像**：优先使用直连官方 GitHub API 响应里该资产的
//!   `digest` 字段（`sha256:<64 hex>`），缺失时回退直连官方 `SHA256SUMS.txt`；两者均
//!   拿不到则 fail-closed 拒绝安装；
//! - 安装包本身允许走可选镜像模板（含 `{tag}` / `{asset}`），流式写入 `.part` 临时文件、
//!   重读磁盘做字节数与 SHA256 最终校验后再原子落位到 `{updates_dir}/{version}/{asset}`；
//! - HTTP 客户端自动遵循 `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY` 与 Windows 系统代理。

use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;

use rustls::pki_types::ServerName;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

use crate::tls::tls_connector;

/// GitHub 仓库路径（`<owner>/<repo>`）。
pub const GITHUB_REPO: &str = "dreamlonglll/mini-mail";
/// 项目仓库首页链接。
pub const GITHUB_REPO_URL: &str = "https://github.com/dreamlonglll/mini-mail";
/// 连接到收到响应头的超时（含代理隧道与重定向单跳）。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 流式下载连续无数据的停滞超时。
pub const STALL_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_RELEASES_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_SHA256SUMS_BYTES: usize = 1024 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 6;
const USER_AGENT: &str = concat!("mini-mail/", env!("CARGO_PKG_VERSION"));

static PART_SEQ: AtomicU64 = AtomicU64::new(0);

// ─── 语义版本与频道规则（纯函数） ──────────────────────────────────

/// 语义版本比较（SemVer §11）：
/// 去前导 `v`/`V`，忽略 `+` 后的 build metadata；主干按 `.` 分段数值比较（缺段按 0）；
/// 主干相同时正式版 > 预发布（`1.0.0 > 1.0.0-beta`），同有预发布时按 §11.4 逐段比较。
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    fn parse(s: &str) -> (Vec<u64>, Option<&str>) {
        let s = s.trim().trim_start_matches(['v', 'V']);
        let s = s.split('+').next().unwrap_or(s);
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) => (core, (!pre.is_empty()).then_some(pre)),
            None => (s, None),
        };
        let nums = core
            .split('.')
            .map(|seg| {
                seg.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            })
            .collect();
        (nums, pre)
    }
    let ((a_num, a_pre), (b_num, b_pre)) = (parse(a), parse(b));
    for i in 0..a_num.len().max(b_num.len()) {
        let l = a_num.get(i).copied().unwrap_or(0);
        let r = b_num.get(i).copied().unwrap_or(0);
        if l != r {
            return l.cmp(&r);
        }
    }
    match (a_pre, b_pre) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(l), Some(r)) => compare_prerelease(l, r),
    }
}

/// 预发布段比较（SemVer §11.4）：按 `.` 拆标识符，纯数字按数值且恒小于字母数字标识符，
/// 其余按 ASCII 字典序；前缀相同时段多者大（`beta < beta.2 < beta.10 < rc`）。
fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let (mut a_ids, mut b_ids) = (a.split('.'), b.split('.'));
    loop {
        match (a_ids.next(), b_ids.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(l), Some(r)) => {
                let ord = match (l.parse::<u64>(), r.parse::<u64>()) {
                    (Ok(ln), Ok(rn)) => ln.cmp(&rn),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => l.cmp(r),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// 版本号/tag 带 `-` 预发布段（如 `v0.2.0-pre`）即视为预览版。
pub fn is_prerelease(version: &str) -> bool {
    version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split('+')
        .next()
        .unwrap_or("")
        .contains('-')
}

/// 判断是否为桌面端发布 tag：可选 `v`/`V` 前缀后紧跟数字（如 `v0.2.0`、`0.2.0-beta.1`）。
pub fn is_desktop_release_tag(tag: &str) -> bool {
    let tag = tag.trim();
    let rest = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    rest.starts_with(|c: char| c.is_ascii_digit())
}

/// ISO 时间戳格式化为 `2026/12/13`。
pub fn format_published_at(iso: &str) -> String {
    let date = iso.split('T').next().unwrap_or(iso);
    let mut parts = date.split('-');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(y), Some(m), Some(d)) if y.len() == 4 && !m.is_empty() && !d.is_empty() => format!(
            "{y}/{}/{}",
            m.trim_start_matches('0'),
            d.trim_start_matches('0')
        ),
        _ => iso.to_string(),
    }
}

/// 格式化字节数为人类可读字符串（`B` / `KB` / `MB` / `GB`）。
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Release 里的单个附件资产（安装包、校验和文件等）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: u64,
    pub download_url: String,
    /// GitHub API 返回的 `digest` 字段（`"sha256:<64 hex>"`）解析出的小写 SHA256。
    pub sha256: Option<String>,
}

/// 一条 GitHub Release 的摘要信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub url: String,
    pub published_at: String,
    pub prerelease: bool,
    pub body: String,
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseInfo {
    /// 按精确文件名查找一条 release 资产。
    pub fn find_asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == name)
    }

    /// 是否属于预览版：GitHub 标为 `prerelease` 或版本号含预发布段均算。
    pub fn is_prerelease(&self) -> bool {
        self.prerelease || is_prerelease(&self.version)
    }
}

/// 解析 GitHub API 资产上的 `digest` 字段（`"sha256:<64 hex>"`）。
pub fn parse_sha256_digest(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(hex.to_ascii_lowercase())
}

/// 从 GitHub `/releases` JSON 数组解析公开的桌面端 release 列表。
pub fn parse_releases_json(json: &serde_json::Value) -> Vec<ReleaseInfo> {
    json.as_array()
        .map(|list| {
            list.iter()
                .filter(|r| !r.get("draft").and_then(|v| v.as_bool()).unwrap_or(false))
                .filter(|r| {
                    r.get("tag_name")
                        .and_then(|v| v.as_str())
                        .is_some_and(is_desktop_release_tag)
                })
                .map(|r| {
                    let field = |name: &str| {
                        r.get(name)
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string()
                    };
                    let assets = r
                        .get("assets")
                        .and_then(|v| v.as_array())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| {
                                    let name = item.get("name")?.as_str()?.trim();
                                    let download_url =
                                        item.get("browser_download_url")?.as_str()?.trim();
                                    let size = item.get("size")?.as_u64()?;
                                    if name.is_empty() || download_url.is_empty() || size == 0 {
                                        return None;
                                    }
                                    let sha256 = item
                                        .get("digest")
                                        .and_then(|v| v.as_str())
                                        .and_then(parse_sha256_digest);
                                    Some(ReleaseAsset {
                                        name: name.to_string(),
                                        size,
                                        download_url: download_url.to_string(),
                                        sha256,
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    ReleaseInfo {
                        version: field("tag_name"),
                        url: field("html_url"),
                        published_at: field("published_at"),
                        prerelease: r
                            .get("prerelease")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        body: field("body"),
                        assets,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 解析本次检查是否包含预览版：显式偏好优先，缺省跟随当前版本。
pub fn resolve_include_prerelease(preference: Option<bool>, current: &str) -> bool {
    preference.unwrap_or_else(|| is_prerelease(current))
}

/// 按频道规则挑出最新的一条 release（不保证比当前版本新）。
pub fn pick_latest(releases: Vec<ReleaseInfo>, include_prerelease: bool) -> Option<ReleaseInfo> {
    releases
        .into_iter()
        .filter(|r| include_prerelease || !r.is_prerelease())
        .max_by(|x, y| compare_versions(&x.version, &y.version))
}

/// 只有严格比 `current` 更新时才返回 `Some`。
pub fn pick_newer(release: ReleaseInfo, current: &str) -> Option<ReleaseInfo> {
    compare_versions(&release.version, current)
        .is_gt()
        .then_some(release)
}

/// 启动自检查到的版本是否应该在侧栏高亮提醒：符合当前频道、严格更新、且不等于用户忽略的那一版。
pub fn should_announce(
    latest: &ReleaseInfo,
    current: &str,
    ignored: Option<&str>,
    include_prerelease: bool,
) -> bool {
    (include_prerelease || !latest.is_prerelease())
        && compare_versions(&latest.version, current).is_gt()
        && !ignored.is_some_and(|v| compare_versions(&latest.version, v).is_eq())
}

// ─── 平台资产匹配与校验和解析 ─────────────────────────────────────

/// 各发布平台的安装包目标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateTarget {
    WindowsX64,
    MacosArm64,
    MacosX64,
    LinuxDebX64,
    LinuxTarX64,
}

/// 根据 release tag 与平台目标生成与 `.github/workflows/release.yml` 精确对齐的安装包文件名。
pub fn expected_asset_name(tag: &str, target: UpdateTarget) -> String {
    let version = tag.trim().trim_start_matches(['v', 'V']);
    match target {
        UpdateTarget::WindowsX64 => format!("Mini-Mail_{version}_x64-setup.exe"),
        UpdateTarget::MacosArm64 => format!("Mini-Mail_{version}_aarch64.dmg"),
        UpdateTarget::MacosX64 => format!("Mini-Mail_{version}_x64.dmg"),
        UpdateTarget::LinuxDebX64 => {
            let deb_version = version.replace('-', "~");
            format!("Mini-Mail_{deb_version}_amd64.deb")
        }
        UpdateTarget::LinuxTarX64 => format!("Mini-Mail_{version}_amd64.tar.gz"),
    }
}

/// 在 `release.assets` 中精确查找匹配目标平台的安装包。
pub fn select_asset(release: &ReleaseInfo, target: UpdateTarget) -> Option<ReleaseAsset> {
    let wanted = expected_asset_name(&release.version, target);
    release.find_asset(&wanted).cloned()
}

/// 探测当前运行平台对应的发布目标。
pub fn current_target() -> Option<UpdateTarget> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some(UpdateTarget::WindowsX64)
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some(UpdateTarget::MacosArm64)
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Some(UpdateTarget::MacosX64)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let exe = std::env::current_exe().ok();
        Some(classify_linux_target(exe.as_deref()))
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        None
    }
}

/// Linux 上按 `current_exe` 是否位于 `/usr/lib/mini-mail` 区分 `.deb` 安装版与 `.tar.gz` 便携版。
pub fn classify_linux_target(exe: Option<&Path>) -> UpdateTarget {
    if exe.is_some_and(|path| path.starts_with("/usr/lib/mini-mail")) {
        UpdateTarget::LinuxDebX64
    } else {
        UpdateTarget::LinuxTarX64
    }
}

/// 匹配当前运行平台在这条 release 中的安装包资产。
pub fn match_asset(release: &ReleaseInfo) -> Option<ReleaseAsset> {
    select_asset(release, current_target()?)
}

/// 校验自定义更新镜像模板是否合法：必须以 `http://` 或 `https://` 开头、含 `{asset}` 且不含空白。
pub fn is_valid_download_template(template: &str) -> bool {
    let t = template.trim();
    (t.starts_with("https://") || t.starts_with("http://"))
        && t.contains("{asset}")
        && !t.chars().any(char::is_whitespace)
}

/// 解析安装包的下载地址：配置了非空镜像模板时按模板替换 `{tag}` / `{asset}`，否则直连官方。
pub fn resolve_installer_url(
    template: Option<&str>,
    tag: &str,
    asset: &ReleaseAsset,
) -> Result<String, UpdateError> {
    let custom = template.map(str::trim).filter(|s| !s.is_empty());
    if let Some(tpl) = custom {
        if !is_valid_download_template(tpl) {
            return Err(UpdateError::Template);
        }
        Ok(tpl.replace("{tag}", tag).replace("{asset}", &asset.name))
    } else {
        Ok(asset.download_url.clone())
    }
}

/// 从标准 `sha256sum` 格式文本中解析指定资产名对应的 64 位小写 SHA256。
/// 兼容 `<hex>  <name>`、`<hex> *<name>`、`./<name>`。
pub fn parse_sha256sums(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(split_at) = line.find(char::is_whitespace) else {
            continue;
        };
        let hash = &line[..split_at];
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let rest = line[split_at..].trim_start();
        let name = rest.strip_prefix('*').unwrap_or(rest);
        let name = name.strip_prefix("./").unwrap_or(name);
        if name == asset_name {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

// ─── 缓存目录、安全路径与清理 ─────────────────────────────────────

/// 返回默认的在线更新安装包缓存目录：
/// - 设了 `MINI_MAIL_DATA_DIR` 时为 `{MINI_MAIL_DATA_DIR}/updates`；
/// - 否则为 `{local_data_dir}/mini-mail/updates`（Windows 即 `%LOCALAPPDATA%\mini-mail\updates`，
///   与 NSIS 安装器 `UPDATES_DIR` 保持一致；与 Roaming 下的邮件库隔离）。
pub fn default_updates_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MINI_MAIL_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("updates");
    }
    dirs::data_local_dir()
        .or_else(dirs::data_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("mini-mail")
        .join("updates")
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control)
}

fn sanitize_version_dir(version: &str) -> Option<String> {
    let cleaned: String = version
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
        .collect();
    if is_safe_filename(&cleaned) {
        Some(cleaned)
    } else {
        None
    }
}

/// 目标缓存路径：`{updates_root}/{version}/{asset_name}`（防止路径穿越）。
pub fn cached_installer_path(
    updates_root: &Path,
    version: &str,
    asset_name: &str,
) -> Result<PathBuf, UpdateError> {
    let ver_dir = sanitize_version_dir(version)
        .ok_or_else(|| UpdateError::Io(format!("非法版本目录名：{version}")))?;
    if !is_safe_filename(asset_name) {
        return Err(UpdateError::Io(format!("非法资产文件名：{asset_name}")));
    }
    Ok(updates_root.join(ver_dir).join(asset_name))
}

/// 流式计算本地文件的 SHA256（小写 64 位 hex）与精确字节数。
pub fn sha256_file(path: &Path) -> Result<(String, u64), UpdateError> {
    let mut file = File::open(path)
        .map_err(|err| UpdateError::Io(format!("打开 {} 失败：{err}", path.display())))?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| UpdateError::Io(format!("读取 {} 失败：{err}", path.display())))?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
        total += n as u64;
    }
    let digest = ctx.finish();
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok((hex, total))
}

/// 清理 `updates/` 中不高于当前版本的旧安装包目录及残留 `.part-*` 临时文件。
pub fn cleanup_stale_updates_in(updates_root: &Path, current_version: &str) {
    let Ok(entries) = fs::read_dir(updates_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(".part-") {
            let _ = fs::remove_file(&path);
            continue;
        }
        if path.is_dir() && !compare_versions(name_str, current_version).is_gt() {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// 规范化 Windows 路径用于目录相等判断（去 `\\?\`、统一 `\`、去尾 `\`、ASCII 忽略大小写）。
pub fn normalize_windows_dir(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(&raw);
    let unified = stripped.replace('/', "\\");
    unified.trim_end_matches('\\').to_ascii_lowercase()
}

// ─── 错误类型与下载进度 ──────────────────────────────────────────

/// 下载 / 校验 / 安装更新的失败原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateError {
    /// 当前系统或 CPU 架构无对应的自动安装包。
    UnsupportedPlatform,
    /// 该 release 下未找到当前平台的安装包资产。
    AssetMissing,
    /// 拿不到官方 SHA256（API 未附 digest 且无合法 SHA256SUMS.txt 条目），拒绝安装。
    ChecksumUnavailable,
    /// 自定义下载镜像模板非法。
    Template,
    /// 连接服务器超时或失败。
    Connect(String),
    /// 服务器返回非 2xx HTTP 状态码。
    Http(u16),
    /// 下载长时间无数据。
    Stalled,
    /// 下载内容超过声明大小。
    TooLarge,
    /// 文件 SHA256 或字节数与官方不符。
    Integrity,
    /// 本地文件读写错误。
    Io(String),
    /// 其他网络传输错误。
    Network(String),
    /// 启动安装程序或打开文件管理器失败。
    Launch(String),
}

impl UpdateError {
    /// 用户可读的中文错误说明。
    pub fn describe(&self) -> String {
        match self {
            Self::UnsupportedPlatform => "当前系统架构暂不支持应用内自动更新".into(),
            Self::AssetMissing => "该版本尚未包含当前平台的安装包".into(),
            Self::ChecksumUnavailable => "无法获取官方 SHA256 校验值，已中止安装".into(),
            Self::Template => {
                "自定义下载源模板格式无效（需以 http(s):// 开头、包含 {asset} 且不含空格）".into()
            }
            Self::Connect(detail) => format!("连接下载源失败：{detail}"),
            Self::Http(status) => format!("下载源返回 HTTP {status}"),
            Self::Stalled => format!("超过 {} 秒未收到数据，下载已超时", STALL_TIMEOUT.as_secs()),
            Self::TooLarge => "下载体积超出官方声明的大小上限".into(),
            Self::Integrity => "安装包 SHA256 完整性校验未通过，已丢弃文件".into(),
            Self::Io(detail) => format!("读写本地文件失败：{detail}"),
            Self::Network(detail) => format!("网络传输中断：{detail}"),
            Self::Launch(detail) => format!("启动安装程序失败：{detail}"),
        }
    }
}

/// 下载阶段回调（供 UI 状态机实时更新进度条）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadProgress {
    FetchingChecksum,
    Downloading { received: u64, total: u64 },
    Verifying,
}

// ─── 高层异步接口（Release 查询 & 流式下载校验） ────────────────────

/// 拉取 GitHub Releases 列表（异步）。
pub async fn fetch_releases() -> Result<Vec<ReleaseInfo>, String> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases?per_page=30");
    fetch_releases_from(&url).await
}

/// 从指定 Releases API URL 拉取并解析公开的桌面端 release 列表（便于本地回环测试）。
pub async fn fetch_releases_from(api_url: &str) -> Result<Vec<ReleaseInfo>, String> {
    let bytes = match fetch_bytes_with_redirects(
        api_url,
        "application/vnd.github+json",
        MAX_RELEASES_JSON_BYTES,
        None,
    )
    .await
    {
        Ok(b) => b,
        Err(UpdateError::Http(404)) => return Err("尚未发布任何版本".into()),
        Err(UpdateError::Http(status)) => return Err(format!("请求 GitHub 失败（HTTP {status}）")),
        Err(UpdateError::Connect(e) | UpdateError::Network(e)) => {
            log::warn!("[update] 检查更新失败：{e}");
            return Err("检查更新失败，请检查网络或代理后稍后重试".into());
        }
        Err(err) => return Err(err.describe()),
    };

    let json: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析发布信息失败：{e}"))?;
    let releases = parse_releases_json(&json);
    if releases.is_empty() {
        return Err("尚未发布任何版本".into());
    }
    Ok(releases)
}

/// 拉取列表并按频道挑出最新版（设置 → 关于页手动检查用）。
pub async fn fetch_latest_release(include_prerelease: bool) -> Result<ReleaseInfo, String> {
    pick_latest(fetch_releases().await?, include_prerelease)
        .ok_or_else(|| "当前频道暂无可用版本".into())
}

/// 启动静默自检：拉取最新 release，严格比当前版本新才返回 `Some`，任何失败均返回 `None`。
pub async fn newer_release(current: &str, include_prerelease: bool) -> Option<ReleaseInfo> {
    pick_newer(
        fetch_latest_release(include_prerelease).await.ok()?,
        current,
    )
}

/// 同步阻塞封装（供不直接依赖 `tokio` 的桌面壳在独立后台线程调用）。
pub fn fetch_latest_release_blocking(include_prerelease: bool) -> Result<ReleaseInfo, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("无法初始化后台网络运行时：{err}"))?;
    rt.block_on(fetch_latest_release(include_prerelease))
}

/// 同步阻塞版启动静默自检。
pub fn newer_release_blocking(current: &str, include_prerelease: bool) -> Option<ReleaseInfo> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(newer_release(current, include_prerelease))
}

/// 取消句柄（对上层隐藏 `tokio` 通道类型）。
pub struct DownloadCancelHandle {
    tx: Option<oneshot::Sender<()>>,
}

impl DownloadCancelHandle {
    /// 发送取消信号，立即中止进行中的下载或校验和拉取。
    pub fn cancel(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
    }
}

/// 取消信号接收端（配对 [`DownloadCancelHandle`] 使用）。
pub struct DownloadCancelToken {
    rx: oneshot::Receiver<()>,
}

/// 创建一对下载取消控制句柄与令牌。
pub fn download_cancel_pair() -> (DownloadCancelHandle, DownloadCancelToken) {
    let (tx, rx) = oneshot::channel();
    (
        DownloadCancelHandle { tx: Some(tx) },
        DownloadCancelToken { rx },
    )
}

/// 同步阻塞版端到端下载与 SHA256 校验（供独立后台线程直接调用）。
#[allow(clippy::too_many_arguments)]
pub fn download_and_verify_installer_blocking(
    updates_root: &Path,
    release: &ReleaseInfo,
    asset: &ReleaseAsset,
    download_template: Option<&str>,
    cancel: DownloadCancelToken,
    on_progress: impl FnMut(DownloadProgress),
) -> Result<Option<PathBuf>, UpdateError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| UpdateError::Network(format!("创建下载运行时失败：{err}")))?;
    rt.block_on(download_and_verify_installer(
        updates_root,
        release,
        asset,
        download_template,
        cancel.rx,
        on_progress,
    ))
}

/// 从官方 `SHA256SUMS.txt` 拉取并解析指定资产的期望 SHA256。
pub async fn fetch_sha256_from_sums(
    url: &str,
    asset_name: &str,
    cancel: Option<&mut oneshot::Receiver<()>>,
) -> Result<String, UpdateError> {
    let bytes =
        fetch_bytes_with_redirects(url, "text/plain,*/*;q=0.8", MAX_SHA256SUMS_BYTES, cancel)
            .await?;
    let text = String::from_utf8(bytes).map_err(|_| UpdateError::ChecksumUnavailable)?;
    parse_sha256sums(&text, asset_name).ok_or(UpdateError::ChecksumUnavailable)
}

/// 端到端下载并校验更新安装包：
/// 1. 获取官方期望 SHA256（优先 API `digest`，缺省直连官方 `SHA256SUMS.txt`，绝不走镜像）；
/// 2. 若本地缓存文件已存在且大小 + SHA256 吻合，直接复用；
/// 3. 否则按下载地址（允许走镜像模板）流式写入 `.part` 文件并回调进度；
/// 4. 重读磁盘文件做最终字节数 + SHA256 校验，通过后原子重命名落位。
///
/// 取消时返回 `Ok(None)` 并尽力清理临时文件；成功返回 `Ok(Some(final_path))`。
#[allow(clippy::too_many_arguments)]
pub async fn download_and_verify_installer(
    updates_root: &Path,
    release: &ReleaseInfo,
    asset: &ReleaseAsset,
    download_template: Option<&str>,
    mut cancel_rx: oneshot::Receiver<()>,
    mut on_progress: impl FnMut(DownloadProgress),
) -> Result<Option<PathBuf>, UpdateError> {
    let final_path = cached_installer_path(updates_root, &release.version, &asset.name)?;
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| UpdateError::Io(format!("创建 {} 失败：{err}", parent.display())))?;
    }

    // 1. 取官方期望 SHA256（绝不经自定义镜像）
    let expected_sha256 = if let Some(hash) = asset.sha256.clone() {
        hash
    } else {
        let Some(sums_asset) = release.find_asset("SHA256SUMS.txt") else {
            return Err(UpdateError::ChecksumUnavailable);
        };
        on_progress(DownloadProgress::FetchingChecksum);
        match fetch_sha256_from_sums(&sums_asset.download_url, &asset.name, Some(&mut cancel_rx))
            .await
        {
            Ok(hash) => hash,
            Err(UpdateError::Network(msg)) if msg == "__cancelled__" => return Ok(None),
            Err(err) => return Err(err),
        }
    };

    if is_cancelled(&mut cancel_rx) {
        return Ok(None);
    }

    // 2. 检查本地是否已有完整校验缓存
    if final_path.is_file() {
        on_progress(DownloadProgress::Verifying);
        match sha256_file(&final_path) {
            Ok((actual, size)) if size == asset.size && actual == expected_sha256 => {
                return Ok(Some(final_path));
            }
            _ => {
                let _ = fs::remove_file(&final_path);
            }
        }
    }

    // 3. 解析下载地址（此处允许自定义镜像模板）
    let download_url = resolve_installer_url(download_template, &release.version, asset)?;
    on_progress(DownloadProgress::Downloading {
        received: 0,
        total: asset.size,
    });

    let seq = PART_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let part_path = updates_root.join(format!(".part-{}-{seq}", std::process::id()));

    let download_res = fetch_to_file_with_redirects(
        &download_url,
        &part_path,
        asset.size,
        &mut cancel_rx,
        |received| {
            on_progress(DownloadProgress::Downloading {
                received,
                total: asset.size,
            });
        },
    )
    .await;

    match download_res {
        Ok(true) => {}
        Ok(false) => {
            remove_part_best_effort(&part_path);
            return Ok(None);
        }
        Err(err) => {
            remove_part_best_effort(&part_path);
            return Err(err);
        }
    }

    // 4. 重读磁盘文件做最终 SHA256 + 字节数校验
    on_progress(DownloadProgress::Verifying);
    match sha256_file(&part_path) {
        Ok((actual, size)) if size == asset.size && actual == expected_sha256 => {}
        Ok(_) => {
            remove_part_best_effort(&part_path);
            return Err(UpdateError::Integrity);
        }
        Err(err) => {
            remove_part_best_effort(&part_path);
            return Err(err);
        }
    }

    if is_cancelled(&mut cancel_rx) {
        remove_part_best_effort(&part_path);
        return Ok(None);
    }

    // 5. 原子落位
    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    if let Err(err) = fs::rename(&part_path, &final_path) {
        remove_part_best_effort(&part_path);
        return Err(UpdateError::Io(format!(
            "落位安装包 {} 失败：{err}",
            final_path.display()
        )));
    }
    Ok(Some(final_path))
}

fn is_cancelled(rx: &mut oneshot::Receiver<()>) -> bool {
    !matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty))
}

fn remove_part_best_effort(path: &Path) {
    for attempt in 0..3 {
        match fs::remove_file(path) {
            Ok(()) => return,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < 2 => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => return,
        }
    }
}

// ─── 轻量代理感知 HTTP/HTTPS 流式客户端 ───────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedUrl {
    fn parse(raw: &str) -> Result<ParsedUrl, UpdateError> {
        let (https, rest) = if let Some(r) = raw.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = raw.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(UpdateError::Connect(
                "仅支持 http:// 与 https:// 地址".into(),
            ));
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
            return Err(UpdateError::Connect("地址缺少主机名".into()));
        }
        let default_port = if https { 443 } else { 80 };
        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            let Some((h, tail)) = rest.split_once(']') else {
                return Err(UpdateError::Connect("IPv6 主机格式无效".into()));
            };
            let port = if let Some(p) = tail.strip_prefix(':') {
                p.parse::<u16>()
                    .map_err(|_| UpdateError::Connect("端口无效".into()))?
            } else {
                default_port
            };
            (h.to_owned(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            (
                h.to_owned(),
                p.parse::<u16>()
                    .map_err(|_| UpdateError::Connect("端口无效".into()))?,
            )
        } else {
            (authority.to_owned(), default_port)
        };
        if host.is_empty() {
            return Err(UpdateError::Connect("主机名为空".into()));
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

fn resolve_redirect(base: &ParsedUrl, location: &str) -> Result<String, UpdateError> {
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct HttpProxy {
    host: String,
    port: u16,
    basic_auth: Option<String>,
}

/// 解析目标 URL 应当使用的 HTTP 代理（环境变量优先，Windows 上回退读取系统代理设置）。
fn detect_http_proxy(target: &ParsedUrl) -> Option<HttpProxy> {
    if is_loopback_host(&target.host) {
        return None;
    }
    let env_no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .ok();
    if let Some(no_proxy) = env_no_proxy.as_deref()
        && host_matches_bypass_list(&target.host, no_proxy)
    {
        return None;
    }
    let env_vars: &[&str] = if target.https {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    for key in env_vars {
        if let Ok(raw) = std::env::var(key)
            && !raw.trim().is_empty()
        {
            return parse_proxy_spec(&raw);
        }
    }
    detect_windows_system_proxy(target)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn host_matches_bypass_list(host: &str, bypass: &str) -> bool {
    let host_lc = host.to_ascii_lowercase();
    for raw in bypass.split([',', ';']) {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "*" {
            return true;
        }
        if pat == "<local>" && !host_lc.contains('.') {
            return true;
        }
        let pat = pat.split(':').next().unwrap_or(&pat);
        if let Some(suffix) = pat.strip_prefix("*.") {
            if host_lc == suffix || host_lc.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if let Some(suffix) = pat.strip_prefix('.') {
            if host_lc == suffix || host_lc.ends_with(pat) {
                return true;
            }
        } else if host_lc == pat {
            return true;
        }
    }
    false
}

fn parse_proxy_spec(raw: &str) -> Option<HttpProxy> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 跳过 socks 代理（本轻量客户端仅支持 HTTP CONNECT 代理；socks 回退直连）。
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if trimmed.contains("://") {
        return None;
    } else {
        trimmed
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let (basic_auth, host_port) = match authority.rsplit_once('@') {
        Some((user_info, hp)) if !user_info.is_empty() => {
            use base64::Engine as _;
            let encoded = base64::engine::general_purpose::STANDARD.encode(user_info.as_bytes());
            (Some(encoded), hp)
        }
        _ => (None, authority),
    };
    let (host, port) = if let Some(inner) = host_port.strip_prefix('[') {
        let (h, tail) = inner.split_once(']')?;
        let p = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        (h.to_owned(), p)
    } else {
        let (h, p) = host_port.rsplit_once(':')?;
        (h.to_owned(), p.parse::<u16>().ok()?)
    };
    if host.is_empty() {
        return None;
    }
    Some(HttpProxy {
        host,
        port,
        basic_auth,
    })
}

#[cfg(windows)]
fn detect_windows_system_proxy(target: &ParsedUrl) -> Option<HttpProxy> {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_DWORD, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut key: HKEY = null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }

    let read_dword = |name: &str| -> Option<u32> {
        let w = wide(name);
        let mut ty = 0u32;
        let mut val = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let st = unsafe {
            RegQueryValueExW(
                key,
                w.as_ptr(),
                null(),
                &mut ty,
                (&mut val as *mut u32).cast(),
                &mut len,
            )
        };
        (st == ERROR_SUCCESS && ty == REG_DWORD).then_some(val)
    };

    let read_sz = |name: &str| -> Option<String> {
        let w = wide(name);
        let mut ty = 0u32;
        let mut bytes = 0u32;
        let q1 =
            unsafe { RegQueryValueExW(key, w.as_ptr(), null(), &mut ty, null_mut(), &mut bytes) };
        if q1 != ERROR_SUCCESS || ty != REG_SZ || bytes < 2 {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        let q2 = unsafe {
            RegQueryValueExW(
                key,
                w.as_ptr(),
                null(),
                &mut ty,
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if q2 != ERROR_SUCCESS {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(
            OsString::from_wide(&buf[..len])
                .to_string_lossy()
                .into_owned(),
        )
    };

    let enabled = read_dword("ProxyEnable").unwrap_or(0) != 0;
    let server = enabled.then(|| read_sz("ProxyServer")).flatten();
    let override_list = enabled.then(|| read_sz("ProxyOverride")).flatten();
    unsafe { RegCloseKey(key) };

    let server = server?;
    if let Some(bypass) = override_list.as_deref()
        && host_matches_bypass_list(&target.host, bypass)
    {
        return None;
    }
    parse_windows_proxy_server(&server, target.https)
}

#[cfg(not(windows))]
fn detect_windows_system_proxy(_target: &ParsedUrl) -> Option<HttpProxy> {
    None
}

/// 解析 Windows `ProxyServer` 字符串（支持 `127.0.0.1:7890` 或 `http=127.0.0.1:7890;https=127.0.0.1:7890`）。
/// 只有 Windows 的系统代理读取与单元测试用到；其他平台不编译，免得 dead_code 警告在 CI 的 `-D warnings` 下报错。
#[cfg(any(windows, test))]
fn parse_windows_proxy_server(server: &str, https: bool) -> Option<HttpProxy> {
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        return parse_proxy_spec(trimmed);
    }
    let want = if https { "https" } else { "http" };
    let mut fallback = None;
    for part in trimmed.split(';') {
        if let Some((proto, addr)) = part.trim().split_once('=') {
            let p = proto.trim().to_ascii_lowercase();
            if p == want {
                return parse_proxy_spec(addr);
            }
            if p == "http" && fallback.is_none() {
                fallback = parse_proxy_spec(addr);
            }
        }
    }
    fallback
}

trait AsyncByteStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncByteStream for T {}

struct ResponseHead {
    status: u16,
    location: Option<String>,
    content_length: Option<u64>,
    chunked: bool,
}

async fn connect_and_send(
    url: &ParsedUrl,
    accept: &str,
) -> Result<(BufReader<Box<dyn AsyncByteStream>>, ResponseHead), UpdateError> {
    let proxy = detect_http_proxy(url);
    let mut stream: Box<dyn AsyncByteStream> = match (&proxy, url.https) {
        (Some(p), true) => {
            let mut tcp = TcpStream::connect((p.host.as_str(), p.port))
                .await
                .map_err(|e| UpdateError::Connect(e.to_string()))?;
            establish_connect_tunnel(&mut tcp, url, p).await?;
            let sni = ServerName::try_from(url.host.clone())
                .map_err(|_| UpdateError::Connect("无效的 TLS 主机名".into()))?;
            let connector = tls_connector().map_err(|e| UpdateError::Connect(e.to_string()))?;
            let tls = connector
                .connect(sni, tcp)
                .await
                .map_err(|e| UpdateError::Connect(e.to_string()))?;
            Box::new(tls)
        }
        (Some(p), false) => {
            let tcp = TcpStream::connect((p.host.as_str(), p.port))
                .await
                .map_err(|e| UpdateError::Connect(e.to_string()))?;
            Box::new(tcp)
        }
        (None, true) => {
            let tcp = TcpStream::connect((url.host.as_str(), url.port))
                .await
                .map_err(|e| UpdateError::Connect(e.to_string()))?;
            let sni = ServerName::try_from(url.host.clone())
                .map_err(|_| UpdateError::Connect("无效的 TLS 主机名".into()))?;
            let connector = tls_connector().map_err(|e| UpdateError::Connect(e.to_string()))?;
            let tls = connector
                .connect(sni, tcp)
                .await
                .map_err(|e| UpdateError::Connect(e.to_string()))?;
            Box::new(tls)
        }
        (None, false) => {
            let tcp = TcpStream::connect((url.host.as_str(), url.port))
                .await
                .map_err(|e| UpdateError::Connect(e.to_string()))?;
            Box::new(tcp)
        }
    };

    let request_target = if proxy.is_some() && !url.https {
        url.absolute_uri()
    } else {
        url.path_and_query.clone()
    };
    let mut req = format!(
        "GET {request_target} HTTP/1.1\r\n\
         Host: {}\r\n\
         User-Agent: {USER_AGENT}\r\n\
         Accept: {accept}\r\n\
         Accept-Encoding: identity\r\n\
         Connection: close\r\n",
        url.host_header()
    );
    if !url.https
        && let Some(auth) = proxy.as_ref().and_then(|p| p.basic_auth.as_deref())
    {
        req.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| UpdateError::Connect(e.to_string()))?;
    stream
        .flush()
        .await
        .map_err(|e| UpdateError::Connect(e.to_string()))?;

    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let head = read_response_head(&mut reader).await?;
    Ok((reader, head))
}

async fn establish_connect_tunnel(
    tcp: &mut TcpStream,
    target: &ParsedUrl,
    proxy: &HttpProxy,
) -> Result<(), UpdateError> {
    let authority = format!(
        "{}:{}",
        if target.host.contains(':') {
            format!("[{}]", target.host)
        } else {
            target.host.clone()
        },
        target.port
    );
    let mut req = format!(
        "CONNECT {authority} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         User-Agent: {USER_AGENT}\r\n\
         Proxy-Connection: Keep-Alive\r\n"
    );
    if let Some(auth) = proxy.basic_auth.as_deref() {
        req.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    req.push_str("\r\n");
    tcp.write_all(req.as_bytes())
        .await
        .map_err(|e| UpdateError::Connect(e.to_string()))?;
    tcp.flush()
        .await
        .map_err(|e| UpdateError::Connect(e.to_string()))?;

    // 逐字节读取代理响应头，避免预读到 TLS ServerHello 字节。
    let mut header = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        if header.len() >= MAX_HEADER_BYTES {
            return Err(UpdateError::Connect("代理响应头过大".into()));
        }
        let n = tcp
            .read(&mut byte)
            .await
            .map_err(|e| UpdateError::Connect(e.to_string()))?;
        if n == 0 {
            return Err(UpdateError::Connect("代理服务器提前关闭连接".into()));
        }
        header.push(byte[0]);
        if header.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&header);
    let status_line = text.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| UpdateError::Connect(format!("代理响应无效：{status_line}")))?;
    if !(200..300).contains(&status) {
        return Err(UpdateError::Connect(format!(
            "代理隧道建立失败（HTTP {status}）"
        )));
    }
    Ok(())
}

async fn read_response_head<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<ResponseHead, UpdateError> {
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| UpdateError::Connect(e.to_string()))?;
        if n == 0 {
            return Err(UpdateError::Connect("服务器提前关闭连接".into()));
        }
        total_bytes += n;
        if total_bytes > MAX_HEADER_BYTES {
            return Err(UpdateError::Connect("HTTP 响应头过大".into()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        lines.push(trimmed.to_owned());
    }

    let status_line = lines
        .first()
        .ok_or_else(|| UpdateError::Connect("缺少 HTTP 状态行".into()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| UpdateError::Connect("无效的 HTTP 状态行".into()))?;

    let mut location = None;
    let mut content_length = None;
    let mut chunked = false;
    for line in lines.iter().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("location") {
                location = Some(val.to_owned());
            } else if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<u64>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    Ok(ResponseHead {
        status,
        location,
        content_length,
        chunked,
    })
}

async fn open_following_redirects(
    start_url: &str,
    accept: &str,
    mut cancel: Option<&mut oneshot::Receiver<()>>,
) -> Result<(BufReader<Box<dyn AsyncByteStream>>, ResponseHead), UpdateError> {
    let mut current = start_url.trim().to_owned();
    let mut ever_https = false;
    for _ in 0..=MAX_REDIRECTS {
        let parsed = ParsedUrl::parse(&current)?;
        if ever_https && !parsed.https {
            return Err(UpdateError::Connect(
                "拒绝从 HTTPS 降级重定向到 HTTP".into(),
            ));
        }
        if parsed.https {
            ever_https = true;
        }
        let step = tokio::time::timeout(CONNECT_TIMEOUT, connect_and_send(&parsed, accept));
        let (reader, head) = if let Some(rx) = cancel.as_deref_mut() {
            tokio::select! {
                _ = &mut *rx => return Err(UpdateError::Network("__cancelled__".into())),
                res = step => res.map_err(|_| UpdateError::Connect("连接超时".into()))??,
            }
        } else {
            step.await
                .map_err(|_| UpdateError::Connect("连接超时".into()))??
        };
        if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = head.location else {
                return Err(UpdateError::Http(head.status));
            };
            let next_url = resolve_redirect(&parsed, &location)?;
            if parsed.https && next_url.to_ascii_lowercase().starts_with("http://") {
                return Err(UpdateError::Connect(
                    "拒绝从 HTTPS 降级重定向到 HTTP".into(),
                ));
            }
            current = next_url;
            continue;
        }
        if !(200..300).contains(&head.status) {
            return Err(UpdateError::Http(head.status));
        }
        return Ok((reader, head));
    }
    Err(UpdateError::Connect(format!(
        "重定向次数超过上限（{MAX_REDIRECTS}）"
    )))
}

async fn read_body_streaming<R, F>(
    reader: &mut BufReader<R>,
    head: &ResponseHead,
    max_bytes: u64,
    mut cancel: Option<&mut oneshot::Receiver<()>>,
    mut on_chunk: F,
) -> Result<u64, UpdateError>
where
    R: AsyncRead + Unpin,
    F: FnMut(&[u8], u64) -> Result<(), UpdateError>,
{
    if head.content_length.is_some_and(|len| len > max_bytes) {
        return Err(UpdateError::TooLarge);
    }
    let mut received = 0u64;

    if head.chunked {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut size_line = String::new();
            let n = read_line_with_cancel(reader, &mut size_line, cancel.as_deref_mut()).await?;
            if n == 0 {
                return Err(UpdateError::Network("chunked 响应被意外截断".into()));
            }
            let size_str = size_line.split(';').next().unwrap_or("").trim();
            let mut remaining = u64::from_str_radix(size_str, 16)
                .map_err(|_| UpdateError::Network("chunk 大小无效".into()))?;
            if remaining == 0 {
                break;
            }
            while remaining > 0 {
                let to_read = (remaining as usize).min(buf.len());
                let n = read_slice_with_cancel(reader, &mut buf[..to_read], cancel.as_deref_mut())
                    .await?;
                if n == 0 {
                    return Err(UpdateError::Network("chunked 数据流提前结束".into()));
                }
                received = received.saturating_add(n as u64);
                if received > max_bytes {
                    return Err(UpdateError::TooLarge);
                }
                on_chunk(&buf[..n], received)?;
                remaining -= n as u64;
            }
            // 读取 chunk 末尾 CRLF
            let mut crlf = String::new();
            let _ = read_line_with_cancel(reader, &mut crlf, cancel.as_deref_mut()).await?;
        }
    } else {
        let mut buf = vec![0u8; 64 * 1024];
        let expected_limit = head.content_length;
        loop {
            let to_read = match expected_limit {
                Some(len) => {
                    let left = len.saturating_sub(received);
                    if left == 0 {
                        break;
                    }
                    (left as usize).min(buf.len())
                }
                None => buf.len(),
            };
            let n =
                read_slice_with_cancel(reader, &mut buf[..to_read], cancel.as_deref_mut()).await?;
            if n == 0 {
                break;
            }
            received = received.saturating_add(n as u64);
            if received > max_bytes {
                return Err(UpdateError::TooLarge);
            }
            on_chunk(&buf[..n], received)?;
        }
        if let Some(len) = expected_limit
            && received < len
        {
            return Err(UpdateError::Network(format!(
                "响应未完整传输：收到 {received} / {len} 字节"
            )));
        }
    }

    Ok(received)
}

async fn read_slice_with_cancel<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut [u8],
    cancel: Option<&mut oneshot::Receiver<()>>,
) -> Result<usize, UpdateError> {
    let fut = tokio::time::timeout(STALL_TIMEOUT, reader.read(buf));
    let res = if let Some(rx) = cancel {
        tokio::select! {
            _ = rx => return Err(UpdateError::Network("__cancelled__".into())),
            r = fut => r,
        }
    } else {
        fut.await
    };
    res.map_err(|_| UpdateError::Stalled)?
        .map_err(|e| UpdateError::Network(e.to_string()))
}

async fn read_line_with_cancel<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    line: &mut String,
    cancel: Option<&mut oneshot::Receiver<()>>,
) -> Result<usize, UpdateError> {
    let fut = tokio::time::timeout(STALL_TIMEOUT, reader.read_line(line));
    let res = if let Some(rx) = cancel {
        tokio::select! {
            _ = rx => return Err(UpdateError::Network("__cancelled__".into())),
            r = fut => r,
        }
    } else {
        fut.await
    };
    res.map_err(|_| UpdateError::Stalled)?
        .map_err(|e| UpdateError::Network(e.to_string()))
}

async fn fetch_bytes_with_redirects(
    url: &str,
    accept: &str,
    max_bytes: usize,
    mut cancel: Option<&mut oneshot::Receiver<()>>,
) -> Result<Vec<u8>, UpdateError> {
    let (mut reader, head) = open_following_redirects(url, accept, cancel.as_deref_mut()).await?;
    let mut out = Vec::new();
    read_body_streaming(&mut reader, &head, max_bytes as u64, cancel, |chunk, _| {
        out.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    Ok(out)
}

/// 返回 `Ok(true)` 表示完整写入；`Ok(false)` 表示被取消。
async fn fetch_to_file_with_redirects(
    url: &str,
    path: &Path,
    expected_bytes: u64,
    cancel: &mut oneshot::Receiver<()>,
    mut on_received: impl FnMut(u64),
) -> Result<bool, UpdateError> {
    let (mut reader, head) = match open_following_redirects(url, "*/*", Some(cancel)).await {
        Ok(pair) => pair,
        Err(UpdateError::Network(msg)) if msg == "__cancelled__" => return Ok(false),
        Err(err) => return Err(err),
    };
    let mut file = File::create(path)
        .map_err(|err| UpdateError::Io(format!("创建 {} 失败：{err}", path.display())))?;
    let res = read_body_streaming(
        &mut reader,
        &head,
        expected_bytes,
        Some(cancel),
        |chunk, received| {
            file.write_all(chunk)
                .map_err(|err| UpdateError::Io(format!("写入 {} 失败：{err}", path.display())))?;
            on_received(received);
            Ok(())
        },
    )
    .await;
    match res {
        Ok(received) => {
            file.sync_all()
                .map_err(|err| UpdateError::Io(format!("刷盘 {} 失败：{err}", path.display())))?;
            if received != expected_bytes {
                return Err(UpdateError::Network(format!(
                    "下载不完整：收到 {received} / {expected_bytes} 字节"
                )));
            }
            Ok(true)
        }
        Err(UpdateError::Network(msg)) if msg == "__cancelled__" => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn sample_release(tag: &str, assets: Vec<ReleaseAsset>) -> ReleaseInfo {
        ReleaseInfo {
            version: tag.to_string(),
            url: format!("{GITHUB_REPO_URL}/releases/tag/{tag}"),
            published_at: "2026-12-13T08:00:00Z".to_string(),
            prerelease: is_prerelease(tag),
            body: String::new(),
            assets,
        }
    }

    fn sample_asset(name: &str, size: u64) -> ReleaseAsset {
        ReleaseAsset {
            name: name.to_string(),
            size,
            download_url: format!("{GITHUB_REPO_URL}/releases/download/v0.2.0/{name}"),
            sha256: None,
        }
    }

    #[test]
    fn compare_versions_handles_semver_and_prerelease() {
        assert_eq!(compare_versions("v0.2.0", "0.1.0"), Ordering::Greater);
        assert_eq!(compare_versions("0.1.0", "v0.1.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("0.9.9", "0.10.0"), Ordering::Less);
        assert_eq!(compare_versions("v1.0.0-beta", "0.14.0"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0-beta", "1.0.0"), Ordering::Less);
        assert_eq!(compare_versions("v1.0.0", "v1.0.0-beta"), Ordering::Greater);
        assert_eq!(
            compare_versions("1.0.0-beta", "1.0.0-beta.2"),
            Ordering::Less
        );
        assert_eq!(
            compare_versions("1.0.0-beta.2", "1.0.0-beta.10"),
            Ordering::Less
        );
        assert_eq!(
            compare_versions("1.0.0-beta.10", "1.0.0-rc"),
            Ordering::Less
        );
        assert_eq!(compare_versions("1.0.0-1", "1.0.0-alpha"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0+build5", "1.0.0"), Ordering::Equal);
        assert!(is_prerelease("v0.2.0-pre"));
        assert!(!is_prerelease("v0.2.0"));
        assert!(!is_prerelease("0.2.0+build"));
    }

    #[test]
    fn desktop_tag_and_channel_selection() {
        assert!(is_desktop_release_tag("v0.2.0"));
        assert!(is_desktop_release_tag("0.2.0-beta.1"));
        assert!(!is_desktop_release_tag("mobile-v1.0.0"));
        assert!(!is_desktop_release_tag("nightly"));
        assert!(!is_desktop_release_tag("v"));

        assert!(!resolve_include_prerelease(None, "0.1.0"));
        assert!(resolve_include_prerelease(None, "0.2.0-pre"));
        assert!(resolve_include_prerelease(Some(true), "0.1.0"));
        assert!(!resolve_include_prerelease(Some(false), "0.2.0-pre"));

        let list = vec![
            sample_release("v0.1.0", vec![]),
            sample_release("v0.2.0-beta.1", vec![]),
            sample_release("v0.1.5", vec![]),
        ];
        assert_eq!(
            pick_latest(list.clone(), false).map(|r| r.version),
            Some("v0.1.5".to_string())
        );
        assert_eq!(
            pick_latest(list, true).map(|r| r.version),
            Some("v0.2.0-beta.1".to_string())
        );

        let r_next = sample_release("v0.2.0", vec![]);
        let r_pre = sample_release("v0.2.1-pre", vec![]);
        assert!(should_announce(&r_next, "0.1.0", None, false));
        assert!(!should_announce(&r_next, "0.1.0", Some("0.2.0"), false));
        assert!(!should_announce(&r_next, "0.1.0", Some("v0.2.0"), false));
        assert!(should_announce(&r_next, "0.1.0", Some("v0.1.9"), false));
        assert!(!should_announce(&r_pre, "0.1.0", None, false));
        assert!(should_announce(&r_pre, "0.1.0", None, true));
    }

    #[test]
    fn asset_naming_and_selection_matches_release_workflow() {
        assert_eq!(
            expected_asset_name("v0.2.0", UpdateTarget::WindowsX64),
            "Mini-Mail_0.2.0_x64-setup.exe"
        );
        assert_eq!(
            expected_asset_name("v0.2.0", UpdateTarget::MacosArm64),
            "Mini-Mail_0.2.0_aarch64.dmg"
        );
        assert_eq!(
            expected_asset_name("v0.2.0", UpdateTarget::MacosX64),
            "Mini-Mail_0.2.0_x64.dmg"
        );
        assert_eq!(
            expected_asset_name("v0.2.0", UpdateTarget::LinuxDebX64),
            "Mini-Mail_0.2.0_amd64.deb"
        );
        assert_eq!(
            expected_asset_name("v0.2.0-beta.2", UpdateTarget::LinuxDebX64),
            "Mini-Mail_0.2.0~beta.2_amd64.deb"
        );
        assert_eq!(
            expected_asset_name("v0.2.0-beta.2", UpdateTarget::LinuxTarX64),
            "Mini-Mail_0.2.0-beta.2_amd64.tar.gz"
        );

        let rel = sample_release(
            "v0.2.0",
            vec![
                sample_asset("Mini-Mail_0.2.0_x64-setup.exe", 15_000_000),
                sample_asset("Mini-Mail_0.2.0_aarch64.dmg", 20_000_000),
            ],
        );
        assert_eq!(
            select_asset(&rel, UpdateTarget::WindowsX64).unwrap().name,
            "Mini-Mail_0.2.0_x64-setup.exe"
        );
        assert!(select_asset(&rel, UpdateTarget::MacosX64).is_none());

        assert_eq!(
            classify_linux_target(Some(Path::new("/usr/lib/mini-mail/mini-mail"))),
            UpdateTarget::LinuxDebX64
        );
        assert_eq!(
            classify_linux_target(Some(Path::new("/home/u/mini-mail/mini-mail"))),
            UpdateTarget::LinuxTarX64
        );
    }

    #[test]
    fn parses_releases_json_sha256sums_and_templates() {
        let digest = "A".repeat(64);
        let raw = serde_json::json!([
            {
                "tag_name": "v0.2.0",
                "html_url": "https://github.com/dreamlonglll/mini-mail/releases/tag/v0.2.0",
                "published_at": "2026-12-13T08:00:00Z",
                "draft": false,
                "prerelease": false,
                "body": "## 更新内容",
                "assets": [
                    {
                        "name": "Mini-Mail_0.2.0_x64-setup.exe",
                        "size": 15000000,
                        "browser_download_url": "https://github.com/dreamlonglll/mini-mail/releases/download/v0.2.0/Mini-Mail_0.2.0_x64-setup.exe",
                        "digest": format!("sha256:{digest}")
                    },
                    {
                        "name": "empty.bin",
                        "size": 0,
                        "browser_download_url": "https://example.invalid/empty.bin"
                    }
                ]
            },
            {
                "tag_name": "v0.2.1",
                "draft": true,
                "assets": []
            }
        ]);
        let list = parse_releases_json(&raw);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].assets.len(), 1);
        assert_eq!(
            list[0].assets[0].sha256.as_deref(),
            Some("a".repeat(64).as_str())
        );
        assert_eq!(format_published_at("2026-12-03T01:00:00Z"), "2026/12/3");

        let h1 = "0123456789abcdef".repeat(4);
        let sums = format!("# sums\n{h1}  Mini-Mail_0.2.0_x64-setup.exe\n");
        assert_eq!(
            parse_sha256sums(&sums, "Mini-Mail_0.2.0_x64-setup.exe").as_deref(),
            Some(h1.as_str())
        );
        assert_eq!(parse_sha256sums(&sums, "missing.exe"), None);

        let asset = sample_asset("Mini-Mail_0.2.0_x64-setup.exe", 100);
        assert_eq!(
            resolve_installer_url(
                Some("https://mirror.example/gh/{tag}/{asset}"),
                "v0.2.0",
                &asset
            )
            .unwrap(),
            "https://mirror.example/gh/v0.2.0/Mini-Mail_0.2.0_x64-setup.exe"
        );
        assert_eq!(
            resolve_installer_url(Some("ftp://bad/{asset}"), "v0.2.0", &asset),
            Err(UpdateError::Template)
        );
        assert_eq!(
            resolve_installer_url(Some("https://bad/no-placeholder"), "v0.2.0", &asset),
            Err(UpdateError::Template)
        );
    }

    #[test]
    fn cache_path_traversal_guard_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        fs::create_dir_all(base.join("v0.1.0")).unwrap();
        fs::create_dir_all(base.join("v0.1.1")).unwrap();
        fs::create_dir_all(base.join("v0.2.0")).unwrap();
        fs::write(base.join(".part-1-0"), b"part").unwrap();

        cleanup_stale_updates_in(base, "0.1.1");
        assert!(!base.join("v0.1.0").exists());
        assert!(!base.join("v0.1.1").exists());
        assert!(!base.join(".part-1-0").exists());
        assert!(base.join("v0.2.0").exists());

        assert!(cached_installer_path(base, "v0.2.0", "../evil.exe").is_err());
        assert!(cached_installer_path(base, "..", "a.exe").is_err());
        assert_eq!(
            cached_installer_path(base, "../evil", "a.exe").unwrap(),
            base.join("..evil").join("a.exe")
        );

        assert_eq!(
            normalize_windows_dir(Path::new(r"\\?\C:\Users\Alice\AppData\Local\Mini-Mail\")),
            r"c:\users\alice\appdata\local\mini-mail"
        );
    }

    #[test]
    fn proxy_spec_and_bypass_parsing() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7890", true),
            Some(HttpProxy {
                host: "127.0.0.1".into(),
                port: 7890,
                basic_auth: None,
            })
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443", true),
            Some(HttpProxy {
                host: "127.0.0.1".into(),
                port: 8443,
                basic_auth: None,
            })
        );
        assert!(host_matches_bypass_list(
            "api.github.com",
            "*.github.com;localhost"
        ));
        assert!(!host_matches_bypass_list(
            "example.com",
            "*.github.com;localhost"
        ));
        assert!(host_matches_bypass_list("intranet", "<local>"));
    }

    #[tokio::test]
    async fn end_to_end_download_redirect_sums_and_integrity_check() {
        let payload = b"mini-mail-installer-binary-payload-v0.2.0";
        let expected_hash = {
            let d = ring::digest::digest(&ring::digest::SHA256, payload);
            d.as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let sums_body = format!("{expected_hash}  Mini-Mail_0.2.0_x64-setup.exe\n");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sums_body_clone = sums_body.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let sums = sums_body_clone.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /SHA256SUMS.txt ") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sums}",
                            sums.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("GET /download ") {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: /cdn/setup.exe\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("GET /cdn/setup.exe ") {
                        let mut resp = format!(
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                            payload.len()
                        )
                        .into_bytes();
                        resp.extend_from_slice(payload);
                        resp.extend_from_slice(b"\r\n0\r\n\r\n");
                        let _ = sock.write_all(&resp).await;
                    } else if req.starts_with("GET /tampered") {
                        let bad = vec![b'X'; payload.len()];
                        let mut resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bad.len()
                        )
                        .into_bytes();
                        resp.extend_from_slice(&bad);
                        let _ = sock.write_all(&resp).await;
                    } else if req.starts_with("GET /releases ") {
                        let body = serde_json::json!([
                            {
                                "tag_name": "v0.2.0",
                                "html_url": format!("http://{addr}/release"),
                                "published_at": "2026-12-13T08:00:00Z",
                                "draft": false,
                                "prerelease": false,
                                "body": "## 更新说明\n- 修复问题",
                                "assets": []
                            }
                        ])
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let release = ReleaseInfo {
            version: "v0.2.0".into(),
            url: format!("http://{addr}/release"),
            published_at: "2026-12-13T08:00:00Z".into(),
            prerelease: false,
            body: "## 更新".into(),
            assets: vec![
                ReleaseAsset {
                    name: "Mini-Mail_0.2.0_x64-setup.exe".into(),
                    size: payload.len() as u64,
                    download_url: format!("http://{addr}/download"),
                    sha256: None,
                },
                ReleaseAsset {
                    name: "SHA256SUMS.txt".into(),
                    size: sums_body.len() as u64,
                    download_url: format!("http://{addr}/SHA256SUMS.txt"),
                    sha256: None,
                },
            ],
        };

        let mut stages = Vec::new();
        let (_tx, rx) = oneshot::channel();
        let saved = download_and_verify_installer(
            temp.path(),
            &release,
            &release.assets[0],
            None,
            rx,
            |p| stages.push(p),
        )
        .await
        .unwrap()
        .expect("应成功下载并校验");

        assert_eq!(fs::read(&saved).unwrap(), payload);
        assert!(stages.contains(&DownloadProgress::FetchingChecksum));
        assert!(stages.contains(&DownloadProgress::Verifying));

        // 篡改镜像内容必须被 fail-closed 拦截且不残留文件
        let temp2 = tempfile::tempdir().unwrap();
        let (_tx2, rx2) = oneshot::channel();
        let err = download_and_verify_installer(
            temp2.path(),
            &release,
            &release.assets[0],
            Some(&format!("http://{addr}/tampered?asset={{asset}}")),
            rx2,
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(err, UpdateError::Integrity);
        assert!(
            !temp2
                .path()
                .join("v0.2.0/Mini-Mail_0.2.0_x64-setup.exe")
                .exists()
        );

        // Releases JSON 接口拉取与解析
        let fetched = fetch_releases_from(&format!("http://{addr}/releases"))
            .await
            .unwrap();
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched[0].version, "v0.2.0");

        // 预取消信号应立刻返回 Ok(None) 且不写文件
        let temp3 = tempfile::tempdir().unwrap();
        let (tx3, rx3) = oneshot::channel();
        let _ = tx3.send(());
        let cancelled = download_and_verify_installer(
            temp3.path(),
            &release,
            &release.assets[0],
            None,
            rx3,
            |_| {},
        )
        .await
        .unwrap();
        assert!(cancelled.is_none());

        server.abort();
    }
}
