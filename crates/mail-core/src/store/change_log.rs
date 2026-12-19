//! 服务器专用的变更日志：用 SQLite 触发器记录 `folders` / `messages` 的增删改，
//! 供 mail-server 的变更流（`GET /v1/changes`）使用。
//!
//! 只有 mail-server 会调用 [`Store::enable_change_log`]；桌面端和手机端不调用，没有这部分开销。
//! 变更日志不属于常规 schema 迁移，不改 `SCHEMA_VERSION`。
//!
//! 记录规则：
//!
//! - 定位统一用 IMAP 原生标识：文件夹是「账户 + 路径」，邮件是「账户 + 文件夹路径 + UIDVALIDITY + UID」。
//!   行删掉以后就查不到了，所以删除时在触发器里当场记下定位信息。
//! - **本地占位行不记日志**。本地乐观更新会产生只在本机有意义的行，它们都以 `uidvalidity IS NULL` 为标记：
//!   乐观移动、删除移入「已删除」、发信后乐观写入「已发送」会分配 `LOCAL_UID_BASE` 起的临时 UID，
//!   未同步的本地草稿也没有 UIDVALIDITY。这些临时 UID 不对应服务器上的任何邮件，下发给客户端反而会
//!   和客户端自己的占位 UID 冲突，所以：
//!   - 真实邮件移成占位行（乐观移动 / 删除）时，只记一条旧位置的 `delete`；
//!   - 占位行拿到真实 UID（`COPYUID` / `APPENDUID` 回填，或同步时按 Message-ID 就地升级）时，
//!     那次 UPDATE 记一条新位置的 `upsert`；
//!   - 插入、更新、删除占位行本身都不记；
//!   - 回写失败回滚时，占位行改回原位置，同样按「新位置 upsert」记录，客户端据此恢复。
//! - 文件夹被删除时记一条文件夹 `delete`；级联删除的邮件此时已查不到文件夹路径，不再逐封记录，
//!   客户端收到文件夹 `delete` 后自行清掉其中的邮件。
//! - 文件夹改名时记旧路径 `delete`、新路径 `upsert`，并为其中每封真实邮件补记新路径下的 `upsert`。
//! - 内容没有变化的 UPDATE（例如重算计数后数值不变）不记；文件夹的 `uidnext` 只是同步水位，变化也不记。

use std::collections::HashMap;

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use super::Store;
use crate::model::AccountId;

/// 变更日志表。`seq` 用 AUTOINCREMENT，裁剪后也不会复用旧序号，客户端游标始终单调。
const CREATE_CHANGE_LOG_SQL: &str = "CREATE TABLE IF NOT EXISTS change_log (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id  INTEGER NOT NULL,
    entity      TEXT    NOT NULL,
    op          TEXT    NOT NULL,
    folder_path TEXT,
    uidvalidity INTEGER,
    uid         INTEGER,
    at          INTEGER NOT NULL
);";

/// 本模块创建的全部触发器名，重新启用时先删后建，保证触发器定义跟上当前表结构。
const TRIGGER_NAMES: [&str; 8] = [
    "change_log_folders_ai",
    "change_log_folders_au_path",
    "change_log_folders_au",
    "change_log_folders_ad",
    "change_log_messages_ai",
    "change_log_messages_au_old",
    "change_log_messages_au_new",
    "change_log_messages_ad",
];

/// 触发器里取当前 Unix 秒（UTC）。
const NOW_SQL: &str = "CAST(strftime('%s', 'now') AS INTEGER)";

/// 一条变更的操作类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChangeOp {
    /// 新增或内容变化，客户端按定位读取最新快照覆盖本地。
    Upsert,
    /// 已删除（或已离开该定位）。
    Delete,
}

/// 一条变更指向的对象。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ChangeTarget {
    /// 文件夹，按「账户 + 路径」定位。
    Folder { path: String },
    /// 邮件，按「账户 + 文件夹路径 + UIDVALIDITY + UID」定位。
    Message {
        folder_path: String,
        uidvalidity: u32,
        uid: u32,
    },
}

/// 变更日志里的一条记录（同一对象只保留最新一条）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeEntry {
    /// 单调递增的变更序号。
    pub seq: i64,
    pub account_id: AccountId,
    pub op: ChangeOp,
    pub target: ChangeTarget,
}

