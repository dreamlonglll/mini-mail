//! 经邮件中转服务器（mail-server）收发的界面共用部分：配对表单、配对错误归类、服务器上账户的选择，
//! 以及设置页服务器列表用到的状态汇总与长文本处理。添加账户向导与设置页共用，不含网络与数据库访问。

use std::collections::{BTreeSet, HashMap};

use mail_core::model::{AccountId, MailServer, MailServerId};
use mail_core::relay::error_text::RelayErrorText;
use mail_core::relay::pair_link::PairLink;
use mail_core::relay::proto::AccountSyncStatus;
use mail_core::relay::setup::{PairingError, PairingErrorKind, RemoteAccount, RemoteAccountState};
use mail_core::relay::transport::RelayError;
use mail_core::sync::AccountSyncState;
use mail_core::tls::CertPin;
use zeroize::Zeroize;

/// 配对表单：粘贴配对链接，或分别填写服务器地址、配对码和可选的证书指纹。
#[derive(Default)]
pub(crate) struct PairForm {
    /// 为真时分别填写各项，否则粘贴配对链接。
    pub manual: bool,
    pub link: String,
    pub server_url: String,
    pub code: String,
    pub pin: String,
}

impl PairForm {
    /// 重新配对某台服务器：预填它的地址和已记下的证书指纹，改为分别填写，用户只需填新的配对码。
    /// 不预填指纹的话，自签名证书的服务器只填配对码会被判为「服务器证书不受信任」；
    /// 服务器换了证书时，用户可以改掉预填的指纹，或改为粘贴新的配对链接。
    pub(crate) fn for_server(server: &MailServer) -> PairForm {
        let mut form = PairForm::default();
        form.manual = true;
        form.server_url = server.base_url.clone();
        form.pin = server.tls_pin.clone().unwrap_or_default();
        form
    }

    /// 校验并拼出配对信息，错误文字直接给界面显示。
    pub(crate) fn build(&self) -> Result<PairLink, String> {
        if self.manual {
            let pin = match self.pin.trim() {
                "" => None,
                text => Some(CertPin::parse(text).map_err(|e| format!("{e}"))?),
            };
            PairLink::new(&self.server_url, &self.code, pin).map_err(|e| format!("{e}"))
        } else {
            PairLink::parse(&self.link).map_err(|e| format!("{e}"))
        }
    }

    /// 清空配对码等一次性凭据。
    pub(crate) fn clear_secrets(&mut self) {
        self.link.zeroize();
        self.code.zeroize();
    }
}

impl Drop for PairForm {
    fn drop(&mut self) {
        self.clear_secrets();
    }
}

/// 配对失败的类别：界面按类别给出不同的标题与处理建议。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairFailureKind {
    /// 填写的内容不对（链接格式、地址、配对码、指纹），还没有发出请求。
    Input,
    /// 配对码无效、已使用或已过期。
    InvalidCode,
    /// 服务器证书与配对链接里的指纹不一致。
    PinMismatch,
    /// 连不上服务器：网络不通、地址或端口不对、超时。
    Unreachable,
    /// 服务器证书不受信任（自签名证书却没有给指纹）。
    Untrusted,
    /// 服务器拒绝了这次配对（权限或限流）。
    Rejected,
    /// 其余错误（接口版本不兼容、本地保存失败等）。
    Other,
}

/// 一次配对失败：类别加内核返回的中文错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PairFailure {
    pub kind: PairFailureKind,
    pub message: String,
}

impl PairFailure {
    pub(crate) fn input(message: impl Into<String>) -> PairFailure {
        PairFailure {
            kind: PairFailureKind::Input,
            message: message.into(),
        }
    }

    /// 按内核错误归类：配对被拒（[`PairingError`]）、传输层错误（[`RelayError`]），其余归为「配对失败」。
    pub(crate) fn from_error(err: &anyhow::Error) -> PairFailure {
        if let Some(rejected) = err.downcast_ref::<PairingError>() {
            let kind = match rejected.kind {
                PairingErrorKind::InvalidCode => PairFailureKind::InvalidCode,
                PairingErrorKind::CertPinMismatch => PairFailureKind::PinMismatch,
                PairingErrorKind::RateLimited | PairingErrorKind::Forbidden => {
                    PairFailureKind::Rejected
                }
            };
            return PairFailure {
                kind,
                message: rejected.message.clone(),
            };
        }
        let kind = match err.downcast_ref::<RelayError>() {
            Some(RelayError::Network { .. } | RelayError::Timeout) => PairFailureKind::Unreachable,
            Some(RelayError::CertUntrusted(_)) => PairFailureKind::Untrusted,
            Some(RelayError::CertPinMismatch { .. }) => PairFailureKind::PinMismatch,
            Some(RelayError::Unauthorized) => PairFailureKind::InvalidCode,
            _ => PairFailureKind::Other,
        };
        PairFailure {
            kind,
            message: format!("{err:#}"),
        }
    }

