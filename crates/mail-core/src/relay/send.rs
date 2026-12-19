//! 经服务器发信：经服务器账户用它替代直连账户的 `smtp::send_mail_blocking_with_auth`。
//!
//! 界面的用法（与直连发信对照）：
//!
//! 1. 在界面线程上用 [`RelaySendTarget::resolve`] 取出服务器地址、证书指纹、设备令牌和服务器上的账户 id；
//! 2. 在后台线程调用 [`send_outgoing_via_server_blocking`]：内部用 `build_mime_message` 生成 MIME（与直连一致），
//!    信封收件人含密送，幂等键由原文算出；也可以自己生成 MIME 后调用 [`send_via_server_blocking`]；
//! 3. 发送成功后照旧调用 `Store::record_sent_message` 写本地「已发送」并记下密送，
//!    但**不要**再调用 `Store::queue_append_sent` 排 `AppendSent`：服务器会按服务商规则把邮件追加到「已发送」，
//!    同步回来的副本按 Message-ID 就地升级本地那一行，记下的密送随行保留。
//!    （即使排了，同步引擎也会直接丢弃经服务器账户的 `AppendSent`。）
//!
//! 网络失败、超时、服务器 5xx / 429，以及服务器还在处理同一个幂等键的请求（409）时，
//! 用同一个幂等键自动重试，服务器保证只发一次。

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use crate::model::{Account, AccountId, AccountSource, MailServer};
use crate::relay::client::{RelayClient, error_code_of};
use crate::relay::proto::{Secret, SendRequest, SendResponse, error_code};
use crate::relay::setup::block_on;
use crate::relay::transport::RelayError;
use crate::smtp::{OutgoingMessage, SentReceipt, build_mime_message};
use crate::store::Store;
use crate::vault::Vault;

/// 一次发信最多尝试的次数（含第一次）。
pub const SEND_ATTEMPTS: u32 = 4;
/// 重试的初始等待，之后每次翻倍。
const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
/// 重试等待的上限（含服务器 `Retry-After` 给的值）。
const RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

/// 经服务器发信失败。
#[derive(Debug, thiserror::Error)]
pub enum RelaySendError {
    #[error("该账户不是经邮件服务器收发的账户")]
    NotRelayAccount,
    #[error("未找到该账户所属的邮件服务器，请重新添加账户")]
    ServerMissing,
    #[error("没有这台邮件服务器的设备令牌，请重新配对")]
    TokenMissing,
    /// 服务器上已没有这个账户（或本设备无权访问）。
    #[error("服务器上已没有这个账户，或这台设备无权访问它，没有发出")]
    AccountMissing,
    /// 服务器上同一 id 的账户已换成别的邮箱：服务器重建后账户 id 被重新分配，绝不能用它发信。
    #[error(
        "服务器上的账户已变化（服务器可能重建过），为免用别人的邮箱发信，没有发出；请移除这个账户后重新添加"
    )]
    AccountChanged,
    #[error("请至少填写一位有效收件人")]
    NoRecipients,
    #[error("构造邮件失败：{0}")]
    Build(String),
    #[error("读取本地数据失败：{0}")]
    Local(String),
    #[error("经邮件服务器发信失败：{0}")]
    Relay(#[from] RelayError),
}

impl RelaySendError {
    /// 设备令牌失效或证书变化：界面应提示重新配对，而不是让用户重发。
    pub fn needs_repair(&self) -> bool {
        matches!(
            self,
            RelaySendError::TokenMissing
                | RelaySendError::Relay(RelayError::Unauthorized)
                | RelaySendError::Relay(RelayError::CertPinMismatch { .. })
        )
    }
}

/// 经服务器发信需要的连接信息：服务器、设备令牌和该账户在服务器上的 id。
#[derive(Clone)]
pub struct RelaySendTarget {
    pub server: MailServer,
    /// 该账户在服务器上的 id。
    pub remote_account_id: AccountId,
    /// 本机记下的这个账户的邮箱：发信前核对服务器上 `remote_account_id` 的账户确实还是它。
    pub account_email: String,
    token: Secret,
}

impl RelaySendTarget {
    /// 从本地库和 vault 里取出经服务器账户的发信目标。
    pub fn resolve(
        store: &Store,
        vault: &Vault,
        account: &Account,
    ) -> Result<RelaySendTarget, RelaySendError> {
        let AccountSource::Relay {
            server_id,
            remote_account_id,
        } = account.source
        else {
            return Err(RelaySendError::NotRelayAccount);
        };
        let server = store
            .mail_server(server_id)
            .map_err(|e| RelaySendError::Local(format!("{e:#}")))?
            .ok_or(RelaySendError::ServerMissing)?;
        let token = vault
            .server_token(server_id)
            .filter(|t| !t.is_empty())
            .ok_or(RelaySendError::TokenMissing)?;
        Ok(RelaySendTarget {
            server,
            remote_account_id,
            account_email: account.email.trim().to_owned(),
            token: Secret::new(token),
        })
    }

    /// 访问这台服务器的客户端。
    pub fn client(&self) -> Result<RelayClient, RelaySendError> {
        Ok(RelayClient::for_server(&self.server, self.token.expose())?)
    }
}

