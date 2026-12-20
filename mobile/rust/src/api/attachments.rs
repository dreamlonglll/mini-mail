//! 附件：写到 App 缓存目录，由 Dart 侧用系统方式打开。
//!
//! 附件列表随正文一起返回（`mailbox::get_body` / `open_message` 的 `BodyInfo::attachments`），
//! 每项带消毒后的文件名、危险扩展名标记与「不允许直接打开」标记。

use crate::api::models::ExportedAttachment;
use crate::state;

/// 把一个附件写到 `dir` 下（Dart 传 App 缓存目录里的子目录，必须是绝对路径）：
/// `dir/msg-<邮件 id>-<序号>/<消毒后的文件名>`。文件名先经 mail-core `sanitize_attachment_filename`
/// 去掉路径穿越、Bidi / 零宽控制字符与非法字符。附件数据随正文下载，本地没有时返回错误。
pub fn export_attachment(
    message_id: i64,
    index: u32,
    dir: String,
) -> Result<ExportedAttachment, String> {
    state::service()?.export_attachment(message_id, index, &dir)
}