    /// 错误卡片的标题。
    pub(crate) fn title(&self) -> &'static str {
        match self.kind {
            PairFailureKind::Input => "请检查填写的内容",
            PairFailureKind::InvalidCode => "配对码无效",
            PairFailureKind::PinMismatch => "证书指纹不符",
            PairFailureKind::Unreachable => "连不上服务器",
            PairFailureKind::Untrusted => "服务器证书不受信任",
            PairFailureKind::Rejected => "服务器拒绝了配对",
            PairFailureKind::Other => "配对失败",
        }
    }

    /// 处理建议。
    pub(crate) fn hint(&self) -> Option<&'static str> {
        match self.kind {
            PairFailureKind::InvalidCode => Some(
                "配对码只能用一次，10 分钟内有效。请在服务器上重新执行 mail-server pair 生成新的配对码。",
            ),
            PairFailureKind::PinMismatch => Some(
                "服务器出示的证书与指纹对不上：可能是链接没有复制完整，也可能连接被人冒充。请重新复制完整的配对链接，确认无误前不要继续。",
            ),
            PairFailureKind::Unreachable => Some(
                "请确认服务器地址和端口无误、mail-server 正在运行、防火墙已放行，并检查本机网络或代理设置。",
            ),
            PairFailureKind::Untrusted => Some(
                "使用自签名证书的服务器需要证书指纹：请粘贴完整的配对链接，或在「证书指纹」里填写 mail-server 输出的 sha256 指纹。",
            ),
            PairFailureKind::Input | PairFailureKind::Rejected | PairFailureKind::Other => None,
        }
    }
}

/// 服务器上的账户选择列表。
pub(crate) struct AccountPicker {
    pub rows: Vec<PickerRow>,
    /// 勾选的账户（服务器上的账户 id）。
    pub selected: BTreeSet<AccountId>,
}

/// 选择列表里的一行。
pub(crate) struct PickerRow {
    pub account: RemoteAccount,
    /// 不能勾选（或已添加）时的说明。
    pub note: Option<String>,
    /// 服务器上这个邮箱的同步问题。
    pub remote_problem: Option<String>,
}

impl PickerRow {
    pub(crate) fn can_add(&self) -> bool {
        self.account.state.can_add()
    }

    pub(crate) fn email(&self) -> &str {
        self.account.info.email.trim()
    }
}

impl AccountPicker {
    /// `servers` 用来说明「在另一台服务器上」时写出那台服务器的名称。
    pub(crate) fn new(accounts: Vec<RemoteAccount>, servers: &[MailServer]) -> AccountPicker {
        let names: HashMap<MailServerId, &str> =
            servers.iter().map(|s| (s.id, s.name.as_str())).collect();
        let rows = accounts
            .into_iter()
            .map(|account| PickerRow {
                note: remote_state_note(account.state, &names),
                remote_problem: remote_sync_problem(&account.info.sync),
                account,
            })
            .collect();
        AccountPicker {
            rows,
            selected: BTreeSet::new(),
        }
    }

    /// 能勾选的账户数。
    pub(crate) fn addable(&self) -> usize {
        self.rows.iter().filter(|r| r.can_add()).count()
    }

    /// 勾选的、仍然可以添加的账户（服务器上的 id，按列表顺序）。
    pub(crate) fn chosen_ids(&self) -> Vec<AccountId> {
        self.rows
            .iter()
            .filter(|r| r.can_add() && self.selected.contains(&r.account.info.id))
            .map(|r| r.account.info.id)
            .collect()
    }
}

