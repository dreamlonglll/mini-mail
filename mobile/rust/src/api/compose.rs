//! 发信。

use crate::api::models::{SendRequest, SentInfo};
use crate::state;

/// 发送一封纯文本邮件（直连 SMTP，阻塞到发送完成），成功后写入本地「已发送」并排队 IMAP APPEND
/// （由同步引擎按服务商规则保存到服务器的「已发送」）。
///
/// 经 mail-server 的账户改走服务器的 `/v1/send`，由后续任务在这里按账户来源分支。
pub fn send_message(request: SendRequest) -> Result<SentInfo, String> {
    state::service()?.send_message(&request)
}
