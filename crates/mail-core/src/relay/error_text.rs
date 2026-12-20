//! 访问邮件服务器出错时给用户看的文案，桌面端与手机端共用。
//!
//! 经服务器账户的同步状态由同步引擎（`server_worker`）用这里的文案生成，两端界面直接显示；
//! 界面自己发的请求（检查服务器信息等）出错时也用这里转成文案。
//!
//! 主文案（[`RelayErrorText::message`]）说清楚是哪台服务器、出了什么事、可以怎么办；
//! os error、TLS 细节、服务器返回的错误码等底层原因放进 [`RelayErrorText::detail`]，
//! 界面放在悬停提示或「详情」里，或者只写日志，不要堆在主文案里。

use crate::relay::transport::{NetworkErrorKind, RelayError};

/// 出错之后由谁再试：决定可重试的错误结尾说「稍后会自动重试」还是「请稍后再试」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryHint {
    /// 同步引擎会自动重连（账户的同步状态）。
    Automatic,
    /// 一次性的请求（打开邮件、搜索、检查服务器信息等），要用户自己再试。
    Manual,
}

impl RetryHint {
    fn phrase(self) -> &'static str {
        match self {
            RetryHint::Automatic => "稍后会自动重试",
            RetryHint::Manual => "请稍后再试",
        }
    }
}

/// 一条给用户看的错误文案。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayErrorText {
    /// 主文案：哪台服务器、出了什么事、可以怎么办。
    pub message: String,
    /// 底层原因（os error、TLS 细节、服务器返回的错误码等），没有时为 `None`。
    pub detail: Option<String>,
}

impl RelayErrorText {
    fn new(message: String) -> RelayErrorText {
        RelayErrorText {
            message,
            detail: None,
        }
    }

    fn caused_by(mut self, detail: impl Into<String>) -> RelayErrorText {
        let detail = detail.into();
        let detail = detail.trim();
        if !detail.is_empty() {
            self.detail = Some(detail.to_owned());
        }
        self
    }

    /// 写日志用：主文案后附上底层原因。
    pub fn with_detail(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{}（原因：{detail}）", self.message),
            None => self.message.clone(),
        }
    }
}

/// 把访问服务器 `server_name` 时出的错转成给用户看的文案。
///
/// `server_name` 是本机记下的服务器名称（为空时文案里不写名称）；`retry` 说明之后是同步引擎自动重试，
/// 还是要用户自己再试。
pub fn relay_error_text(err: &RelayError, server_name: &str, retry: RetryHint) -> RelayErrorText {
    let s = quoted(server_name);
    let again = retry.phrase();
    match err {
        RelayError::Network { kind, detail } => {
            let message = match kind {
                NetworkErrorKind::Refused => {
                    format!("连不上邮件服务器{s}：服务器可能已停止，或端口没有开放。{again}。")
                }
                NetworkErrorKind::Reset | NetworkErrorKind::Other => {
                    format!("连不上邮件服务器{s}：服务器可能已停止，或网络不通。{again}。")
                }
                NetworkErrorKind::Unreachable => {
                    format!("连不上邮件服务器{s}：本机网络不通，请检查网络连接。{again}。")
                }
                NetworkErrorKind::Dns => format!(
                    "找不到邮件服务器{s}：域名解析失败，请检查网络连接和服务器地址。{again}。"
                ),
            };
            RelayErrorText::new(message).caused_by(detail.as_str())
        }
        RelayError::Timeout => RelayErrorText::new(timeout_message(&s, again)),
        RelayError::RateLimited { retry_after } => {
            let text = RelayErrorText::new(format!(
                "邮件服务器{s}暂时限制了请求频率，{again}。"
            ));
            match retry_after {
                Some(wait) => text.caused_by(format!(
                    "服务器要求 {} 秒后再试（HTTP 429）",
                    wait.as_secs()
                )),
                None => text.caused_by("HTTP 429"),
            }
        }
        RelayError::Server {
            status,
            code,
            message,
        } => server_status_text(&s, again, *status, code, message),
        RelayError::Unauthorized => RelayErrorText::new(format!(
            "邮件服务器{s}的设备令牌已失效（可能已被吊销），请重新配对。"
        ))
        .caused_by("HTTP 401"),
        RelayError::Forbidden => RelayErrorText::new(format!(
            "这台设备在邮件服务器{s}上没有执行这个操作的权限；需要时请在服务器上授予权限后重新配对。"
        ))
        .caused_by("HTTP 403"),
        RelayError::NotFound => {
            RelayErrorText::new(format!("邮件服务器{s}上找不到请求的内容。")).caused_by("HTTP 404")
        }
        RelayError::Gone => RelayErrorText::new(format!(
            "邮件服务器{s}上的数据已失效，需要重新同步。"
        ))
        .caused_by("HTTP 410"),
        RelayError::CertPinMismatch { expected, actual } => RelayErrorText::new(format!(
            "邮件服务器{s}的证书变了，与配对时记下的指纹不一致。如果服务器重装过或换过证书，请重新配对；否则连接可能被人冒充，请先确认服务器安全。"
        ))
        .caused_by(format!(
            "配对时记下的指纹：{expected}；服务器现在的证书指纹：{actual}"
        )),
        RelayError::CertUntrusted(reason) => RelayErrorText::new(format!(
            "邮件服务器{s}的证书不受信任，无法安全连接。如果服务器换成了自签名证书，请用服务器上新生成的配对链接重新配对。"
        ))
        .caused_by(reason.as_str()),
        RelayError::TooLarge { limit } => RelayErrorText::new(format!(
            "邮件服务器{s}返回的数据太大（超过 {}），已放弃接收。",
            human_size(*limit)
        )),
        RelayError::Decode(reason) => RelayErrorText::new(format!(
            "无法识别邮件服务器{s}的响应，mail-server 与本程序的版本可能不兼容，请把两边升级到同一版本。"
        ))
        .caused_by(reason.as_str()),
        RelayError::Invalid(reason) => {
            RelayErrorText::new(format!("邮件服务器{s}的本地配置有误：{reason}"))
        }
    }
}

