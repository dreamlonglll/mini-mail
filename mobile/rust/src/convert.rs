//! mail-core 模型与同步事件 → Dart 侧数据类型（`api::models`）。只做字段搬运，不加业务规则。

use std::collections::HashMap;

use mail_core::content::Document;
use mail_core::model::{
    Account, AccountSource, Address, Attachment, Folder, FolderRole, MailServer, MailServerId,
    MessageBody, MessageSummary, Security,
};
use mail_core::preset::ProviderPreset;
use mail_core::probe::ProbeReport;
use mail_core::relay::proto::AccountSyncStatus;
use mail_core::relay::setup::{PairingError, PairingErrorKind, RemoteAccount, RemoteAccountState};
use mail_core::relay::transport::RelayError;
use mail_core::security::{
    InspectedLink, is_dangerous_attachment_ext, sanitize_attachment_filename,
};
use mail_core::sync::{AccountSyncState, SyncEvent};

use crate::api::models::{
    AccountInfo, AccountSourceKind, AccountStatus, AddressInfo, AttachmentInfo, BodyInfo,
    FolderInfo, FolderRoleKind, LinkCheck, MailEvent, MailEventKind, MailServerInfo, MessageItem,
    PairFailure, PairFailureKind, ProbeOutcome, ProviderInfo, RemoteAccountItem,
    RemoteAccountStateKind, ServerHealthKind, ServerSecurity, SyncStateKind,
};

/// 不允许直接打开的安装包类扩展名。桌面端拒绝直接运行 `.exe` 等可执行文件（`platform::is_safe_to_open_directly`），
/// 手机上对应的是安装包：打开就是调起系统安装器。
const OPEN_BLOCKED_EXTENSIONS: &[&str] = &["apk", "apks", "apkm", "xapk"];

pub(crate) fn account_status(state: &AccountSyncState) -> AccountStatus {
    let (kind, detail) = match state {
        AccountSyncState::Idle => (SyncStateKind::Idle, None),
        AccountSyncState::Syncing(text) => (SyncStateKind::Syncing, Some(text.clone())),
        AccountSyncState::Listening => (SyncStateKind::Listening, None),
        AccountSyncState::AuthFailed(text) => (SyncStateKind::AuthFailed, Some(text.clone())),
        AccountSyncState::Error(text) => (SyncStateKind::Error, Some(text.clone())),
    };
    AccountStatus { kind, detail }
}

pub(crate) fn idle_status() -> AccountStatus {
    AccountStatus {
        kind: SyncStateKind::Idle,
        detail: None,
    }
}

pub(crate) fn account_info(account: &Account, status: AccountStatus) -> AccountInfo {
    AccountInfo {
        id: account.id,
        email: account.email.clone(),
        display_name: account.display_name.clone(),
        label: account.short_label().to_owned(),
        source: match account.source {
            AccountSource::Direct => AccountSourceKind::Direct,
            AccountSource::Relay { .. } => AccountSourceKind::Relay,
        },
        server_id: account.source.server_id(),
        imap_host: account.imap.host.clone(),
        smtp_host: account.smtp.host.clone(),
        signature: account.signature.clone(),
        status,
    }
}

pub(crate) fn server_security(security: Security) -> ServerSecurity {
    match security {
        Security::Tls => ServerSecurity::Tls,
        Security::StartTls => ServerSecurity::StartTls,
        Security::None => ServerSecurity::None,
    }
}

pub(crate) fn core_security(security: ServerSecurity) -> Security {
    match security {
        ServerSecurity::Tls => Security::Tls,
        ServerSecurity::StartTls => Security::StartTls,
        ServerSecurity::None => Security::None,
    }
}

pub(crate) fn provider_info(preset: &ProviderPreset) -> ProviderInfo {
    ProviderInfo {
        name: preset.name.to_owned(),
        secret_label: preset.secret_label.to_owned(),
        secret_hint: preset.secret_hint.to_owned(),
        guide_url: preset.secret_guide.map(|g| g.url.to_owned()),
        imap_host: preset.imap_host.to_owned(),
        imap_port: u32::from(preset.imap_port),
        imap_security: server_security(preset.imap_security),
        smtp_host: preset.smtp_host.to_owned(),
        smtp_port: u32::from(preset.smtp_port),
        smtp_security: server_security(preset.smtp_security),
    }
}

