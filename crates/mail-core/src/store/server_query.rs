//! 邮件中转服务（mail-server）专用的查询与事件记录。桌面端和手机端不调用。
//!
//! - 变更流 reset、回填、搜索用到的只读查询；
//! - 服务器事件（回写失败、账户状态变化）与变更共用同一条序号：先在 `change_log` 里插一条
//!   `entity = 'event'`、不带定位信息的占位记录拿到序号，事件内容按这个序号存进 `server_events`。
//!   [`Store::changes_since`] 读到占位记录时跳过（不产生变更），但返回的 `next` 照常越过它，
//!   所以客户端只要一个游标；裁剪变更日志时占位记录一起被裁，[`Store::prune_server_events`]
//!   再删掉序号早于日志下限的事件，事件的保留期限与变更一致。
//!
//! 和变更日志一样，这些表不属于常规 schema 迁移，不改 `SCHEMA_VERSION`。

use std::collections::HashMap;

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter};

use super::{Store, map_folder, map_message};
use crate::model::{AccountId, Folder, FolderId, MessageId, MessageSummary};

/// 服务器事件表：`seq` 就是变更日志里对应占位记录的序号。
const CREATE_SERVER_EVENTS_SQL: &str = "CREATE TABLE IF NOT EXISTS server_events (
    seq        INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL,
    kind       TEXT    NOT NULL,
    payload    TEXT    NOT NULL,
    at         INTEGER NOT NULL
);";

/// 与 `map_message` 一一对应的列清单（表别名 `m`）。
const MESSAGE_COLUMNS: &str = "m.id, m.account_id, m.folder_id, m.uid, m.message_id, m.subject,
        m.from_name, m.from_email, m.reply_to_json, m.to_json, m.cc_json, m.date, m.preview,
        m.seen, m.flagged, m.answered, m.draft, m.has_attachments, m.size,
        m.in_reply_to, m.references_header, m.sender_auth_aligned, m.sender_auth_failed";

/// SQLite 单条语句的参数个数上限留足余量后的分批大小。
const ID_CHUNK: usize = 500;

/// 一条待回写操作的轻量信息（不含 APPEND 的整封原文），mail-server 跟踪写操作的回写结果用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingOpBrief {
    /// `pending_ops` 的行 id。
    pub id: i64,
    /// 乐观版本号：同一封邮件的同类标记操作合并到已有行时递增。
    pub version: i64,
    pub message_id: Option<MessageId>,
    /// `op_kind` 原文：`set_seen`、`set_flagged`、`set_answered`、`move`、`delete`、
    /// `append_sent`、`mark_folder_all_seen`。
    pub kind: String,
    /// 操作所在（移动、删除时是来源）文件夹。
    pub folder_id: Option<FolderId>,
    /// 移动的目标文件夹、删除时移入的「已删除」。
    pub dest_folder_id: Option<FolderId>,
    /// 标记类操作的目标值。
    pub flag_value: bool,
}

/// 一条服务器事件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerEventRecord {
    /// 事件在变更序列里的序号。
    pub seq: i64,
    pub account_id: AccountId,
    /// 事件类型（与 `payload` 里的 `kind` 一致），方便不解析 JSON 就能筛选。
    pub kind: String,
    /// 事件内容（JSON）。
    pub payload: String,
    /// 记录时间，Unix 秒（UTC）。
    pub at: i64,
}

impl Store {
    /// 创建服务器事件表（幂等）。需要先调用 [`Store::enable_change_log`]。
    pub fn enable_server_events(&self) -> Result<()> {
        self.conn
            .execute_batch(CREATE_SERVER_EVENTS_SQL)
            .context("创建服务器事件表失败")?;
        Ok(())
    }

