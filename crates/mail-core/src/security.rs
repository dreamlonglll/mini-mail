//! 邮件安全与隐私边界辅助：
//! - 附件文件名消毒（防路径穿越、Bidi/RLO 伪装、Windows 保留设备名、末尾点空格）与危险扩展名识别；
//! - 链接规范化解析与钓鱼检测（显示域名与真实域名不一致、userinfo 伪装、IDN Punycode）；
//! - `Authentication-Results` 解析（DMARC / DKIM pass 且与 `From` 域名对齐）；
//! - RFC 5322 `References` 会话链拼接。

use std::collections::HashSet;

use url::Url;

/// 常见危险附件扩展名（可执行程序、脚本、快捷方式、含宏办公文档、磁盘镜像等）。
const DANGEROUS_EXTENSIONS: &[&str] = &[
    "ade",
    "adp",
    "apk",
    "appx",
    "appxbundle",
    "bat",
    "cab",
    "chm",
    "cmd",
    "com",
    "cpl",
    "dll",
    "docm",
    "dotm",
    "exe",
    "hta",
    "img",
    "inf",
    "ins",
    "iso",
    "isp",
    "jar",
    "jse",
    "js",
    "lnk",
    "mde",
    "msc",
    "msh",
    "msh1",
    "msh2",
    "mshxml",
    "msh1xml",
    "msh2xml",
    "msi",
    "msix",
    "msixbundle",
    "msp",
    "mst",
    "ocx",
    "pif",
    "potm",
    "ppam",
    "ppsm",
    "pptm",
    "ps1",
    "ps1xml",
    "ps2",
    "ps2xml",
    "psc1",
    "psc2",
    "psm1",
    "reg",
    "scf",
    "scr",
    "sct",
    "shb",
    "shs",
    "sldm",
    "url",
    "vb",
    "vbe",
    "vbs",
    "vhd",
    "vhdx",
    "vxd",
    "ws",
    "wsc",
    "wsf",
    "wsh",
    "xlam",
    "xlsm",
    "xltm",
];

/// Windows 保留设备名（不区分大小写，带扩展名如 `CON.txt` 同样非法）。
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
    "COM8", "COM9", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 是否为 Unicode 双向文本控制字符（可被用于 RLO 扩展名伪装，如 `invoice\u{202E}fdp.exe`）或零宽隐形符。
fn is_bidi_or_invisible_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// 清理附件文件名：防路径穿越、Bidi/RLO 伪装、Windows 非法字符、保留设备名及尾部点/空格。
pub fn sanitize_attachment_filename(name: &str) -> String {
    // 1. 剥离任意路径前缀。
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);

    // 2. 剔除 Bidi/RLO 方向控制符与控制字符，替换 Windows 非法字符。
    let mut cleaned = String::with_capacity(base.len());
    for c in base.chars() {
        if is_bidi_or_invisible_control(c) {
            continue;
        }
        if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
            cleaned.push('_');
        } else {
            cleaned.push(c);
        }
    }

    // 3. 剥离首尾空白、开头点（防隐藏文件/相对路径）以及尾部点和空格（Windows 会静默丢弃导致绕过）。
    let trimmed = cleaned
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return "attachment".to_owned();
    }

    // 4. 限制最大字符长度（保留扩展名）。
    let mut safe = truncate_filename(trimmed, 200);

    // 5. 处理 Windows 保留设备名（如 CON、NUL.txt、com1.pdf）。
    let stem = safe.split('.').next().unwrap_or(&safe).trim_end();
    if WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        safe.insert(0, '_');
    }

    // 最终再次确认无尾部点/空格。
    let final_name = safe.trim_end_matches(['.', ' ']);
    if final_name.is_empty() {
        "attachment".to_owned()
    } else {
        final_name.to_owned()
    }
}

fn truncate_filename(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        return name.to_owned();
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && ext.chars().count() <= 16
    {
        let keep = max_chars.saturating_sub(ext.chars().count() + 1).max(1);
        let short_stem: String = stem.chars().take(keep).collect();
        let short_stem = short_stem.trim_end_matches(['.', ' ']);
        if !short_stem.is_empty() {
            return format!("{short_stem}.{ext}");
        }
    }
    let truncated: String = name.chars().take(max_chars).collect();
    truncated.trim_end_matches(['.', ' ']).to_owned()
}

