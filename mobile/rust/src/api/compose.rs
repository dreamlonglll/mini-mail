//! 写信：新邮件、回复、全部回复、转发、草稿箱，发送前检查与发出，往来联系人（收件人补全）。
//!
//! 写信页编辑一份 [`ComposeDraft`]：正文是纯文本（含签名），原邮件有 HTML 时回复 / 转发保留原排版引用。
//! **点发送先存进草稿箱，再从草稿箱发出**：界面调 [`prepare_send`]（检查收件人与发信路线，不联网，存进草稿箱），
//! 给用户几秒撤销的机会，再调 [`send_draft`]。撤销、发送失败、App 被系统杀掉时，邮件都还在草稿箱里。
//! 规则与桌面端一致，实现见 `crate::compose`。

use crate::api::models::{AddressInfo, ComposeDraft, PrepareSendOutcome, SendOutcome};
use crate::state;

/// 新邮件：发件账户的签名放在正文开头（空一行后是签名）。
pub fn new_draft(account_id: i64) -> Result<ComposeDraft, String> {
    state::service()?.new_draft(account_id)
}

/// 回复（`reply_all = false`）或全部回复：原邮件有 Reply-To 时回复它，否则回复发件人；全部回复把原邮件的收件人、
/// 抄送（去掉自己）放进抄送。主题加 `Re:`，带 In-Reply-To / References，发出后原邮件标为已回复。
/// 用原邮件所属的账户发出；正文是签名 + 引用（原邮件有 HTML 时保留原排版，放在 `quote` 里）。
pub fn reply_draft(message_id: i64, reply_all: bool) -> Result<ComposeDraft, String> {
    state::service()?.reply_draft(message_id, reply_all)
}

/// 转发：主题加 `Fwd:`，带上原邮件的普通附件（本地没有数据的不带，个数见 `skipped_attachments`）。
pub fn forward_draft(message_id: i64) -> Result<ComposeDraft, String> {
    state::service()?.forward_draft(message_id)
}

/// 读出草稿箱里的一封草稿接着写（草稿的附件以「邮件 id + 序号」引用，不经过 Dart）。
pub fn load_draft(draft_id: i64) -> Result<ComposeDraft, String> {
    state::service()?.load_draft(draft_id)
}

/// 存进草稿箱（新建或更新），返回保存后的草稿：有了 `draft_id`，附件都换成草稿自己的（选的文件已读进库，
/// 界面可以删掉缓存里的副本）。附件没变时只更新文字，不重写附件数据。草稿箱的列表与计数经事件流刷新。
pub fn save_draft(draft: ComposeDraft) -> Result<ComposeDraft, String> {
    state::service()?.save_draft(&draft)
}

/// 删除草稿箱里的一封草稿（「丢弃」）；只删本机的草稿，已经不在了不算错。
pub fn delete_draft(draft_id: i64) -> Result<(), String> {
    state::service()?.delete_draft(draft_id)
}

/// 准备发送：检查收件人格式与发信路线（直连要有密码 / 授权码，经服务器要有设备令牌，不联网），通过后存进草稿箱。
/// 没通过时什么也不存，看 [`PrepareSendOutcome::error`]（要重新配对时带上服务器）。
pub fn prepare_send(draft: ComposeDraft) -> Result<PrepareSendOutcome, String> {
    Ok(state::service()?.prepare_send(&draft))
}

/// 发出草稿箱里的一封草稿，阻塞到发送完成，按账户来源选路：
/// - 直连：本机凭据连 SMTP，成功后写入本地「已发送」并排队 IMAP APPEND（由同步引擎保存到服务器的「已发送」）；
/// - 经服务器：交给所属服务器的 `/v1/send`（网络失败时用同一个幂等键重试，服务器保证只发一次），由服务器追加到「已发送」。
///
/// 成功后删掉草稿；失败不抛异常、草稿留着，看 [`SendOutcome::error`]，设备令牌失效或证书变化时 `repair_server_id`
/// 指出要重新配对的服务器。
pub fn send_draft(draft_id: i64) -> Result<SendOutcome, String> {
    Ok(state::service()?.send_draft(draft_id))
}

/// 往来联系人（写信时补全收件人）：按邮箱去重，有名字的优先，最近往来的在前，最多 `limit` 个。
pub fn known_contacts(limit: u32) -> Result<Vec<AddressInfo>, String> {
    state::service()?.known_contacts(limit)
}