impl fmt::Debug for RelaySendTarget {
    /// 设备令牌是凭据，调试输出里隐去。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelaySendTarget")
            .field("server", &self.server.base_url)
            .field("remote_account_id", &self.remote_account_id)
            .field("account_email", &self.account_email)
            .field("token", &"<已隐藏>")
            .finish()
    }
}

/// SMTP 信封：`MAIL FROM` 与 `RCPT TO`（收件人、抄送、密送去重后的地址）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayEnvelope {
    pub from: String,
    pub recipients: Vec<String>,
}

/// 按与直连 SMTP 发信相同的规则生成信封：发件人地址；收件人、抄送、密送按地址（不分大小写）去重。
pub fn envelope_of(outgoing: &OutgoingMessage) -> RelayEnvelope {
    let mut seen = HashSet::new();
    let recipients = outgoing
        .to
        .iter()
        .chain(&outgoing.cc)
        .chain(&outgoing.bcc)
        .map(|addr| addr.email.trim())
        .filter(|email| !email.is_empty() && seen.insert(email.to_ascii_lowercase()))
        .map(str::to_owned)
        .collect();
    RelayEnvelope {
        from: outgoing.from.email.trim().to_owned(),
        recipients,
    }
}

/// 由账户和邮件原文算出的幂等键：同一封邮件（同一份原文）重试时得到同一个键，不同的邮件一定不同。
pub fn idempotency_key_for(remote_account_id: AccountId, raw: &[u8]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(&remote_account_id.to_le_bytes());
    ctx.update(raw);
    let digest = ctx.finish();
    let hex: String = digest.as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("mm-{hex}")
}

