//! 发信。

use crate::api::models::{SendOutcome, SendRequest};
use crate::state;

/// 发送一封纯文本邮件，阻塞到发送完成，按账户来源选路：
/// - 直连：本机凭据连 SMTP，成功后写入本地「已发送」并排队 IMAP APPEND（由同步引擎按服务商规则保存到服务器的「已发送」）；
/// - 经服务器：交给所属服务器的 `/v1/send`（网络失败时用同一个幂等键重试，服务器保证只发一次），成功后写入本地「已发送」，
///   由服务器追加到「已发送」。设备令牌失效或证书变化时 `repair_server_id` 指出要重新配对的服务器。
///
/// `reply_to_message_id` 非空时带上回复头，发出后把原邮件标为已回复。发送失败不抛异常，看 [`SendOutcome::error`]。
pub fn send_message(request: SendRequest) -> Result<SendOutcome, String> {
    Ok(state::service()?.send_message(&request))
}