/// [`relay_error_text`] 的 `anyhow::Error` 版本：错误链里有 [`RelayError`] 时转成文案，否则为 `None`。
pub fn relay_error_text_of(
    err: &anyhow::Error,
    server_name: &str,
    retry: RetryHint,
) -> Option<RelayErrorText> {
    err.downcast_ref::<RelayError>()
        .or_else(|| {
            err.chain()
                .find_map(|cause| cause.downcast_ref::<RelayError>())
        })
        .map(|relay| relay_error_text(relay, server_name, retry))
}

fn timeout_message(s: &str, again: &str) -> String {
    format!("连接邮件服务器{s}超时：网络较慢，或服务器没有响应。{again}。")
}

fn server_status_text(
    s: &str,
    again: &str,
    status: u16,
    code: &str,
    message: &str,
) -> RelayErrorText {
    let message = message.trim();
    // 服务器没给错误体时 transport 填的是「服务器返回 HTTP …」，不当作服务器的说明。
    let server_said =
        (!message.is_empty() && message != format!("服务器返回 HTTP {status}")).then_some(message);
    let mut detail = format!("HTTP {status}");
    if !code.is_empty() {
        detail.push_str(&format!("，错误码 {code}"));
    }
    match status {
        408 => {
            if let Some(said) = server_said {
                detail.push_str(&format!("：{said}"));
            }
            RelayErrorText::new(timeout_message(s, again)).caused_by(detail)
        }
        502..=504 => {
            if let Some(said) = server_said {
                detail.push_str(&format!("：{said}"));
            }
            RelayErrorText::new(format!(
                "邮件服务器{s}暂时不可用（HTTP {status}），可能正在重启或维护。{again}。"
            ))
            .caused_by(detail)
        }
        500.. => {
            if let Some(said) = server_said {
                detail.push_str(&format!("：{said}"));
            }
            RelayErrorText::new(format!(
                "邮件服务器{s}内部出错（HTTP {status}）。{again}；一直出现时请查看服务器日志。"
            ))
            .caused_by(detail)
        }
        // 其余 4xx：服务器的说明是写给用户看的中文，放在主文案里。
        _ => match server_said {
            Some(said) => {
                RelayErrorText::new(format!("邮件服务器{s}拒绝了请求：{said}")).caused_by(detail)
            }
            None => RelayErrorText::new(format!("邮件服务器{s}拒绝了请求（HTTP {status}）。"))
                .caused_by(if code.is_empty() {
                    String::new()
                } else {
                    detail
                }),
        },
    }
}

/// 「「名称」」；名称为空时为空串（文案里就不写名称）。
fn quoted(server_name: &str) -> String {
    let name = server_name.trim();
    if name.is_empty() {
        String::new()
    } else {
        format!("「{name}」")
    }
}