/// 判断附件（经清洗后的）扩展名是否属于常见高危可执行/脚本/宏类型。
pub fn is_dangerous_attachment_ext(filename: &str) -> bool {
    let safe = sanitize_attachment_filename(filename);
    let Some((_, ext)) = safe.rsplit_once('.') else {
        return false;
    };
    let lower = ext.trim().to_ascii_lowercase();
    DANGEROUS_EXTENSIONS.contains(&lower.as_str())
}

/// 经解析和钓鱼风险检查后的链接信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedLink {
    /// 经 `url::Url` 解析并重新序列化后的规范地址。
    pub normalized_url: String,
    /// `http`/`https` 链接的真实主机名（小写 / Punycode）。
    pub host: Option<String>,
    /// 是否为 `mailto:` 链接。
    pub is_mailto: bool,
    /// 链接中带有 `user@host` 凭据段（常用于钓鱼伪装真实域名）。
    pub has_userinfo: bool,
    /// 真实主机名包含 IDN Punycode（`xn--`），存在同形字风险。
    pub is_punycode: bool,
    /// 若链接可见文字形似网址/域名但与实际目标域名不一致，记录显示文字里宣称的域名。
    pub deceptive_display_host: Option<String>,
}

impl InspectedLink {
    /// 打开前是否需要向用户弹出确认提示。
    pub fn needs_confirmation(&self) -> bool {
        self.deceptive_display_host.is_some() || self.has_userinfo || self.is_punycode
    }

    /// 供确认弹窗展示的中文风险说明。
    pub fn warning_reason(&self) -> Option<String> {
        let host = self.host.as_deref().unwrap_or("");
        if let Some(display) = &self.deceptive_display_host {
            return Some(format!(
                "链接文字显示为「{display}」，但实际将打开域名「{host}」，可能存在钓鱼风险。"
            ));
        }
        if self.has_userinfo {
            return Some(format!(
                "链接地址包含用户名片段（@），实际将访问域名「{host}」，请核实后再打开。"
            ));
        }
        if self.is_punycode {
            return Some(format!(
                "链接使用国际化编码域名（{host}），请确认是否为可信网站。"
            ));
        }
        None
    }
}

/// 校验并规范化邮件中的链接，检测常见钓鱼伪装（仅放行 `http`、`https`、`mailto`）。
pub fn inspect_link(raw_href: &str, visible_text: Option<&str>) -> Result<InspectedLink, String> {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() {
        return Err("链接地址为空".into());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || is_bidi_or_invisible_control(c))
    {
        return Err("链接包含非法控制字符，已拒绝打开".into());
    }

    let parsed = Url::parse(trimmed).map_err(|_| format!("链接格式无效：{trimmed}"))?;
    match parsed.scheme() {
        "mailto" => Ok(InspectedLink {
            normalized_url: parsed.as_str().to_owned(),
            host: None,
            is_mailto: true,
            has_userinfo: false,
            is_punycode: false,
            deceptive_display_host: None,
        }),
        "http" | "https" => {
            let host = parsed
                .host_str()
                .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .ok_or_else(|| "链接缺少有效域名".to_owned())?;
            let has_userinfo = !parsed.username().is_empty() || parsed.password().is_some();
            let is_punycode = host.split('.').any(|label| label.starts_with("xn--"));

            let deceptive_display_host = visible_text
                .and_then(extract_display_url_host)
                .filter(|shown| !hosts_equivalent(shown, &host));

            Ok(InspectedLink {
                normalized_url: parsed.as_str().to_owned(),
                host: Some(host),
                is_mailto: false,
                has_userinfo,
                is_punycode,
                deceptive_display_host,
            })
        }
        other => Err(format!("不支持打开 {other}: 协议链接")),
    }
}