/// [`Store::changes_since`] 的一页结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangePage {
    /// 按 `seq` 升序排列、同一对象只保留最新一条的变更。
    pub entries: Vec<ChangeEntry>,
    /// 本次扫描到的最大 `seq`，客户端下次从这里继续；没有变更时等于传入的 `since`。
    pub next: i64,
}

impl Store {
    /// 启用变更日志：幂等地创建 `change_log` 表，以及挂在 `folders`、`messages` 上的
    /// INSERT / UPDATE / DELETE 触发器。只有 mail-server 调用。
    ///
    /// 每次调用都会按当前表结构重建触发器（先删后建），以后给 `folders` / `messages` 加列时，
    /// 服务器重启后新列的变化也能被记录。已有的日志记录与序号不受影响。
    pub fn enable_change_log(&self) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .context("开启变更日志事务失败")?;
        tx.execute_batch(CREATE_CHANGE_LOG_SQL)
            .context("创建变更日志表失败")?;
        for name in TRIGGER_NAMES {
            tx.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};"))
                .with_context(|| format!("删除旧触发器 {name} 失败"))?;
        }
        let folder_columns = table_columns(&tx, "folders")?;
        let message_columns = table_columns(&tx, "messages")?;
        tx.execute_batch(&build_triggers_sql(&folder_columns, &message_columns))
            .context("创建变更日志触发器失败")?;
        tx.commit().context("提交变更日志事务失败")?;
        Ok(())
    }

    /// 读取 `seq > since` 的变更，最多扫描 `limit` 条（`limit` 为 0 时按 1 处理，保证游标能前进）。
    ///
    /// 扫描范围内同一对象只保留最新一条：文件夹按「账户 + 路径」，邮件按
    /// 「账户 + 文件夹路径 + UIDVALIDITY + UID」判断。`next` 是扫描到的最大 `seq`，
    /// 没有变更时等于 `since`。未启用变更日志时返回错误。
    pub fn changes_since(&self, since: i64, limit: usize) -> Result<ChangePage> {
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT seq, account_id, entity, op, folder_path, uidvalidity, uid
                   FROM change_log
                  WHERE seq > ?1
                  ORDER BY seq ASC
                  LIMIT ?2",
            )
            .context("读取变更日志失败（是否已启用变更日志？）")?;
        let rows = stmt
            .query_map(params![since, limit], |r| {
                Ok(RawChange {
                    seq: r.get(0)?,
                    account_id: r.get(1)?,
                    entity: r.get(2)?,
                    op: r.get(3)?,
                    folder_path: r.get(4)?,
                    uidvalidity: r.get(5)?,
                    uid: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("读取变更日志失败")?;

        let next = rows.last().map_or(since, |r| r.seq);
        let mut latest: HashMap<(AccountId, ChangeTarget), ChangeEntry> = HashMap::new();
        for raw in rows {
            let Some(entry) = raw.into_entry() else {
                continue;
            };
            // 行按 seq 升序扫描，后来的同一对象直接覆盖先前的记录。
            latest.insert((entry.account_id, entry.target.clone()), entry);
        }
        let mut entries: Vec<ChangeEntry> = latest.into_values().collect();
        entries.sort_by_key(|e| e.seq);
        Ok(ChangePage { entries, next })
    }

    /// 返回 `(最早仍保留的 seq, 已分配的最大 seq)`，用来判断客户端游标是否已过期。
    ///
    /// 客户端游标 `since` 满足 `since >= 最早 seq - 1` 时，它之后的变更都还在日志里；
    /// 否则中间有变更已被裁剪，需要让客户端全量重同步。日志为空时最早 seq 为最大 seq + 1
    /// （已分配的变更都已裁剪，或者从未产生过变更，此时为 `(1, 0)`）。未启用变更日志时返回错误。
    pub fn change_log_bounds(&self) -> Result<(i64, i64)> {
        let (min_seq, max_seq): (Option<i64>, Option<i64>) = self
            .conn
            .query_row("SELECT MIN(seq), MAX(seq) FROM change_log", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .context("读取变更日志范围失败（是否已启用变更日志？）")?;
        // AUTOINCREMENT 在 sqlite_sequence 里记着历史上分配过的最大序号，表被裁空后也不会回退。
        let allocated: Option<i64> = self
            .conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'change_log'",
                [],
                |r| r.get(0),
            )
            .optional()
            .context("读取变更日志已分配序号失败")?;
        let latest = allocated.unwrap_or(0).max(max_seq.unwrap_or(0));
        Ok((min_seq.unwrap_or(latest + 1), latest))
    }

    /// 裁剪变更日志：删除 `at < older_than_unix` 的记录，并且只保留最新的 `keep_max_rows` 条
    /// （两个条件任一满足即删除；`keep_max_rows` 为 0 时清空）。返回删除的条数。
    pub fn prune_change_log(
        &mut self,
        older_than_unix: i64,
        keep_max_rows: usize,
    ) -> Result<usize> {
        let keep = i64::try_from(keep_max_rows).unwrap_or(i64::MAX);
        let tx = self.write_tx().context("开启变更日志裁剪事务失败")?;
        let by_age = tx
            .execute("DELETE FROM change_log WHERE at < ?1", [older_than_unix])
            .context("按时间裁剪变更日志失败")?;
        let by_count = if keep == 0 {
            tx.execute("DELETE FROM change_log", [])
        } else {
            tx.execute(
                "DELETE FROM change_log
                  WHERE seq < (SELECT seq FROM change_log ORDER BY seq DESC LIMIT 1 OFFSET ?1)",
                [keep - 1],
            )
        }
        .context("按条数裁剪变更日志失败")?;
        tx.commit().context("提交变更日志裁剪失败")?;
        Ok(by_age + by_count)
    }
}

/// 变更日志表里的原始一行。
struct RawChange {
    seq: i64,
    account_id: AccountId,
    entity: String,
    op: String,
    folder_path: Option<String>,
    uidvalidity: Option<u32>,
    uid: Option<u32>,
}

impl RawChange {
    /// 转成对外的记录；缺定位信息或类型无法识别的行（正常不会出现）直接跳过。
    fn into_entry(self) -> Option<ChangeEntry> {
        let op = match self.op.as_str() {
            "upsert" => ChangeOp::Upsert,
            "delete" => ChangeOp::Delete,
            _ => return None,
        };
        let path = self.folder_path?;
        let target = match self.entity.as_str() {
            "folder" => ChangeTarget::Folder { path },
            "message" => ChangeTarget::Message {
                folder_path: path,
                uidvalidity: self.uidvalidity?,
                uid: self.uid?,
            },
            _ => return None,
        };
        Some(ChangeEntry {
            seq: self.seq,
            account_id: self.account_id,
            op,
            target,
        })
    }
}

/// 读取表的全部列名（`PRAGMA table_info` 的顺序）。
fn table_columns(tx: &Transaction<'_>, table: &str) -> Result<Vec<String>> {
    let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .with_context(|| format!("读取表 {table} 的列失败"))?;
    Ok(columns)
}

/// 生成「除 `skip` 外任一列有变化」的条件；没有可比较的列时恒为假。
fn any_column_changed(columns: &[String], skip: &[&str]) -> String {
    let parts: Vec<String> = columns
        .iter()
        .filter(|c| !skip.iter().any(|s| c.eq_ignore_ascii_case(s)))
        .map(|c| {
            let quoted = c.replace('"', "\"\"");
            format!("old.\"{quoted}\" IS NOT new.\"{quoted}\"")
        })
        .collect();
    if parts.is_empty() {
        "0".to_owned()
    } else {
        format!("({})", parts.join(" OR "))
    }
}

/// 按当前表结构生成全部触发器的 SQL。
fn build_triggers_sql(folder_columns: &[String], message_columns: &[String]) -> String {
    // 文件夹：路径、账户之外的展示字段变化才记 upsert；uidnext 只是同步水位，不算内容变化。
    let folder_changed =
        any_column_changed(folder_columns, &["id", "account_id", "path", "uidnext"]);
    // 邮件：除主键外任一列变化都算内容变化。
    let message_changed = any_column_changed(message_columns, &["id"]);
    format!(
        "CREATE TRIGGER change_log_folders_ai
         AFTER INSERT ON folders
         BEGIN
             INSERT INTO change_log (account_id, entity, op, folder_path, at)
             VALUES (new.account_id, 'folder', 'upsert', new.path, {NOW_SQL});
         END;

         CREATE TRIGGER change_log_folders_au_path
         AFTER UPDATE ON folders
         WHEN old.path IS NOT new.path OR old.account_id IS NOT new.account_id
         BEGIN
             INSERT INTO change_log (account_id, entity, op, folder_path, at)
             VALUES (old.account_id, 'folder', 'delete', old.path, {NOW_SQL});
             INSERT INTO change_log (account_id, entity, op, folder_path, at)
             VALUES (new.account_id, 'folder', 'upsert', new.path, {NOW_SQL});
             INSERT INTO change_log (account_id, entity, op, folder_path, uidvalidity, uid, at)
             SELECT new.account_id, 'message', 'upsert', new.path, m.uidvalidity, m.uid, {NOW_SQL}
               FROM messages m
              WHERE m.folder_id = new.id AND m.uidvalidity IS NOT NULL
              ORDER BY m.uid ASC;
         END;

         CREATE TRIGGER change_log_folders_au
         AFTER UPDATE ON folders
         WHEN old.path IS new.path AND old.account_id IS new.account_id AND {folder_changed}
         BEGIN
             INSERT INTO change_log (account_id, entity, op, folder_path, at)
             VALUES (new.account_id, 'folder', 'upsert', new.path, {NOW_SQL});
         END;

         CREATE TRIGGER change_log_folders_ad
         AFTER DELETE ON folders
         BEGIN
             INSERT INTO change_log (account_id, entity, op, folder_path, at)
             VALUES (old.account_id, 'folder', 'delete', old.path, {NOW_SQL});
         END;

         CREATE TRIGGER change_log_messages_ai
         AFTER INSERT ON messages
         WHEN new.uidvalidity IS NOT NULL
         BEGIN
             INSERT INTO change_log (account_id, entity, op, folder_path, uidvalidity, uid, at)
             SELECT new.account_id, 'message', 'upsert', f.path, new.uidvalidity, new.uid, {NOW_SQL}
               FROM folders f
              WHERE f.id = new.folder_id;
         END;

         CREATE TRIGGER change_log_messages_au_old
         AFTER UPDATE ON messages
         WHEN old.uidvalidity IS NOT NULL
          AND (old.folder_id IS NOT new.folder_id
               OR old.uid IS NOT new.uid
               OR old.uidvalidity IS NOT new.uidvalidity
               OR old.account_id IS NOT new.account_id)
         BEGIN
             INSERT INTO change_log (account_id, entity, op, folder_path, uidvalidity, uid, at)
             SELECT old.account_id, 'message', 'delete', f.path, old.uidvalidity, old.uid, {NOW_SQL}
               FROM folders f
              WHERE f.id = old.folder_id;
         END;

         CREATE TRIGGER change_log_messages_au_new
         AFTER UPDATE ON messages
         WHEN new.uidvalidity IS NOT NULL AND {message_changed}
         BEGIN
             INSERT INTO change_log (account_id, entity, op, folder_path, uidvalidity, uid, at)
             SELECT new.account_id, 'message', 'upsert', f.path, new.uidvalidity, new.uid, {NOW_SQL}
               FROM folders f
              WHERE f.id = new.folder_id;
         END;

         CREATE TRIGGER change_log_messages_ad
         AFTER DELETE ON messages
         WHEN old.uidvalidity IS NOT NULL
         BEGIN
             INSERT INTO change_log (account_id, entity, op, folder_path, uidvalidity, uid, at)
             SELECT old.account_id, 'message', 'delete', f.path, old.uidvalidity, old.uid, {NOW_SQL}
               FROM folders f
              WHERE f.id = old.folder_id;
         END;"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        Account, AccountSource, Address, AuthMethod, Flags, FolderId, FolderRole, MessageId,
        MessageSummary, SavedDraft, Security, ServerConfig,
    };

    fn sample_account(email: &str) -> Account {
        let server = ServerConfig {
            host: "mail.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        Account {
            id: 0,
            display_name: "服务器账户".into(),
            email: email.into(),
            login: email.into(),
            imap: server.clone(),
            smtp: server,
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        }
    }

    fn sample_message(account_id: AccountId, folder_id: FolderId, uid: u32) -> MessageSummary {
        MessageSummary {
            id: 0,
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("cl-{uid}@example.com")),
            subject: format!("变更日志 #{uid}"),
            from: Some(Address::new("发件人", "sender@example.com")),
            reply_to: Vec::new(),
            to: vec![Address::new("", "me@example.com")],
            cc: Vec::new(),
            date: 1_700_000_000 + i64::from(uid) * 60,
            preview: format!("预览 {uid}"),
            flags: Flags::default(),
            has_attachments: false,
            size: 256,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
            sender_auth_failed: false,
        }
    }

    fn folder_id(store: &Store, account_id: AccountId, role: FolderRole) -> FolderId {
        store
            .folders_of(account_id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == role)
            .unwrap()
            .id
    }

    fn message_id_of(store: &Store, folder_id: FolderId, uid: u32) -> MessageId {
        store
            .list_messages(folder_id, "")
            .unwrap()
            .into_iter()
            .find(|m| m.uid == uid)
            .unwrap()
            .id
    }

    fn folder_change(
        account_id: AccountId,
        op: ChangeOp,
        path: &str,
    ) -> (AccountId, ChangeOp, ChangeTarget) {
        (account_id, op, ChangeTarget::Folder { path: path.into() })
    }

    fn message_change(
        account_id: AccountId,
        op: ChangeOp,
        folder_path: &str,
        uidvalidity: u32,
        uid: u32,
    ) -> (AccountId, ChangeOp, ChangeTarget) {
        (
            account_id,
            op,
            ChangeTarget::Message {
                folder_path: folder_path.into(),
                uidvalidity,
                uid,
            },
        )
    }

    /// 去掉 seq，只比较「账户 + 操作 + 对象」，顺序与 `entries` 一致。
    fn shape(page: &ChangePage) -> Vec<(AccountId, ChangeOp, ChangeTarget)> {
        page.entries
            .iter()
            .map(|e| (e.account_id, e.op, e.target.clone()))
            .collect()
    }

    fn message_entries(page: &ChangePage) -> Vec<(AccountId, ChangeOp, ChangeTarget)> {
        shape(page)
            .into_iter()
            .filter(|(_, _, t)| matches!(t, ChangeTarget::Message { .. }))
            .collect()
    }

    fn count_schema_objects(store: &Store, kind: &str, like: &str) -> i64 {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name LIKE ?2",
                params![kind, like],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn change_log_absent_until_enabled_and_enable_is_idempotent() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("plain@ex.com")).unwrap();
        let inbox = folder_id(&store, acc.id, FolderRole::Inbox);
        store
            .upsert_messages_batch(&[sample_message(acc.id, inbox, 1)], Some(7))
            .unwrap();

        // 桌面端不启用：既没有表也没有触发器，查询接口直接报错。
        assert_eq!(count_schema_objects(&store, "table", "change_log"), 0);
        assert_eq!(count_schema_objects(&store, "trigger", "change_log_%"), 0);
        assert!(store.changes_since(0, 10).is_err());
        assert!(store.change_log_bounds().is_err());

        store.enable_change_log().unwrap();
        store.enable_change_log().unwrap();
        assert_eq!(count_schema_objects(&store, "table", "change_log"), 1);
        assert_eq!(
            count_schema_objects(&store, "trigger", "change_log_%"),
            TRIGGER_NAMES.len() as i64
        );
        // 启用前的数据不补记，也不影响 schema 版本号。
        assert_eq!(store.changes_since(0, 10).unwrap(), ChangePage::default());
        let version: i32 = store
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, super::super::SCHEMA_VERSION);

        // 重复启用不会产生重复记录。
        store
            .upsert_messages_batch(&[sample_message(acc.id, inbox, 2)], Some(7))
            .unwrap();
        let page = store.changes_since(0, 100).unwrap();
        assert_eq!(
            message_entries(&page),
            vec![message_change(acc.id, ChangeOp::Upsert, "INBOX", 7, 2)]
        );
        let raw_rows: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM change_log WHERE entity = 'message'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw_rows, 1);
    }

    #[test]
    fn records_message_insert_flag_update_and_delete_with_dedup() {
        let mut store = Store::open_in_memory().unwrap();
        store.enable_change_log().unwrap();
        let acc = store.add_account(&sample_account("srv@ex.com")).unwrap();
        let inbox = folder_id(&store, acc.id, FolderRole::Inbox);
        store
            .update_folder_sync_state(inbox, Some(7), Some(10))
            .unwrap();
        let start = store.changes_since(0, 1000).unwrap();
        // 新账户预建 5 个文件夹，收件箱随后写入 UIDVALIDITY，合并后每个文件夹一条 upsert。
        assert_eq!(start.entries.len(), 5);
        assert!(start.entries.iter().all(|e| e.op == ChangeOp::Upsert));
        let cursor0 = start.next;

        // 插入两封真实邮件：两条邮件 upsert，外加收件箱计数变化。
        store
            .upsert_messages_batch(
                &[
                    sample_message(acc.id, inbox, 1),
                    sample_message(acc.id, inbox, 2),
                ],
                Some(7),
            )
            .unwrap();
        let page = store.changes_since(cursor0, 100).unwrap();
        assert_eq!(
            shape(&page),
            vec![
                message_change(acc.id, ChangeOp::Upsert, "INBOX", 7, 1),
                message_change(acc.id, ChangeOp::Upsert, "INBOX", 7, 2),
                folder_change(acc.id, ChangeOp::Upsert, "INBOX"),
            ]
        );
        let cursor1 = page.next;

        // 同步回来的标记变化：只有 uid 1 被记录。
        let seen = Flags {
            seen: true,
            ..Flags::default()
        };
        assert!(store.sync_flags_batch(inbox, &[(1, seen)]).unwrap());
        let page = store.changes_since(cursor1, 100).unwrap();
        assert_eq!(
            shape(&page),
            vec![
                message_change(acc.id, ChangeOp::Upsert, "INBOX", 7, 1),
                folder_change(acc.id, ChangeOp::Upsert, "INBOX"),
            ]
        );
        let cursor2 = page.next;

        // 内容没变的重复写入与重算计数不产生记录。
        let mut same = sample_message(acc.id, inbox, 2);
        same.flags = Flags::default();
        store.upsert_messages_batch(&[same], Some(7)).unwrap();
        assert!(!store.reconcile_folder_counts(inbox).unwrap());
        let page = store.changes_since(cursor2, 100).unwrap();
        assert!(page.entries.is_empty());
        assert_eq!(page.next, cursor2);

        // 远端已删除的邮件被清理：记下删除时的完整定位。
        assert_eq!(store.prune_missing_uids(inbox, 1, None, &[1]).unwrap(), 1);
        let page = store.changes_since(cursor2, 100).unwrap();
        assert_eq!(
            shape(&page),
            vec![
                message_change(acc.id, ChangeOp::Delete, "INBOX", 7, 2),
                folder_change(acc.id, ChangeOp::Upsert, "INBOX"),
            ]
        );

        // 从头读：同一对象只保留最新一条，按 seq 升序。
        let all = store.changes_since(cursor0, 1000).unwrap();
        assert_eq!(
            message_entries(&all),
            vec![
                message_change(acc.id, ChangeOp::Upsert, "INBOX", 7, 1),
                message_change(acc.id, ChangeOp::Delete, "INBOX", 7, 2),
            ]
        );
        assert!(all.entries.windows(2).all(|w| w[0].seq < w[1].seq));
        assert_eq!(all.next, page.next);
    }

    #[test]
    fn folder_rename_delete_and_account_delete_are_recorded() {
        let mut store = Store::open_in_memory().unwrap();
        store.enable_change_log().unwrap();
        let acc = store.add_account(&sample_account("fold@ex.com")).unwrap();
        let work = store
            .create_folder(acc.id, "工作", Some('/'), FolderRole::Other)
            .unwrap();
        store
            .update_folder_sync_state(work.id, Some(3), Some(5))
            .unwrap();
        store
            .upsert_messages_batch(
                &[
                    sample_message(acc.id, work.id, 1),
                    sample_message(acc.id, work.id, 2),
                ],
                Some(3),
            )
            .unwrap();
        let cursor = store.changes_since(0, 1000).unwrap().next;

        // 改名：旧路径 delete、新路径 upsert，并为其中的邮件补记新路径下的 upsert。
        store.rename_folder(work.id, "项目").unwrap();
        let page = store.changes_since(cursor, 100).unwrap();
        assert_eq!(
            shape(&page),
            vec![
                folder_change(acc.id, ChangeOp::Delete, "工作"),
                folder_change(acc.id, ChangeOp::Upsert, "项目"),
                message_change(acc.id, ChangeOp::Upsert, "项目", 3, 1),
                message_change(acc.id, ChangeOp::Upsert, "项目", 3, 2),
            ]
        );
        let cursor = page.next;

        // 删除文件夹：只记一条文件夹 delete，级联删除的邮件不逐封记录。
        store.delete_folder(work.id).unwrap();
        let page = store.changes_since(cursor, 100).unwrap();
        assert_eq!(
            shape(&page),
            vec![folder_change(acc.id, ChangeOp::Delete, "项目")]
        );
        let cursor = page.next;

        // 删除账户：其下每个文件夹各记一条 delete。
        store.delete_account(acc.id).unwrap();
        let page = store.changes_since(cursor, 100).unwrap();
        let mut deleted: Vec<String> = page
            .entries
            .iter()
            .filter(|e| e.op == ChangeOp::Delete)
            .filter_map(|e| match &e.target {
                ChangeTarget::Folder { path } => Some(path.clone()),
                ChangeTarget::Message { .. } => None,
            })
            .collect();
        deleted.sort();
        assert_eq!(deleted, vec!["Drafts", "INBOX", "Junk", "Sent", "Trash"]);
        assert!(page.entries.iter().all(|e| e.account_id == acc.id));
    }

    #[test]
    fn placeholder_rows_are_not_logged_until_bound_to_real_uid() {
        let mut store = Store::open_in_memory().unwrap();
        store.enable_change_log().unwrap();
        let acc = store.add_account(&sample_account("move@ex.com")).unwrap();
        let inbox = folder_id(&store, acc.id, FolderRole::Inbox);
        let trash = folder_id(&store, acc.id, FolderRole::Trash);
        let archive = store
            .create_folder(acc.id, "归档", Some('/'), FolderRole::Other)
            .unwrap()
            .id;
        store
            .update_folder_sync_state(inbox, Some(7), None)
            .unwrap();
        store
            .update_folder_sync_state(trash, Some(9), None)
            .unwrap();
        store
            .update_folder_sync_state(archive, Some(11), None)
            .unwrap();
        store
            .upsert_messages_batch(
                &[
                    sample_message(acc.id, inbox, 5),
                    sample_message(acc.id, inbox, 6),
                ],
                Some(7),
            )
            .unwrap();
        let cursor = store.changes_since(0, 1000).unwrap().next;

        // 乐观移动：真实邮件变成目标文件夹里的占位行，只记旧位置的 delete。
        let moved = message_id_of(&store, inbox, 5);
        assert!(store.queue_move_message(moved, archive).unwrap());
        let placeholder = store.message(moved).unwrap().unwrap();
        assert!(placeholder.uid >= super::super::LOCAL_UID_BASE);
        let page = store.changes_since(cursor, 100).unwrap();
        assert_eq!(
            message_entries(&page),
            vec![message_change(acc.id, ChangeOp::Delete, "INBOX", 7, 5)]
        );
        let cursor = page.next;

        // 本地草稿同样是占位行，不记日志。
        store
            .save_draft(&SavedDraft {
                account_id: acc.id,
                to: "bob@example.com".into(),
                subject: "只在本机的草稿".into(),
                body: "草稿正文".into(),
                ..SavedDraft::default()
            })
            .unwrap();
        let page = store.changes_since(cursor, 100).unwrap();
        assert!(message_entries(&page).is_empty());
        let cursor = page.next;

        // COPYUID 回填真实 UID：记新位置的 upsert。
        let op = store
            .list_pending_ops(acc.id)
            .unwrap()
            .into_iter()
            .find(|op| op.message_id == Some(moved))
            .unwrap();
        store
            .bind_remote_uid_and_complete_op(op.id, op.version, Some(moved), archive, 42, 11)
            .unwrap();
        let page = store.changes_since(cursor, 100).unwrap();
        assert_eq!(
            message_entries(&page),
            vec![message_change(acc.id, ChangeOp::Upsert, "归档", 11, 42)]
        );
        let cursor = page.next;

        // 删除移入「已删除」后被服务器拒绝：先记原位置 delete，回滚后再记原位置 upsert，合并为 upsert。
        let deleted = message_id_of(&store, inbox, 6);
        assert!(store.queue_delete_message(deleted).unwrap());
        let page = store.changes_since(cursor, 100).unwrap();
        assert_eq!(
            message_entries(&page),
            vec![message_change(acc.id, ChangeOp::Delete, "INBOX", 7, 6)]
        );
        let op = store
            .list_pending_ops(acc.id)
            .unwrap()
            .into_iter()
            .find(|op| op.message_id == Some(deleted))
            .unwrap();
        store.rollback_pending_op(op.id, op.version).unwrap();
        let page = store.changes_since(cursor, 100).unwrap();
        assert_eq!(
            message_entries(&page),
            vec![message_change(acc.id, ChangeOp::Upsert, "INBOX", 7, 6)]
        );

        // 日志里从未出现过临时 UID。
        let local_rows: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM change_log WHERE entity = 'message' AND (uid >= ?1 OR uidvalidity IS NULL)",
                [super::super::LOCAL_UID_BASE],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(local_rows, 0);
    }

    #[test]
    fn changes_since_pages_by_limit() {
        let mut store = Store::open_in_memory().unwrap();
        store.enable_change_log().unwrap();
        let acc = store.add_account(&sample_account("page@ex.com")).unwrap();

        let first = store.changes_since(0, 2).unwrap();
        assert_eq!(first.entries.len(), 2);
        assert_eq!(first.next, 2);
        let second = store.changes_since(first.next, 2).unwrap();
        assert_eq!(second.next, 4);
        let third = store.changes_since(second.next, 10).unwrap();
        assert_eq!(third.entries.len(), 1);
        assert_eq!(third.next, 5);
        assert_eq!(third.entries[0].account_id, acc.id);

        // 没有新变更时 next 等于 since；limit 为 0 时按 1 处理，游标仍能前进。
        let empty = store.changes_since(5, 10).unwrap();
        assert!(empty.entries.is_empty());
        assert_eq!(empty.next, 5);
        let one = store.changes_since(0, 0).unwrap();
        assert_eq!(one.entries.len(), 1);
        assert_eq!(one.next, 1);
    }

    #[test]
    fn prune_by_age_and_count_keeps_sequence_monotonic() {
        let mut store = Store::open_in_memory().unwrap();
        store.enable_change_log().unwrap();
        assert_eq!(store.change_log_bounds().unwrap(), (1, 0));

        let acc = store.add_account(&sample_account("prune@ex.com")).unwrap();
        assert_eq!(store.change_log_bounds().unwrap(), (1, 5));

        // 前两条改成很久以前写入：按时间裁掉它们。
        store
            .conn
            .execute("UPDATE change_log SET at = 100 WHERE seq <= 2", [])
            .unwrap();
        assert_eq!(store.prune_change_log(1_000, usize::MAX).unwrap(), 2);
        assert_eq!(store.change_log_bounds().unwrap(), (3, 5));

        // 按条数只保留最新 2 条。
        assert_eq!(store.prune_change_log(0, 2).unwrap(), 1);
        assert_eq!(store.change_log_bounds().unwrap(), (4, 5));
        let page = store.changes_since(0, 100).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].seq, 4);
        assert_eq!(page.next, 5);

        // 全部裁掉后最早 seq 为最大 seq + 1，新变更也不会复用旧序号。
        assert_eq!(store.prune_change_log(0, 0).unwrap(), 2);
        assert_eq!(store.change_log_bounds().unwrap(), (6, 5));
        store
            .create_folder(acc.id, "新文件夹", Some('/'), FolderRole::Other)
            .unwrap();
        assert_eq!(store.change_log_bounds().unwrap(), (6, 6));
        let page = store.changes_since(5, 100).unwrap();
        assert_eq!(
            shape(&page),
            vec![folder_change(acc.id, ChangeOp::Upsert, "新文件夹")]
        );
        assert_eq!(page.next, 6);
    }
}
