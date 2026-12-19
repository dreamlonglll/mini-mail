//! 签发配对码、拼配对链接、在终端打印二维码。
//!
//! 配对流程见设计文档第 7 节：服务器上执行 `mail-server pair` 得到一次性配对码和链接，
//! 客户端扫码或粘贴链接后调用 `POST /v1/pair` 换取设备令牌。

use std::time::Duration;

use anyhow::{Context, Result, bail};
use mail_core::relay::proto::{PairingLink, Secret};
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;

use crate::db::{PairingGrant, ServerDb};
use crate::secret;

/// 配对码默认有效期。
pub const DEFAULT_TTL: Duration = Duration::from_secs(10 * 60);
/// 有效期下限与上限。
pub const MIN_TTL: Duration = Duration::from_secs(60);
pub const MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// 新签发的配对码：明文只显示这一次，库里只存哈希。
#[derive(Debug)]
pub struct IssuedPairingCode {
    pub code: Secret,
    /// Unix 秒（UTC）。
    pub expires_at: i64,
}

/// 签发配对码。`now` 为当前 Unix 秒。
pub fn issue_code(
    db: &ServerDb,
    grant: &PairingGrant,
    ttl: Duration,
    now: i64,
) -> Result<IssuedPairingCode> {
    if grant.scopes.is_empty() {
        bail!("至少要授予一项权限（read、write、send、admin）");
    }
    if !(MIN_TTL..=MAX_TTL).contains(&ttl) {
        bail!("配对码有效期需在 1 分钟到 24 小时之间");
    }
    db.purge_expired_pairing_codes(now)?;
    let code = secret::new_pairing_code()?;
    let hash = secret::hash_pairing_code(code.expose()).context("生成的配对码格式异常")?;
    let ttl_secs = i64::try_from(ttl.as_secs()).context("有效期过长")?;
    let expires_at = now + ttl_secs;
    db.insert_pairing_code(&hash, grant, now, expires_at)?;
    Ok(IssuedPairingCode { code, expires_at })
}

/// 配对链接 `minimail://pair?url=…&code=…[&pin=sha256:…]`。
pub fn pairing_link(public_url: &str, code: &Secret, pin: Option<&str>) -> String {
    PairingLink {
        url: public_url.to_owned(),
        code: code.clone(),
        pin: pin.map(str::to_owned),
    }
    .to_uri()
}

/// 把文本渲染成终端里的二维码（每个字符上下两个模块）。按深色终端反色，四周留白。
pub fn render_qr(text: &str) -> Result<String> {
    let code = QrCode::new(text.as_bytes()).context("生成二维码失败")?;
    Ok(code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

/// 解析有效期，如 `30s`、`10m`、`1h`、`1h30m`。必须带单位。
pub fn parse_ttl(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("有效期不能为空".into());
    }
    let mut total: u64 = 0;
    let mut number = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            number.push(ch);
            continue;
        }
        let unit = match ch.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => return Err(format!("无法识别的时长单位「{ch}」，可用 s、m、h、d")),
        };
        let value: u64 = number
            .parse()
            .map_err(|_| format!("时长格式不对：{text}（例如 30s、10m、1h）"))?;
        total = value
            .checked_mul(unit)
            .and_then(|secs| total.checked_add(secs))
            .ok_or_else(|| format!("时长过长：{text}"))?;
        number.clear();
    }
    if !number.is_empty() {
        return Err(format!("时长需要带单位，例如 {number}m 或 {number}s"));
    }
    Ok(Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use mail_core::relay::proto::Scope;

    use super::*;

    fn grant() -> PairingGrant {
        PairingGrant {
            device_name: "我的手机".into(),
            scopes: vec![Scope::Read],
            allowed_accounts: None,
        }
    }

    #[test]
    fn issued_code_can_be_redeemed_once() {
        let mut db = ServerDb::open_in_memory().unwrap();
        let issued = issue_code(&db, &grant(), DEFAULT_TTL, 1_000).unwrap();
        assert_eq!(issued.expires_at, 1_600);
        let hash = secret::hash_pairing_code(&issued.code.expose().to_lowercase()).unwrap();
        let device = crate::db::NewDevice {
            id: "dev1",
            requested_name: "",
            platform: "",
            token_hash: &[1u8; 32],
        };
        assert!(
            db.redeem_pairing_code(&hash, &device, 1_100)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn issue_rejects_empty_scopes_and_bad_ttl() {
        let db = ServerDb::open_in_memory().unwrap();
        let mut no_scope = grant();
        no_scope.scopes.clear();
        assert!(issue_code(&db, &no_scope, DEFAULT_TTL, 0).is_err());
        assert!(issue_code(&db, &grant(), Duration::from_secs(5), 0).is_err());
        assert!(issue_code(&db, &grant(), Duration::from_secs(2 * 86_400), 0).is_err());
    }

    #[test]
    fn ttl_parsing_requires_units() {
        assert_eq!(parse_ttl("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(parse_ttl("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_ttl("1h30m"), Ok(Duration::from_secs(5400)));
        assert_eq!(parse_ttl("2D"), Ok(Duration::from_secs(172_800)));
        assert!(parse_ttl("10").is_err());
        assert!(parse_ttl("m").is_err());
        assert!(parse_ttl("5x").is_err());
        assert!(parse_ttl("").is_err());
    }

    #[test]
    fn link_and_qr_render() {
        let code = Secret::new("7K3M-9XQ2");
        let link = pairing_link("https://1.2.3.4:8443", &code, Some("sha256:ab"));
        assert!(link.starts_with(
            "minimail://pair?url=https%3A%2F%2F1.2.3.4%3A8443&code=7K3M-9XQ2&pin=sha256%3Aab"
        ));
        let qr = render_qr(&link).unwrap();
        assert!(qr.lines().count() > 10);
        assert!(qr.contains('█'));
    }
}