/// 不能勾选的原因：已添加、同邮箱已作为直连账户、在另一台服务器上。
pub(crate) fn remote_state_note(
    state: RemoteAccountState,
    server_names: &HashMap<MailServerId, &str>,
) -> Option<String> {
    match state {
        RemoteAccountState::NotAdded => None,
        RemoteAccountState::Added { .. } => Some("已添加到本机".to_owned()),
        RemoteAccountState::DirectExists { .. } => {
            Some("本机已有同一邮箱的直连账户，同一邮箱只能有一个来源".to_owned())
        }
        RemoteAccountState::OtherServer { server_id, .. } => {
            let name = server_names
                .get(&server_id)
                .map_or_else(|| format!("id={server_id}"), |n| (*n).to_owned());
            Some(format!("已经经邮件服务器「{name}」添加到本机"))
        }
    }
}

/// 服务器上这个邮箱的同步问题（授权失效或出错），没有问题时为 `None`。
pub(crate) fn remote_sync_problem(status: &AccountSyncStatus) -> Option<String> {
    match status {
        AccountSyncStatus::AuthFailed { message } => {
            Some(join_detail("服务器上这个邮箱的授权已失效", message))
        }
        AccountSyncStatus::Error { message } => {
            Some(join_detail("服务器同步这个邮箱出错", message))
        }
        _ => None,
    }
}

fn join_detail(head: &str, detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        head.to_owned()
    } else {
        format!("{head}：{detail}")
    }
}

/// 一台服务器名下账户同步状态的汇总，设置页的服务器列表显示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServerHealth {
    /// 名下还没有账户。
    NoAccounts,
    /// 至少一个账户在长轮询（实时）。
    Connected,
    Syncing,
    /// 都空闲或还没开始同步。
    Idle,
    /// 令牌失效或证书变化：要重新配对。
    NeedsRepair(String),
    /// 连接或同步出错。
    Error(String),
}

impl ServerHealth {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            ServerHealth::NoAccounts => "没有账户",
            ServerHealth::Connected => "已连接",
            ServerHealth::Syncing => "同步中",
            ServerHealth::Idle => "空闲",
            ServerHealth::NeedsRepair(_) => "需要重新配对",
            ServerHealth::Error(_) => "出错",
        }
    }

    pub(crate) fn detail(&self) -> Option<&str> {
        match self {
            ServerHealth::NeedsRepair(m) | ServerHealth::Error(m) => Some(m.as_str()),
            _ => None,
        }
    }
}

/// 汇总名下各账户的同步状态：要重新配对 > 出错 > 同步中 > 已连接 > 空闲。
pub(crate) fn summarize_server_health<'a>(
    states: impl IntoIterator<Item = Option<&'a AccountSyncState>>,
) -> ServerHealth {
    let mut any = false;
    let mut repair = None;
    let mut error = None;
    let mut syncing = false;
    let mut listening = false;
    for state in states {
        any = true;
        match state {
            Some(AccountSyncState::AuthFailed(m)) => {
                repair.get_or_insert_with(|| m.clone());
            }
            Some(AccountSyncState::Error(m)) => {
                error.get_or_insert_with(|| m.clone());
            }
            Some(AccountSyncState::Syncing(_)) => syncing = true,
            Some(AccountSyncState::Listening) => listening = true,
            Some(AccountSyncState::Idle) | None => {}
        }
    }
    if !any {
        ServerHealth::NoAccounts
    } else if let Some(m) = repair {
        ServerHealth::NeedsRepair(m)
    } else if let Some(m) = error {
        ServerHealth::Error(m)
    } else if syncing {
        ServerHealth::Syncing
    } else if listening {
        ServerHealth::Connected
    } else {
        ServerHealth::Idle
    }
}

/// 服务器信息（`GET /v1/info`）的检查结果，设置页据此决定能否推送账户。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServerInfoState {
    Checking,
    Ready {
        admin: bool,
        version: String,
    },
    /// 检查失败：主文案，以及悬停提示里显示的底层原因。
    Failed(RelayErrorText),
}

/// 设置页服务器列表的一行。
#[derive(Clone, Debug)]
pub(crate) struct ServerView {
    pub server: MailServer,
    /// 名下账户的邮箱。
    pub accounts: Vec<String>,
    pub health: ServerHealth,
    pub info: Option<ServerInfoState>,
}