pub(crate) fn probe_outcome(report: &ProbeReport) -> ProbeOutcome {
    ProbeOutcome {
        imap_ok: report.imap_ok,
        imap_detail: report.imap_detail.clone(),
        smtp_ok: report.smtp_ok,
        smtp_detail: report.smtp_detail.clone(),
    }
}

pub(crate) fn folder_role(role: FolderRole) -> FolderRoleKind {
    match role {
        FolderRole::Inbox => FolderRoleKind::Inbox,
        FolderRole::Sent => FolderRoleKind::Sent,
        FolderRole::Drafts => FolderRoleKind::Drafts,
        FolderRole::Trash => FolderRoleKind::Trash,
        FolderRole::Junk => FolderRoleKind::Junk,
        FolderRole::Archive => FolderRoleKind::Archive,
        FolderRole::Flagged => FolderRoleKind::Flagged,
        FolderRole::All => FolderRoleKind::All,
        FolderRole::Important => FolderRoleKind::Important,
        FolderRole::Other => FolderRoleKind::Other,
    }
}

pub(crate) fn folder_info(folder: &Folder) -> FolderInfo {
    FolderInfo {
        id: folder.id,
        account_id: folder.account_id,
        path: folder.path.clone(),
        name: folder.display_name().to_owned(),
        role: folder_role(folder.role),
        depth: u32::try_from(folder.depth()).unwrap_or(u32::MAX),
        selectable: folder.selectable,
        unread: folder.unread,
        total: folder.total,
    }
}

pub(crate) fn address(addr: &Address) -> AddressInfo {
    AddressInfo {
        name: addr.name.clone(),
        email: addr.email.clone(),
    }
}

pub(crate) fn addresses(list: &[Address]) -> Vec<AddressInfo> {
    list.iter().map(address).collect()
}

pub(crate) fn message_item(msg: &MessageSummary) -> MessageItem {
    MessageItem {
        id: msg.id,
        account_id: msg.account_id,
        folder_id: msg.folder_id,
        subject: msg.subject.clone(),
        from: msg.from.as_ref().map(address),
        date: msg.date,
        preview: msg.preview.clone(),
        seen: msg.flags.seen,
        flagged: msg.flags.flagged,
        answered: msg.flags.answered,
        has_attachments: msg.has_attachments,
        is_draft: msg.flags.draft,
    }
}

/// 安装包类附件不允许直接打开（按消毒后的文件名判断）。
pub(crate) fn is_open_blocked(safe_name: &str) -> bool {
    safe_name.rsplit_once('.').is_some_and(|(_, ext)| {
        OPEN_BLOCKED_EXTENSIONS.contains(&ext.trim().to_ascii_lowercase().as_str())
    })
}

fn attachment_info(att: &Attachment) -> AttachmentInfo {
    let safe_name = sanitize_attachment_filename(&att.filename);
    AttachmentInfo {
        index: u32::try_from(att.index).unwrap_or(u32::MAX),
        filename: att.filename.clone(),
        dangerous: is_dangerous_attachment_ext(&safe_name),
        open_blocked: is_open_blocked(&safe_name),
        safe_name,
        mime_type: att.mime_type.clone(),
        size: i64::try_from(att.size).unwrap_or(i64::MAX),
        // 与桌面端附件栏一致：只有带 Content-ID 的内嵌资源算正文的一部分，没有 Content-ID 的 inline 部分照样列为附件
        inline: att.inline && att.content_id.is_some(),
    }
}

/// 链接检查结果 → Dart。`mailto:` 的收件人取 `?` 之前的部分（与桌面端 `open_confirmed_target` 一致）。
pub(crate) fn link_check(link: &InspectedLink) -> LinkCheck {
    let mailto_address = link.is_mailto.then(|| {
        let address = link
            .normalized_url
            .strip_prefix("mailto:")
            .unwrap_or_default();
        let address = address.split('?').next().unwrap_or_default();
        // 百分号编码（`%40` 等）还原成文字，无效的序列原样保留
        crate::body_html::percent_decode(address)
    });
    LinkCheck {
        url: link.normalized_url.clone(),
        host: link.host.clone(),
        is_mailto: link.is_mailto,
        mailto_address,
        warning: link.warning_reason(),
    }
}

