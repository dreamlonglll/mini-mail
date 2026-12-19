//! 邮件中转服务的配对链接：`minimail://pair?url=<https 地址>&code=<配对码>&pin=sha256:<hex>`。
//!
//! 服务器上执行 `mail-server pair` 时输出该链接（同时打印二维码）；手机扫码或桌面端粘贴后，
//! 客户端用其中的配对码调用 `POST /v1/pair` 换取设备令牌。`pin` 可选，只有 IP、使用自签名证书的
//! 服务器才带。用户也可以分别填写「地址 + 配对码」，由界面层调用 [`PairLink::new`] 拼装并校验。

use std::fmt;
use std::str::FromStr;

use anyhow::{Result, anyhow, bail};
use url::{Host, Url};

use crate::tls::CertPin;

/// 配对链接的协议名。
pub const PAIR_LINK_SCHEME: &str = "minimail";
/// 配对链接的「主机」部分，即 `minimail://pair?…` 里的 `pair`。
const PAIR_LINK_HOST: &str = "pair";
/// 配对码的最大长度（字符数）。
const MAX_CODE_CHARS: usize = 64;

const NOT_A_PAIR_LINK: &str = "不是有效的配对链接：应以 minimail://pair? 开头";

/// 解析、校验后的配对信息。
#[derive(Clone, PartialEq, Eq)]
pub struct PairLink {
    /// 规范化后的服务器地址：`https://主机[:端口][/路径前缀]`，末尾不带 `/`。
    pub base_url: String,
    /// 一次性配对码（已去掉首尾空白）。
    pub code: String,
    /// 服务器自签名证书的指纹；`None` 表示按公共 CA 校验。
    pub pin: Option<CertPin>,
}

impl PairLink {
    /// 由「地址 + 配对码 (+ 指纹)」拼装并校验，供用户分别填写各字段时使用。
    ///
    /// 地址没写协议时按 `https://` 补全；只接受 https，回环地址（本机开发）也允许 http。
    pub fn new(base_url: &str, code: &str, pin: Option<CertPin>) -> Result<Self> {
        Ok(Self {
            base_url: normalize_base_url(base_url)?,
            code: normalize_code(code)?,
            pin,
        })
    }

    /// 解析 `minimail://pair?url=…&code=…&pin=…` 链接；各参数按百分号编码解码，非法时返回中文错误。
    pub fn parse(link: &str) -> Result<Self> {
        let trimmed = link.trim();
        if trimmed.is_empty() {
            bail!("配对链接为空");
        }
        let url = Url::parse(trimmed).map_err(|_| anyhow!(NOT_A_PAIR_LINK))?;
        let is_pair_link = url.scheme().eq_ignore_ascii_case(PAIR_LINK_SCHEME)
            && url
                .host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case(PAIR_LINK_HOST))
            && matches!(url.path(), "" | "/");
        if !is_pair_link {
            bail!(NOT_A_PAIR_LINK);
        }

        let mut base_url = None;
        let mut code = None;
        let mut pin = None;
        for (key, value) in url.query_pairs() {
            let slot = match key.as_ref() {
                "url" => &mut base_url,
                "code" => &mut code,
                "pin" => &mut pin,
                // 未知参数留给以后的版本扩展，直接忽略。
                _ => continue,
            };
            if slot.is_some() {
                bail!("配对链接中的参数 {key} 重复出现");
            }
            *slot = Some(value.into_owned());
        }

        let base_url = base_url
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow!("配对链接缺少服务器地址（url 参数）"))?;
        let code = code
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow!("配对链接缺少配对码（code 参数）"))?;
        let pin = match pin.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(text) => Some(CertPin::parse(text).map_err(|e| anyhow!("配对链接中的{e}"))?),
        };
        Self::new(&base_url, &code, pin)
    }

    /// 生成配对链接（各参数按百分号编码），`parse` 可原样解析回来。
    pub fn to_link(&self) -> String {
        let mut url = Url::parse(&format!("{PAIR_LINK_SCHEME}://{PAIR_LINK_HOST}"))
            .expect("固定的配对链接前缀必然合法");
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("url", &self.base_url)
                .append_pair("code", &self.code);
            if let Some(pin) = &self.pin {
                query.append_pair("pin", &pin.to_string());
            }
        }
        url.into()
    }
}