/// 证书指纹的缩短显示：`sha256:` 加前后各 8 位；没有指纹时说明按公共 CA 校验。
pub(crate) fn short_pin(pin: Option<&str>) -> String {
    let Some(pin) = pin.map(str::trim).filter(|p| !p.is_empty()) else {
        return "公共 CA 证书（未固定指纹）".to_owned();
    };
    let hex = pin.strip_prefix(CertPin::PREFIX).unwrap_or(pin);
    let chars: Vec<char> = hex.chars().collect();
    if chars.len() <= 20 {
        return format!("{}{hex}", CertPin::PREFIX);
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 8..].iter().collect();
    format!("{}{head}…{tail}", CertPin::PREFIX)
}

/// 证书指纹的完整说明（悬停提示用）。
pub(crate) fn pin_tooltip(pin: Option<&str>) -> String {
    match pin.map(str::trim).filter(|p| !p.is_empty()) {
        Some(pin) => pin.to_owned(),
        None => "没有固定证书指纹，按公共 CA 校验服务器证书".to_owned(),
    }
}

/// 经服务器收发的账户：重新授权的按钮与菜单文字换成「重新配对」。
pub(crate) fn reauth_label(is_relay: bool) -> &'static str {
    if is_relay {
        "重新配对"
    } else {
        "重新授权"
    }
}

/// 服务器上这个邮箱的授权失效（要在直连设备上重新授权后推送），与连接层的错误区分开。
pub(crate) fn is_remote_mailbox_auth_error(message: &str) -> bool {
    message.starts_with("服务器上这个邮箱的授权已失效")
}

/// 服务器上邮箱授权失效时的处理说明：本机没有这个邮箱的凭据，重新配对也解决不了。
pub(crate) const REMOTE_AUTH_HINT: &str = "这个邮箱的密码或授权保存在服务器上，本机没有它的凭据。请在一台直连这个邮箱的设备上重新授权，再在「设置 → 账户与签名 → 邮件服务器」里用「推送直连账户」更新服务器上的凭据。";

