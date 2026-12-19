//! 邮件服务器（mail-server）：配对、服务器列表、服务器上的账户、添加账户、改名、重新配对、移除。
//!
//! 与桌面端（`crates/mini-mail/src/wizard/relay.rs`、`relay_ui.rs`）同一套流程与文案：
//! 粘贴配对链接或分别填写服务器地址、配对码和可选的证书指纹 → 配对 → 列出服务器上的账户、勾选后添加。
//! 配对失败不抛异常，而是在 [`PairOutcome::failure`] 里按类别给出标题、原因与处理建议。
//!
//! 涉及网络的函数（配对、列出 / 添加账户）会阻塞到请求完成（配对 30 秒、其余 20 秒超时），由 flutter_rust_bridge
//! 的线程池执行（普通线程，不在 tokio 运行时里，内部用 mail-core 的 `block_on`）。配对、重新配对、添加账户、
//! 移除服务器之后都已通知同步引擎重新加载账户。

use crate::api::models::{
    AccountInfo, MailServerInfo, PairInput, PairLinkInfo, PairOutcome, RemoteAccountItem,
};
use crate::servers;
use crate::state;

/// 解析配对链接 `minimail://pair?url=…&code=…&pin=…`（「从剪贴板读取」后回填表单用），不联网。
pub fn parse_pair_link(link: String) -> Result<PairLinkInfo, String> {
    servers::parse_pair_link(&link)
}

/// 配对一台服务器：用配对码换设备令牌，服务器记进本地库、令牌存进加密凭据文件。
///
/// `device_name` 是登记到服务器上的设备名（Dart 传 Android 设备型号）。同一地址已配对过时按重新配对处理。
pub fn pair_server(input: PairInput, device_name: String) -> Result<PairOutcome, String> {
    Ok(state::service()?.pair_server(&input, &device_name))
}

/// 重新配对（设备令牌失效、证书变化时）：配对信息里的地址必须就是这台服务器，地址不填时沿用它的地址。
/// 名下账户和本机已下载的邮件都保留。
pub fn repair_server(
    server_id: i64,
    input: PairInput,
    device_name: String,
) -> Result<PairOutcome, String> {
    Ok(state::service()?.repair_server(server_id, &input, &device_name))
}

/// 已配对的服务器：名称、地址、证书指纹、名下账户与状态汇总（要重新配对 > 出错 > 同步中 > 已连接 > 空闲）。
pub fn list_servers() -> Result<Vec<MailServerInfo>, String> {
    state::service()?.list_servers()
}

pub fn get_server(server_id: i64) -> Result<MailServerInfo, String> {
    state::service()?.server_info(server_id)
}

/// 服务器上本设备可见的账户（`GET /v1/accounts`），标注能否添加及原因。
pub fn list_remote_accounts(server_id: i64) -> Result<Vec<RemoteAccountItem>, String> {
    state::service()?.list_remote_accounts(server_id)
}

/// 把服务器上勾选的账户（服务器上的账户 id）添加到本机。同一邮箱已有别的来源时整批都不添加。
pub fn add_remote_accounts(
    server_id: i64,
    remote_ids: Vec<i64>,
) -> Result<Vec<AccountInfo>, String> {
    state::service()?.add_remote_accounts(server_id, &remote_ids)
}

/// 改名，返回改名后的服务器。
pub fn rename_server(server_id: i64, name: String) -> Result<MailServerInfo, String> {
    state::service()?.rename_server(server_id, &name)
}

/// 移除服务器：名下账户及其在本机缓存的邮件一并删除，清除设备令牌（不影响服务器上的数据）。
pub fn remove_server(server_id: i64) -> Result<(), String> {
    state::service()?.remove_server(server_id)
}
