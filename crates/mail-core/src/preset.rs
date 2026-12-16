//! 常见邮箱服务商预设与按域名自动识别。

use crate::model::{AuthMethod, OAuthProvider, Security, ServerConfig};

/// 预设服务商标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderId {
    Qq,
    Netease163,
    Netease126,
    Gmail,
    Outlook,
    Custom,
}

/// 浏览器中申请授权码 / 应用专用密码的引导信息。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SecretApplyGuide {
    /// 引导卡片标题。
    pub title: &'static str,
    /// 按顺序展示的简明步骤。
    pub steps: &'static [&'static str],
    /// 打开浏览器按钮的文案。
    pub action_label: &'static str,
    /// 官方申请页完整 HTTPS 地址（必须已为 `url::Url` 规范化形态，供内置白名单精确匹配）。
    pub url: &'static str,
    /// 展示给用户核对的精简官方地址。
    pub display_url: &'static str,
}

/// 一个邮箱服务商的默认服务器与提示信息。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: ProviderId,
    pub name: &'static str,
    pub subtitle: &'static str,
    pub domains: &'static [&'static str],
    pub imap_host: &'static str,
    pub imap_port: u16,
    pub imap_security: Security,
    pub smtp_host: &'static str,
    pub smtp_port: u16,
    pub smtp_security: Security,
    pub auth: AuthMethod,
    pub secret_label: &'static str,
    pub secret_hint: &'static str,
    pub secret_guide: Option<SecretApplyGuide>,
}

impl ProviderPreset {
    pub fn imap_config(&self) -> ServerConfig {
        ServerConfig {
            host: self.imap_host.to_owned(),
            port: self.imap_port,
            security: self.imap_security,
        }
    }

    pub fn smtp_config(&self) -> ServerConfig {
        ServerConfig {
            host: self.smtp_host.to_owned(),
            port: self.smtp_port,
            security: self.smtp_security,
        }
    }
}

