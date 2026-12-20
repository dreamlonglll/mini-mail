//! 按客户端给的定位（账户 + 文件夹路径 + UIDVALIDITY + UID）找服务器本地库里的一封邮件：
//! 写操作（`/v1/ops`）与下载原文（`/v1/messages/raw`）共用。
//!
//! 文件夹的 UIDVALIDITY 已知时必须与定位一致；还不知道时（服务器还没完整同步过这个文件夹，
//! 例如邮件刚被移进「归档」「已删除」、或发信后追加进「已发送」，`COPYUID` / `APPENDUID`
//! 已经给了邮件真实位置）以邮件行自己记下的 UIDVALIDITY 为准，不能一律当成「UIDVALIDITY 变了」。

use mail_core::model::{FolderId, MessageSummary};
use mail_core::relay::proto::MessageLocator;
use mail_core::store::Store;

/// 定位的结果。
#[derive(Debug)]
pub(super) enum Located {
    Found {
        message: Box<MessageSummary>,
        folder: FolderId,
    },
    NoFolder,
    /// UIDVALIDITY 与定位不一致，带服务器当前的值。
    UidValidityChanged(Option<u32>),
    NoMessage,
}

/// 按定位找邮件（会阻塞）。
pub(super) fn locate(store: &Store, locator: &MessageLocator) -> anyhow::Result<Located> {
    let Some(folder) = store.folder_by_path(locator.account, &locator.folder)? else {
        return Ok(Located::NoFolder);
    };
    let folder_uv = store
        .folder_sync_state(folder.id)?
        .and_then(|state| state.uidvalidity);
    if let Some(current) = folder_uv
        && current != locator.uidvalidity
    {
        return Ok(Located::UidValidityChanged(Some(current)));
    }
    Ok(
        match store.real_message_at(locator.account, &locator.folder, locator.uid)? {
            Some((message, uv)) if uv == locator.uidvalidity => Located::Found {
                message: Box::new(message),
                folder: folder.id,
            },
            Some((_, uv)) => Located::UidValidityChanged(Some(uv)),
            None => Located::NoMessage,
        },
    )
}

#[cfg(test)]
mod tests {
    use mail_core::model::{
        Account, AccountSource, Address, AuthMethod, Flags, FolderRole, Security, ServerConfig,
    };

    use super::*;

    #[test]
    fn locate_checks_folder_or_row_uidvalidity() {
        let mut store = Store::open_in_memory().unwrap();
        let server = ServerConfig {
            host: "imap.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        let account = store
            .add_account(&Account {
                id: 0,
                display_name: "我".into(),
                email: "me@example.com".into(),
                login: "me@example.com".into(),
                imap: server.clone(),
                smtp: server,
                auth: AuthMethod::Password,
                signature: String::new(),
                note: String::new(),
                group_id: None,
                sort_order: 0,
                source: AccountSource::Direct,
            })
            .unwrap();
        let folders = store.folders_of(account.id).unwrap();
        let folder_of = |role: FolderRole| folders.iter().find(|f| f.role == role).unwrap().id;
        let (inbox, trash) = (folder_of(FolderRole::Inbox), folder_of(FolderRole::Trash));
        store
            .update_folder_sync_state(inbox, Some(7), None)
            .unwrap();
        let saved = store
            .upsert_messages_batch(
                &[mail_core::model::MessageSummary {
                    id: 0,
                    account_id: account.id,
                    folder_id: inbox,
                    uid: 5,
                    message_id: Some("loc@example.com".into()),
                    subject: "定位".into(),
                    from: Some(Address::new("", "a@example.com")),
                    reply_to: Vec::new(),
                    to: Vec::new(),
                    cc: Vec::new(),
                    date: 1_700_000_000,
                    preview: String::new(),
                    flags: Flags::default(),
                    has_attachments: false,
                    size: 10,
                    in_reply_to: None,
                    references: None,
                    sender_auth_aligned: false,
                    sender_auth_failed: false,
                }],
                Some(7),
            )
            .unwrap();
        let at = |folder: &str, uidvalidity: u32, uid: u32| MessageLocator {
            account: account.id,
            folder: folder.into(),
            uidvalidity,
            uid,
        };

        assert!(matches!(
            locate(&store, &at("INBOX", 7, 5)).unwrap(),
            Located::Found { folder, .. } if folder == inbox
        ));
        assert!(matches!(
            locate(&store, &at("INBOX", 8, 5)).unwrap(),
            Located::UidValidityChanged(Some(7))
        ));
        assert!(matches!(
            locate(&store, &at("INBOX", 7, 6)).unwrap(),
            Located::NoMessage
        ));
        assert!(matches!(
            locate(&store, &at("没有", 7, 5)).unwrap(),
            Located::NoFolder
        ));

        // 移进还没同步过的「已删除」，COPYUID 回填后按邮件行的 UIDVALIDITY 定位。
        let id = saved[0].0;
        assert!(store.queue_move_message(id, trash).unwrap());
        let op = store.list_pending_ops(account.id).unwrap().remove(0);
        store
            .bind_remote_uid_and_complete_op(op.id, op.version, Some(id), trash, 30, 9)
            .unwrap();
        assert!(matches!(
            locate(&store, &at("Trash", 9, 30)).unwrap(),
            Located::Found { folder, .. } if folder == trash
        ));
        assert!(matches!(
            locate(&store, &at("Trash", 10, 30)).unwrap(),
            Located::UidValidityChanged(Some(9))
        ));
        assert!(matches!(
            locate(&store, &at("Trash", 9, 31)).unwrap(),
            Located::NoMessage
        ));
    }
}
