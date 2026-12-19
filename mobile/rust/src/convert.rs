//! mail-core 模型与同步事件 → Dart 侧数据类型（`api::models`）。只做字段搬运，不加业务规则。

use mail_core::content::Document;
use mail_core::model::{
    Account, AccountSource, Address, Attachment, Folder, FolderRole, MessageBody, MessageSummary,
};
use mail_core::preset::ProviderPreset;
use mail_core::probe::ProbeReport;
use mail_core::sync::{AccountSyncState, SyncEvent};

use crate::api::models::{
    AccountInfo, AccountSourceKind, AccountStatus, AddressInfo, AttachmentInfo, BodyInfo,
    FolderInfo, FolderRoleKind, MailEvent, MailEventKind, MessageItem, ProbeOutcome, ProviderInfo,
    SyncStateKind,
};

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
        status,
    }
}

pub(crate) fn provider_info(preset: &ProviderPreset) -> ProviderInfo {
    ProviderInfo {
        name: preset.name.to_owned(),
        secret_label: preset.secret_label.to_owned(),
        secret_hint: preset.secret_hint.to_owned(),
        guide_url: preset.secret_guide.map(|g| g.url.to_owned()),
        imap_host: preset.imap_host.to_owned(),
        smtp_host: preset.smtp_host.to_owned(),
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
    }
}

fn attachment_info(att: &Attachment) -> AttachmentInfo {
    AttachmentInfo {
        index: u32::try_from(att.index).unwrap_or(u32::MAX),
        filename: att.filename.clone(),
        mime_type: att.mime_type.clone(),
        size: i64::try_from(att.size).unwrap_or(i64::MAX),
        inline: att.inline,
    }
}

/// 正文：优先 text/plain；只有 HTML 时用 mail-core 的 `Document`（桌面端纯文本视图同一套转换）转成纯文本。
pub(crate) fn body_info(body: &MessageBody) -> BodyInfo {
    let text = match body.text.as_deref() {
        Some(text) if !text.trim().is_empty() => text.to_owned(),
        _ => Document::from_body(body).plain_text(),
    };
    BodyInfo {
        text,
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