/// 正文：优先 text/plain；只有 HTML 时用 mail-core 的 `Document`（桌面端纯文本视图同一套转换）转成纯文本。
/// 正文的纯文本：有 text/plain 用它，只有 HTML 时由 `content::Document` 转成纯文本（阅读页显示的、回复转发引用的都是它）。
pub(crate) fn plain_text(body: &MessageBody) -> String {
    match body.text.as_deref() {
        Some(text) if !text.trim().is_empty() => text.to_owned(),
        _ => Document::from_body(body).plain_text(),
    }
}

pub(crate) fn body_info(body: &MessageBody) -> BodyInfo {
    BodyInfo {
        text: plain_text(body),
        html: body.html.clone(),
        attachments: body.attachments.iter().map(attachment_info).collect(),
    }
}

/// 同步事件 → Dart 事件。服务端搜索结果（`RemoteSearchDone`）本阶段没有界面，返回 `None` 丢弃。
pub(crate) fn mail_event(event: SyncEvent) -> Option<MailEvent> {
    let mut out = MailEvent {
        kind: MailEventKind::AccountState,
        account_id: None,
        folder_id: None,
        message_id: None,
        message_ids: Vec::new(),
        status: None,
        error: None,
        added: 0,
        has_more: false,
    };
    match event {
        SyncEvent::AccountState { account_id, state } => {
            out.account_id = Some(account_id);
            out.status = Some(account_status(&state));
        }
        SyncEvent::FoldersUpdated { account_id } => {
            out.kind = MailEventKind::FoldersUpdated;
            out.account_id = Some(account_id);
        }
        SyncEvent::MessagesUpdated {
            account_id,
            folder_id,
        } => {
            out.kind = MailEventKind::MessagesUpdated;
            out.account_id = Some(account_id);
            out.folder_id = Some(folder_id);
        }
        SyncEvent::BodyReady { message_id } => {
            out.kind = MailEventKind::BodyReady;
            out.message_id = Some(message_id);
        }
        SyncEvent::BodyFailed { message_id, error } => {
            out.kind = MailEventKind::BodyFailed;
            out.message_id = Some(message_id);
            out.error = Some(error);
        }
        SyncEvent::NewMail {
            account_id,
            folder_id,
            message_ids,
        } => {
            out.kind = MailEventKind::NewMail;
            out.account_id = Some(account_id);
            out.folder_id = Some(folder_id);
            out.message_ids = message_ids;
        }
        SyncEvent::OperationFailed {
            account_id,
            folder_id,
            message,
        } => {
            out.kind = MailEventKind::OperationFailed;
            out.account_id = Some(account_id);
            out.folder_id = folder_id;
            out.error = Some(message);
        }
        SyncEvent::OlderLoaded {
            account_id,
            folder_id,
            added,
            has_more,
        } => {
            out.kind = MailEventKind::OlderLoaded;
            out.account_id = Some(account_id);
            out.folder_id = Some(folder_id);
            out.added = u32::try_from(added).unwrap_or(u32::MAX);
            out.has_more = has_more;
        }
        // TODO(搜索)：手机端加入服务端搜索时再转发。
        SyncEvent::RemoteSearchDone { .. } => return None,
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 邮件服务器（与桌面端 `crates/mini-mail/src/relay_ui.rs` 的归类与文案一致）
// ---------------------------------------------------------------------------

/// 填写内容不对（还没发出请求）的配对失败。
pub(crate) fn pair_input_failure(message: impl Into<String>) -> PairFailure {
    pair_failure_of(PairFailureKind::Input, message.into())
}

/// 配对失败按内核错误归类：配对被拒（`PairingError`）、传输层错误（`RelayError`），其余归为「配对失败」。
pub(crate) fn pair_failure(err: &anyhow::Error) -> PairFailure {
    if let Some(rejected) = err.downcast_ref::<PairingError>() {
        let kind = match rejected.kind {
            PairingErrorKind::InvalidCode => PairFailureKind::InvalidCode,
            PairingErrorKind::CertPinMismatch => PairFailureKind::PinMismatch,
            PairingErrorKind::RateLimited | PairingErrorKind::Forbidden => {
                PairFailureKind::Rejected
            }
        };
        return pair_failure_of(kind, rejected.message.clone());
    }
    let kind = match err.downcast_ref::<RelayError>() {
        Some(RelayError::Network { .. } | RelayError::Timeout) => PairFailureKind::Unreachable,
        Some(RelayError::CertUntrusted(_)) => PairFailureKind::Untrusted,
        Some(RelayError::CertPinMismatch { .. }) => PairFailureKind::PinMismatch,
        Some(RelayError::Unauthorized) => PairFailureKind::InvalidCode,
        _ => PairFailureKind::Other,
    };
    pair_failure_of(kind, format!("{err:#}"))
}

fn pair_failure_of(kind: PairFailureKind, message: String) -> PairFailure {
    let title = match kind {
        PairFailureKind::Input => "请检查填写的内容",
        PairFailureKind::InvalidCode => "配对码无效",
        PairFailureKind::PinMismatch => "证书指纹不符",
        PairFailureKind::Unreachable => "连不上服务器",
        PairFailureKind::Untrusted => "服务器证书不受信任",
        PairFailureKind::Rejected => "服务器拒绝了配对",
        PairFailureKind::Other => "配对失败",
    };
    let hint = match kind {
        PairFailureKind::InvalidCode => Some(
            "配对码只能用一次，10 分钟内有效。请在服务器上重新执行 mail-server pair 生成新的配对码。",
        ),
        PairFailureKind::PinMismatch => Some(
            "服务器出示的证书与指纹对不上：可能是链接没有复制完整，也可能连接被人冒充。请重新复制完整的配对链接，确认无误前不要继续。",
        ),
        PairFailureKind::Unreachable => {
            Some("请确认服务器地址和端口无误、mail-server 正在运行、防火墙已放行，并检查手机网络。")
        }
        PairFailureKind::Untrusted => Some(
            "使用自签名证书的服务器需要证书指纹：请粘贴完整的配对链接，或在「证书指纹」里填写 mail-server 输出的 sha256 指纹。",
        ),
        PairFailureKind::Input | PairFailureKind::Rejected | PairFailureKind::Other => None,
    };
    PairFailure {
        kind,
        title: title.to_owned(),
        message,
        hint: hint.map(str::to_owned),
    }
}

/// 服务器上的一个账户 → Dart。`server_names` 用来说明「已经经另一台服务器添加」时写出那台服务器的名称。
pub(crate) fn remote_account_item(
    account: &RemoteAccount,
    server_names: &HashMap<MailServerId, String>,
) -> RemoteAccountItem {
    let (state, local_account_id, note) = match account.state {
        RemoteAccountState::NotAdded => (RemoteAccountStateKind::NotAdded, None, None),
        RemoteAccountState::Added { account_id } => (
            RemoteAccountStateKind::Added,
            Some(account_id),
            Some("已添加到本机".to_owned()),
        ),
        RemoteAccountState::DirectExists { account_id } => (
            RemoteAccountStateKind::DirectExists,
            Some(account_id),
            Some("本机已有同一邮箱的直连账户，同一邮箱只能有一个来源".to_owned()),
        ),
        RemoteAccountState::OtherServer {
            account_id,
            server_id,
        } => {
            let name = server_names
                .get(&server_id)
                .cloned()
                .unwrap_or_else(|| format!("id={server_id}"));
            (
                RemoteAccountStateKind::OtherServer,
                Some(account_id),
                Some(format!("已经经邮件服务器「{name}」添加到本机")),
            )
        }
    };
    RemoteAccountItem {
        remote_id: account.info.id,
        email: account.info.email.trim().to_owned(),
        display_name: account.info.display_name.trim().to_owned(),
        state,
        can_add: account.state.can_add(),
        note,
        local_account_id,
        remote_problem: remote_sync_problem(&account.info.sync),
    }
}

/// 服务器上这个邮箱的同步问题（授权失效或出错），没有问题时为 `None`。
fn remote_sync_problem(status: &AccountSyncStatus) -> Option<String> {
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

/// 汇总名下各账户的同步状态：要重新配对 > 出错 > 同步中 > 已连接 > 空闲（`None` 表示引擎还没报告过）。
pub(crate) fn server_health(
    states: &[Option<AccountStatus>],
) -> (ServerHealthKind, Option<String>) {
    if states.is_empty() {
        return (ServerHealthKind::NoAccounts, None);
    }
    let mut repair = None;
    let mut error = None;
    let mut syncing = false;
    let mut listening = false;
    for status in states.iter().flatten() {
        let detail = || status.detail.clone().unwrap_or_default();
        match status.kind {
            SyncStateKind::AuthFailed => {
                repair.get_or_insert_with(detail);
            }
            SyncStateKind::Error => {
                error.get_or_insert_with(detail);
            }
            SyncStateKind::Syncing => syncing = true,
            SyncStateKind::Listening => listening = true,
            SyncStateKind::Idle => {}
        }
    }
    if let Some(detail) = repair {
        (ServerHealthKind::NeedsRepair, Some(detail))
    } else if let Some(detail) = error {
        (ServerHealthKind::Error, Some(detail))
    } else if syncing {
        (ServerHealthKind::Syncing, None)
    } else if listening {
        (ServerHealthKind::Connected, None)
    } else {
        (ServerHealthKind::Idle, None)
    }
}

pub(crate) fn server_health_label(kind: ServerHealthKind) -> &'static str {
    match kind {
        ServerHealthKind::NoAccounts => "没有账户",
        ServerHealthKind::Connected => "已连接",
        ServerHealthKind::Syncing => "同步中",
        ServerHealthKind::Idle => "空闲",
        ServerHealthKind::NeedsRepair => "需要重新配对",
        ServerHealthKind::Error => "出错",
    }
}

/// 本机没有这台服务器的设备令牌时的说明（也算要重新配对）。
pub(crate) const TOKEN_MISSING: &str = "没有这台邮件服务器的设备令牌，请重新配对";

/// 一台服务器 → Dart：名下账户与它们的状态汇总；`token_missing` 时直接算作要重新配对。
pub(crate) fn mail_server_info(
    server: &MailServer,
    accounts: &[Account],
    states: &[Option<AccountStatus>],
    token_missing: bool,
) -> MailServerInfo {
    let (mut health, mut detail) = server_health(states);
    if token_missing {
        health = ServerHealthKind::NeedsRepair;
        detail = Some(TOKEN_MISSING.to_owned());
    }
    MailServerInfo {
        id: server.id,
        name: server.name.clone(),
        base_url: server.base_url.clone(),
        tls_pin: server
            .tls_pin
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned),
        account_count: u32::try_from(accounts.len()).unwrap_or(u32::MAX),
        account_emails: accounts.iter().map(|a| a.email.clone()).collect(),
        health,
        health_label: server_health_label(health).to_owned(),
        health_detail: detail.filter(|d| !d.trim().is_empty()),
        created_at: server.created_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_sync_events() {
        let ev = mail_event(SyncEvent::AccountState {
            account_id: 3,
            state: AccountSyncState::AuthFailed("授权码错误".into()),
        })
        .expect("账户状态要转发");
        assert_eq!(ev.kind, MailEventKind::AccountState);
        assert_eq!(ev.account_id, Some(3));
        assert_eq!(
            ev.status,
            Some(AccountStatus {
                kind: SyncStateKind::AuthFailed,
                detail: Some("授权码错误".into()),
            })
        );

        let ev = mail_event(SyncEvent::OlderLoaded {
            account_id: 1,
            folder_id: 2,
            added: 40,
            has_more: true,
        })
        .unwrap();
        assert_eq!(
            (ev.kind, ev.folder_id, ev.added, ev.has_more),
            (MailEventKind::OlderLoaded, Some(2), 40, true)
        );

        let ev = mail_event(SyncEvent::NewMail {
            account_id: 1,
            folder_id: 2,
            message_ids: vec![7, 8],
        })
        .unwrap();
        assert_eq!(ev.message_ids, vec![7, 8]);

        assert!(
            mail_event(SyncEvent::RemoteSearchDone {
                account_id: 1,
                folder_id: 2,
                query: "x".into(),
                matched: 0,
                matched_ids: Vec::new(),
                error: None,
            })
            .is_none()
        );
    }

    #[test]
    fn attachment_names_are_sanitized_and_flagged() {
        let body = MessageBody {
            text: Some("正文".into()),
            html: None,
            attachments: vec![
                Attachment {
                    index: 0,
                    filename: "../../invoice\u{202E}fdp.exe".into(),
                    mime_type: "application/octet-stream".into(),
                    size: 10,
                    content_id: None,
                    inline: false,
                },
                Attachment {
                    index: 1,
                    filename: "报价单.docm".into(),
                    mime_type: "application/octet-stream".into(),
                    size: 10,
                    content_id: None,
                    inline: false,
                },
                Attachment {
                    index: 2,
                    filename: "更新.APK".into(),
                    mime_type: "application/vnd.android.package-archive".into(),
                    size: 10,
                    content_id: None,
                    inline: false,
                },
                Attachment {
                    index: 3,
                    filename: "logo.png".into(),
                    mime_type: "image/png".into(),
                    size: 10,
                    content_id: Some("logo@x".into()),
                    inline: true,
                },
                Attachment {
                    index: 4,
                    filename: "photo.jpg".into(),
                    mime_type: "image/jpeg".into(),
                    size: 10,
                    content_id: None,
                    inline: true,
                },
            ],
        };
        let atts = body_info(&body).attachments;
        // 路径前缀与 RLO 控制字符去掉，伪装成 PDF 的可执行文件现出原形
        assert_eq!(atts[0].safe_name, "invoicefdp.exe");
        assert!(atts[0].dangerous);
        assert!(atts[1].dangerous, "含宏文档");
        assert!(!atts[1].open_blocked);
        assert!(atts[2].open_blocked, "安装包不允许直接打开");
        assert!(atts[3].inline);
        assert!(!atts[4].inline, "没有 Content-ID 的 inline 部分照样算附件");
        assert!(!atts[4].dangerous);
    }

    #[test]
    fn link_check_extracts_mailto_address() {
        let link = mail_core::security::inspect_link("mailto:zhang%40example.com?subject=hi", None)
            .unwrap();
        let check = link_check(&link);
        assert!(check.is_mailto);
        assert_eq!(check.mailto_address.as_deref(), Some("zhang@example.com"));
        assert!(check.warning.is_none());

        let link =
            mail_core::security::inspect_link("https://evil.example/login", Some("www.bank.com"))
                .unwrap();
        let check = link_check(&link);
        assert_eq!(check.host.as_deref(), Some("evil.example"));
        assert!(check.warning.unwrap().contains("www.bank.com"));
    }

    fn remote(id: i64, email: &str, state: RemoteAccountState) -> RemoteAccount {
        use mail_core::model::{AuthMethod, ServerConfig};
        let config = |host: &str| ServerConfig {
            host: host.into(),
            port: 993,
            security: Security::Tls,
        };
        RemoteAccount {
            info: mail_core::relay::proto::AccountInfo {
                id,
                email: format!(" {email} "),
                display_name: " 张三 ".into(),
                signature: String::new(),
                login: String::new(),
                imap: config("imap.gmail.com"),
                smtp: config("smtp.gmail.com"),
                auth: AuthMethod::Password,
                sync: AccountSyncStatus::Listening,
            },
            state,
        }
    }

    #[test]
    fn converts_remote_account_states() {
        let names = HashMap::from([(7, "公司服务器".to_owned())]);
        let item = remote_account_item(
            &remote(1, "me@gmail.com", RemoteAccountState::NotAdded),
            &names,
        );
        assert_eq!(item.state, RemoteAccountStateKind::NotAdded);
        assert!(item.can_add);
        assert_eq!(item.note, None);
        assert_eq!(item.local_account_id, None);
        assert_eq!(item.email, "me@gmail.com");
        assert_eq!(item.display_name, "张三");
        assert_eq!(item.remote_problem, None);

        let item = remote_account_item(
            &remote(2, "a@b.com", RemoteAccountState::Added { account_id: 11 }),
            &names,
        );
        assert_eq!(
            (item.state, item.can_add, item.local_account_id),
            (RemoteAccountStateKind::Added, false, Some(11))
        );
        assert_eq!(item.note.as_deref(), Some("已添加到本机"));

        let item = remote_account_item(
            &remote(
                3,
                "c@qq.com",
                RemoteAccountState::DirectExists { account_id: 12 },
            ),
            &names,
        );
        assert_eq!(item.state, RemoteAccountStateKind::DirectExists);
        assert!(!item.can_add);
        assert!(item.note.unwrap().contains("直连账户"));

        let other = |server_id| {
            remote_account_item(
                &remote(
                    4,
                    "d@corp.com",
                    RemoteAccountState::OtherServer {
                        account_id: 13,
                        server_id,
                    },
                ),
                &names,
            )
        };
        assert_eq!(
            other(7).note.as_deref(),
            Some("已经经邮件服务器「公司服务器」添加到本机")
        );
        assert!(other(99).note.unwrap().contains("「id=99」"));
        assert_eq!(other(7).state, RemoteAccountStateKind::OtherServer);

        let mut problem = remote(5, "e@gmail.com", RemoteAccountState::NotAdded);
        problem.info.sync = AccountSyncStatus::AuthFailed {
            message: "invalid_grant".into(),
        };
        assert_eq!(
            remote_account_item(&problem, &names)
                .remote_problem
                .as_deref(),
            Some("服务器上这个邮箱的授权已失效：invalid_grant")
        );
    }

    fn status(kind: SyncStateKind, detail: Option<&str>) -> Option<AccountStatus> {
        Some(AccountStatus {
            kind,
            detail: detail.map(str::to_owned),
        })
    }

    #[test]
    fn server_health_prefers_repair_then_error() {
        assert_eq!(server_health(&[]).0, ServerHealthKind::NoAccounts);
        assert_eq!(server_health(&[None]).0, ServerHealthKind::Idle);
        assert_eq!(
            server_health(&[status(SyncStateKind::Listening, None), None]).0,
            ServerHealthKind::Connected
        );
        assert_eq!(
            server_health(&[
                status(SyncStateKind::Listening, None),
                status(SyncStateKind::Syncing, Some("正在同步收件箱…")),
            ])
            .0,
            ServerHealthKind::Syncing
        );
        assert_eq!(
            server_health(&[
                status(SyncStateKind::Error, Some("超时")),
                status(SyncStateKind::Syncing, None),
            ]),
            (ServerHealthKind::Error, Some("超时".into()))
        );
        assert_eq!(
            server_health(&[
                status(SyncStateKind::Error, Some("超时")),
                status(
                    SyncStateKind::AuthFailed,
                    Some("服务器令牌已失效，请重新配对")
                ),
            ]),
            (
                ServerHealthKind::NeedsRepair,
                Some("服务器令牌已失效，请重新配对".into())
            )
        );
        assert_eq!(
            server_health_label(ServerHealthKind::NeedsRepair),
            "需要重新配对"
        );
    }

    #[test]
    fn classifies_pairing_failures() {
        let rejected = anyhow::Error::new(PairingError {
            kind: PairingErrorKind::InvalidCode,
            message: "配对码无效、已使用或已过期".into(),
        });
        let failure = pair_failure(&rejected);
        assert_eq!(failure.kind, PairFailureKind::InvalidCode);
        assert_eq!(failure.title, "配对码无效");
        assert!(failure.hint.unwrap().contains("mail-server pair"));

        let pin = anyhow::Error::new(PairingError {
            kind: PairingErrorKind::CertPinMismatch,
            message: "指纹不一致".into(),
        });
        assert_eq!(pair_failure(&pin).kind, PairFailureKind::PinMismatch);
        let limited = anyhow::Error::new(PairingError {
            kind: PairingErrorKind::RateLimited,
            message: "太频繁".into(),
        });
        assert_eq!(pair_failure(&limited).kind, PairFailureKind::Rejected);

        let net = anyhow::Error::new(RelayError::network(
            mail_core::relay::transport::NetworkErrorKind::Refused,
            "拒绝连接",
        ))
        .context("配对失败");
        let failure = pair_failure(&net);
        assert_eq!(failure.kind, PairFailureKind::Unreachable);
        assert_eq!(failure.title, "连不上服务器");
        assert!(failure.message.contains("拒绝连接"), "{}", failure.message);

        let untrusted =
            anyhow::Error::new(RelayError::CertUntrusted("自签名".into())).context("配对失败");
        assert_eq!(pair_failure(&untrusted).kind, PairFailureKind::Untrusted);
        let other = anyhow::anyhow!("服务器的接口版本不兼容");
        let failure = pair_failure(&other);
        assert_eq!((failure.kind, failure.hint), (PairFailureKind::Other, None));
        assert_eq!(
            pair_input_failure("配对链接为空").kind,
            PairFailureKind::Input
        );
    }

    #[test]
    fn html_only_body_falls_back_to_plain_text() {
        let body = MessageBody {
            text: None,
            html: Some("<p>你好，<b>世界</b></p><script>alert(1)</script>".into()),
            attachments: Vec::new(),
        };
        let info = body_info(&body);
        assert!(info.text.contains("你好"));
        assert!(info.text.contains("世界"));
        assert!(!info.text.contains("alert"));
        assert!(info.html.is_some());
    }
}