/// 添加账户向导提供的全部服务商预设。
pub const PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: ProviderId::Qq,
        name: "QQ 邮箱",
        subtitle: "qq.com / foxmail.com",
        domains: &["qq.com", "foxmail.com"],
        imap_host: "imap.qq.com",
        imap_port: 993,
        imap_security: Security::Tls,
        smtp_host: "smtp.qq.com",
        smtp_port: 465,
        smtp_security: Security::Tls,
        auth: AuthMethod::Password,
        secret_label: "授权码",
        secret_hint: "请先在 QQ 邮箱网页端「设置 → 账户」开启 IMAP/SMTP 服务，并填写生成的 16 位授权码（非 QQ 登录密码）。",
        secret_guide: Some(SecretApplyGuide {
            title: "在浏览器中获取 QQ 邮箱授权码",
            steps: &[
                "登录 QQ 邮箱网页版，进入「设置 → 账号」",
                "开启「IMAP/SMTP 服务」并按提示生成 16 位授权码",
                "复制生成的授权码粘贴到下方（非 QQ 登录密码）",
            ],
            action_label: "打开 QQ 邮箱网页版",
            url: "https://mail.qq.com/",
            display_url: "mail.qq.com",
        }),
    },
    ProviderPreset {
        id: ProviderId::Netease163,
        name: "网易 163",
        subtitle: "163.com",
        domains: &["163.com"],
        imap_host: "imap.163.com",
        imap_port: 993,
        imap_security: Security::Tls,
        smtp_host: "smtp.163.com",
        smtp_port: 465,
        smtp_security: Security::Tls,
        auth: AuthMethod::Password,
        secret_label: "授权码",
        secret_hint: "请在 163 邮箱网页端「设置 → POP3/SMTP/IMAP」开启 IMAP/SMTP 服务，并使用生成的客户端授权密码。",
        secret_guide: Some(SecretApplyGuide {
            title: "在浏览器中获取 163 邮箱授权码",
            steps: &[
                "登录 163 邮箱网页版，进入「设置 → POP3/SMTP/IMAP」",
                "开启「IMAP/SMTP 服务」并新增客户端授权密码",
                "复制生成的授权码粘贴到下方（非邮箱登录密码）",
            ],
            action_label: "打开 163 邮箱网页版",
            url: "https://mail.163.com/",
            display_url: "mail.163.com",
        }),
    },
    ProviderPreset {
        id: ProviderId::Netease126,
        name: "网易 126",
        subtitle: "126.com",
        domains: &["126.com"],
        imap_host: "imap.126.com",
        imap_port: 993,
        imap_security: Security::Tls,
        smtp_host: "smtp.126.com",
        smtp_port: 465,
        smtp_security: Security::Tls,
        auth: AuthMethod::Password,
        secret_label: "授权码",
        secret_hint: "请在 126 邮箱网页端「设置 → POP3/SMTP/IMAP」开启 IMAP/SMTP 服务，并使用生成的客户端授权密码。",
        secret_guide: Some(SecretApplyGuide {
            title: "在浏览器中获取 126 邮箱授权码",
            steps: &[
                "登录 126 邮箱网页版，进入「设置 → POP3/SMTP/IMAP」",
                "开启「IMAP/SMTP 服务」并新增客户端授权密码",
                "复制生成的授权码粘贴到下方（非邮箱登录密码）",
            ],
            action_label: "打开 126 邮箱网页版",
            url: "https://mail.126.com/",
            display_url: "mail.126.com",
        }),
    },
    ProviderPreset {
        id: ProviderId::Gmail,
        name: "Gmail",
        subtitle: "gmail.com",
        domains: &["gmail.com", "googlemail.com"],
        imap_host: "imap.gmail.com",
        imap_port: 993,
        imap_security: Security::Tls,
        smtp_host: "smtp.gmail.com",
        smtp_port: 465,
        smtp_security: Security::Tls,
        auth: AuthMethod::OAuth2(OAuthProvider::Google),
        secret_label: "应用专用密码",
        secret_hint: "推荐使用浏览器 OAuth2（PKCE）安全登录 Gmail，也可切换为 Google 两步验证生成的 16 位应用专用密码。",
        secret_guide: Some(SecretApplyGuide {
            title: "在浏览器中申请 Google 应用专用密码",
            steps: &[
                "需先开启 Google 账户「两步验证」，再前往下方申请页",
                "输入应用名称（如 Mini-Mail）并创建 16 位应用专用密码",
                "复制生成的 16 位密码粘贴到下方（空格会自动忽略）",
            ],
            action_label: "前往 Google 申请",
            url: "https://myaccount.google.com/apppasswords",
            display_url: "myaccount.google.com/apppasswords",
        }),
    },
    ProviderPreset {
        id: ProviderId::Outlook,
        name: "Outlook",
        subtitle: "outlook.com / hotmail.com",
        domains: &["outlook.com", "hotmail.com", "live.com", "msn.com"],
        imap_host: "outlook.office365.com",
        imap_port: 993,
        imap_security: Security::Tls,
        smtp_host: "smtp.office365.com",
        smtp_port: 587,
        smtp_security: Security::StartTls,
        auth: AuthMethod::OAuth2(OAuthProvider::Microsoft),
        secret_label: "应用专用密码",
        secret_hint: "推荐使用浏览器 OAuth2（PKCE）安全登录 Outlook / Microsoft 365，也可按需切换为应用专用密码。",
        secret_guide: Some(SecretApplyGuide {
            title: "在浏览器中申请 Microsoft 应用密码",
            steps: &[
                "个人版 Outlook / Hotmail 建议优先使用「浏览器 OAuth2」",
                "若账户支持应用密码，请先开启双重验证，在「安全 → 高级安全选项」中创建",
                "复制生成的应用密码粘贴到下方",
            ],
            action_label: "前往 Microsoft 安全页",
            url: "https://account.microsoft.com/security",
            display_url: "account.microsoft.com/security",
        }),
    },
    ProviderPreset {
        id: ProviderId::Custom,
        name: "自定义邮箱",
        subtitle: "手动填写 IMAP / SMTP",
        domains: &[],
        imap_host: "",
        imap_port: 993,
        imap_security: Security::Tls,
        smtp_host: "",
        smtp_port: 465,
        smtp_security: Security::Tls,
        auth: AuthMethod::Password,
        secret_label: "密码 / 授权码",
        secret_hint: "填写邮件服务商提供的 IMAP / SMTP 服务器地址、端口与加密方式。",
        secret_guide: None,
    },
];

/// 按标识取服务商预设。
pub fn preset_by_id(id: ProviderId) -> &'static ProviderPreset {
    PRESETS
        .iter()
        .find(|p| p.id == id)
        .unwrap_or(&PRESETS[PRESETS.len() - 1])
}

/// 根据邮箱地址后缀猜测对应的服务商预设。
pub fn detect_preset_by_email(email: &str) -> Option<&'static ProviderPreset> {
    let domain = email.trim().rsplit_once('@')?.1.to_ascii_lowercase();
    PRESETS
        .iter()
        .find(|p| p.domains.iter().any(|d| *d == domain))
}

/// 根据已有账户的 IMAP 主机（优先）或邮箱后缀识别对应的服务商预设。
///
/// 若 `imap_host` 非空但指向本地/自建服务器，不按邮箱域名强行套用内置预设，
/// 避免给自建或测试账户错误清理密码空格或误弹官方网页引导。
pub fn detect_preset_for_account(email: &str, imap_host: &str) -> Option<&'static ProviderPreset> {
    let host = imap_host.trim();
    if !host.is_empty() {
        return PRESETS
            .iter()
            .find(|p| !p.imap_host.is_empty() && p.imap_host.eq_ignore_ascii_case(host));
    }
    detect_preset_by_email(email)
}