/// 测试与快照：服务器上的一个账户（不含凭据）。
#[cfg(test)]
pub(crate) fn remote_info_for_test(
    id: AccountId,
    email: &str,
) -> mail_core::relay::proto::AccountInfo {
    use mail_core::model::{AuthMethod, Security, ServerConfig};
    let config = |host: &str, port: u16| ServerConfig {
        host: host.into(),
        port,
        security: Security::Tls,
    };
    mail_core::relay::proto::AccountInfo {
        id,
        email: email.into(),
        display_name: String::new(),
        signature: String::new(),
        login: email.into(),
        imap: config("imap.example.test", 993),
        smtp: config("smtp.example.test", 465),
        auth: AuthMethod::Password,
        sync: AccountSyncStatus::Idle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(id: MailServerId, name: &str) -> MailServer {
        MailServer {
            id,
            name: name.into(),
            base_url: format!("https://{name}.example.test"),
            tls_pin: None,
            device_id: "d".into(),
            server_epoch: "e".into(),
            change_cursor: 0,
            sort_order: 0,
            created_at: 0,
        }
    }

    fn remote(id: AccountId, email: &str, state: RemoteAccountState) -> RemoteAccount {
        RemoteAccount {
            info: remote_info_for_test(id, email),
            state,
        }
    }

    #[test]
    fn pair_form_builds_link_or_fields_with_chinese_errors() {
        let mut form = PairForm::default();
        assert_eq!(form.build().unwrap_err(), "配对链接为空");
        form.link = "minimail://pair?url=https://1.2.3.4:8443&code=AB-12".into();
        let link = form.build().unwrap();
        assert_eq!(link.base_url, "https://1.2.3.4:8443");
        assert_eq!(link.code, "AB-12");

        let mut manual = PairForm::for_server(&server(1, "relay"));
        assert_eq!(manual.server_url, "https://relay.example.test");
        assert!(manual.pin.is_empty(), "公共 CA 证书的服务器不预填指纹");
        assert!(manual.build().unwrap_err().contains("配对码为空"));
        manual.code = "XY-99".into();
        manual.pin = "sha256:zz".into();
        assert!(manual.build().unwrap_err().contains("证书指纹"));
        manual.pin = format!("sha256:{}", "ab".repeat(32));
        let link = manual.build().unwrap();
        assert_eq!(link.base_url, "https://relay.example.test");
        assert!(link.pin.is_some());
    }

    /// 重新配对自签名证书的服务器时预填已记下的指纹：只填新配对码就能配对，不会被判为证书不受信任。
    #[test]
    fn repair_form_prefills_known_pin() {
        let pin = format!("sha256:{}", "cd".repeat(32));
        let mut known = server(2, "self-signed");
        known.tls_pin = Some(pin.clone());
        let mut form = PairForm::for_server(&known);
        assert!(form.manual);
        assert_eq!(form.pin, pin);
        form.code = "NEW1-CODE".into();
        let link = form.build().unwrap();
        assert_eq!(link.base_url, "https://self-signed.example.test");
        assert_eq!(link.code, "NEW1-CODE");
        assert_eq!(link.pin.map(|p| p.to_string()), Some(pin));
    }

    #[test]
    fn pair_failure_distinguishes_code_pin_and_network() {
        let code = anyhow::Error::new(PairingError {
            kind: PairingErrorKind::InvalidCode,
            message: "配对码无效".into(),
        });
        assert_eq!(
            PairFailure::from_error(&code).kind,
            PairFailureKind::InvalidCode
        );
        let pin = anyhow::Error::new(PairingError {
            kind: PairingErrorKind::CertPinMismatch,
            message: "指纹不一致".into(),
        });
        assert_eq!(
            PairFailure::from_error(&pin).kind,
            PairFailureKind::PinMismatch
        );
        let net = anyhow::Error::new(RelayError::network(
            mail_core::relay::transport::NetworkErrorKind::Refused,
            "拒绝连接",
        ))
        .context("配对失败");
        let failure = PairFailure::from_error(&net);
        assert_eq!(failure.kind, PairFailureKind::Unreachable);
        assert!(failure.message.contains("拒绝连接"), "{}", failure.message);
        assert_eq!(failure.title(), "连不上服务器");
        let other = anyhow::anyhow!("服务器的接口版本不兼容");
        assert_eq!(PairFailure::from_error(&other).kind, PairFailureKind::Other);
    }

    #[test]
    fn picker_notes_explain_why_rows_are_locked() {
        let servers = [server(1, "vps"), server(2, "office")];
        let picker = AccountPicker::new(
            vec![
                remote(1, "alice@example.test", RemoteAccountState::NotAdded),
                remote(
                    2,
                    "bob@example.test",
                    RemoteAccountState::Added { account_id: 7 },
                ),
                remote(
                    3,
                    "carol@example.test",
                    RemoteAccountState::DirectExists { account_id: 8 },
                ),
                remote(
                    4,
                    "dave@example.test",
                    RemoteAccountState::OtherServer {
                        account_id: 9,
                        server_id: 2,
                    },
                ),
            ],
            &servers,
        );
        assert_eq!(picker.addable(), 1);
        assert!(picker.rows[0].note.is_none());
        assert_eq!(picker.rows[1].note.as_deref(), Some("已添加到本机"));
        assert!(picker.rows[2].note.as_deref().unwrap().contains("直连"));
        assert!(
            picker.rows[3]
                .note
                .as_deref()
                .unwrap()
                .contains("「office」")
        );

        let mut picker = picker;
        picker.selected.extend([1, 2, 3]);
        assert_eq!(picker.chosen_ids(), vec![1], "锁定的行即使勾上也不提交");
    }

    #[test]
    fn health_summary_prefers_repair_then_error() {
        let auth = AccountSyncState::AuthFailed("服务器令牌已失效，请重新配对".into());
        let err = AccountSyncState::Error("超时".into());
        let listening = AccountSyncState::Listening;
        assert_eq!(summarize_server_health([]), ServerHealth::NoAccounts);
        assert_eq!(
            summarize_server_health([Some(&listening), None]),
            ServerHealth::Connected
        );
        assert_eq!(
            summarize_server_health([Some(&listening), Some(&err)]),
            ServerHealth::Error("超时".into())
        );
        assert!(matches!(
            summarize_server_health([Some(&err), Some(&auth)]),
            ServerHealth::NeedsRepair(_)
        ));
        assert_eq!(summarize_server_health([None]), ServerHealth::Idle);
    }

    #[test]
    fn short_pin_keeps_head_and_tail() {
        let pin = format!("sha256:{}{}", "0123456789abcdef".repeat(3), "fedcba98");
        assert_eq!(short_pin(Some(&pin)), "sha256:01234567…fedcba98");
        assert!(short_pin(None).contains("公共 CA"));
        assert_eq!(short_pin(Some("  ")), short_pin(None));
    }
}