fn extract_display_url_host(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|&c| !is_bidi_or_invisible_control(c))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }

    // 显式带 http(s):// 的显示文本。
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let parsed = Url::parse(trimmed).ok()?;
        return parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty());
    }

    // 邮箱地址（如 user@example.com）不当成钓鱼网址。
    if trimmed.contains('@') {
        return None;
    }

    // 裸域名/网址形态（如 `www.bank.com/login` 或 `paypal.com`）。
    let candidate = trimmed
        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\''))
        .trim_end_matches(['.', ',', ';', ':', '!', '?']);
    if candidate.is_empty() || !candidate.contains('.') {
        return None;
    }
    let host_part = candidate
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.');
    if !looks_like_domain_name(host_part) {
        return None;
    }
    let parsed = Url::parse(&format!("https://{candidate}")).ok()?;
    parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
}

fn looks_like_domain_name(s: &str) -> bool {
    let labels: Vec<&str> = s.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let Some(tld) = labels.last() else {
        return false;
    };
    // TLD 至少 2 个 ASCII 字母，避免把 `v1.2` / `report.2026` 误认成域名。
    if tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

fn hosts_equivalent(shown: &str, actual: &str) -> bool {
    let a = strip_www(shown);
    let b = strip_www(actual);
    a.eq_ignore_ascii_case(b)
}

fn strip_www(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

/// 验证邮件 `Authentication-Results` 信头是否证明 `From` 域名已通过 DMARC 或对齐的 DKIM 认证。
///
/// 防止攻击者仅靠伪造 `From` 地址绕过“信任发件人自动加载远程图片”。
pub fn verify_sender_auth(auth_results_headers: &[String], from_email: &str) -> bool {
    let Some(from_domain) = email_domain(from_email) else {
        return false;
    };
    for header in auth_results_headers {
        let stripped = strip_rfc5322_comments(header);
        // 首段是 authserv-id（接收服务器标识），后续以 `;` 分隔各个结果子句。
        for clause in stripped.split(';').skip(1) {
            let tokens = tokenize_auth_clause(clause);
            if tokens.is_empty() {
                continue;
            }
            let Some((method, result)) = tokens[0].split_once('=') else {
                continue;
            };
            let method = method.trim().to_ascii_lowercase();
            let result = result.trim().to_ascii_lowercase();
            if result != "pass" {
                continue;
            }

            if method == "dmarc" {
                let header_from = find_auth_prop(&tokens[1..], "header.from");
                match header_from {
                    Some(hf) => {
                        let hf_dom = email_domain(&hf).unwrap_or_else(|| normalize_domain(&hf));
                        if domains_aligned(&from_domain, &hf_dom) {
                            return true;
                        }
                    }
                    // 部分服务器（如简写 `dmarc=pass` 未附带 `header.from`）的 DMARC pass 本身即代表对齐。
                    None => return true,
                }
            } else if method == "dkim"
                && let Some(d) = find_auth_prop(&tokens[1..], "header.d")
            {
                let dkim_dom = normalize_domain(&d);
                if domains_aligned(&from_domain, &dkim_dom) {
                    return true;
                }
            }
        }
    }
    false
}

fn email_domain(email: &str) -> Option<String> {
    let (_, domain) = email.trim().rsplit_once('@')?;
    let dom = normalize_domain(domain);
    if dom.is_empty() || !dom.contains('.') {
        None
    } else {
        Some(dom)
    }
}

fn normalize_domain(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '<' | '>' | ';'))
        .trim_start_matches('@')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// 检查 `from_domain` 与认证域 `auth_domain` 是否对齐（完全相同，或 `from_domain` 为 `auth_domain` 子域，
/// 或 `auth_domain` 为 `from_domain` 的子域且二者同属非顶级有效域）。
fn domains_aligned(from_domain: &str, auth_domain: &str) -> bool {
    if from_domain.is_empty() || auth_domain.is_empty() || !auth_domain.contains('.') {
        return false;
    }
    if from_domain == auth_domain {
        return true;
    }
    // 严格防止 `not-example.com` 误匹配 `example.com`：必须按 `.` 边界匹配。
    from_domain.ends_with(&format!(".{auth_domain}"))
        || (from_domain.contains('.') && auth_domain.ends_with(&format!(".{from_domain}")))
}

fn strip_rfc5322_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth = 0u32;
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            if depth == 0 {
                out.push(ch);
            }
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_quotes || depth > 0) {
            escaped = true;
            continue;
        }
        if depth == 0 && ch == '"' {
            in_quotes = !in_quotes;
            out.push(ch);
            continue;
        }
        if !in_quotes {
            if ch == '(' {
                depth = depth.saturating_add(1);
                out.push(' ');
                continue;
            }
            if ch == ')' && depth > 0 {
                depth -= 1;
                out.push(' ');
                continue;
            }
        }
        if depth == 0 {
            out.push(ch);
        }
    }
    out
}