/// 判断规范化后的 URL 是否精确匹配任一内置服务商的官方授权码 / 应用密码申请页。
pub fn is_builtin_secret_apply_url(normalized_url: &str) -> bool {
    PRESETS
        .iter()
        .filter_map(|p| p.secret_guide.map(|g| g.url))
        .any(|url| url == normalized_url)
}

/// 规范化用户粘贴的密码或授权码：
/// - 已知服务商生成的授权码 / 应用专用密码不含空白字符（例如 Google 展示为 `xxxx xxxx xxxx xxxx`），
///   移除 ASCII 空白避免直接复制粘贴时因空格导致登录失败；
/// - 自定义邮箱可能是允许包含空格的普通密码，保持原样不做改动。
pub fn normalize_secret_for_provider(provider: ProviderId, secret: &str) -> String {
    match provider {
        ProviderId::Custom => secret.to_owned(),
        ProviderId::Qq
        | ProviderId::Netease163
        | ProviderId::Netease126
        | ProviderId::Gmail
        | ProviderId::Outlook => secret
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::inspect_link;

    #[test]
    fn detects_known_domains_case_insensitively() {
        assert_eq!(
            detect_preset_by_email("Alice@QQ.COM").map(|p| p.id),
            Some(ProviderId::Qq)
        );
        assert_eq!(
            detect_preset_by_email("dev@foxmail.com").map(|p| p.id),
            Some(ProviderId::Qq)
        );
        assert_eq!(
            detect_preset_by_email("user@163.com").map(|p| p.id),
            Some(ProviderId::Netease163)
        );
        assert_eq!(
            detect_preset_by_email("user@126.com").map(|p| p.id),
            Some(ProviderId::Netease126)
        );
        assert_eq!(
            detect_preset_by_email("user@gmail.com").map(|p| p.id),
            Some(ProviderId::Gmail)
        );
        assert_eq!(
            detect_preset_by_email("user@hotmail.com").map(|p| p.id),
            Some(ProviderId::Outlook)
        );
        assert!(detect_preset_by_email("user@corp.example").is_none());
    }

    #[test]
    fn detects_account_preset_by_imap_host_and_ignores_custom_servers() {
        assert_eq!(
            detect_preset_for_account("alice@company.example", "IMAP.GMAIL.COM").map(|p| p.id),
            Some(ProviderId::Gmail)
        );
        assert_eq!(
            detect_preset_for_account("alice@qq.com", "imap.qq.com").map(|p| p.id),
            Some(ProviderId::Qq)
        );
        assert!(detect_preset_for_account("alice@qq.com", "127.0.0.1").is_none());
        assert_eq!(
            detect_preset_for_account("alice@163.com", "").map(|p| p.id),
            Some(ProviderId::Netease163)
        );
    }

    #[test]
    fn builtin_secret_guide_urls_are_valid_normalized_https_and_exact_matched() {
        for preset in PRESETS {
            if preset.id == ProviderId::Custom {
                assert!(preset.secret_guide.is_none());
                continue;
            }
            let guide = preset
                .secret_guide
                .expect("内置服务商必须配置浏览器申请引导");
            assert!(!guide.title.is_empty());
            assert!(!guide.steps.is_empty());
            assert!(!guide.action_label.is_empty());
            assert!(!guide.display_url.is_empty());
            assert!(
                guide.url.starts_with("https://"),
                "{} 申请页必须使用 https",
                preset.name
            );
            let inspected = inspect_link(guide.url, None).expect("申请页 URL 必须合法");
            assert_eq!(
                inspected.normalized_url, guide.url,
                "{} 申请页 URL 须保持规范化形态以便精确匹配白名单",
                preset.name
            );
            assert!(is_builtin_secret_apply_url(&inspected.normalized_url));
        }

        // 相似路径、子路径或附加参数不得匹配内置白名单。
        for other in [
            "https://myaccount.google.com/apppasswords/evil",
            "https://myaccount.google.com/apppasswords?next=https://evil.example",
            "https://mail.qq.com/cgi-bin/frame_html",
            "https://mail.163.com.evil.example/",
        ] {
            let inspected = inspect_link(other, None).unwrap();
            assert!(
                !is_builtin_secret_apply_url(&inspected.normalized_url),
                "{other} 不应被视为内置申请页"
            );
        }
    }

    #[test]
    fn normalizes_secret_spaces_only_for_known_providers() {
        assert_eq!(
            normalize_secret_for_provider(ProviderId::Gmail, "abcd efgh ijkl mnop"),
            "abcdefghijklmnop"
        );
        assert_eq!(
            normalize_secret_for_provider(ProviderId::Qq, "  abcd efgh\r\n"),
            "abcdefgh"
        );
        assert_eq!(
            normalize_secret_for_provider(ProviderId::Custom, "  my pass word "),
            "  my pass word "
        );
    }
}