fn human_size(bytes: usize) -> String {
    const MB: usize = 1024 * 1024;
    if bytes >= MB {
        format!("{} MB", bytes / MB)
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} 字节")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::tls::CertPin;

    const NAME: &str = "e2e 服务器 B";

    fn auto(err: &RelayError) -> RelayErrorText {
        relay_error_text(err, NAME, RetryHint::Automatic)
    }

    fn network(kind: NetworkErrorKind, detail: &str) -> RelayError {
        RelayError::network(kind, detail)
    }

    /// e2e 里停掉服务器 B 后的错误：主文案说清是哪台服务器、怎么回事、会自动重试；os error 只在详情里。
    #[test]
    fn reset_during_handshake_names_server_and_hides_os_error() {
        let raw = "TLS 握手失败: 远程主机强迫关闭了一个现有的连接。 (os error 10054)";
        let text = auto(&network(NetworkErrorKind::Reset, raw));
        assert_eq!(
            text.message,
            "连不上邮件服务器「e2e 服务器 B」：服务器可能已停止，或网络不通。稍后会自动重试。"
        );
        assert_eq!(text.detail.as_deref(), Some(raw));
        assert!(!text.message.contains("os error"));
        assert!(text.with_detail().contains("os error 10054"));

        let manual = relay_error_text(
            &network(NetworkErrorKind::Reset, raw),
            NAME,
            RetryHint::Manual,
        );
        assert!(
            manual.message.ends_with("请稍后再试。"),
            "{}",
            manual.message
        );
    }

    #[test]
    fn each_category_has_its_own_message() {
        let refused = auto(&network(NetworkErrorKind::Refused, "os error 10061"));
        assert!(
            refused.message.contains("端口没有开放"),
            "{}",
            refused.message
        );
        let dns = auto(&network(NetworkErrorKind::Dns, "os error 11001"));
        assert!(
            dns.message
                .starts_with("找不到邮件服务器「e2e 服务器 B」：域名解析失败"),
            "{}",
            dns.message
        );
        let unreachable = auto(&network(NetworkErrorKind::Unreachable, "os error 10051"));
        assert!(unreachable.message.contains("本机网络不通"));

        let timeout = auto(&RelayError::Timeout);
        assert_eq!(
            timeout.message,
            "连接邮件服务器「e2e 服务器 B」超时：网络较慢，或服务器没有响应。稍后会自动重试。"
        );
        assert_eq!(timeout.detail, None);

        let limited = auto(&RelayError::RateLimited {
            retry_after: Some(Duration::from_secs(7)),
        });
        assert!(limited.message.contains("限制了请求频率"));
        assert!(limited.detail.as_deref().unwrap().contains("7 秒"));

        let unavailable = auto(&RelayError::Server {
            status: 502,
            code: String::new(),
            message: "服务器返回 HTTP 502".into(),
        });
        assert!(
            unavailable.message.contains("暂时不可用（HTTP 502）"),
            "{}",
            unavailable.message
        );
        assert_eq!(unavailable.detail.as_deref(), Some("HTTP 502"));
        let internal = auto(&RelayError::Server {
            status: 500,
            code: "internal".into(),
            message: "数据库已锁定".into(),
        });
        assert!(internal.message.contains("内部出错（HTTP 500）"));
        assert!(!internal.message.contains("数据库已锁定"));
        assert_eq!(
            internal.detail.as_deref(),
            Some("HTTP 500，错误码 internal：数据库已锁定")
        );
        let rejected = auto(&RelayError::Server {
            status: 400,
            code: "bad_request".into(),
            message: "邮件太大".into(),
        });
        assert_eq!(
            rejected.message,
            "邮件服务器「e2e 服务器 B」拒绝了请求：邮件太大"
        );

        let expected = CertPin::from_sha256([1; 32]);
        let actual = CertPin::from_sha256([2; 32]);
        let pin = auto(&RelayError::CertPinMismatch { expected, actual });
        assert!(pin.message.contains("证书变了"));
        assert!(pin.message.contains("重新配对"));
        let detail = pin.detail.unwrap();
        assert!(detail.contains(&expected.to_string()) && detail.contains(&actual.to_string()));
        let untrusted = auto(&RelayError::CertUntrusted("证书已过期".into()));
        assert!(untrusted.message.contains("证书不受信任"));
        assert!(untrusted.message.contains("重新配对"));
        assert_eq!(untrusted.detail.as_deref(), Some("证书已过期"));

        let token = auto(&RelayError::Unauthorized);
        assert!(token.message.contains("令牌已失效"));
        assert!(token.message.contains("「e2e 服务器 B」"));
        assert!(
            auto(&RelayError::TooLarge {
                limit: 64 * 1024 * 1024
            })
            .message
            .contains("64 MB")
        );
        assert!(
            auto(&RelayError::Decode("expected value".into()))
                .message
                .contains("版本可能不兼容")
        );
    }

    #[test]
    fn empty_name_and_anyhow_wrapping() {
        let text = relay_error_text(&RelayError::Timeout, "  ", RetryHint::Manual);
        assert_eq!(
            text.message,
            "连接邮件服务器超时：网络较慢，或服务器没有响应。请稍后再试。"
        );
        let wrapped = anyhow::Error::new(RelayError::Timeout).context("读取服务器上的账户失败");
        assert_eq!(
            relay_error_text_of(&wrapped, NAME, RetryHint::Manual).map(|t| t.message),
            Some(
                "连接邮件服务器「e2e 服务器 B」超时：网络较慢，或服务器没有响应。请稍后再试。"
                    .to_owned()
            )
        );
        assert_eq!(
            relay_error_text_of(
                &anyhow::anyhow!("本地数据库打不开"),
                NAME,
                RetryHint::Manual
            ),
            None
        );
    }
}