fn tokenize_auth_clause(clause: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in clause.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            c if c.is_ascii_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn find_auth_prop(tokens: &[String], key: &str) -> Option<String> {
    for tok in tokens {
        if let Some((k, v)) = tok.split_once('=')
            && k.trim().eq_ignore_ascii_case(key)
        {
            return Some(v.trim().to_owned());
        }
    }
    None
}

/// 按 RFC 5322 构造回复邮件的 `References` 头：保留原邮件 `References` 链并去重追加父邮件 `Message-ID`。
pub fn build_references_chain(
    existing_refs: Option<&str>,
    parent_message_id: Option<&str>,
) -> Option<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(raw) = existing_refs {
        for token in extract_angle_ids(raw) {
            let key = token.to_ascii_lowercase();
            if seen.insert(key) {
                ids.push(token);
            }
        }
    }
    if let Some(pid) = parent_message_id {
        let cleaned = pid
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .trim();
        if !cleaned.is_empty() && !cleaned.contains(['\r', '\n', ' ']) {
            let key = cleaned.to_ascii_lowercase();
            if seen.insert(key) {
                ids.push(cleaned.to_owned());
            }
        }
    }

    if ids.is_empty() {
        return None;
    }
    // 防止超长会话链撑爆邮件头：保留根邮件 + 最近 19 封（RFC 5322 推荐做法）。
    if ids.len() > 20 {
        let root = ids[0].clone();
        let tail = ids[ids.len() - 19..].to_vec();
        ids = Vec::with_capacity(20);
        ids.push(root);
        ids.extend(tail);
    }

    Some(
        ids.into_iter()
            .map(|id| format!("<{id}>"))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// 从 `References` / `In-Reply-To` 信头文本中提取所有不含尖括号的 Message-ID。
pub fn extract_angle_ids(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = raw;
    while let Some(lt) = rest.find('<') {
        let after = &rest[lt + 1..];
        if let Some(gt) = after.find('>') {
            let id = after[..gt].trim();
            if !id.is_empty() && !id.contains(['\r', '\n', ' ']) {
                out.push(id.to_owned());
            }
            rest = &after[gt + 1..];
        } else {
            break;
        }
    }
    if out.is_empty() {
        for tok in raw.split_whitespace() {
            let id = tok.trim_matches(|c| c == '<' || c == '>');
            if !id.is_empty() && id.contains('@') {
                out.push(id.to_owned());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_attachment_blocks_traversal_bidi_reserved_and_trailing_dots() {
        assert_eq!(sanitize_attachment_filename("../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_attachment_filename(r"C:\evil\a<b>c:d.txt"),
            "a_b_c_d.txt"
        );
        // RLO 攻击：`invoice\u{202E}fdp.exe` 过滤后还原真实扩展名 `invoicefdp.exe`。
        assert_eq!(
            sanitize_attachment_filename("invoice\u{202E}fdp.exe"),
            "invoicefdp.exe"
        );
        assert!(is_dangerous_attachment_ext("invoice\u{202E}fdp.exe"));
        // Windows 保留设备名。
        assert_eq!(sanitize_attachment_filename("CON"), "_CON");
        assert_eq!(sanitize_attachment_filename("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_attachment_filename("LPT1.pdf"), "_LPT1.pdf");
        // 尾部点与空格。
        assert_eq!(sanitize_attachment_filename("report.pdf. . "), "report.pdf");
        assert_eq!(sanitize_attachment_filename("..."), "attachment");
    }

    #[test]
    fn dangerous_extension_detection_covers_scripts_and_safe_docs() {
        assert!(is_dangerous_attachment_ext("setup.exe"));
        assert!(is_dangerous_attachment_ext("script.PS1 "));
        assert!(is_dangerous_attachment_ext("macro.docm."));
        assert!(is_dangerous_attachment_ext("fake.pdf.lnk"));
        assert!(!is_dangerous_attachment_ext("report.pdf"));
        assert!(!is_dangerous_attachment_ext("photo.png"));
        assert!(!is_dangerous_attachment_ext("notes.txt"));
    }

    #[test]
    fn inspect_link_normalizes_and_detects_phishing() {
        let ok = inspect_link("https://example.com/a?x=1", Some("点击查看")).unwrap();
        assert_eq!(ok.normalized_url, "https://example.com/a?x=1");
        assert_eq!(ok.host.as_deref(), Some("example.com"));
        assert!(!ok.needs_confirmation());

        // 同域名 www 视为一致。
        let same =
            inspect_link("https://www.example.com/p", Some("https://example.com/p")).unwrap();
        assert!(!same.needs_confirmation());

        // 显示域名与真实域名不一致 -> 钓鱼告警。
        let phish = inspect_link(
            "https://evil.example/login",
            Some("https://paypal.com/verify"),
        )
        .unwrap();
        assert!(phish.needs_confirmation());
        assert_eq!(phish.deceptive_display_host.as_deref(), Some("paypal.com"));

        // 裸域名文字伪装。
        let bare = inspect_link("https://evil.test/", Some("bank.example.com/reset")).unwrap();
        assert!(bare.needs_confirmation());
        assert_eq!(
            bare.deceptive_display_host.as_deref(),
            Some("bank.example.com")
        );

        // userinfo 伪装。
        let userinfo = inspect_link("https://paypal.com@evil.test/login", Some("登录")).unwrap();
        assert!(userinfo.has_userinfo);
        assert!(userinfo.needs_confirmation());

        // 拒绝危险协议与控制字符。
        assert!(inspect_link("file:///C:/Windows/win.ini", None).is_err());
        assert!(inspect_link("javascript:alert(1)", None).is_err());
        assert!(inspect_link("ms-msdt:/id", None).is_err());
        assert!(inspect_link("https://example.com/\r\nfoo", None).is_err());
    }

    #[test]
    fn verify_sender_auth_checks_dmarc_and_aligned_dkim() {
        // DMARC pass 且 header.from 对齐。
        assert!(verify_sender_auth(
            &["mx.google.com; dkim=pass header.d=bank.com; dmarc=pass (p=REJECT) header.from=bank.com".into()],
            "alerts@bank.com"
        ));
        // DKIM pass 且子域对齐。
        assert!(verify_sender_auth(
            &["mx.local; dkim=pass header.i=@mail.example.com header.d=example.com".into()],
            "noreply@mail.example.com"
        ));
        // 伪造 From：DKIM 是 evil.com 签的，From 冒充 bank.com -> 拒绝！
        assert!(!verify_sender_auth(
            &["mx.local; dkim=pass header.d=evil.com; dmarc=fail header.from=bank.com".into()],
            "security@bank.com"
        ));
        // 近似域名后缀绕过尝试：evil-bank.com != bank.com -> 拒绝！
        assert!(!verify_sender_auth(
            &["mx.local; dkim=pass header.d=evil-bank.com".into()],
            "alerts@bank.com"
        ));
        // 无认证头 -> 拒绝。
        assert!(!verify_sender_auth(&[], "alerts@bank.com"));
    }

    #[test]
    fn build_references_chain_preserves_ancestors_and_deduplicates() {
        assert_eq!(
            build_references_chain(Some("<root@ex.com> <mid@ex.com>"), Some("leaf@ex.com"))
                .as_deref(),
            Some("<root@ex.com> <mid@ex.com> <leaf@ex.com>")
        );
        assert_eq!(
            build_references_chain(Some("<root@ex.com>"), Some("<root@ex.com>")).as_deref(),
            Some("<root@ex.com>")
        );
        assert_eq!(
            build_references_chain(None, Some("only@ex.com")).as_deref(),
            Some("<only@ex.com>")
        );
    }
}