impl FromStr for PairLink {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl fmt::Debug for PairLink {
    /// 配对码是一次性凭据，调试输出里隐去。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairLink")
            .field("base_url", &self.base_url)
            .field("code", &"<已隐藏>")
            .field("pin", &self.pin)
            .finish()
    }
}

/// 校验并规范化邮件服务器地址。
///
/// - 只接受 https；为了本机开发，回环地址（`localhost`、`127.0.0.0/8`、`::1`）也允许 http；
/// - 没写协议时按 `https://` 补全，例如 `1.2.3.4:8443` → `https://1.2.3.4:8443`；
/// - 不能带用户名密码、查询参数和 `#` 片段；可以带路径前缀（反向代理挂在子路径下时）；
/// - 结果末尾不带 `/`，默认端口 443 省略，域名转小写，便于按地址去重。
pub fn normalize_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("服务器地址为空");
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&with_scheme).map_err(|_| anyhow!("服务器地址无效：{trimmed}"))?;
    let Some(host) = url.host() else {
        bail!("服务器地址缺少主机名：{trimmed}");
    };
    match url.scheme() {
        "https" => {}
        "http" if is_loopback(&host) => {}
        "http" => bail!("服务器地址必须使用 https（只有本机回环地址允许 http）：{trimmed}"),
        other => bail!("服务器地址只支持 https，不支持 {other}：{trimmed}"),
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("服务器地址不能包含用户名或密码");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("服务器地址不能包含查询参数或 # 片段");
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn is_loopback(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn normalize_code(raw: &str) -> Result<String> {
    let code = raw.trim();
    if code.is_empty() {
        bail!("配对码为空");
    }
    if code.chars().count() > MAX_CODE_CHARS {
        bail!("配对码过长，请检查是否粘贴了多余内容");
    }
    if !code.chars().all(|c| c.is_ascii_graphic()) {
        bail!("配对码格式无效：只能包含英文字母、数字和连字符等符号，不能有空格");
    }
    Ok(code.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn pin() -> CertPin {
        CertPin::parse(HEX).unwrap()
    }

    #[test]
    fn parses_link_with_encoded_fields_and_pin() {
        let link = format!(
            "minimail://pair?url=https%3A%2F%2F1.2.3.4%3A8443&code=ABCD%2D1234&pin=sha256%3A{HEX}"
        );
        let parsed = PairLink::parse(&link).unwrap();
        assert_eq!(parsed.base_url, "https://1.2.3.4:8443");
        assert_eq!(parsed.code, "ABCD-1234");
        assert_eq!(parsed.pin, Some(pin()));
    }

    #[test]
    fn parses_link_with_raw_fields_and_compatible_pin_forms() {
        // 设计文档里的未编码写法；指纹用大写加冒号分隔
        let colon = HEX
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap().to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(":");
        let link = format!(
            "  MINIMAIL://PAIR/?url=https://Mail.Example.COM:443/relay/&code= XXXX-XXXX &pin=SHA256:{colon}&v=2\n"
        );
        let parsed = PairLink::parse(&link).unwrap();
        assert_eq!(parsed.base_url, "https://mail.example.com/relay");
        assert_eq!(parsed.code, "XXXX-XXXX");
        assert_eq!(parsed.pin, Some(pin()));
    }

    #[test]
    fn pin_is_optional() {
        let parsed =
            PairLink::parse("minimail://pair?url=https://mail.example.com&code=A1B2").unwrap();
        assert_eq!(parsed.base_url, "https://mail.example.com");
        assert_eq!(parsed.pin, None);
        let empty_pin =
            PairLink::parse("minimail://pair?url=https://mail.example.com&code=A1B2&pin=").unwrap();
        assert_eq!(empty_pin.pin, None);
    }

    #[test]
    fn http_only_allowed_for_loopback() {
        for url in [
            "http://127.0.0.1:8080",
            "http://127.9.9.9",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            let parsed = PairLink::new(url, "CODE", None).unwrap();
            assert_eq!(parsed.base_url, url);
        }
        for url in [
            "http://1.2.3.4:8443",
            "http://mail.example.com",
            "http://10.0.0.1",
        ] {
            let err = PairLink::new(url, "CODE", None).unwrap_err().to_string();
            assert!(err.contains("必须使用 https"), "{url} → {err}");
        }
    }

    #[test]
    fn new_fills_scheme_and_validates() {
        let parsed = PairLink::new(" 1.2.3.4:8443/ ", " AB-12 ", Some(pin())).unwrap();
        assert_eq!(parsed.base_url, "https://1.2.3.4:8443");
        assert_eq!(parsed.code, "AB-12");
        assert_eq!(parsed.pin, Some(pin()));

        let long_code = "A".repeat(65);
        let cases = [
            ("", "CODE", "服务器地址为空"),
            ("ftp://1.2.3.4", "CODE", "只支持 https"),
            ("https://user:pw@1.2.3.4", "CODE", "用户名或密码"),
            ("https://1.2.3.4/?a=1", "CODE", "查询参数"),
            ("https://1.2.3.4/#x", "CODE", "查询参数"),
            ("https://", "CODE", "服务器地址无效"),
            ("https://1.2.3.4", "  ", "配对码为空"),
            ("https://1.2.3.4", "AB CD", "配对码格式无效"),
            ("https://1.2.3.4", "配对码", "配对码格式无效"),
            ("https://1.2.3.4", long_code.as_str(), "配对码过长"),
        ];
        for (url, code, expect) in cases {
            let err = PairLink::new(url, code, None).unwrap_err().to_string();
            assert!(err.contains(expect), "{url:?} {code:?} → {err}");
        }
    }

    #[test]
    fn rejects_malformed_links() {
        let cases = [
            ("", "配对链接为空"),
            ("随便一段文字", "不是有效的配对链接"),
            ("https://1.2.3.4:8443/pair?code=A", "不是有效的配对链接"),
            (
                "minimail://other?url=https://a.com&code=A",
                "不是有效的配对链接",
            ),
            (
                "minimail://pair/x?url=https://a.com&code=A",
                "不是有效的配对链接",
            ),
            ("minimail://pair?code=A", "缺少服务器地址"),
            ("minimail://pair?url=&code=A", "缺少服务器地址"),
            ("minimail://pair?url=https://a.com", "缺少配对码"),
            (
                "minimail://pair?url=https://a.com&code=A&code=B",
                "重复出现",
            ),
            (
                "minimail://pair?url=http://1.2.3.4&code=A",
                "必须使用 https",
            ),
            (
                "minimail://pair?url=https://a.com&code=A&pin=sha1:abcd",
                "证书指纹",
            ),
            (
                "minimail://pair?url=https://a.com&code=A&pin=sha256:abcd",
                "证书指纹",
            ),
        ];
        for (link, expect) in cases {
            let err = PairLink::parse(link).unwrap_err().to_string();
            assert!(err.contains(expect), "{link:?} → {err}");
        }
    }

    #[test]
    fn to_link_round_trips_and_debug_hides_code() {
        let original = PairLink::new("https://1.2.3.4:8443", "AB+CD/12", Some(pin())).unwrap();
        let link = original.to_link();
        assert!(link.starts_with("minimail://pair?url=https%3A%2F%2F1.2.3.4%3A8443&code="));
        assert_eq!(link.parse::<PairLink>().unwrap(), original);

        let no_pin = PairLink::new("https://mail.example.com", "XXXX-XXXX", None).unwrap();
        assert_eq!(PairLink::parse(&no_pin.to_link()).unwrap(), no_pin);

        let debug = format!("{original:?}");
        assert!(!debug.contains("AB+CD"));
        assert!(debug.contains("<已隐藏>"));
    }
}
