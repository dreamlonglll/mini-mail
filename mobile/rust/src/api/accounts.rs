//! 账户：列表、按邮箱匹配服务商、添加直连账户（预设或手动填写服务器）、删除。
//!
//! 经 mail-server 的账户（配对、多服务器）由后续任务在这里加入，界面的「添加账户」页面已留好入口。

use crate::api::models::{AccountInfo, AddAccountOutcome, ManualAccountRequest, ProviderInfo};
use crate::service::MailService;
use crate::state;

pub fn list_accounts() -> Result<Vec<AccountInfo>, String> {
    state::service()?.list_accounts()
}

/// 按邮箱后缀匹配服务商预设（QQ、163、126、Gmail、Outlook）；不认识的域名返回空。
pub fn detect_provider(email: String) -> Option<ProviderInfo> {
    MailService::detect_provider(&email)
}

/// 添加直连账户：邮箱 + 密码 / 授权码，自动套用预设的 IMAP / SMTP 配置。
///
/// `skip_probe = false` 时先做连接测试（IMAP 登录 + SMTP 握手，约 10 秒超时），没通过就不保存、返回测试详情；
/// 用户确认后可以 `skip_probe = true` 再调一次直接保存（与桌面端向导「保存账户」一致）。
pub fn add_direct_account(
    email: String,
    secret: String,
    display_name: Option<String>,
    skip_probe: bool,
) -> Result<AddAccountOutcome, String> {
    state::service()?.add_direct_account(&email, &secret, display_name.as_deref(), skip_probe)
}

/// 添加手动填写服务器的直连账户（邮箱没有预设，或用户选了「手动设置服务器」）：
/// IMAP / SMTP 的主机、端口（1–65535）、加密方式（SSL/TLS、STARTTLS、不加密），登录名为空时用邮箱地址。
///
/// 参数不合法时返回错误提示（不联网）；之后与 [`add_direct_account`] 相同：`skip_probe = false` 先做连接测试，
/// 没通过就不保存、返回测试详情，用户确认后可以 `skip_probe = true` 再调一次直接保存。
pub fn add_manual_account(
    request: ManualAccountRequest,
    skip_probe: bool,
) -> Result<AddAccountOutcome, String> {
    state::service()?.add_manual_account(&request, skip_probe)
}

/// 改发件人名称（发信时显示的名字）与邮件签名（纯文本，新邮件、回复、转发时自动加在正文开头），返回更新后的账户。
/// 只改本机：经服务器收发的账户也一样，发信时由本机按这里的名称写进邮件。
pub fn update_account_profile(
    account_id: i64,
    display_name: String,
    signature: String,
) -> Result<AccountInfo, String> {
    state::service()?.update_account_profile(account_id, &display_name, &signature)
}

/// 删除账户及其本地缓存的文件夹、邮件、待回写操作与凭据（不影响服务器上的邮件）。
pub fn remove_account(account_id: i64) -> Result<(), String> {
    state::service()?.remove_account(account_id)
}