/// 经服务器发出一封已生成好的邮件（`POST /v1/send`）。
///
/// - `raw`：`build_mime_message` 生成的完整 MIME；
/// - `envelope_from` / `recipients`：SMTP 信封，收件人要含密送（见 [`envelope_of`]）；
/// - `idempotency_key`：同一封邮件的所有重试都用同一个键（见 [`idempotency_key_for`]）。
///
/// 发信前先取服务器上的账户列表，核对 `remote_account_id` 的账户邮箱就是本机这个账户
/// （服务器重建 `mail.db` 后账户 id 可能被重新分配给别的邮箱），对不上时不发，返回
/// [`RelaySendError::AccountChanged`]。
///
/// 网络失败等可重试的错误按 1、2、4 秒退避，用同一个幂等键最多尝试 [`SEND_ATTEMPTS`] 次。
/// 成功后界面照旧调用 `record_sent_message` 记下密送，但不要排 `AppendSent`（见模块说明）。
pub async fn send_via_server(
    target: &RelaySendTarget,
    raw: &[u8],
    envelope_from: &str,
    recipients: &[String],
    idempotency_key: &str,
) -> Result<SendResponse, RelaySendError> {
    let recipients: Vec<String> = recipients
        .iter()
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty())
        .collect();
    if recipients.is_empty() {
        return Err(RelaySendError::NoRecipients);
    }
    let client = target.client()?;
    let request = SendRequest {
        account: target.remote_account_id,
        envelope_from: envelope_from.trim().to_owned(),
        recipients,
        raw: raw.to_vec(),
    };
    let mut attempt = 1;
    loop {
        match client.accounts().await {
            Ok(list) => {
                check_remote_account(target, &list.accounts)?;
                break;
            }
            Err(err) if attempt < SEND_ATTEMPTS && should_retry(&err) => {
                let delay = retry_delay(&err, attempt);
                log::warn!(
                    "经邮件服务器发信前核对账户失败，{} 秒后重试：{err}",
                    delay.as_secs_f32()
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(err) => return Err(err.into()),
        }
    }
    loop {
        match client.send(&request, idempotency_key).await {
            Ok(response) => return Ok(response),
            Err(err) if attempt < SEND_ATTEMPTS && should_retry(&err) => {
                let delay = retry_delay(&err, attempt);
                log::warn!(
                    "经邮件服务器发信第 {attempt} 次失败，{} 秒后用同一个幂等键重试：{err}",
                    delay.as_secs_f32()
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// [`send_via_server`] 的阻塞版本，供界面的后台发信线程调用（不能在 tokio 运行时里调用）。
///
/// 成功后界面照旧调用 `record_sent_message` 记下密送，但不要排 `AppendSent`。
pub fn send_via_server_blocking(
    target: &RelaySendTarget,
    raw: &[u8],
    envelope_from: &str,
    recipients: &[String],
    idempotency_key: &str,
) -> Result<SendResponse, RelaySendError> {
    block_on(send_via_server(
        target,
        raw,
        envelope_from,
        recipients,
        idempotency_key,
    ))
    .map_err(|e| RelaySendError::Local(format!("{e:#}")))?
}

/// 生成 MIME 并经服务器发出，返回与直连 SMTP 发信相同的回执（Message-ID 与原文）。
///
/// 信封按 [`envelope_of`]，幂等键按 [`idempotency_key_for`]。成功后界面照旧调用
/// `record_sent_message(account_id, outgoing, &receipt.message_id)` 记下密送，但不要排 `AppendSent`。
pub async fn send_outgoing_via_server(
    target: &RelaySendTarget,
    outgoing: &OutgoingMessage,
) -> Result<SentReceipt, RelaySendError> {
    let envelope = envelope_of(outgoing);
    if envelope.recipients.is_empty() {
        return Err(RelaySendError::NoRecipients);
    }
    let receipt =
        build_mime_message(outgoing).map_err(|e| RelaySendError::Build(format!("{e:#}")))?;
    let key = idempotency_key_for(target.remote_account_id, &receipt.raw_rfc5322);
    send_via_server(
        target,
        &receipt.raw_rfc5322,
        &envelope.from,
        &envelope.recipients,
        &key,
    )
    .await?;
    Ok(receipt)
}

/// [`send_outgoing_via_server`] 的阻塞版本，供界面的后台发信线程调用。
pub fn send_outgoing_via_server_blocking(
    target: &RelaySendTarget,
    outgoing: &OutgoingMessage,
) -> Result<SentReceipt, RelaySendError> {
    block_on(send_outgoing_via_server(target, outgoing))
        .map_err(|e| RelaySendError::Local(format!("{e:#}")))?
}

/// 核对服务器上 `remote_account_id` 的账户就是本机记下的邮箱。
fn check_remote_account(
    target: &RelaySendTarget,
    remote: &[crate::relay::proto::AccountInfo],
) -> Result<(), RelaySendError> {
    let info = remote
        .iter()
        .find(|a| a.id == target.remote_account_id)
        .ok_or(RelaySendError::AccountMissing)?;
    if info
        .email
        .trim()
        .eq_ignore_ascii_case(target.account_email.trim())
    {
        Ok(())
    } else {
        log::warn!(
            "邮件服务器「{}」上 id={} 的账户是 {}，与本机的 {} 对不上，拒绝经它发信",
            target.server.name,
            target.remote_account_id,
            info.email,
            target.account_email
        );
        Err(RelaySendError::AccountChanged)
    }
}

/// 可重试：网络、超时、5xx、429，以及服务器还在处理同一个幂等键的请求（409 conflict）。
fn should_retry(err: &RelayError) -> bool {
    err.is_retryable()
        || (matches!(err, RelayError::Server { status: 409, .. })
            && error_code_of(err).is_none_or(|code| code == error_code::CONFLICT))
}

fn retry_delay(err: &RelayError, attempt: u32) -> Duration {
    if let RelayError::RateLimited {
        retry_after: Some(after),
    } = err
    {
        return (*after).min(RETRY_MAX_DELAY);
    }
    (RETRY_BASE_DELAY * 2u32.saturating_pow(attempt.saturating_sub(1))).min(RETRY_MAX_DELAY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Address;

    #[test]
    fn envelope_dedupes_recipients_including_bcc() {
        let outgoing = OutgoingMessage {
            from: Address::new("我", " me@gmail.com "),
            to: vec![Address::new("", "a@x.com"), Address::new("", "B@x.com")],
            cc: vec![Address::new("", "b@x.com")],
            bcc: vec![Address::new("", "secret@x.com"), Address::new("", " ")],
            ..Default::default()
        };
        assert_eq!(
            envelope_of(&outgoing),
            RelayEnvelope {
                from: "me@gmail.com".into(),
                recipients: vec!["a@x.com".into(), "B@x.com".into(), "secret@x.com".into()],
            }
        );
    }

    #[test]
    fn idempotency_key_is_stable_per_message() {
        let a = idempotency_key_for(1, b"raw-1");
        assert_eq!(a, idempotency_key_for(1, b"raw-1"));
        assert_ne!(a, idempotency_key_for(1, b"raw-2"));
        assert_ne!(a, idempotency_key_for(2, b"raw-1"));
        assert!(a.starts_with("mm-") && a.len() == 35);
    }

    #[test]
    fn retry_policy_covers_transient_and_in_progress() {
        assert!(should_retry(&RelayError::Timeout));
        assert!(should_retry(&RelayError::Server {
            status: 503,
            code: String::new(),
            message: String::new()
        }));
        assert!(should_retry(&RelayError::Server {
            status: 409,
            code: "conflict".into(),
            message: String::new()
        }));
        assert!(!should_retry(&RelayError::Server {
            status: 409,
            code: "uidvalidity_changed".into(),
            message: String::new()
        }));
        assert!(!should_retry(&RelayError::Unauthorized));
        assert_eq!(retry_delay(&RelayError::Timeout, 1), Duration::from_secs(1));
        assert_eq!(retry_delay(&RelayError::Timeout, 3), Duration::from_secs(4));
        assert_eq!(
            retry_delay(
                &RelayError::RateLimited {
                    retry_after: Some(Duration::from_secs(300))
                },
                1
            ),
            RETRY_MAX_DELAY
        );
        assert!(RelaySendError::Relay(RelayError::Unauthorized).needs_repair());
        assert!(!RelaySendError::NoRecipients.needs_repair());
    }
}