    /// 变更日志还没分配过序号时先占一个，返回当前已分配的最大序号。
    ///
    /// 这样日志头永远不小于 1，客户端游标 0 只表示「从未同步」：服务器没有任何账户时，
    /// reset 返回的 `next` 也不会是 0，客户端不会反复 reset。
    pub fn ensure_change_seq_started(&self) -> Result<i64> {
        let (_, latest) = self.change_log_bounds()?;
        if latest > 0 {
            return Ok(latest);
        }
        self.conn
            .execute(
                "INSERT INTO change_log (account_id, entity, op, at)
                 VALUES (0, 'marker', 'upsert', ?1)",
                [chrono::Utc::now().timestamp()],
            )
            .context("初始化变更序号失败")?;
        Ok(self.conn.last_insert_rowid())
    }

    /// 记一条服务器事件：在变更日志里占一个序号，事件内容存进 `server_events`，返回序号。
    pub fn append_server_event(
        &mut self,
        account_id: AccountId,
        kind: &str,
        payload: &str,
    ) -> Result<i64> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .context("开启服务器事件事务失败")?;
        let now = chrono::Utc::now().timestamp();
        tx.execute(
            "INSERT INTO change_log (account_id, entity, op, at)
             VALUES (?1, 'event', 'upsert', ?2)",
            params![account_id, now],
        )
        .context("为服务器事件分配序号失败")?;
        let seq = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO server_events (seq, account_id, kind, payload, at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![seq, account_id, kind, payload, now],
        )
        .context("保存服务器事件失败")?;
        tx.commit().context("提交服务器事件失败")?;
        Ok(seq)
    }

    /// 序号在 `(after, upto]` 之间的服务器事件，按序号升序。
    pub fn server_events_between(&self, after: i64, upto: i64) -> Result<Vec<ServerEventRecord>> {
        if upto <= after {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT seq, account_id, kind, payload, at
               FROM server_events
              WHERE seq > ?1 AND seq <= ?2
              ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![after, upto], |r| {
            Ok(ServerEventRecord {
                seq: r.get(0)?,
                account_id: r.get(1)?,
                kind: r.get(2)?,
                payload: r.get(3)?,
                at: r.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取服务器事件失败")
    }

    /// 裁剪服务器事件：删掉序号早于变更日志保留下限的（占位记录已被裁掉，客户端游标过期后也不会再读），
    /// 并且只保留最新的 `keep_max_rows` 条。返回删除的条数。
    pub fn prune_server_events(&mut self, keep_max_rows: usize) -> Result<usize> {
        let (min_seq, _) = self.change_log_bounds()?;
        let keep = i64::try_from(keep_max_rows).unwrap_or(i64::MAX);
        let tx = self.write_tx().context("开启服务器事件裁剪事务失败")?;
        let by_log = tx
            .execute("DELETE FROM server_events WHERE seq < ?1", [min_seq])
            .context("按变更日志下限裁剪服务器事件失败")?;
        let by_count = if keep == 0 {
            tx.execute("DELETE FROM server_events", [])
        } else {
            tx.execute(
                "DELETE FROM server_events
                  WHERE seq < (SELECT seq FROM server_events ORDER BY seq DESC LIMIT 1 OFFSET ?1)",
                [keep - 1],
            )
        }
        .context("按条数裁剪服务器事件失败")?;
        tx.commit().context("提交服务器事件裁剪失败")?;
        Ok(by_log + by_count)
    }

    /// 全部文件夹及其当前的 UIDVALIDITY（变更流 reset 时生成文件夹快照用），按账户、id 排列。
    pub fn folders_with_uidvalidity(&self) -> Result<Vec<(Folder, Option<u32>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, path, delimiter, role, selectable, unread, total, uidvalidity
               FROM folders
              ORDER BY account_id ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |r| Ok((map_folder(r)?, r.get::<_, Option<u32>>(8)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取文件夹快照失败")
    }

    /// 文件夹里已与服务器对齐的真实邮件（`uidvalidity` 非空，不含本地占位行和草稿），
    /// 只取 UID 小于 `before_uid` 的（不给时不限），按 UID 从大到小，最多 `limit` 封。
    pub fn real_messages_before_uid(
        &self,
        folder_id: FolderId,
        before_uid: Option<u32>,
        limit: usize,
    ) -> Result<Vec<MessageSummary>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {MESSAGE_COLUMNS}
               FROM messages m
              WHERE m.folder_id = ?1 AND m.uidvalidity IS NOT NULL
                AND (?2 IS NULL OR m.uid < ?2)
              ORDER BY m.uid DESC
              LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![folder_id, before_uid, limit], map_message)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取更早的邮件失败")
    }

    /// 按定位（账户 + 文件夹路径 + UID）读取一封已与服务器对齐的真实邮件，连同这一行记下的 UIDVALIDITY。
    ///
    /// 调用方拿邮件行自己的 UIDVALIDITY 核对客户端给的定位，而不只看文件夹的：邮件移进、追加进
    /// 服务器还没完整同步过的文件夹（`COPYUID` / `APPENDUID`）后，文件夹本身还没有 UIDVALIDITY，
    /// 邮件行却已经是真实位置，变更流、写操作和下载原文都要能按它定位。占位行、草稿不返回。
    pub fn real_message_at(
        &self,
        account_id: AccountId,
        folder_path: &str,
        uid: u32,
    ) -> Result<Option<(MessageSummary, u32)>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {MESSAGE_COLUMNS}, m.uidvalidity
                       FROM messages m
                       JOIN folders f ON f.id = m.folder_id
                      WHERE f.account_id = ?1 AND f.path = ?2 AND m.uid = ?3
                        AND m.uidvalidity IS NOT NULL"
                ),
                params![account_id, folder_path, uid],
                |r| Ok((map_message(r)?, r.get::<_, u32>(23)?)),
            )
            .optional()
            .context("按定位读取邮件失败")
    }

    /// 账户当前全部待回写操作的轻量信息，按行 id 升序。
    pub fn pending_op_briefs(&self, account_id: AccountId) -> Result<Vec<PendingOpBrief>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, version, message_id, op_kind, folder_id, dest_folder_id, flag_value
               FROM pending_ops
              WHERE account_id = ?1
              ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([account_id], |r| {
            Ok(PendingOpBrief {
                id: r.get(0)?,
                version: r.get(1)?,
                message_id: r.get(2)?,
                kind: r.get(3)?,
                folder_id: r.get(4)?,
                dest_folder_id: r.get(5)?,
                flag_value: r.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取待回写操作失败")
    }

    /// 给出的邮件里已与服务器对齐的那些（`uidvalidity` 非空）：邮件 id → UIDVALIDITY。
    /// 本地占位行、未同步草稿、不存在的 id 不在结果里。
    pub fn real_message_uidvalidities(&self, ids: &[MessageId]) -> Result<HashMap<MessageId, u32>> {
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(ID_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let mut stmt = self.conn.prepare(&format!(
                "SELECT id, uidvalidity FROM messages
                  WHERE uidvalidity IS NOT NULL AND id IN ({placeholders})"
            ))?;
            let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, MessageId>(0)?, r.get::<_, u32>(1)?))
            })?;
            for row in rows {
                let (id, uidvalidity) = row.context("读取邮件 UIDVALIDITY 失败")?;
                out.insert(id, uidvalidity);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        Account, AccountSource, Address, AuthMethod, Flags, FolderRole, SavedDraft, Security,
        ServerConfig,
    };

    fn server_store() -> (Store, AccountId, FolderId) {
        let mut store = Store::open_in_memory().unwrap();
        store.enable_change_log().unwrap();
        store.enable_server_events().unwrap();
        let server = ServerConfig {
            host: "mail.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        let account = store
            .add_account(&Account {
                id: 0,
                display_name: "服务器".into(),
                email: "srv@example.com".into(),
                login: "srv@example.com".into(),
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
        let inbox = store
            .folders_of(account.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        (store, account.id, inbox)
    }

    fn message(account_id: AccountId, folder_id: FolderId, uid: u32) -> MessageSummary {
        MessageSummary {
            id: 0,
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("sq-{uid}@example.com")),
            subject: format!("第 {uid} 封"),
            from: Some(Address::new("发件人", "sender@example.com")),
            reply_to: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            date: 1_700_000_000 + i64::from(uid),
            preview: String::new(),
            flags: Flags::default(),
            has_attachments: false,
            size: 100,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
            sender_auth_failed: false,
        }
    }

    #[test]
    fn seq_starts_at_one_even_without_any_change() {
        let store = Store::open_in_memory().unwrap();
        store.enable_change_log().unwrap();
        assert_eq!(store.change_log_bounds().unwrap(), (1, 0));
        assert_eq!(store.ensure_change_seq_started().unwrap(), 1);
        // 已经有序号后不再占。
        assert_eq!(store.ensure_change_seq_started().unwrap(), 1);
        assert_eq!(store.change_log_bounds().unwrap(), (1, 1));
        // 占位记录不产生变更，但游标照常前进。
        let page = store.changes_since(0, 10).unwrap();
        assert!(page.entries.is_empty());
        assert_eq!(page.next, 1);
    }

    #[test]
    fn server_events_share_change_sequence_and_are_pruned_with_log() {
        let (mut store, account_id, inbox) = server_store();
        let cursor = store.changes_since(0, 1000).unwrap().next;

        let first = store
            .append_server_event(
                account_id,
                "operation_failed",
                r#"{"kind":"operation_failed"}"#,
            )
            .unwrap();
        store
            .upsert_messages_batch(&[message(account_id, inbox, 1)], Some(7))
            .unwrap();
        let second = store
            .append_server_event(account_id, "account_state", r#"{"kind":"account_state"}"#)
            .unwrap();
        assert!(cursor < first && first < second);

        // 变更流跳过事件占位记录，但 next 越过了它们。
        let page = store.changes_since(cursor, 100).unwrap();
        assert_eq!(page.next, second);
        assert!(
            page.entries
                .iter()
                .all(|e| e.seq != first && e.seq != second)
        );
        assert!(!page.entries.is_empty(), "新邮件仍应出现在变更里");

        let events = store.server_events_between(cursor, page.next).unwrap();
        assert_eq!(
            events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![first, second]
        );
        assert_eq!(events[0].kind, "operation_failed");
        assert_eq!(events[0].account_id, account_id);
        assert!(
            store
                .server_events_between(second, second)
                .unwrap()
                .is_empty()
        );

        // 只保留最新 1 条。
        assert_eq!(store.prune_server_events(1).unwrap(), 1);
        let left = store.server_events_between(0, i64::MAX).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].seq, second);

        // 变更日志裁空后，下限越过所有事件，事件一并删除。
        store.prune_change_log(0, 0).unwrap();
        assert_eq!(store.prune_server_events(100).unwrap(), 1);
        assert!(store.server_events_between(0, i64::MAX).unwrap().is_empty());
    }

    #[test]
    fn folder_snapshots_and_real_messages_skip_placeholders() {
        let (mut store, account_id, inbox) = server_store();
        store
            .update_folder_sync_state(inbox, Some(7), None)
            .unwrap();
        let saved = store
            .upsert_messages_batch(
                &(1..=5)
                    .map(|uid| message(account_id, inbox, uid))
                    .collect::<Vec<_>>(),
                Some(7),
            )
            .unwrap();
        // 本地草稿是占位行，不算真实邮件。
        let draft = store
            .save_draft(&SavedDraft {
                account_id,
                subject: "草稿".into(),
                ..SavedDraft::default()
            })
            .unwrap();

        let folders = store.folders_with_uidvalidity().unwrap();
        let (inbox_folder, uidvalidity) = folders.iter().find(|(f, _)| f.id == inbox).unwrap();
        assert_eq!(inbox_folder.total, 5);
        assert_eq!(*uidvalidity, Some(7));
        assert!(
            folders
                .iter()
                .any(|(f, uv)| f.role == FolderRole::Sent && uv.is_none())
        );

        let newest = store.real_messages_before_uid(inbox, None, 2).unwrap();
        assert_eq!(newest.iter().map(|m| m.uid).collect::<Vec<_>>(), vec![5, 4]);
        let older = store.real_messages_before_uid(inbox, Some(4), 10).unwrap();
        assert_eq!(
            older.iter().map(|m| m.uid).collect::<Vec<_>>(),
            vec![3, 2, 1]
        );
        assert!(
            store
                .real_messages_before_uid(inbox, Some(1), 10)
                .unwrap()
                .is_empty()
        );

        let mut ids: Vec<MessageId> = saved.iter().map(|(id, _)| *id).collect();
        ids.push(draft);
        ids.push(999_999);
        let real = store.real_message_uidvalidities(&ids).unwrap();
        assert_eq!(real.len(), 5);
        assert!(real.values().all(|uv| *uv == 7));
        assert!(!real.contains_key(&draft));
    }

    /// 移进服务器还没同步过的文件夹的邮件：文件夹没有 UIDVALIDITY，但 `COPYUID` 回填后邮件行有，
    /// 按定位能读到它和它自己的 UIDVALIDITY；回填之前的占位行读不到。
    #[test]
    fn real_message_at_uses_row_uidvalidity_in_unsynced_folder() {
        let (mut store, account_id, inbox) = server_store();
        store
            .update_folder_sync_state(inbox, Some(7), None)
            .unwrap();
        let saved = store
            .upsert_messages_batch(
                &(1..=3)
                    .map(|uid| message(account_id, inbox, uid))
                    .collect::<Vec<_>>(),
                Some(7),
            )
            .unwrap();
        let (found, uv) = store
            .real_message_at(account_id, "INBOX", 2)
            .unwrap()
            .unwrap();
        assert_eq!((found.uid, uv), (2, 7));
        assert!(
            store
                .real_message_at(account_id, "INBOX", 9)
                .unwrap()
                .is_none()
        );

        let trash = store
            .folders_of(account_id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Trash)
            .unwrap()
            .id;
        let id = saved[1].0;
        assert!(store.queue_move_message(id, trash).unwrap());
        let placeholder = store.message(id).unwrap().unwrap();
        assert!(
            store
                .real_message_at(account_id, "Trash", placeholder.uid)
                .unwrap()
                .is_none(),
            "占位行不对应服务商上的邮件"
        );
        let op = store.list_pending_ops(account_id).unwrap().remove(0);
        assert!(
            store
                .bind_remote_uid_and_complete_op(op.id, op.version, Some(id), trash, 40, 9)
                .unwrap()
        );
        assert_eq!(
            store.folder_sync_state(trash).unwrap().unwrap().uidvalidity,
            None
        );
        let (moved, uv) = store
            .real_message_at(account_id, "Trash", 40)
            .unwrap()
            .unwrap();
        assert_eq!((moved.id, uv), (id, 9));
        assert!(
            store
                .real_message_at(account_id, "INBOX", 2)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn pending_op_briefs_track_versions_and_targets() {
        let (mut store, account_id, inbox) = server_store();
        store
            .update_folder_sync_state(inbox, Some(7), None)
            .unwrap();
        let saved = store
            .upsert_messages_batch(&[message(account_id, inbox, 1)], Some(7))
            .unwrap();
        let id = saved[0].0;
        assert!(store.pending_op_briefs(account_id).unwrap().is_empty());

        assert!(store.queue_set_seen(id, true).unwrap());
        let first = store.pending_op_briefs(account_id).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].kind, "set_seen");
        assert_eq!(first[0].message_id, Some(id));
        assert_eq!(first[0].folder_id, Some(inbox));
        assert!(first[0].flag_value);

        // 同一封邮件再改一次已读：合并进同一行，版本号递增。
        assert!(store.queue_set_seen(id, false).unwrap());
        let second = store.pending_op_briefs(account_id).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, first[0].id);
        assert!(second[0].version > first[0].version);
        assert!(!second[0].flag_value);
    }
}
