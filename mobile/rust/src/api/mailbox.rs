//! 文件夹、邮件列表、阅读、标记 / 删除 / 移动与同步控制。
//!
//! 读操作只读本地库；写操作先改本地库并持久化到 `pending_ops`，再由同步引擎回写服务器（离线也不会丢），
//! 服务器拒绝时本地回滚并经事件流发 `OperationFailed`。

use std::time::Duration;

use crate::api::models::{
    BodyInfo, FolderInfo, MessageDetail, MessagePage, NewMailNotice, OpenedMessage, SyncRoundReport,
};
use crate::background::RoundTiming;
use crate::state;

/// 账户下的文件夹，按侧栏顺序（收件箱在前）。
pub fn list_folders(account_id: i64) -> Result<Vec<FolderInfo>, String> {
    state::service()?.list_folders(account_id)
}

/// 本地库里文件夹的一页邮件（新的在前）。`has_more_local = false` 时再往下翻要调 [`load_older`]。
pub fn list_messages(folder_id: i64, offset: u32, limit: u32) -> Result<MessagePage, String> {
    state::service()?.list_messages(folder_id, offset, limit)
}

/// 单封邮件详情（不含正文）；邮件已不存在时返回空。
pub fn get_message(message_id: i64) -> Result<Option<MessageDetail>, String> {
    state::service()?.message_detail(message_id)
}

/// 打开一封邮件：未读的标为已读，本地没有正文就请求下载（与桌面端点开邮件一致）。
pub fn open_message(message_id: i64) -> Result<OpenedMessage, String> {
    state::service()?.open_message(message_id)
}

/// 请求从服务器下载正文（「下载正文」「重试下载」），结果看事件流的 `BodyReady` / `BodyFailed`。
pub fn fetch_body(message_id: i64) -> Result<(), String> {
    state::service()?.fetch_body(message_id)
}

/// 读取已下载的正文（纯文本 + 原始 HTML + 附件列表）；还没下载时返回空。
pub fn get_body(message_id: i64) -> Result<Option<BodyInfo>, String> {
    state::service()?.body(message_id)
}

pub fn set_seen(message_id: i64, seen: bool) -> Result<(), String> {
    state::service()?.set_seen(message_id, seen)
}

pub fn set_flagged(message_id: i64, flagged: bool) -> Result<(), String> {
    state::service()?.set_flagged(message_id, flagged)
}

/// 删除：不在「已删除」里时移进去，已在其中（或账户没有「已删除」）则彻底删除。返回是否彻底删除。
///
/// `allow_permanent` 只在用户确认过「彻底删除」后传 `true`；为 `false` 而这次会是彻底删除时不删，返回错误。
pub fn delete_message(message_id: i64, allow_permanent: bool) -> Result<bool, String> {
    state::service()?.delete_message(message_id, allow_permanent)
}

/// 移动到同一账户的另一个文件夹。
pub fn move_message(message_id: i64, dest_folder_id: i64) -> Result<(), String> {
    state::service()?.move_message(message_id, dest_folder_id)
}

/// 立即同步指定账户（为空时同步全部账户），用于下拉刷新。
pub fn sync_now(account_id: Option<i64>) -> Result<(), String> {
    state::service()?.sync_now(account_id);
    Ok(())
}

/// 同步单个文件夹的最新信头与标记（进入文件夹时调用）。
pub fn sync_folder(folder_id: i64) -> Result<(), String> {
    state::service()?.sync_folder(folder_id)
}

/// 从服务器回填更早的邮件（最多 `limit` 封），完成后事件流发 `OlderLoaded`。
pub fn load_older(folder_id: i64, limit: u32) -> Result<(), String> {
    state::service()?.load_older(folder_id, limit)
}

/// 立即同步全部账户并等这一轮结束（各账户都同步完且安静几秒，或到 `timeout_secs`）。
///
/// 后台收信任务把活交给界面时由界面调用：新邮件照常经事件流（`NewMail`）通知，这里只是等到这一轮结束，
/// 后台任务随后才结束（进程在那之后可能被系统冻结）。
pub fn sync_round(timeout_secs: u32) -> Result<SyncRoundReport, String> {
    let timing = RoundTiming::with_timeout(Duration::from_secs(u64::from(timeout_secs.max(1))));
    Ok(state::service()?.sync_round(timing, true))
}

/// 新邮件通知的内容：`NewMail` 事件里的邮件 → 账户、发件人、主题。去重，只留还在收件箱里、仍未读的。
pub fn new_mail_notices(message_ids: Vec<i64>) -> Result<Vec<NewMailNotice>, String> {
    state::service()?.new_mail_notices(&message_ids)
}
