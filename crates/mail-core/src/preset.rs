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
        secret_hint: "推荐使用浏览器 OAuth2（PKCE）安全登录 Gmail，也可在下方切换为 Google 两步验证生成的 16 位应用专用密码。",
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
