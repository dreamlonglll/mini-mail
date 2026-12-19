//! 阅读页：HTML 正文、远程图片信任列表、打开链接前的检查。
//!
//! 安全约束与桌面端一致：正文禁用 JS、远程图片默认拦截、链接打开前二次确认（反钓鱼判断复用 mail-core `security`）。
//! WebView 的设置（禁用 JavaScript、拦截全部导航）在 Dart 侧 `lib/ui/reader/html_body_view.dart`。

use crate::api::models::{HtmlBody, LinkCheck};
use crate::service::MailService;
use crate::state;

/// 交给 WebView 的 HTML 正文：注入 CSP（禁止脚本、框架、插件、表单提交，远程图片默认拦截）、`cid:` 内嵌图片换成
/// data: URI（单张 4MB、合计 12MB 以内）、链接地址换成 `link_prefix` + 序号（点击时按序号取真实地址与链接文字）。
///
/// `allow_remote = true`：用户对这封邮件选了「显示远程图片」。发件人在信任列表里且本封通过 DMARC / DKIM 对齐认证时
/// 不传也会放行（与桌面端一致）。正文没下载或没有 HTML 时返回空（界面显示纯文本）。
pub fn get_html_body(message_id: i64, allow_remote: bool) -> Result<Option<HtmlBody>, String> {
    state::service()?.html_body(message_id, allow_remote)
}

/// 把发件人加入（`trusted = true`）或移出远程图片信任列表，与桌面端共用同一张表。
pub fn set_sender_trusted(email: String, trusted: bool) -> Result<(), String> {
    state::service()?.set_sender_trusted(&email, trusted)
}

/// 打开链接前的检查：只放行 `http`、`https`、`mailto`（其它协议返回错误提示）；链接文字形似网址但与真实域名不一致、
/// 地址带用户名段、国际化编码域名时给出警告。`text` 是正文里的链接文字。
pub fn inspect_link(href: String, text: Option<String>) -> Result<LinkCheck, String> {
    MailService::inspect_link(&href, text.as_deref())
}
