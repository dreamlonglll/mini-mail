//! 本地 SQLite 缓存：账户、文件夹、邮件摘要与正文。
//!
//! 本模块不依赖任何界面库。默认数据目录是 `dirs::data_dir()/mini-mail`
//! （设置 `MINI_MAIL_DATA_DIR` 可覆盖，便于隔离测试）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
    types::Value,
};
use serde::{Deserialize, Serialize};

use crate::content::Document;
use crate::imap::RemoteFolder;
use crate::mime::build_preview;
use crate::model::{
    Account, AccountGroup, AccountGroupId, AccountId, AccountSource, Address, AppSettings,
    Attachment, AttachmentData, AuthMethod, ComposeFormat, Flags, Folder, FolderId, FolderRole,
    MailServer, MailServerId, MessageBody, MessageId, MessageSummary, OAuthProvider, SavedDraft,
    Security, ServerConfig, sanitize_account_note, sanitize_group_name,
};
use crate::search::{
    SearchClauseKind, SearchHit, TextField, format_addresses, hit_snippet, parse_query,
};
use crate::security::{SenderAuthStatus, extract_angle_ids};
use crate::smtp::{OutgoingMessage, parse_recipient_input};

mod change_log;
mod server_query;

pub use change_log::{ChangeEntry, ChangeOp, ChangePage, ChangeTarget};
pub use server_query::{PendingOpBrief, ServerEventRecord};

// 经服务器（mail-server）收发的账户：变更流与信头页写库（同步引擎的 server_worker 用）。
mod relay_apply;
pub use relay_apply::{
    QueuedRelayFolderOp, RelayAccountRef, RelayApplied, RelayApplyOptions, RelayFolderOp,
    RelayMessageTarget, RelayNewMail, RelayOpFailure, RelayPageApplied, RelayPageKind,
};

const SCHEMA_VERSION: i32 = 14;
/// 账户查询的列清单，列序号与 [`map_account`] 一一对应，改动时两处要一起改。
const ACCOUNT_COLUMNS: &str = "id, display_name, email, login,
        imap_host, imap_port, imap_security,
        smtp_host, smtp_port, smtp_security,
        auth_method, signature, note, group_id, sort_order,
        source, server_id, remote_account_id";
/// 邮件中转服务器查询的列清单，列序号与 [`map_mail_server`] 一一对应。
const MAIL_SERVER_COLUMNS: &str = "id, name, base_url, tls_pin, device_id, server_epoch,
        change_cursor, sort_order, created_at";
/// 本地暂存记录（未同步草稿、发信乐观写入的已发送、乐观移动/删除占位行）使用的临时 UID 起点，避免与 IMAP 服务器 UID 冲突。
const LOCAL_UID_BASE: u32 = 2_000_000_000;
/// 写入 FTS5 索引的正文最大字节数，防止超大 HTML 撑爆全文索引与写事务。
const MAX_FTS_BODY_BYTES: usize = 128 * 1024;
/// 单个附件写入 SQLite BLOB 缓存的最大体积（25 MiB）。
pub const MAX_CACHED_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
/// 单封邮件全部附件写入 SQLite BLOB 缓存的最大总体积（50 MiB）。
pub const MAX_CACHED_MESSAGE_ATTACHMENTS_BYTES: usize = 50 * 1024 * 1024;

/// 文件夹的 IMAP 同步水位。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FolderSyncState {
    pub uidvalidity: Option<u32>,
    pub uidnext: Option<u32>,
    pub min_uid: u32,
    pub max_uid: u32,
}

/// 邮件检索的作用域：全库、单个文件夹，或跨所有账户聚合的统一标准角色（如统一收件箱）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchScope {
    All,
    Folder(FolderId),
    UnifiedRole(FolderRole),
}

/// 持久化在本地 `pending_ops` 表中的待回写 IMAP 操作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingOpKind {
    SetSeen {
        folder_id: FolderId,
        uid: u32,
        uidvalidity: Option<u32>,
        seen: bool,
        prev_seen: bool,
    },
    SetFlagged {
        folder_id: FolderId,
        uid: u32,
        uidvalidity: Option<u32>,
        flagged: bool,
        prev_flagged: bool,
    },
    SetAnswered {
        folder_id: FolderId,
        uid: u32,
        uidvalidity: Option<u32>,
        answered: bool,
        prev_answered: bool,
    },
    Move {
        from_folder_id: FolderId,
        dest_folder_id: FolderId,
        uid: u32,
        uidvalidity: Option<u32>,
    },
    Delete {
        folder_id: FolderId,
        dest_trash_id: Option<FolderId>,
        uid: u32,
        uidvalidity: Option<u32>,
    },
    AppendSent {
        raw_rfc5322: Vec<u8>,
        message_id_hdr: Option<String>,
    },
    /// 对整个文件夹在远端批量标记所有未读邮件为 `\Seen`（覆盖未同步到本地的远端未读）。
    MarkFolderAllSeen {
        folder_id: FolderId,
        prev_unread: u32,
    },
}

/// 一条持久化的待回写操作记录。
#[derive(Clone, Debug)]
pub struct PendingOp {
    pub id: i64,
    pub version: i64,
    pub account_id: AccountId,
    pub message_id: Option<MessageId>,
    pub kind: PendingOpKind,
    pub snapshot_json: Option<String>,
}

/// 彻底删除前保留的本地快照，用于服务器拒绝删除时完整回滚。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct DeletedMessageSnapshot {
    summary: MessageSummary,
    uidvalidity: Option<u32>,
    body: Option<MessageBody>,
}

/// 返回默认数据目录；`MINI_MAIL_DATA_DIR` 非空时优先生效。
pub fn default_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MINI_MAIL_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("mini-mail")
}

/// 本地邮件数据库。
pub struct Store {
    conn: Connection,
    is_disk: bool,
}

impl Store {
    /// 打开磁盘上的 SQLite 数据库（父目录不存在会自动创建）。
    pub fn open(path: impl AsRef<Path>) -> Result<Store> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建数据目录失败：{}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("打开本地数据库失败：{}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA secure_delete = ON;",
        )
        .context("配置 SQLite PRAGMA 失败")?;
        let mut store = Store {
            conn,
            is_disk: true,
        };
        store.migrate()?;
        Ok(store)
    }

    /// 打开内存数据库（测试与演示模式用）。
    pub fn open_in_memory() -> Result<Store> {
        let conn = Connection::open_in_memory().context("打开内存 SQLite 失败")?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA secure_delete = ON;",
        )
        .context("配置内存 SQLite PRAGMA 失败")?;
        let mut store = Store {
            conn,
            is_disk: false,
        };
        store.migrate()?;
        Ok(store)
    }

    /// 开启立即写锁事务（`BEGIN IMMEDIATE`），避免先读后写升级锁时触发 `SQLITE_BUSY_SNAPSHOT`。
    pub(crate) fn write_tx(&mut self) -> rusqlite::Result<Transaction<'_>> {
        self.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    fn migrate(&mut self) -> Result<()> {
        let version: i32 = self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("读取数据库版本号失败")?;
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        if version > SCHEMA_VERSION {
            return Err(anyhow!(
                "本地数据库版本（{version}）高于当前程序支持的版本（{SCHEMA_VERSION}）"
            ));
        }

        let tx = self.write_tx().context("开启迁移事务失败")?;
        if version < 1 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS accounts (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    display_name  TEXT    NOT NULL,
                    email         TEXT    NOT NULL UNIQUE,
                    login         TEXT    NOT NULL,
                    imap_host     TEXT    NOT NULL,
                    imap_port     INTEGER NOT NULL,
                    imap_security TEXT    NOT NULL,
                    smtp_host     TEXT    NOT NULL,
                    smtp_port     INTEGER NOT NULL,
                    smtp_security TEXT    NOT NULL,
                    auth_method   TEXT    NOT NULL,
                    signature     TEXT    NOT NULL DEFAULT '',
                    created_at    INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS folders (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                    path        TEXT    NOT NULL,
                    delimiter   TEXT,
                    role        TEXT    NOT NULL,
                    selectable  INTEGER NOT NULL DEFAULT 1,
                    uidvalidity INTEGER,
                    uidnext     INTEGER,
                    unread      INTEGER NOT NULL DEFAULT 0,
                    total       INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(account_id, path)
                );

                CREATE TABLE IF NOT EXISTS messages (
                    id              INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id      INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                    folder_id       INTEGER NOT NULL REFERENCES folders(id)  ON DELETE CASCADE,
                    uid             INTEGER NOT NULL,
                    uidvalidity     INTEGER,
                    message_id      TEXT,
                    subject         TEXT    NOT NULL DEFAULT '',
                    from_name       TEXT,
                    from_email      TEXT,
                    to_json         TEXT    NOT NULL DEFAULT '[]',
                    cc_json         TEXT    NOT NULL DEFAULT '[]',
                    date            INTEGER NOT NULL DEFAULT 0,
                    preview         TEXT    NOT NULL DEFAULT '',
                    seen            INTEGER NOT NULL DEFAULT 0,
                    flagged         INTEGER NOT NULL DEFAULT 0,
                    answered        INTEGER NOT NULL DEFAULT 0,
                    draft           INTEGER NOT NULL DEFAULT 0,
                    has_attachments INTEGER NOT NULL DEFAULT 0,
                    size            INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(folder_id, uid)
                );

                CREATE TABLE IF NOT EXISTS message_bodies (
                    message_id       INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
                    text             TEXT,
                    html             TEXT,
                    attachments_json TEXT NOT NULL DEFAULT '[]'
                );

                CREATE INDEX IF NOT EXISTS idx_folders_account
                    ON folders(account_id);
                CREATE INDEX IF NOT EXISTS idx_messages_folder_date
                    ON messages(folder_id, date DESC, id DESC);",
            )
            .context("初始化数据库表失败")?;
        }
        if version < 2 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS message_attachments (
                    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                    idx        INTEGER NOT NULL,
                    filename   TEXT    NOT NULL,
                    mime_type  TEXT    NOT NULL,
                    content_id TEXT,
                    inline     INTEGER NOT NULL DEFAULT 0,
                    data       BLOB    NOT NULL,
                    PRIMARY KEY (message_id, idx)
                );

                CREATE TABLE IF NOT EXISTS trusted_senders (
                    email      TEXT    PRIMARY KEY NOT NULL,
                    created_at INTEGER NOT NULL
                );",
            )
            .context("迁移数据库至 v2 失败")?;
        }
        if version < 3 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS draft_meta (
                    message_id        INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
                    to_raw            TEXT    NOT NULL DEFAULT '',
                    cc_raw            TEXT    NOT NULL DEFAULT '',
                    bcc_raw           TEXT    NOT NULL DEFAULT '',
                    in_reply_to       TEXT,
                    references_header TEXT,
                    reply_to_message  INTEGER
                );",
            )
            .context("迁移数据库至 v3 失败")?;
        }
        if version < 4 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS app_settings (
                    key   TEXT PRIMARY KEY NOT NULL,
                    value TEXT NOT NULL
                );",
            )
            .context("迁移数据库至 v4 失败")?;
        }
        if version < 5 {
            ensure_column_tx(
                &tx,
                "messages",
                "reply_to_json",
                "TEXT NOT NULL DEFAULT '[]'",
            )?;
            ensure_column_tx(&tx, "messages", "in_reply_to", "TEXT")?;
            ensure_column_tx(&tx, "messages", "references_header", "TEXT")?;
            ensure_column_tx(
                &tx,
                "messages",
                "sender_auth_aligned",
                "INTEGER NOT NULL DEFAULT 0",
            )?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS pending_ops (
                    id             INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id     INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                    message_id     INTEGER,
                    op_kind        TEXT    NOT NULL,
                    folder_id      INTEGER,
                    dest_folder_id INTEGER,
                    uid            INTEGER NOT NULL DEFAULT 0,
                    uidvalidity    INTEGER,
                    flag_value     INTEGER NOT NULL DEFAULT 0,
                    payload        BLOB,
                    snapshot_json  TEXT,
                    created_at     INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_pending_ops_account
                    ON pending_ops(account_id, id ASC);
                CREATE INDEX IF NOT EXISTS idx_messages_account_msgid
                    ON messages(account_id, message_id);",
            )
            .context("迁移数据库至 v5 失败")?;
        }
        if version < 6 {
            ensure_column_tx(&tx, "accounts", "note", "TEXT NOT NULL DEFAULT ''")
                .context("迁移数据库至 v6 失败")?;
        }
        if version < 7 {
            tx.execute_batch(
                "DROP TABLE IF EXISTS messages_fts;

                CREATE VIRTUAL TABLE messages_fts USING fts5(
                    subject,
                    sender,
                    recipients,
                    preview,
                    body_text,
                    attachments,
                    tokenize='unicode61'
                );

                CREATE TRIGGER IF NOT EXISTS messages_fts_ad
                AFTER DELETE ON messages BEGIN
                    DELETE FROM messages_fts WHERE rowid = old.id;
                END;",
            )
            .context("迁移数据库至 v7（重建全文搜索索引）失败")?;
            rebuild_fts_tx(&tx)?;
        }
        if version < 8 {
            ensure_column_tx(
                &tx,
                "messages",
                "sender_auth_failed",
                "INTEGER NOT NULL DEFAULT 0",
            )
            .context("迁移数据库至 v8（添加发件人认证失败标记）失败")?;
            ensure_column_tx(&tx, "pending_ops", "version", "INTEGER NOT NULL DEFAULT 1")
                .context("迁移数据库至 v8（添加 pending_ops 乐观版本号）失败")?;
        }
        if version < 9 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS account_groups (
                    id         INTEGER PRIMARY KEY AUTOINCREMENT,
                    name       TEXT    NOT NULL,
                    sort_order INTEGER NOT NULL DEFAULT 0,
                    collapsed  INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_account_groups_order
                    ON account_groups(sort_order ASC, id ASC);",
            )
            .context("迁移数据库至 v9（创建账户分组表）失败")?;
            ensure_column_tx(
                &tx,
                "accounts",
                "group_id",
                "INTEGER REFERENCES account_groups(id) ON DELETE SET NULL",
            )
            .context("迁移数据库至 v9（添加账户所属分组列）失败")?;
        }
        if version < 10 {
            ensure_column_tx(&tx, "accounts", "sort_order", "INTEGER NOT NULL DEFAULT 0")
                .context("迁移数据库至 v10（添加账户排序列）失败")?;
            let ids: Vec<AccountId> = {
                let mut stmt = tx.prepare("SELECT id FROM accounts ORDER BY id ASC")?;
                let rows = stmt.query_map([], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (idx, id) in ids.into_iter().enumerate() {
                tx.execute(
                    "UPDATE accounts SET sort_order = ?1 WHERE id = ?2",
                    params![idx as i64, id],
                )?;
            }
        }
        if version < 11 {
            ensure_column_tx(
                &tx,
                "draft_meta",
                "compose_format",
                "TEXT NOT NULL DEFAULT 'plain'",
            )
            .context("迁移数据库至 v11（添加草稿正文格式列）失败")?;
        }
        if version < 12 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS calendars (
                    id             INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id     INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                    kind           TEXT    NOT NULL DEFAULT 'local',
                    name           TEXT    NOT NULL,
                    color          INTEGER NOT NULL DEFAULT 2450411,
                    visible        INTEGER NOT NULL DEFAULT 1,
                    read_only      INTEGER NOT NULL DEFAULT 0,
                    remote_url     TEXT,
                    remote_id      TEXT,
                    sync_token     TEXT,
                    ctag           TEXT,
                    username       TEXT,
                    sort_order     INTEGER NOT NULL DEFAULT 0,
                    last_synced_at INTEGER,
                    last_error     TEXT,
                    created_at     INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_calendars_order
                    ON calendars(sort_order ASC, id ASC);

                CREATE TABLE IF NOT EXISTS calendar_events (
                    id                INTEGER PRIMARY KEY AUTOINCREMENT,
                    calendar_id       INTEGER NOT NULL REFERENCES calendars(id) ON DELETE CASCADE,
                    uid               TEXT    NOT NULL,
                    remote_href       TEXT,
                    remote_etag       TEXT,
                    title             TEXT    NOT NULL DEFAULT '',
                    description       TEXT    NOT NULL DEFAULT '',
                    location          TEXT    NOT NULL DEFAULT '',
                    meeting_url       TEXT,
                    start_ts          INTEGER NOT NULL,
                    end_ts            INTEGER NOT NULL,
                    all_day           INTEGER NOT NULL DEFAULT 0,
                    tzid              TEXT,
                    rrule             TEXT,
                    exdates_json      TEXT    NOT NULL DEFAULT '[]',
                    status            TEXT    NOT NULL DEFAULT 'CONFIRMED',
                    organizer_json    TEXT,
                    attendees_json    TEXT    NOT NULL DEFAULT '[]',
                    my_status         TEXT    NOT NULL DEFAULT 'NEEDS-ACTION',
                    reminder_mins     INTEGER,
                    source_message_id INTEGER REFERENCES messages(id) ON DELETE SET NULL,
                    sequence          INTEGER NOT NULL DEFAULT 0,
                    raw_ics           TEXT,
                    updated_at        INTEGER NOT NULL,
                    UNIQUE(calendar_id, uid)
                );
                CREATE INDEX IF NOT EXISTS idx_cal_events_cal_start
                    ON calendar_events(calendar_id, start_ts);
                CREATE INDEX IF NOT EXISTS idx_cal_events_uid
                    ON calendar_events(uid);
                CREATE INDEX IF NOT EXISTS idx_cal_events_source_msg
                    ON calendar_events(source_message_id);

                CREATE TABLE IF NOT EXISTS calendar_reminders_state (
                    event_id         INTEGER NOT NULL REFERENCES calendar_events(id) ON DELETE CASCADE,
                    occurrence_start INTEGER NOT NULL,
                    fired_at         INTEGER,
                    snooze_until     INTEGER,
                    dismissed        INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (event_id, occurrence_start)
                );

                CREATE TABLE IF NOT EXISTS calendar_pending_ops (
                    id           INTEGER PRIMARY KEY AUTOINCREMENT,
                    calendar_id  INTEGER NOT NULL REFERENCES calendars(id) ON DELETE CASCADE,
                    kind_json    TEXT    NOT NULL,
                    created_at   INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_cal_pending_cal
                    ON calendar_pending_ops(calendar_id, id ASC);

                CREATE VIRTUAL TABLE IF NOT EXISTS calendar_events_fts USING fts5(
                    title,
                    location,
                    description,
                    attendees,
                    tokenize='unicode61'
                );

                CREATE TRIGGER IF NOT EXISTS cal_events_fts_ad
                AFTER DELETE ON calendar_events BEGIN
                    DELETE FROM calendar_events_fts WHERE rowid = old.id;
                END;",
            )
            .context("迁移数据库至 v12（创建日历与日程表）失败")?;

            // 若库中尚无任何日历，预建一本默认本地日历，保证开箱即用。
            let cal_count: i64 =
                tx.query_row("SELECT COUNT(*) FROM calendars", [], |r| r.get(0))?;
            if cal_count == 0 {
                let now = chrono::Utc::now().timestamp();
                tx.execute(
                    "INSERT INTO calendars (kind, name, color, visible, read_only, sort_order, created_at)
                     VALUES ('local', '我的日程', 2450411, 1, 0, 0, ?1)",
                    [now],
                )?;
            }
        }
        if version < 13 {
            // 密送只在发件人自己的「已发送」副本里有意义：本机发出时记下，或服务器副本保留了 Bcc 头。
            ensure_column_tx(&tx, "messages", "bcc_json", "TEXT NOT NULL DEFAULT '[]'")
                .context("迁移数据库至 v13（添加密送列）失败")?;
        }
        if version < 14 {
            // 账户来源：直连，或经某台邮件中转服务器（mail-server）收发。
            // 删除服务器时级联删除其名下账户，进而级联删除这些账户的文件夹与邮件。
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS mail_servers (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    name          TEXT    NOT NULL,
                    base_url      TEXT    NOT NULL UNIQUE,
                    tls_pin       TEXT,
                    device_id     TEXT    NOT NULL,
                    server_epoch  TEXT    NOT NULL,
                    change_cursor INTEGER NOT NULL DEFAULT 0,
                    sort_order    INTEGER NOT NULL DEFAULT 0,
                    created_at    INTEGER NOT NULL
                );",
            )
            .context("迁移数据库至 v14（创建邮件中转服务器表）失败")?;
            ensure_column_tx(&tx, "accounts", "source", "TEXT NOT NULL DEFAULT 'direct'")
                .context("迁移数据库至 v14（添加账户来源列）失败")?;
            ensure_column_tx(
                &tx,
                "accounts",
                "server_id",
                "INTEGER REFERENCES mail_servers(id) ON DELETE CASCADE",
            )
            .context("迁移数据库至 v14（添加账户所属服务器列）失败")?;
            ensure_column_tx(&tx, "accounts", "remote_account_id", "INTEGER")
                .context("迁移数据库至 v14（添加服务器账户 id 列）失败")?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_accounts_server
                    ON accounts(server_id);",
            )
            .context("迁移数据库至 v14（创建账户服务器索引）失败")?;
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .context("更新数据库版本号失败")?;
        tx.commit().context("提交迁移事务失败")?;

        // 磁盘库启用增量回收（auto_vacuum = INCREMENTAL），仅在尚未开启时执行一次 VACUUM 生效。
        if self.is_disk {
            let av: i32 = self
                .conn
                .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                .unwrap_or(0);
            if av == 0 {
                let _ = self
                    .conn
                    .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;");
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 账户
    // -----------------------------------------------------------------------

    /// 列出所有账户，按 `sort_order ASC, id ASC` 排序。
    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ACCOUNT_COLUMNS}
               FROM accounts
              ORDER BY sort_order ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], map_account)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取账户列表失败")
    }

    /// 按 id 读取单个账户。
    pub fn account(&self, id: AccountId) -> Result<Option<Account>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {ACCOUNT_COLUMNS}
                       FROM accounts
                      WHERE id = ?1"
                ),
                [id],
                map_account,
            )
            .optional()
            .context("读取账户失败")
    }

    /// 新增账户，并预建标准初始文件夹（收件箱、草稿箱、已发送、垃圾邮件、已删除）。
    ///
    /// 同一邮箱（不区分大小写）在本地只能有一个账户，无论来源是直连还是经服务器。
    pub fn add_account(&mut self, account: &Account) -> Result<Account> {
        let email = account.email.trim();
        if email.is_empty() {
            return Err(anyhow!("邮箱地址不能为空"));
        }
        let note = sanitize_account_note(&account.note);
        let (source, server_id, remote_account_id) = source_to_columns(account.source);
        let tx = self.write_tx()?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM accounts WHERE lower(email) = lower(?1)",
                [email],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Err(anyhow!("邮箱账户 {email} 已存在"));
        }
        ensure_mail_server_exists_tx(&tx, server_id)?;
        if let Some(gid) = account.group_id {
            let group_exists: Option<i64> = tx
                .query_row("SELECT id FROM account_groups WHERE id = ?1", [gid], |r| {
                    r.get(0)
                })
                .optional()?;
            if group_exists.is_none() {
                return Err(anyhow!("未找到分组 id={gid}"));
            }
        }
        let next_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM accounts",
            [],
            |r| r.get(0),
        )?;
        let now = chrono::Utc::now().timestamp();
        tx.execute(
            "INSERT INTO accounts (
                display_name, email, login,
                imap_host, imap_port, imap_security,
                smtp_host, smtp_port, smtp_security,
                auth_method, signature, note, group_id, sort_order, created_at,
                source, server_id, remote_account_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                       ?16, ?17, ?18)",
            params![
                account.display_name.trim(),
                email,
                account.login.trim(),
                account.imap.host.trim(),
                i64::from(account.imap.port),
                security_to_str(account.imap.security),
                account.smtp.host.trim(),
                i64::from(account.smtp.port),
                security_to_str(account.smtp.security),
                auth_to_str(account.auth),
                account.signature,
                &note,
                account.group_id,
                next_order,
                now,
                source,
                server_id,
                remote_account_id,
            ],
        )
        .context("保存账户失败")?;
        let id = tx.last_insert_rowid();

        let defaults = [
            ("INBOX", FolderRole::Inbox),
            ("Drafts", FolderRole::Drafts),
            ("Sent", FolderRole::Sent),
            ("Junk", FolderRole::Junk),
            ("Trash", FolderRole::Trash),
        ];
        for (path, role) in defaults {
            tx.execute(
                "INSERT INTO folders (account_id, path, delimiter, role, selectable)
                 VALUES (?1, ?2, '/', ?3, 1)",
                params![id, path, role_to_str(role)],
            )?;
        }
        tx.commit()?;

        let mut saved = account.clone();
        saved.id = id;
        saved.email = email.to_owned();
        saved.display_name = account.display_name.trim().to_owned();
        saved.login = account.login.trim().to_owned();
        saved.note = note;
        saved.sort_order = next_order;
        Ok(saved)
    }

    /// 更新已有账户的配置（含收发来源）。
    pub fn update_account(&mut self, account: &Account) -> Result<()> {
        let note = sanitize_account_note(&account.note);
        let (source, server_id, remote_account_id) = source_to_columns(account.source);
        let tx = self.write_tx()?;
        ensure_mail_server_exists_tx(&tx, server_id)?;
        let affected = tx.execute(
            "UPDATE accounts
                SET display_name = ?1,
                    email = ?2,
                    login = ?3,
                    imap_host = ?4,
                    imap_port = ?5,
                    imap_security = ?6,
                    smtp_host = ?7,
                    smtp_port = ?8,
                    smtp_security = ?9,
                    auth_method = ?10,
                    signature = ?11,
                    note = ?12,
                    source = ?13,
                    server_id = ?14,
                    remote_account_id = ?15
              WHERE id = ?16",
            params![
                account.display_name.trim(),
                account.email.trim(),
                account.login.trim(),
                account.imap.host.trim(),
                i64::from(account.imap.port),
                security_to_str(account.imap.security),
                account.smtp.host.trim(),
                i64::from(account.smtp.port),
                security_to_str(account.smtp.security),
                auth_to_str(account.auth),
                account.signature,
                note,
                source,
                server_id,
                remote_account_id,
                account.id,
            ],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到账户 id={}", account.id));
        }
        tx.commit()?;
        Ok(())
    }

    /// 更新账户的发件人显示名与邮件签名。
    pub fn update_account_profile(
        &mut self,
        id: AccountId,
        display_name: &str,
        signature: &str,
    ) -> Result<()> {
        let affected = self.conn.execute(
            "UPDATE accounts SET display_name = ?1, signature = ?2 WHERE id = ?3",
            params![display_name.trim(), signature, id],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到账户 id={id}"));
        }
        Ok(())
    }

    /// 更新账户的本地备注（留空即清除），返回规整后的备注文本。
    pub fn update_account_note(&mut self, id: AccountId, note: &str) -> Result<String> {
        let cleaned = sanitize_account_note(note);
        let affected = self.conn.execute(
            "UPDATE accounts SET note = ?1 WHERE id = ?2",
            params![&cleaned, id],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到账户 id={id}"));
        }
        Ok(cleaned)
    }

    /// 删除账户及其全部本地缓存文件夹、邮件、附件与待办操作（同步清理 FTS5 并回收空闲页与 WAL）。
    pub fn delete_account(&mut self, id: AccountId) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE account_id = ?1)",
            [id],
        )?;
        tx.execute("DELETE FROM accounts WHERE id = ?1", [id])
            .context("删除账户失败")?;
        tx.commit()?;
        if self.is_disk {
            let _ = self
                .conn
                .execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);");
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 邮件中转服务器（mail-server）
    // -----------------------------------------------------------------------

    /// 列出全部已配对的邮件中转服务器，按 `sort_order ASC, id ASC` 排序。
    pub fn list_mail_servers(&self) -> Result<Vec<MailServer>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {MAIL_SERVER_COLUMNS}
               FROM mail_servers
              ORDER BY sort_order ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], map_mail_server)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取邮件服务器列表失败")
    }

    /// 按 id 读取单台邮件中转服务器。
    pub fn mail_server(&self, id: MailServerId) -> Result<Option<MailServer>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {MAIL_SERVER_COLUMNS}
                       FROM mail_servers
                      WHERE id = ?1"
                ),
                [id],
                map_mail_server,
            )
            .optional()
            .context("读取邮件服务器失败")
    }

    /// 新增一台邮件中转服务器。
    ///
    /// 名称规整空白与控制字符后不能为空；`base_url` 去掉首尾空白和末尾的 `/` 后在本地唯一。
    /// 传入的 `id`、`sort_order`、`created_at` 会被忽略：排在最后，添加时间取当前时间。
    pub fn add_mail_server(&mut self, server: &MailServer) -> Result<MailServer> {
        let name = sanitize_account_note(&server.name);
        if name.is_empty() {
            return Err(anyhow!("服务器名称不能为空"));
        }
        let base_url = normalize_base_url(&server.base_url);
        if base_url.is_empty() {
            return Err(anyhow!("服务器地址不能为空"));
        }
        let tls_pin = normalize_tls_pin(server.tls_pin.as_deref());
        let tx = self.write_tx()?;
        let exists: Option<MailServerId> = tx
            .query_row(
                "SELECT id FROM mail_servers WHERE lower(base_url) = lower(?1)",
                [&base_url],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Err(anyhow!("邮件服务器 {base_url} 已存在"));
        }
        let next_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM mail_servers",
            [],
            |r| r.get(0),
        )?;
        let now = chrono::Utc::now().timestamp();
        tx.execute(
            "INSERT INTO mail_servers (
                name, base_url, tls_pin, device_id, server_epoch,
                change_cursor, sort_order, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                &name,
                &base_url,
                &tls_pin,
                server.device_id.trim(),
                server.server_epoch.trim(),
                server.change_cursor,
                next_order,
                now,
            ],
        )
        .context("保存邮件服务器失败")?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(MailServer {
            id,
            name,
            base_url,
            tls_pin,
            device_id: server.device_id.trim().to_owned(),
            server_epoch: server.server_epoch.trim().to_owned(),
            change_cursor: server.change_cursor,
            sort_order: next_order,
            created_at: now,
        })
    }

    /// 更新邮件中转服务器的名称、排序、证书指纹、设备 id 与 epoch（重新配对、改名或拖动排序时用）。
    ///
    /// `base_url` 是服务器的身份，不在这里修改；变更流游标走 [`Store::set_server_change_cursor`]。
    pub fn update_mail_server(&mut self, server: &MailServer) -> Result<()> {
        let name = sanitize_account_note(&server.name);
        if name.is_empty() {
            return Err(anyhow!("服务器名称不能为空"));
        }
        let tls_pin = normalize_tls_pin(server.tls_pin.as_deref());
        let affected = self.conn.execute(
            "UPDATE mail_servers
                SET name = ?1,
                    sort_order = ?2,
                    tls_pin = ?3,
                    device_id = ?4,
                    server_epoch = ?5
              WHERE id = ?6",
            params![
                &name,
                server.sort_order,
                &tls_pin,
                server.device_id.trim(),
                server.server_epoch.trim(),
                server.id,
            ],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到邮件服务器 id={}", server.id));
        }
        Ok(())
    }

    /// 记下已处理到的变更流游标（服务器 `GET /v1/changes` 返回的 `next`）。
    pub fn set_server_change_cursor(&mut self, id: MailServerId, cursor: i64) -> Result<()> {
        let affected = self.conn.execute(
            "UPDATE mail_servers SET change_cursor = ?1 WHERE id = ?2",
            params![cursor, id],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到邮件服务器 id={id}"));
        }
        Ok(())
    }

    /// 列出经指定服务器收发的账户，按 `sort_order ASC, id ASC` 排序。
    pub fn accounts_of_server(&self, id: MailServerId) -> Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ACCOUNT_COLUMNS}
               FROM accounts
              WHERE source = 'relay' AND server_id = ?1
              ORDER BY sort_order ASC, id ASC"
        ))?;
        let rows = stmt.query_map([id], map_account)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取服务器名下账户失败")
    }

    /// 删除邮件中转服务器，并级联删除其名下全部账户及这些账户的文件夹、邮件、附件与待办操作
    /// （同步清理 FTS5 并回收空闲页与 WAL）。
    ///
    /// vault 里的设备令牌不在数据库中，由调用方另行调用 `Vault::remove_server_token` 清理。
    pub fn delete_mail_server(&mut self, id: MailServerId) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "DELETE FROM messages_fts
              WHERE rowid IN (
                    SELECT m.id
                      FROM messages m
                      JOIN accounts a ON a.id = m.account_id
                     WHERE a.server_id = ?1
              )",
            [id],
        )?;
        let affected = tx
            .execute("DELETE FROM mail_servers WHERE id = ?1", [id])
            .context("删除邮件服务器失败")?;
        if affected == 0 {
            return Err(anyhow!("未找到邮件服务器 id={id}"));
        }
        tx.commit()?;
        if self.is_disk {
            let _ = self
                .conn
                .execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);");
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 账户分组
    // -----------------------------------------------------------------------

    /// 列出全部侧栏账户分组，按 `sort_order ASC, id ASC` 排序。
    pub fn list_account_groups(&self) -> Result<Vec<AccountGroup>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, sort_order, collapsed
               FROM account_groups
              ORDER BY sort_order ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_account_group)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取账户分组列表失败")
    }

    /// 新建账户分组，名称去首尾空白且不能与已有分组重名（大小写不敏感）。
    pub fn create_account_group(&mut self, name: &str) -> Result<AccountGroup> {
        let cleaned = sanitize_group_name(name);
        if cleaned.is_empty() {
            return Err(anyhow!("分组名称不能为空"));
        }
        let tx = self.write_tx()?;
        let duplicate: Option<i64> = tx
            .query_row(
                "SELECT id FROM account_groups WHERE lower(name) = lower(?1)",
                [&cleaned],
                |r| r.get(0),
            )
            .optional()?;
        if duplicate.is_some() {
            return Err(anyhow!("已存在同名分组「{cleaned}」"));
        }
        let next_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM account_groups",
            [],
            |r| r.get(0),
        )?;
        let now = chrono::Utc::now().timestamp();
        tx.execute(
            "INSERT INTO account_groups (name, sort_order, collapsed, created_at)
             VALUES (?1, ?2, 0, ?3)",
            params![&cleaned, next_order, now],
        )
        .context("创建账户分组失败")?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(AccountGroup {
            id,
            name: cleaned,
            sort_order: next_order,
            collapsed: false,
        })
    }

    /// 重命名账户分组，返回规整后的名称。
    pub fn rename_account_group(&mut self, id: AccountGroupId, name: &str) -> Result<String> {
        let cleaned = sanitize_group_name(name);
        if cleaned.is_empty() {
            return Err(anyhow!("分组名称不能为空"));
        }
        let tx = self.write_tx()?;
        let duplicate: Option<i64> = tx
            .query_row(
                "SELECT id FROM account_groups WHERE id != ?1 AND lower(name) = lower(?2)",
                params![id, &cleaned],
                |r| r.get(0),
            )
            .optional()?;
        if duplicate.is_some() {
            return Err(anyhow!("已存在同名分组「{cleaned}」"));
        }
        let affected = tx.execute(
            "UPDATE account_groups SET name = ?1 WHERE id = ?2",
            params![&cleaned, id],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到分组 id={id}"));
        }
        tx.commit()?;
        Ok(cleaned)
    }

    /// 持久化分组的折叠/展开状态。
    pub fn set_account_group_collapsed(
        &mut self,
        id: AccountGroupId,
        collapsed: bool,
    ) -> Result<()> {
        let affected = self.conn.execute(
            "UPDATE account_groups SET collapsed = ?1 WHERE id = ?2",
            params![i64::from(collapsed), id],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到分组 id={id}"));
        }
        Ok(())
    }

    /// 按给定 id 顺序重排账户分组的展示次序（未列出的分组保持在尾部原序）。
    pub fn reorder_account_groups(&mut self, ordered_ids: &[AccountGroupId]) -> Result<()> {
        let tx = self.write_tx()?;
        let existing: Vec<AccountGroupId> = {
            let mut stmt =
                tx.prepare("SELECT id FROM account_groups ORDER BY sort_order ASC, id ASC")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let existing_set: HashSet<AccountGroupId> = existing.iter().copied().collect();
        let mut final_order = Vec::with_capacity(existing.len());
        let mut seen = HashSet::with_capacity(existing.len());
        for &id in ordered_ids {
            if existing_set.contains(&id) && seen.insert(id) {
                final_order.push(id);
            }
        }
        for id in existing {
            if seen.insert(id) {
                final_order.push(id);
            }
        }
        for (idx, id) in final_order.into_iter().enumerate() {
            tx.execute(
                "UPDATE account_groups SET sort_order = ?1 WHERE id = ?2",
                params![idx as i64, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 删除账户分组：不会删除组内账户，原组内账户自动变为未分组（`group_id = NULL`）。
    pub fn delete_account_group(&mut self, id: AccountGroupId) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE accounts SET group_id = NULL WHERE group_id = ?1",
            [id],
        )?;
        let affected = tx.execute("DELETE FROM account_groups WHERE id = ?1", [id])?;
        if affected == 0 {
            return Err(anyhow!("未找到分组 id={id}"));
        }
        tx.commit()?;
        Ok(())
    }

    /// 将指定账户分配到某个分组，或传 `None` 移出分组回到未分组。
    pub fn set_account_group(
        &mut self,
        account_id: AccountId,
        group_id: Option<AccountGroupId>,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        if let Some(gid) = group_id {
            let exists: Option<i64> = tx
                .query_row("SELECT id FROM account_groups WHERE id = ?1", [gid], |r| {
                    r.get(0)
                })
                .optional()?;
            if exists.is_none() {
                return Err(anyhow!("未找到分组 id={gid}"));
            }
        }
        let affected = tx.execute(
            "UPDATE accounts SET group_id = ?1 WHERE id = ?2",
            params![group_id, account_id],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到账户 id={account_id}"));
        }
        tx.commit()?;
        Ok(())
    }

    /// 按给定 id 顺序重排账户的展示次序（未列出的账户保持在尾部原序）。
    pub fn reorder_accounts(&mut self, ordered_ids: &[AccountId]) -> Result<()> {
        let tx = self.write_tx()?;
        apply_account_order_tx(&tx, ordered_ids)?;
        tx.commit()?;
        Ok(())
    }

    /// 原子更新指定账户的所属分组并重排全局账户次序（供跨组或组内精确拖拽定位使用）。
    pub fn move_account_to_group_and_reorder(
        &mut self,
        account_id: AccountId,
        group_id: Option<AccountGroupId>,
        ordered_ids: &[AccountId],
    ) -> Result<()> {
        let tx = self.write_tx()?;
        if let Some(gid) = group_id {
            let exists: Option<i64> = tx
                .query_row("SELECT id FROM account_groups WHERE id = ?1", [gid], |r| {
                    r.get(0)
                })
                .optional()?;
            if exists.is_none() {
                return Err(anyhow!("未找到分组 id={gid}"));
            }
        }
        let affected = tx.execute(
            "UPDATE accounts SET group_id = ?1 WHERE id = ?2",
            params![group_id, account_id],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到账户 id={account_id}"));
        }
        apply_account_order_tx(&tx, ordered_ids)?;
        tx.commit()?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 应用设置
    // -----------------------------------------------------------------------

    /// 读取持久化应用设置；未保存过时返回默认配置。
    pub fn load_settings(&self) -> Result<AppSettings> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = 'app'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(serde_json::from_str(&json).unwrap_or_default()),
            None => Ok(AppSettings::default()),
        }
    }

    /// 持久化保存应用设置。
    pub fn save_settings(&mut self, settings: &AppSettings) -> Result<()> {
        let json = serde_json::to_string(settings)?;
        self.conn.execute(
            "INSERT INTO app_settings (key, value) VALUES ('app', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [json],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 文件夹
    // -----------------------------------------------------------------------

    /// 列出全部文件夹。
    pub fn list_folders(&self) -> Result<Vec<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, path, delimiter, role, selectable, unread, total
               FROM folders
              ORDER BY account_id ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_folder)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取文件夹列表失败")
    }

    /// 某个账户下的文件夹，按侧栏顺序排列。
    pub fn folders_of(&self, account: AccountId) -> Result<Vec<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, path, delimiter, role, selectable, unread, total
               FROM folders
              WHERE account_id = ?1",
        )?;
        let mut folders = stmt
            .query_map([account], map_folder)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("读取账户文件夹失败")?;
        folders.sort_by(|a, b| (a.role.order(), &a.path).cmp(&(b.role.order(), &b.path)));
        Ok(folders)
    }

    /// 按 id 读取单个文件夹。
    pub fn folder(&self, id: FolderId) -> Result<Option<Folder>> {
        self.conn
            .query_row(
                "SELECT id, account_id, path, delimiter, role, selectable, unread, total
                   FROM folders
                  WHERE id = ?1",
                [id],
                map_folder,
            )
            .optional()
            .context("读取文件夹失败")
    }

    /// 按账户与服务器上的完整路径读取单个文件夹（变更流按路径定位文件夹时用）。
    pub fn folder_by_path(&self, account_id: AccountId, path: &str) -> Result<Option<Folder>> {
        self.conn
            .query_row(
                "SELECT id, account_id, path, delimiter, role, selectable, unread, total
                   FROM folders
                  WHERE account_id = ?1 AND path = ?2",
                params![account_id, path],
                map_folder,
            )
            .optional()
            .context("按路径读取文件夹失败")
    }

    /// 插入或更新文件夹，并按 RFC 3501 检查 `UIDVALIDITY`：
    /// 若已记录的 `uidvalidity` 发生变化，会清空该文件夹下的旧缓存邮件并返回 `invalidated = true`。
    pub fn upsert_folder(
        &mut self,
        folder: &Folder,
        uidvalidity: Option<u32>,
        uidnext: Option<u32>,
    ) -> Result<(FolderId, bool)> {
        let tx = self.write_tx()?;
        let existing: Option<(FolderId, Option<u32>)> = tx
            .query_row(
                "SELECT id, uidvalidity
                   FROM folders
                  WHERE account_id = ?1 AND path = ?2",
                params![folder.account_id, &folder.path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let delimiter = folder.delimiter.map(|c| c.to_string());
        let mut invalidated = false;
        let folder_id = match existing {
            Some((id, old_uv)) => {
                if let Some(new) = uidvalidity {
                    invalidated = drop_outdated_messages_tx(&tx, id, old_uv, new)?;
                }
                tx.execute(
                    "UPDATE folders
                        SET delimiter = ?1,
                            role = ?2,
                            selectable = ?3,
                            uidvalidity = COALESCE(?4, uidvalidity),
                            uidnext = COALESCE(?5, uidnext)
                      WHERE id = ?6",
                    params![
                        delimiter,
                        role_to_str(folder.role),
                        i64::from(folder.selectable),
                        uidvalidity,
                        uidnext,
                        id,
                    ],
                )?;
                if invalidated {
                    recount_folder_tx(&tx, id)?;
                }
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO folders (
                        account_id, path, delimiter, role, selectable, uidvalidity, uidnext
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        folder.account_id,
                        &folder.path,
                        delimiter,
                        role_to_str(folder.role),
                        i64::from(folder.selectable),
                        uidvalidity,
                        uidnext,
                    ],
                )?;
                tx.last_insert_rowid()
            }
        };
        tx.commit()?;
        Ok((folder_id, invalidated))
    }

    /// 读取文件夹的同步水位（UIDVALIDITY / UIDNEXT / 本地已缓存的最小与最大远端 UID）。
    pub fn folder_sync_state(&self, folder_id: FolderId) -> Result<Option<FolderSyncState>> {
        let row: Option<(Option<u32>, Option<u32>)> = self
            .conn
            .query_row(
                "SELECT uidvalidity, uidnext FROM folders WHERE id = ?1",
                [folder_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((uidvalidity, uidnext)) = row else {
            return Ok(None);
        };
        let (min_uid, max_uid): (u32, u32) = self.conn.query_row(
            "SELECT COALESCE(MIN(uid), 0), COALESCE(MAX(uid), 0)
               FROM messages
              WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
            [folder_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Some(FolderSyncState {
            uidvalidity,
            uidnext,
            min_uid,
            max_uid,
        }))
    }

    /// 更新未同步文件夹从 IMAP `STATUS` 查到的远端总数与未读数（不覆盖已同步且本地计数更新的文件夹）。
    pub fn update_folder_remote_counts(
        &mut self,
        folder_id: FolderId,
        remote_total: u32,
        remote_unread: u32,
    ) -> Result<bool> {
        let tx = self.write_tx()?;
        let current: Option<(u32, u32)> = tx
            .query_row(
                "SELECT total, unread FROM folders WHERE id = ?1",
                [folder_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((old_total, old_unread)) = current else {
            return Ok(false);
        };
        if old_total == remote_total && old_unread == remote_unread {
            return Ok(false);
        }
        tx.execute(
            "UPDATE folders SET total = ?1, unread = ?2 WHERE id = ?3",
            params![remote_total, remote_unread, folder_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// 按本地 `messages` 表重新核对文件夹的 `total` 与 `unread`，仅在计数与本地实际不一致时写回并返回 `true`。
    ///
    /// 用于同步完成后清理先前由轻量 `STATUS` 写入的远端计数残留（如空文件夹或增量同步无变更路径）。
    pub fn reconcile_folder_counts(&mut self, folder_id: FolderId) -> Result<bool> {
        let tx = self.write_tx()?;
        let current: Option<(u32, u32)> = tx
            .query_row(
                "SELECT total, unread FROM folders WHERE id = ?1",
                [folder_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((old_total, old_unread)) = current else {
            return Ok(false);
        };
        let (actual_total, actual_unread): (u32, u32) = tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN seen = 0 THEN 1 ELSE 0 END), 0)
               FROM messages
              WHERE folder_id = ?1",
            [folder_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if old_total == actual_total && old_unread == actual_unread {
            return Ok(false);
        }
        tx.execute(
            "UPDATE folders SET total = ?1, unread = ?2 WHERE id = ?3",
            params![actual_total, actual_unread, folder_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// 检查指定文件夹当前是否还有尚未回写完成的持久化 `pending_ops`。
    pub fn folder_has_pending_ops(&self, folder_id: FolderId) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM pending_ops
                  WHERE folder_id = ?1 OR dest_folder_id = ?1
                  LIMIT 1",
                [folder_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// 更新指定文件夹的 `UIDVALIDITY` / `UIDNEXT`；`UIDVALIDITY` 发生变化，或者还没同步过的文件夹里
    /// 有编号作废的邮件时，清掉这些旧缓存并返回 `true`。
    pub fn update_folder_sync_state(
        &mut self,
        folder_id: FolderId,
        uidvalidity: Option<u32>,
        uidnext: Option<u32>,
    ) -> Result<bool> {
        let tx = self.write_tx()?;
        let old_uv: Option<u32> = tx
            .query_row(
                "SELECT uidvalidity FROM folders WHERE id = ?1",
                [folder_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let invalidated = match uidvalidity {
            Some(new) => drop_outdated_messages_tx(&tx, folder_id, old_uv, new)?,
            None => false,
        };
        tx.execute(
            "UPDATE folders
                SET uidvalidity = COALESCE(?1, uidvalidity),
                    uidnext = COALESCE(?2, uidnext)
              WHERE id = ?3",
            params![uidvalidity, uidnext, folder_id],
        )?;
        if invalidated {
            recount_folder_tx(&tx, folder_id)?;
        }
        tx.commit()?;
        Ok(invalidated)
    }

    /// 用服务器 `LIST` 返回的完整文件夹清单对齐本地文件夹：新增/更新远端存在的，移除已不存在的占位或远端已删文件夹。
    ///
    /// 删除占位文件夹前，会先把其中仅存在本地（`uidvalidity IS NULL`）的草稿或占位行迁移到同角色的保留文件夹，
    /// 防止服务器把“草稿箱”命名为其他路径时级联误删本地草稿。
    pub fn reconcile_folders(
        &mut self,
        account_id: AccountId,
        remote: &[RemoteFolder],
    ) -> Result<Vec<Folder>> {
        if remote.is_empty() {
            return self.folders_of(account_id);
        }
        let tx = self.write_tx()?;
        let remote_paths: HashSet<&str> = remote.iter().map(|f| f.path.as_str()).collect();

        for rf in remote {
            let delimiter = rf.delimiter.map(|c| c.to_string());
            let existing: Option<FolderId> = tx
                .query_row(
                    "SELECT id FROM folders WHERE account_id = ?1 AND path = ?2",
                    params![account_id, &rf.path],
                    |r| r.get(0),
                )
                .optional()?;
            match existing {
                Some(id) => {
                    tx.execute(
                        "UPDATE folders SET delimiter = ?1, role = ?2, selectable = ?3 WHERE id = ?4",
                        params![delimiter, role_to_str(rf.role), i64::from(rf.selectable), id],
                    )?;
                }
                None => {
                    tx.execute(
                        "INSERT INTO folders (account_id, path, delimiter, role, selectable)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            account_id,
                            &rf.path,
                            delimiter,
                            role_to_str(rf.role),
                            i64::from(rf.selectable),
                        ],
                    )?;
                }
            }
        }

        let local_folders: Vec<(FolderId, String, String, bool)> = {
            let mut stmt =
                tx.prepare("SELECT id, path, role, selectable FROM folders WHERE account_id = ?1")?;
            let result = stmt
                .query_map([account_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0))
                })?
                .collect::<rusqlite::Result<Vec<_>>>();
            result?
        };

        let mut recount_targets = HashSet::new();
        for (id, path, role, _) in &local_folders {
            if remote_paths.contains(path.as_str()) {
                continue;
            }
            // 先查该旧文件夹下是否还存有仅本地的草稿或占位行（uidvalidity IS NULL）。
            let local_only_ids: Vec<MessageId> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM messages WHERE folder_id = ?1 AND uidvalidity IS NULL",
                )?;
                let res = stmt
                    .query_map([id], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>();
                res?
            };

            if !local_only_ids.is_empty() {
                // 优先迁移到同账户保留的同角色可选文件夹；找不到时保留该本地文件夹，绝不级联丢失用户草稿。
                let target_id = local_folders
                    .iter()
                    .find(|(cid, cpath, crole, csel)| {
                        *cid != *id
                            && remote_paths.contains(cpath.as_str())
                            && *crole == *role
                            && *csel
                    })
                    .or_else(|| {
                        local_folders.iter().find(|(cid, cpath, crole, csel)| {
                            *cid != *id
                                && remote_paths.contains(cpath.as_str())
                                && crole == role_to_str(FolderRole::Drafts)
                                && *csel
                        })
                    })
                    .map(|(cid, _, _, _)| *cid);

                let Some(dest_id) = target_id else {
                    log::warn!(
                        "文件夹「{path}」中存在 {} 封未同步本地邮件且未找到同角色替代文件夹，保留该文件夹避免丢数据",
                        local_only_ids.len()
                    );
                    continue;
                };

                for msg_id in local_only_ids {
                    let next_uid = alloc_local_placeholder_uid_tx(&tx, dest_id)?;
                    tx.execute(
                        "UPDATE messages SET folder_id = ?1, uid = ?2 WHERE id = ?3",
                        params![dest_id, next_uid, msg_id],
                    )?;
                }
                // 同步更新指向旧文件夹的 pending_ops 目标/源引用。
                tx.execute(
                    "UPDATE pending_ops SET dest_folder_id = ?1 WHERE dest_folder_id = ?2",
                    params![dest_id, id],
                )?;
                recount_targets.insert(dest_id);
            }

            tx.execute(
                "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE folder_id = ?1)",
                [id],
            )?;
            tx.execute("DELETE FROM folders WHERE id = ?1", [id])?;
        }
        for fid in recount_targets {
            recount_folder_tx(&tx, fid)?;
        }
        tx.commit()?;
        self.folders_of(account_id)
    }

    /// 全部账户收件箱里的未读邮件总数。
    pub fn inbox_unread(&self) -> Result<u32> {
        let unread: u32 = self.conn.query_row(
            "SELECT COALESCE(SUM(unread), 0) FROM folders WHERE role = ?1",
            [role_to_str(FolderRole::Inbox)],
            |r| r.get(0),
        )?;
        Ok(unread)
    }

    // -----------------------------------------------------------------------
    // 邮件
    // -----------------------------------------------------------------------

    /// 列出文件夹里最近 `limit` 封邮件摘要（`limit` 为 `None` 时返回全部），新的在前。
    pub fn list_messages_limited(
        &self,
        folder: FolderId,
        limit: Option<usize>,
    ) -> Result<Vec<MessageSummary>> {
        match limit {
            Some(n) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, account_id, folder_id, uid, message_id, subject,
                            from_name, from_email, reply_to_json, to_json, cc_json, date, preview,
                            seen, flagged, answered, draft, has_attachments, size,
                            in_reply_to, references_header, sender_auth_aligned, sender_auth_failed
                       FROM messages
                      WHERE folder_id = ?1
                      ORDER BY date DESC, id DESC
                      LIMIT ?2",
                )?;
                stmt.query_map(params![folder, n as i64], map_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .context("读取分页邮件列表失败")
            }
            None => self.list_messages(folder, ""),
        }
    }

    /// 跨所有账户列出指定标准角色（如收件箱、草稿箱、已发送等）下最近 `limit` 封邮件摘要，新的在前。
    pub fn list_messages_by_role_limited(
        &self,
        role: FolderRole,
        limit: Option<usize>,
    ) -> Result<Vec<MessageSummary>> {
        let role_str = role_to_str(role);
        match limit {
            Some(n) => {
                let mut stmt = self.conn.prepare(
                    "SELECT m.id, m.account_id, m.folder_id, m.uid, m.message_id, m.subject,
                            m.from_name, m.from_email, m.reply_to_json, m.to_json, m.cc_json, m.date, m.preview,
                            m.seen, m.flagged, m.answered, m.draft, m.has_attachments, m.size,
                            m.in_reply_to, m.references_header, m.sender_auth_aligned, m.sender_auth_failed
                       FROM messages m
                       JOIN folders fl ON fl.id = m.folder_id
                      WHERE fl.role = ?1
                      ORDER BY m.date DESC, m.id DESC
                      LIMIT ?2",
                )?;
                stmt.query_map(params![role_str, n as i64], map_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .context("读取统一视图分页邮件列表失败")
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT m.id, m.account_id, m.folder_id, m.uid, m.message_id, m.subject,
                            m.from_name, m.from_email, m.reply_to_json, m.to_json, m.cc_json, m.date, m.preview,
                            m.seen, m.flagged, m.answered, m.draft, m.has_attachments, m.size,
                            m.in_reply_to, m.references_header, m.sender_auth_aligned, m.sender_auth_failed
                       FROM messages m
                       JOIN folders fl ON fl.id = m.folder_id
                      WHERE fl.role = ?1
                      ORDER BY m.date DESC, m.id DESC",
                )?;
                stmt.query_map([role_str], map_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .context("读取统一视图邮件列表失败")
            }
        }
    }

    /// 列出文件夹里的邮件摘要，新的在前；`query` 非空时经 FTS5 + 正文全文过滤。
    pub fn list_messages(&self, folder: FolderId, query: &str) -> Result<Vec<MessageSummary>> {
        if !query.trim().is_empty() {
            return self.search_messages(Some(folder), query);
        }
        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, folder_id, uid, message_id, subject,
                    from_name, from_email, reply_to_json, to_json, cc_json, date, preview,
                    seen, flagged, answered, draft, has_attachments, size,
                    in_reply_to, references_header, sender_auth_aligned, sender_auth_failed
               FROM messages
              WHERE folder_id = ?1
              ORDER BY date DESC, id DESC",
        )?;
        stmt.query_map([folder], map_message)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("读取邮件列表失败")
    }

    /// 全文搜索邮件（支持主题、发件人、预览与已缓存的完整正文；`folder` 为 `None` 时跨全部文件夹搜索）。
    ///
    /// 结合 SQLite FTS5 倒排索引（英文/多词前缀检索）与索引列子串匹配（覆盖中文短词与邮箱片段），
    /// 既保持高速又能准确命中正文中任意中文关键字。
    pub fn search_messages(
        &self,
        folder: Option<FolderId>,
        query: &str,
    ) -> Result<Vec<MessageSummary>> {
        Ok(self
            .search_hits(folder, query)?
            .into_iter()
            .map(|hit| hit.message)
            .collect())
    }

    /// 与 [`Store::search_messages`] 相同，另外给出正文/附件/收件人命中处的片段。
    pub fn search_hits(&self, folder: Option<FolderId>, query: &str) -> Result<Vec<SearchHit>> {
        let scope = match folder {
            Some(fid) => SearchScope::Folder(fid),
            None => SearchScope::All,
        };
        self.search_hits_in_scope(scope, query)
    }

    /// 在指定 [`SearchScope`]（全库 / 单文件夹 / 统一角色目录）内检索邮件，并给出正文/附件/收件人命中片段。
    pub fn search_hits_in_scope(&self, scope: SearchScope, query: &str) -> Result<Vec<SearchHit>> {
        let parsed = parse_query(query);
        if parsed.is_empty() {
            let messages = match scope {
                SearchScope::Folder(fid) => self.list_messages(fid, "")?,
                SearchScope::UnifiedRole(role) => self.list_messages_by_role_limited(role, None)?,
                SearchScope::All => Vec::new(),
            };
            return Ok(messages
                .into_iter()
                .map(|message| SearchHit {
                    message,
                    snippet: None,
                })
                .collect());
        }

        let constraints = parsed.sql_constraints();
        if constraints.impossible {
            return Ok(Vec::new());
        }

        // 1. 优先用 SQLite FTS5 倒排索引召回纯 ASCII 正向自由词；配合 SQLite 端下推过滤，
        //    只读取候选行，不再把整库全部 body_text 拷贝进 Rust 内存。
        let mut fts_ids = std::collections::HashSet::<MessageId>::new();
        let simple_fts_expr = parsed
            .simple_fts_terms()
            .and_then(|terms| build_fts_query(&terms));
        if let Some(fts_expr) = simple_fts_expr.as_deref() {
            let sql = match scope {
                SearchScope::Folder(_) => {
                    "SELECT f.rowid
                       FROM messages_fts f
                       JOIN messages m ON m.id = f.rowid
                      WHERE m.folder_id = ?1 AND messages_fts MATCH ?2"
                }
                SearchScope::UnifiedRole(_) => {
                    "SELECT f.rowid
                       FROM messages_fts f
                       JOIN messages m ON m.id = f.rowid
                       JOIN folders fl ON fl.id = m.folder_id
                      WHERE fl.role = ?1 AND messages_fts MATCH ?2"
                }
                SearchScope::All => "SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1",
            };
            if let Ok(mut stmt) = self.conn.prepare(sql) {
                let ids: rusqlite::Result<Vec<MessageId>> = match scope {
                    SearchScope::Folder(fid) => stmt
                        .query_map(params![fid, fts_expr], |r| r.get(0))?
                        .collect(),
                    SearchScope::UnifiedRole(role) => stmt
                        .query_map(params![role_to_str(role), fts_expr], |r| r.get(0))?
                        .collect(),
                    SearchScope::All => stmt.query_map(params![fts_expr], |r| r.get(0))?.collect(),
                };
                if let Ok(list) = ids {
                    fts_ids.extend(list);
                }
            }
        }

        // 仅当查询涉及正文/全字段搜索时才读取 f.body_text，纯字段（from/to/cc/subject/filename/状态/日期）免读大文本列。
        let needs_body_text = parsed.clauses.iter().any(|c| {
            matches!(
                c.kind,
                SearchClauseKind::Text {
                    field: TextField::Any | TextField::Body,
                    ..
                }
            )
        });
        let needs_attachments = parsed.clauses.iter().any(|c| {
            matches!(
                c.kind,
                SearchClauseKind::Text {
                    field: TextField::Any | TextField::Filename,
                    ..
                }
            )
        });
        let needs_fts_join = needs_body_text || needs_attachments;

        let mut sql = String::from(
            "SELECT m.id, m.account_id, m.folder_id, m.uid, m.message_id, m.subject,
                    m.from_name, m.from_email, m.reply_to_json, m.to_json, m.cc_json, m.date, m.preview,
                    m.seen, m.flagged, m.answered, m.draft, m.has_attachments, m.size,
                    m.in_reply_to, m.references_header, m.sender_auth_aligned, m.sender_auth_failed, ",
        );
        sql.push_str(if needs_body_text {
            "COALESCE(f.body_text, ''), "
        } else {
            "'', "
        });
        sql.push_str(if needs_attachments {
            "COALESCE(f.attachments, ''), "
        } else {
            "'', "
        });
        sql.push_str(
            "fl.role
               FROM messages m
               JOIN folders fl ON fl.id = m.folder_id",
        );
        if needs_fts_join {
            sql.push_str(" LEFT JOIN messages_fts f ON f.rowid = m.id");
        }
        let mut wheres: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut push_val = |val: Value| -> usize {
            values.push(val);
            values.len()
        };

        match scope {
            SearchScope::Folder(fid) => {
                let p = push_val(Value::Integer(fid));
                wheres.push(format!("m.folder_id = ?{p}"));
            }
            SearchScope::UnifiedRole(role) => {
                let p = push_val(Value::Text(role_to_str(role).to_owned()));
                wheres.push(format!("fl.role = ?{p}"));
            }
            SearchScope::All => {}
        }
        if let Some(seen) = constraints.seen {
            let p = push_val(Value::Integer(i64::from(seen)));
            wheres.push(format!("m.seen = ?{p}"));
        }
        if let Some(flagged) = constraints.flagged {
            let p = push_val(Value::Integer(i64::from(flagged)));
            wheres.push(format!("m.flagged = ?{p}"));
        }
        if let Some(draft) = constraints.draft {
            let p = push_val(Value::Integer(i64::from(draft)));
            wheres.push(format!("m.draft = ?{p}"));
        }
        if let Some(answered) = constraints.answered {
            let p = push_val(Value::Integer(i64::from(answered)));
            wheres.push(format!("m.answered = ?{p}"));
        }
        if let Some(has_att) = constraints.has_attachments {
            let p = push_val(Value::Integer(i64::from(has_att)));
            wheres.push(format!("m.has_attachments = ?{p}"));
        }
        if let Some(gte) = constraints.date_gte {
            let p = push_val(Value::Integer(gte));
            wheres.push(format!("m.date >= ?{p}"));
        }
        if let Some(lt) = constraints.date_lt {
            let p = push_val(Value::Integer(lt));
            wheres.push(format!("m.date < ?{p}"));
        }

        // 将正向文本子句下推到 SQLite WHERE，在 C 层过滤掉绝大多数不相关行，避免把全库正文加载进 Rust 堆。
        for clause in &parsed.clauses {
            if clause.negated {
                continue;
            }
            if let SearchClauseKind::Text { field, value, .. } = &clause.kind
                && !value.is_empty()
                && can_pushdown_sqlite_lower(value)
            {
                let p = push_val(Value::Text(value.clone()));
                match field {
                    TextField::Subject => {
                        wheres.push(format!("instr(lower(m.subject), ?{p}) > 0"));
                    }
                    TextField::From => {
                        wheres.push(format!(
                            "(instr(lower(COALESCE(m.from_name, '')), ?{p}) > 0 OR instr(lower(COALESCE(m.from_email, '')), ?{p}) > 0)"
                        ));
                    }
                    TextField::To => {
                        wheres.push(format!(
                            "(instr(lower(m.to_json), ?{p}) > 0 OR instr(lower(m.cc_json), ?{p}) > 0)"
                        ));
                    }
                    TextField::Cc => {
                        wheres.push(format!("instr(lower(m.cc_json), ?{p}) > 0"));
                    }
                    TextField::Filename => {
                        wheres.push(format!(
                            "instr(lower(COALESCE(f.attachments, '')), ?{p}) > 0"
                        ));
                    }
                    TextField::Body => {
                        wheres.push(format!(
                            "(instr(lower(COALESCE(f.body_text, '')), ?{p}) > 0 OR instr(lower(m.preview), ?{p}) > 0)"
                        ));
                    }
                    TextField::Any => {
                        if let Some(fts_expr) = build_fts_query(&[value.as_str()]) {
                            let pf = push_val(Value::Text(fts_expr));
                            wheres.push(format!(
                                "(m.id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?{pf}) \
                                 OR instr(lower(m.subject), ?{p}) > 0 \
                                 OR instr(lower(COALESCE(m.from_name, '')), ?{p}) > 0 \
                                 OR instr(lower(COALESCE(m.from_email, '')), ?{p}) > 0 \
                                 OR instr(lower(m.to_json), ?{p}) > 0 \
                                 OR instr(lower(m.cc_json), ?{p}) > 0 \
                                 OR instr(lower(m.preview), ?{p}) > 0 \
                                 OR instr(lower(COALESCE(f.body_text, '')), ?{p}) > 0 \
                                 OR instr(lower(COALESCE(f.attachments, '')), ?{p}) > 0)"
                            ));
                        } else {
                            wheres.push(format!(
                                "(instr(lower(m.subject), ?{p}) > 0 \
                                 OR instr(lower(COALESCE(m.from_name, '')), ?{p}) > 0 \
                                 OR instr(lower(COALESCE(m.from_email, '')), ?{p}) > 0 \
                                 OR instr(lower(m.to_json), ?{p}) > 0 \
                                 OR instr(lower(m.cc_json), ?{p}) > 0 \
                                 OR instr(lower(m.preview), ?{p}) > 0 \
                                 OR instr(lower(COALESCE(f.body_text, '')), ?{p}) > 0 \
                                 OR instr(lower(COALESCE(f.attachments, '')), ?{p}) > 0)"
                            ));
                        }
                    }
                }
            }
        }

        if !wheres.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&wheres.join(" AND "));
        }
        sql.push_str(" ORDER BY m.date DESC, m.id DESC");

        let mut stmt = self.conn.prepare(&sql)?;
        let mut results = Vec::new();
        for row in stmt.query_map(params_from_iter(values.iter()), map_message_for_search)? {
            let (message, body_text, attachments_raw, folder_role) = row?;
            let att_names: Vec<&str> = attachments_raw
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if fts_ids.contains(&message.id) || parsed.matches(&message, &body_text, &att_names) {
                let snippet =
                    hit_snippet(&message, &body_text, &att_names, &parsed, Some(folder_role));
                results.push(SearchHit { message, snippet });
            }
        }
        Ok(results)
    }

    /// 按 id 读取单封邮件摘要。
    pub fn message(&self, id: MessageId) -> Result<Option<MessageSummary>> {
        self.conn
            .query_row(
                "SELECT id, account_id, folder_id, uid, message_id, subject,
                        from_name, from_email, reply_to_json, to_json, cc_json, date, preview,
                        seen, flagged, answered, draft, has_attachments, size,
                        in_reply_to, references_header, sender_auth_aligned, sender_auth_failed
                   FROM messages
                  WHERE id = ?1",
                [id],
                map_message,
            )
            .optional()
            .context("读取邮件摘要失败")
    }

    /// 按 IMAP 定位（账户 + 文件夹路径 + UID）读取单封邮件摘要（变更流生成信头快照时用）。
    ///
    /// 只返回已与服务器对齐的真实邮件（`uidvalidity IS NOT NULL`）；本地乐观占位行、未同步草稿
    /// 使用的是本地临时 UID，不对应服务器上的任何邮件，所以不会返回。
    pub fn message_by_location(
        &self,
        account_id: AccountId,
        folder_path: &str,
        uid: u32,
    ) -> Result<Option<MessageSummary>> {
        self.conn
            .query_row(
                "SELECT m.id, m.account_id, m.folder_id, m.uid, m.message_id, m.subject,
                        m.from_name, m.from_email, m.reply_to_json, m.to_json, m.cc_json, m.date, m.preview,
                        m.seen, m.flagged, m.answered, m.draft, m.has_attachments, m.size,
                        m.in_reply_to, m.references_header, m.sender_auth_aligned, m.sender_auth_failed
                   FROM messages m
                   JOIN folders f ON f.id = m.folder_id
                  WHERE f.account_id = ?1 AND f.path = ?2 AND m.uid = ?3
                    AND m.uidvalidity IS NOT NULL",
                params![account_id, folder_path, uid],
                map_message,
            )
            .optional()
            .context("按定位读取邮件摘要失败")
    }

    /// 查找同一账户中与指定邮件属于同一会话串的关联邮件（按 `Message-ID` / `In-Reply-To` / `References` 匹配），按时间升序。
    pub fn thread_messages(&self, id: MessageId) -> Result<Vec<MessageSummary>> {
        let Some(anchor) = self.message(id)? else {
            return Ok(Vec::new());
        };
        let mut keys: HashSet<String> = HashSet::new();
        if let Some(mid) = anchor.message_id.as_deref().filter(|s| !s.is_empty()) {
            keys.insert(mid.to_ascii_lowercase());
        }
        if let Some(irt) = anchor.in_reply_to.as_deref().filter(|s| !s.is_empty()) {
            for k in extract_angle_ids(irt) {
                keys.insert(k.to_ascii_lowercase());
            }
        }
        if let Some(refs) = anchor.references.as_deref().filter(|s| !s.is_empty()) {
            for k in extract_angle_ids(refs) {
                keys.insert(k.to_ascii_lowercase());
            }
        }
        if keys.is_empty() {
            return Ok(vec![anchor]);
        }

        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, folder_id, uid, message_id, subject,
                    from_name, from_email, reply_to_json, to_json, cc_json, date, preview,
                    seen, flagged, answered, draft, has_attachments, size,
                    in_reply_to, references_header, sender_auth_aligned, sender_auth_failed
               FROM messages
              WHERE account_id = ?1
                AND (message_id IS NOT NULL OR in_reply_to IS NOT NULL OR references_header IS NOT NULL)
              ORDER BY date ASC, id ASC",
        )?;
        let all = stmt
            .query_map([anchor.account_id], map_message)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut matched: Vec<MessageSummary> = all
            .into_iter()
            .filter(|m| {
                if m.id == anchor.id {
                    return true;
                }
                if let Some(mid) = m.message_id.as_deref()
                    && keys.contains(&mid.to_ascii_lowercase())
                {
                    return true;
                }
                if let Some(irt) = m.in_reply_to.as_deref()
                    && extract_angle_ids(irt)
                        .iter()
                        .any(|k| keys.contains(&k.to_ascii_lowercase()))
                {
                    return true;
                }
                if let Some(refs) = m.references.as_deref()
                    && extract_angle_ids(refs)
                        .iter()
                        .any(|k| keys.contains(&k.to_ascii_lowercase()))
                {
                    return true;
                }
                false
            })
            .collect();
        if matched.is_empty() {
            matched.push(anchor);
        }
        Ok(matched)
    }

    /// 读取单封邮件的正文与附件清单。
    pub fn body(&self, id: MessageId) -> Result<Option<MessageBody>> {
        let row: Option<(Option<String>, Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT text, html, attachments_json
                   FROM message_bodies
                  WHERE message_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .context("读取邮件正文失败")?;
        let Some((text, html, attachments_json)) = row else {
            return Ok(None);
        };
        let attachments: Vec<Attachment> =
            serde_json::from_str(&attachments_json).unwrap_or_default();
        Ok(Some(MessageBody {
            text,
            html,
            attachments,
        }))
    }

    /// 读取单封邮件记下的密送地址；没有记录（大多数邮件）时为空。
    pub fn message_bcc(&self, id: MessageId) -> Result<Vec<Address>> {
        let json: Option<String> = self
            .conn
            .query_row("SELECT bcc_json FROM messages WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()
            .context("读取邮件密送失败")?;
        Ok(json
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default())
    }

    /// 记下从服务器副本 `Bcc` 头解析出的密送。`bcc` 为空时不动已有记录：
    /// 本机发出的邮件按 RFC 5322 不带 `Bcc` 头，同步回来的副本不能把本地记下的密送冲掉。
    pub fn save_message_bcc(&mut self, id: MessageId, bcc: &[Address]) -> Result<()> {
        if bcc.is_empty() {
            return Ok(());
        }
        let json = serde_json::to_string(bcc)?;
        self.conn
            .execute(
                "UPDATE messages SET bcc_json = ?1 WHERE id = ?2",
                params![json, id],
            )
            .context("保存邮件密送失败")?;
        Ok(())
    }

    /// 按 `(folder_id, uid)` 插入或更新一封邮件摘要，并刷新文件夹计数。
    pub fn upsert_message(
        &mut self,
        msg: &MessageSummary,
        uidvalidity: Option<u32>,
    ) -> Result<MessageId> {
        let tx = self.write_tx()?;
        let (id, _) = upsert_message_tx(&tx, msg, uidvalidity)?;
        recount_folder_tx(&tx, msg.folder_id)?;
        tx.commit()?;
        Ok(id)
    }

    /// 在单个 `IMMEDIATE` 事务内批量插入或更新同一文件夹的多封邮件摘要，返回每封的 `(MessageId, 是否新建)`。
    pub fn upsert_messages_batch(
        &mut self,
        items: &[MessageSummary],
        uidvalidity: Option<u32>,
    ) -> Result<Vec<(MessageId, bool)>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.write_tx()?;
        let mut results = Vec::with_capacity(items.len());
        let mut touched_folders = HashSet::new();
        for msg in items {
            let (id, is_new) = upsert_message_tx(&tx, msg, uidvalidity)?;
            results.push((id, is_new));
            touched_folders.insert(msg.folder_id);
        }
        for fid in touched_folders {
            recount_folder_tx(&tx, fid)?;
        }
        tx.commit()?;
        Ok(results)
    }

    /// 写入或覆盖邮件正文与附件信息，并同步刷新 FTS5 正文与附件名索引（HTML 解析在写事务之外执行）。
    pub fn save_body(&mut self, id: MessageId, body: &MessageBody) -> Result<()> {
        let searchable_body = extract_searchable_body(body.text.as_deref(), body.html.as_deref());
        let searchable_attachments = extract_searchable_attachments(&body.attachments);
        let attachments_json = serde_json::to_string(&body.attachments)?;
        let tx = self.write_tx()?;
        save_body_inner_tx(&tx, id, body, &attachments_json)?;
        sync_fts_row_with_body_tx(
            &tx,
            id,
            Some(&searchable_body),
            Some(&searchable_attachments),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 在单个 `IMMEDIATE` 事务中原子写入正文、附件字节、预览与 FTS5 索引（HTML 解析在事务外完成），
    /// 避免附件落盘失败但 `has_body` 已为真导致附件永不补齐。
    pub fn save_message_content(
        &mut self,
        id: MessageId,
        body: &MessageBody,
        attachments: &[AttachmentData],
        preview: &str,
        sender_auth: Option<SenderAuthStatus>,
    ) -> Result<()> {
        let searchable_body = extract_searchable_body(body.text.as_deref(), body.html.as_deref());
        let searchable_attachments = extract_searchable_attachments(&body.attachments);
        let attachments_json = serde_json::to_string(&body.attachments)?;
        let tx = self.write_tx()?;
        save_body_inner_tx(&tx, id, body, &attachments_json)?;
        save_attachments_inner_tx(&tx, id, attachments)?;
        if !preview.is_empty() {
            tx.execute(
                "UPDATE messages SET preview = ?1 WHERE id = ?2 AND (preview = '' OR preview IS NULL)",
                params![preview, id],
            )?;
        }
        if let Some(status) = sender_auth {
            tx.execute(
                "UPDATE messages SET sender_auth_aligned = ?1, sender_auth_failed = ?2 WHERE id = ?3",
                params![i64::from(status.is_passed()), i64::from(status.is_failed()), id],
            )?;
        }
        sync_fts_row_with_body_tx(
            &tx,
            id,
            Some(&searchable_body),
            Some(&searchable_attachments),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 检查本地是否已缓存该邮件正文。
    pub fn has_body(&self, id: MessageId) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM message_bodies WHERE message_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// 更新邮件列表预览文本（正文首次下载后补充），并刷新 FTS5 索引。
    pub fn update_preview(&mut self, id: MessageId, preview: &str) -> Result<()> {
        if preview.is_empty() {
            return Ok(());
        }
        let tx = self.write_tx()?;
        let changed = tx.execute(
            "UPDATE messages SET preview = ?1 WHERE id = ?2 AND (preview = '' OR preview IS NULL)",
            params![preview, id],
        )?;
        if changed > 0 {
            sync_fts_row_with_body_tx(&tx, id, None, None)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 按远端同步回来的标记更新 `(folder_id, uid)` 的 flags，返回是否有变更；
    /// 自动跳过仍有待回写 `pending_ops` 的邮件，防止旧远端状态覆盖用户刚刚的操作。
    pub fn sync_flags_batch(
        &mut self,
        folder_id: FolderId,
        updates: &[(u32, Flags)],
    ) -> Result<bool> {
        if updates.is_empty() {
            return Ok(false);
        }
        let tx = self.write_tx()?;
        if folder_has_mark_all_seen_pending_tx(&tx, folder_id)? {
            return Ok(false);
        }
        let (pending_uids, pending_msg_ids) = pending_targets_in_folder_tx(&tx, folder_id)?;
        let mut changed = false;
        for &(uid, flags) in updates {
            if pending_uids.contains(&uid) {
                continue;
            }
            if !pending_msg_ids.is_empty() {
                let row_id: Option<MessageId> = tx
                    .query_row(
                        "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                        params![folder_id, uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                if row_id.is_some_and(|mid| pending_msg_ids.contains(&mid)) {
                    continue;
                }
            }
            let affected = tx.execute(
                "UPDATE messages
                    SET seen = ?1, flagged = ?2, answered = ?3, draft = ?4
                  WHERE folder_id = ?5 AND uid = ?6 AND uidvalidity IS NOT NULL
                    AND (seen != ?1 OR flagged != ?2 OR answered != ?3 OR draft != ?4)",
                params![
                    i64::from(flags.seen),
                    i64::from(flags.flagged),
                    i64::from(flags.answered),
                    i64::from(flags.draft),
                    folder_id,
                    uid,
                ],
            )?;
            if affected > 0 {
                changed = true;
            }
        }
        if changed {
            recount_folder_tx(&tx, folder_id)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// 清理文件夹中 `uid` 落在 `[min_uid, max_uid]`（`max_uid` 为 `None` 表示不限上限）
    /// 但远端已不存在（被其他端删除或移走）的本地缓存邮件。
    pub fn prune_missing_uids(
        &mut self,
        folder_id: FolderId,
        min_uid: u32,
        max_uid: Option<u32>,
        live_uids: &[u32],
    ) -> Result<usize> {
        let live: HashSet<u32> = live_uids.iter().copied().collect();
        let tx = self.write_tx()?;
        let existing: Vec<(MessageId, u32)> = match max_uid {
            Some(upper) => {
                let mut stmt = tx.prepare(
                    "SELECT id, uid FROM messages
                      WHERE folder_id = ?1 AND uidvalidity IS NOT NULL AND uid >= ?2 AND uid <= ?3",
                )?;
                let result = stmt
                    .query_map(params![folder_id, min_uid, upper], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>();
                result?
            }
            None => {
                let mut stmt = tx.prepare(
                    "SELECT id, uid FROM messages
                      WHERE folder_id = ?1 AND uidvalidity IS NOT NULL AND uid >= ?2",
                )?;
                let result = stmt
                    .query_map(params![folder_id, min_uid], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>();
                result?
            }
        };
        let mut removed = 0usize;
        for (id, uid) in existing {
            if !live.contains(&uid) {
                tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
                removed += 1;
            }
        }
        if removed > 0 {
            recount_folder_tx(&tx, folder_id)?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// 将邮件移动到同账户下的另一个文件夹（本地乐观更新：放入 `LOCAL_UID_BASE` 占位段并设 `uidvalidity = NULL`，
    /// 绝不污染目标文件夹远端 UID 水位，等 `COPYUID` 回填或下次同步按 `Message-ID` 就地升级）。
    pub fn move_message(&mut self, id: MessageId, dest_folder: FolderId) -> Result<()> {
        let _ = self.move_message_inner(id, dest_folder, false)?;
        Ok(())
    }

    /// 移动邮件并在同一 `IMMEDIATE` 事务内写入持久化 `pending_ops`（返回是否入队远端操作）。
    pub fn queue_move_message(&mut self, id: MessageId, dest_folder: FolderId) -> Result<bool> {
        self.move_message_inner(id, dest_folder, true)
    }

    fn move_message_inner(
        &mut self,
        id: MessageId,
        dest_folder: FolderId,
        enqueue_remote: bool,
    ) -> Result<bool> {
        let tx = self.write_tx()?;
        let row: Option<(AccountId, FolderId, u32, Option<u32>)> = tx
            .query_row(
                "SELECT account_id, folder_id, uid, uidvalidity FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((account_id, from_folder, old_uid, old_uv)) = row else {
            return Ok(false);
        };
        if from_folder == dest_folder {
            return Ok(false);
        }
        let local_uid = alloc_local_placeholder_uid_tx(&tx, dest_folder)?;
        tx.execute(
            "UPDATE messages SET folder_id = ?1, uid = ?2, uidvalidity = NULL WHERE id = ?3",
            params![dest_folder, local_uid, id],
        )?;
        recount_folder_tx(&tx, from_folder)?;
        recount_folder_tx(&tx, dest_folder)?;

        let mut queued = false;
        if enqueue_remote {
            let now = chrono::Utc::now().timestamp();
            if old_uv.is_some() {
                tx.execute(
                    "INSERT INTO pending_ops
                        (account_id, message_id, op_kind, folder_id, dest_folder_id, uid, uidvalidity, flag_value, created_at)
                     VALUES (?1, ?2, 'move', ?3, ?4, ?5, ?6, 0, ?7)",
                    params![account_id, id, from_folder, dest_folder, old_uid, old_uv, now],
                )?;
                queued = true;
            } else if let Some(reloc) = find_pending_relocation_tx(&tx, id)? {
                // 占位行二次移动（离线 A → B → C，或 A → B → A 移回原夹）：
                if dest_folder == reloc.from_folder {
                    tx.execute("DELETE FROM pending_ops WHERE id = ?1", [reloc.op_id])?;
                    tx.execute(
                        "UPDATE messages SET folder_id = ?1, uid = ?2, uidvalidity = ?3 WHERE id = ?4",
                        params![reloc.from_folder, reloc.uid, reloc.uidvalidity, id],
                    )?;
                    if let Some(uv) = reloc.uidvalidity {
                        backfill_pending_flag_ops_tx(&tx, id, reloc.from_folder, reloc.uid, uv)?;
                    }
                    recount_folder_tx(&tx, reloc.from_folder)?;
                } else {
                    tx.execute(
                        "UPDATE pending_ops
                            SET op_kind = 'move', dest_folder_id = ?1, created_at = ?2, version = version + 1
                          WHERE id = ?3",
                        params![dest_folder, now, reloc.op_id],
                    )?;
                    tx.execute(
                        "UPDATE pending_ops
                            SET folder_id = ?1
                          WHERE message_id = ?2 AND uidvalidity IS NULL
                            AND op_kind IN ('set_seen', 'set_flagged', 'set_answered')",
                        params![dest_folder, id],
                    )?;
                    queued = true;
                }
            }
        }
        tx.commit()?;
        Ok(queued)
    }

    /// 修改已读状态，并同步更新所在文件夹的未读数。
    pub fn set_seen(&mut self, id: MessageId, seen: bool) -> Result<()> {
        let _ = self.set_seen_inner(id, seen, false)?;
        Ok(())
    }

    /// 将指定文件夹内全部未读邮件标为已读（纯本地，不入队远端）。返回变更封数。
    pub fn mark_folder_all_seen(&mut self, folder_id: FolderId) -> Result<usize> {
        let (count, _) = self.mark_folder_all_seen_inner(folder_id, false)?;
        Ok(count)
    }

    /// 将指定文件夹内全部未读邮件标为已读，并在同一事务中为需要回写的邮件入队 `pending_ops`。
    /// 返回 `(本地已标封数, 是否有入队远端操作)`。
    pub fn queue_mark_folder_all_seen(&mut self, folder_id: FolderId) -> Result<(usize, bool)> {
        self.mark_folder_all_seen_inner(folder_id, true)
    }

    fn mark_folder_all_seen_inner(
        &mut self,
        folder_id: FolderId,
        enqueue_remote: bool,
    ) -> Result<(usize, bool)> {
        let tx = self.write_tx()?;
        let folder_meta: Option<(AccountId, u32, Option<u32>)> = tx
            .query_row(
                "SELECT account_id, unread, uidvalidity FROM folders WHERE id = ?1",
                [folder_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((folder_account_id, prev_unread, folder_uidvalidity)) = folder_meta else {
            return Ok((0, false));
        };
        struct UnseenRow {
            id: MessageId,
            account_id: AccountId,
            uid: u32,
            uidvalidity: Option<u32>,
        }
        let rows: Vec<UnseenRow> = {
            let mut stmt = tx.prepare(
                "SELECT id, account_id, uid, uidvalidity
                   FROM messages
                  WHERE folder_id = ?1 AND seen = 0",
            )?;
            stmt.query_map([folder_id], |r| {
                Ok(UnseenRow {
                    id: r.get(0)?,
                    account_id: r.get(1)?,
                    uid: r.get(2)?,
                    uidvalidity: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if rows.is_empty() && prev_unread == 0 {
            return Ok((0, false));
        }
        if !rows.is_empty() {
            tx.execute(
                "UPDATE messages SET seen = 1 WHERE folder_id = ?1 AND seen = 0",
                [folder_id],
            )?;
        }
        let mut queued_any = false;
        if enqueue_remote {
            for row in &rows {
                if row.uidvalidity.is_some() {
                    enqueue_flag_op_tx(
                        &tx,
                        row.account_id,
                        row.id,
                        "set_seen",
                        folder_id,
                        row.uid,
                        row.uidvalidity,
                        true,
                        false,
                    )?;
                    queued_any = true;
                } else if has_pending_origin_tx(&tx, row.id)? {
                    enqueue_flag_op_tx(
                        &tx,
                        row.account_id,
                        row.id,
                        "set_seen",
                        folder_id,
                        0,
                        None,
                        true,
                        false,
                    )?;
                    queued_any = true;
                }
            }
            // 存在尚未同步到本地的远端未读（典型场景：从未点开过、通过 STATUS 展示未读数的文件夹）时，
            // 入队文件夹级批量已读任务，确保远端服务器上的未读也一并清理。
            if (prev_unread as usize) > rows.len() {
                enqueue_mark_folder_all_seen_tx(&tx, folder_account_id, folder_id, prev_unread)?;
                queued_any = true;
            }
        }
        if folder_uidvalidity.is_some() || !rows.is_empty() {
            recount_folder_tx(&tx, folder_id)?;
        } else {
            // 未同步文件夹的 total 来自远端 STATUS，只清零 unread 保留远端总数显示。
            tx.execute("UPDATE folders SET unread = 0 WHERE id = ?1", [folder_id])?;
        }
        tx.commit()?;
        Ok((rows.len().max(prev_unread as usize), queued_any))
    }

    /// 修改已读状态并在同一事务内持久化回写任务（返回是否入队远端操作）。
    pub fn queue_set_seen(&mut self, id: MessageId, seen: bool) -> Result<bool> {
        self.set_seen_inner(id, seen, true)
    }

    fn set_seen_inner(&mut self, id: MessageId, seen: bool, enqueue_remote: bool) -> Result<bool> {
        let tx = self.write_tx()?;
        let row: Option<(AccountId, FolderId, u32, Option<u32>, bool)> = tx
            .query_row(
                "SELECT account_id, folder_id, uid, uidvalidity, seen != 0 FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((account_id, folder_id, uid, uidvalidity, prev_seen)) = row else {
            return Ok(false);
        };
        if prev_seen != seen {
            tx.execute(
                "UPDATE messages SET seen = ?1 WHERE id = ?2",
                params![i64::from(seen), id],
            )?;
            recount_folder_tx(&tx, folder_id)?;
        }
        let mut queued = false;
        if enqueue_remote && prev_seen != seen {
            if uidvalidity.is_some() {
                enqueue_flag_op_tx(
                    &tx,
                    account_id,
                    id,
                    "set_seen",
                    folder_id,
                    uid,
                    uidvalidity,
                    seen,
                    prev_seen,
                )?;
                queued = true;
            } else if has_pending_origin_tx(&tx, id)? {
                enqueue_flag_op_tx(
                    &tx, account_id, id, "set_seen", folder_id, 0, None, seen, prev_seen,
                )?;
                queued = true;
            }
        }
        tx.commit()?;
        Ok(queued)
    }

    /// 切换星标状态，返回切换后的值。
    pub fn toggle_flagged(&mut self, id: MessageId) -> Result<bool> {
        Ok(self
            .toggle_flagged_inner(id, false)?
            .is_some_and(|(v, _)| v))
    }

    /// 切换星标状态并在同一事务内持久化回写任务，返回 `Some((新状态, 是否入队远端操作))`。
    pub fn queue_toggle_flagged(&mut self, id: MessageId) -> Result<Option<(bool, bool)>> {
        self.toggle_flagged_inner(id, true)
    }

    fn toggle_flagged_inner(
        &mut self,
        id: MessageId,
        enqueue_remote: bool,
    ) -> Result<Option<(bool, bool)>> {
        let tx = self.write_tx()?;
        let row: Option<(AccountId, FolderId, u32, Option<u32>, bool)> = tx
            .query_row(
                "SELECT account_id, folder_id, uid, uidvalidity, flagged != 0 FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((account_id, folder_id, uid, uidvalidity, prev)) = row else {
            return Ok(None);
        };
        let next = !prev;
        tx.execute(
            "UPDATE messages SET flagged = ?1 WHERE id = ?2",
            params![i64::from(next), id],
        )?;
        let mut queued = false;
        if enqueue_remote {
            if uidvalidity.is_some() {
                enqueue_flag_op_tx(
                    &tx,
                    account_id,
                    id,
                    "set_flagged",
                    folder_id,
                    uid,
                    uidvalidity,
                    next,
                    prev,
                )?;
                queued = true;
            } else if has_pending_origin_tx(&tx, id)? {
                enqueue_flag_op_tx(
                    &tx,
                    account_id,
                    id,
                    "set_flagged",
                    folder_id,
                    0,
                    None,
                    next,
                    prev,
                )?;
                queued = true;
            }
        }
        tx.commit()?;
        Ok(Some((next, queued)))
    }

    /// 修改已回复标记（`\Answered`）。
    pub fn set_answered(&mut self, id: MessageId, answered: bool) -> Result<()> {
        let _ = self.set_answered_inner(id, answered, false)?;
        Ok(())
    }

    /// 修改已回复标记并在同一事务内持久化回写任务。
    pub fn queue_set_answered(&mut self, id: MessageId, answered: bool) -> Result<bool> {
        self.set_answered_inner(id, answered, true)
    }

    fn set_answered_inner(
        &mut self,
        id: MessageId,
        answered: bool,
        enqueue_remote: bool,
    ) -> Result<bool> {
        let tx = self.write_tx()?;
        let row: Option<(AccountId, FolderId, u32, Option<u32>, bool)> = tx
            .query_row(
                "SELECT account_id, folder_id, uid, uidvalidity, answered != 0 FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((account_id, folder_id, uid, uidvalidity, prev)) = row else {
            return Ok(false);
        };
        tx.execute(
            "UPDATE messages SET answered = ?1 WHERE id = ?2",
            params![i64::from(answered), id],
        )?;
        let mut queued = false;
        if enqueue_remote {
            if uidvalidity.is_some() {
                enqueue_flag_op_tx(
                    &tx,
                    account_id,
                    id,
                    "set_answered",
                    folder_id,
                    uid,
                    uidvalidity,
                    answered,
                    prev,
                )?;
                queued = true;
            } else if has_pending_origin_tx(&tx, id)? {
                enqueue_flag_op_tx(
                    &tx,
                    account_id,
                    id,
                    "set_answered",
                    folder_id,
                    0,
                    None,
                    answered,
                    prev,
                )?;
                queued = true;
            }
        }
        tx.commit()?;
        Ok(queued)
    }

    /// 删除邮件：不在“已删除”里时移入同账户的“已删除”（使用占位 UID 与 `uidvalidity = NULL`），已在其中则彻底删除。
    pub fn delete_message(&mut self, id: MessageId) -> Result<()> {
        let _ = self.delete_message_inner(id, false)?;
        Ok(())
    }

    /// 删除邮件并在同一 `IMMEDIATE` 事务内写入持久化 `pending_ops`（彻底删除时会保存恢复快照）。
    pub fn queue_delete_message(&mut self, id: MessageId) -> Result<bool> {
        self.delete_message_inner(id, true)
    }

    fn delete_message_inner(&mut self, id: MessageId, enqueue_remote: bool) -> Result<bool> {
        let tx = self.write_tx()?;
        let info: Option<(AccountId, FolderId, u32, Option<u32>)> = tx
            .query_row(
                "SELECT account_id, folder_id, uid, uidvalidity FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((account_id, folder_id, old_uid, old_uv)) = info else {
            return Ok(false);
        };
        let trash: Option<FolderId> = tx
            .query_row(
                "SELECT id FROM folders WHERE account_id = ?1 AND role = ?2 LIMIT 1",
                params![account_id, role_to_str(FolderRole::Trash)],
                |r| r.get(0),
            )
            .optional()?;
        let now = chrono::Utc::now().timestamp();
        let mut queued = false;
        match trash {
            Some(trash_id) if trash_id != folder_id => {
                // 使用 LOCAL_UID_BASE 占位 UID 并清空 uidvalidity，不污染目标文件夹远端 UID 水位。
                let local_uid = alloc_local_placeholder_uid_tx(&tx, trash_id)?;
                tx.execute(
                    "UPDATE messages SET folder_id = ?1, uid = ?2, uidvalidity = NULL WHERE id = ?3",
                    params![trash_id, local_uid, id],
                )?;
                recount_folder_tx(&tx, folder_id)?;
                recount_folder_tx(&tx, trash_id)?;
                if enqueue_remote {
                    if old_uv.is_some() {
                        tx.execute(
                            "INSERT INTO pending_ops
                                (account_id, message_id, op_kind, folder_id, dest_folder_id, uid, uidvalidity, flag_value, created_at)
                             VALUES (?1, ?2, 'delete', ?3, ?4, ?5, ?6, 0, ?7)",
                            params![account_id, id, folder_id, trash_id, old_uid, old_uv, now],
                        )?;
                        queued = true;
                    } else if let Some(reloc) = find_pending_relocation_tx(&tx, id)? {
                        if trash_id == reloc.from_folder {
                            tx.execute("DELETE FROM pending_ops WHERE id = ?1", [reloc.op_id])?;
                            tx.execute(
                                "UPDATE messages SET folder_id = ?1, uid = ?2, uidvalidity = ?3 WHERE id = ?4",
                                params![reloc.from_folder, reloc.uid, reloc.uidvalidity, id],
                            )?;
                            if let Some(uv) = reloc.uidvalidity {
                                backfill_pending_flag_ops_tx(
                                    &tx,
                                    id,
                                    reloc.from_folder,
                                    reloc.uid,
                                    uv,
                                )?;
                            }
                            recount_folder_tx(&tx, reloc.from_folder)?;
                        } else {
                            tx.execute(
                                "UPDATE pending_ops
                                    SET op_kind = 'delete', dest_folder_id = ?1, created_at = ?2, version = version + 1
                                  WHERE id = ?3",
                                params![trash_id, now, reloc.op_id],
                            )?;
                            tx.execute(
                                "UPDATE pending_ops
                                    SET folder_id = ?1
                                  WHERE message_id = ?2 AND uidvalidity IS NULL
                                    AND op_kind IN ('set_seen', 'set_flagged', 'set_answered')",
                                params![trash_id, id],
                            )?;
                            queued = true;
                        }
                    }
                }
            }
            _ => {
                let pending_reloc = if enqueue_remote && old_uv.is_none() {
                    find_pending_relocation_tx(&tx, id)?
                } else {
                    None
                };
                let snapshot_json =
                    if enqueue_remote && (old_uv.is_some() || pending_reloc.is_some()) {
                        load_delete_snapshot_tx(&tx, id, old_uv)
                            .ok()
                            .flatten()
                            .and_then(|mut s| {
                                if let Some(reloc) = pending_reloc {
                                    s.summary.folder_id = reloc.from_folder;
                                    s.summary.uid = reloc.uid;
                                    s.uidvalidity = reloc.uidvalidity;
                                }
                                serde_json::to_string(&s).ok()
                            })
                    } else {
                        None
                    };
                tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
                recount_folder_tx(&tx, folder_id)?;
                if enqueue_remote {
                    if old_uv.is_some() {
                        tx.execute(
                            "INSERT INTO pending_ops
                                (account_id, message_id, op_kind, folder_id, dest_folder_id, uid, uidvalidity, flag_value, snapshot_json, created_at)
                             VALUES (?1, ?2, 'delete', ?3, NULL, ?4, ?5, 0, ?6, ?7)",
                            params![account_id, id, folder_id, old_uid, old_uv, snapshot_json, now],
                        )?;
                        queued = true;
                    } else if let Some(reloc) = pending_reloc {
                        tx.execute(
                            "DELETE FROM pending_ops
                              WHERE message_id = ?1 AND id != ?2
                                AND op_kind IN ('set_seen', 'set_flagged', 'set_answered')",
                            params![id, reloc.op_id],
                        )?;
                        tx.execute(
                            "UPDATE pending_ops
                                SET op_kind = 'delete', message_id = NULL, dest_folder_id = NULL,
                                    snapshot_json = ?1, created_at = ?2, version = version + 1
                              WHERE id = ?3",
                            params![snapshot_json, now, reloc.op_id],
                        )?;
                        queued = true;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(queued)
    }

    /// 将已发送邮件的 IMAP `APPEND` 操作持久化到 `pending_ops`，断线重连后自动重放。
    pub fn queue_append_sent(
        &mut self,
        account_id: AccountId,
        local_message_id: Option<MessageId>,
        message_id_hdr: Option<&str>,
        raw_rfc5322: &[u8],
    ) -> Result<i64> {
        let tx = self.write_tx()?;
        let now = chrono::Utc::now().timestamp();
        tx.execute(
            "INSERT INTO pending_ops
                (account_id, message_id, op_kind, folder_id, dest_folder_id, uid, uidvalidity, flag_value, payload, snapshot_json, created_at)
             VALUES (?1, ?2, 'append_sent', NULL, NULL, 0, NULL, 0, ?3, ?4, ?5)",
            params![account_id, local_message_id, raw_rfc5322, message_id_hdr, now],
        )?;
        let op_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(op_id)
    }

    /// 直接把一条远端回写指令写入 `pending_ops`（供同步引擎兼容直接调用接口，离线也不会丢失）。
    pub fn enqueue_remote_op(
        &mut self,
        account_id: AccountId,
        message_id: Option<MessageId>,
        kind: &PendingOpKind,
    ) -> Result<i64> {
        let tx = self.write_tx()?;
        let now = chrono::Utc::now().timestamp();
        match kind {
            PendingOpKind::SetSeen {
                folder_id,
                uid,
                uidvalidity,
                seen,
                prev_seen,
            } => {
                let uv = uidvalidity.or_else(|| folder_uidvalidity_tx(&tx, *folder_id));
                let snap = serde_json::to_string(&prev_seen).ok();
                tx.execute(
                    "INSERT INTO pending_ops
                        (account_id, message_id, op_kind, folder_id, uid, uidvalidity, flag_value, snapshot_json, created_at)
                     VALUES (?1, ?2, 'set_seen', ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![account_id, message_id, folder_id, uid, uv, i64::from(*seen), snap, now],
                )?;
            }
            PendingOpKind::SetFlagged {
                folder_id,
                uid,
                uidvalidity,
                flagged,
                prev_flagged,
            } => {
                let uv = uidvalidity.or_else(|| folder_uidvalidity_tx(&tx, *folder_id));
                let snap = serde_json::to_string(&prev_flagged).ok();
                tx.execute(
                    "INSERT INTO pending_ops
                        (account_id, message_id, op_kind, folder_id, uid, uidvalidity, flag_value, snapshot_json, created_at)
                     VALUES (?1, ?2, 'set_flagged', ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![account_id, message_id, folder_id, uid, uv, i64::from(*flagged), snap, now],
                )?;
            }
            PendingOpKind::SetAnswered {
                folder_id,
                uid,
                uidvalidity,
                answered,
                prev_answered,
            } => {
                let uv = uidvalidity.or_else(|| folder_uidvalidity_tx(&tx, *folder_id));
                let snap = serde_json::to_string(&prev_answered).ok();
                tx.execute(
                    "INSERT INTO pending_ops
                        (account_id, message_id, op_kind, folder_id, uid, uidvalidity, flag_value, snapshot_json, created_at)
                     VALUES (?1, ?2, 'set_answered', ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![account_id, message_id, folder_id, uid, uv, i64::from(*answered), snap, now],
                )?;
            }
            PendingOpKind::Move {
                from_folder_id,
                dest_folder_id,
                uid,
                uidvalidity,
            } => {
                let uv = uidvalidity.or_else(|| folder_uidvalidity_tx(&tx, *from_folder_id));
                tx.execute(
                    "INSERT INTO pending_ops
                        (account_id, message_id, op_kind, folder_id, dest_folder_id, uid, uidvalidity, flag_value, created_at)
                     VALUES (?1, ?2, 'move', ?3, ?4, ?5, ?6, 0, ?7)",
                    params![account_id, message_id, from_folder_id, dest_folder_id, uid, uv, now],
                )?;
            }
            PendingOpKind::Delete {
                folder_id,
                dest_trash_id,
                uid,
                uidvalidity,
            } => {
                let uv = uidvalidity.or_else(|| folder_uidvalidity_tx(&tx, *folder_id));
                tx.execute(
                    "INSERT INTO pending_ops
                        (account_id, message_id, op_kind, folder_id, dest_folder_id, uid, uidvalidity, flag_value, created_at)
                     VALUES (?1, ?2, 'delete', ?3, ?4, ?5, ?6, 0, ?7)",
                    params![account_id, message_id, folder_id, dest_trash_id, uid, uv, now],
                )?;
            }
            PendingOpKind::AppendSent {
                raw_rfc5322,
                message_id_hdr,
            } => {
                tx.execute(
                    "INSERT INTO pending_ops
                        (account_id, message_id, op_kind, payload, snapshot_json, created_at)
                     VALUES (?1, ?2, 'append_sent', ?3, ?4, ?5)",
                    params![account_id, message_id, raw_rfc5322, message_id_hdr, now],
                )?;
            }
            PendingOpKind::MarkFolderAllSeen {
                folder_id,
                prev_unread,
            } => {
                let op_id =
                    enqueue_mark_folder_all_seen_tx(&tx, account_id, *folder_id, *prev_unread)?;
                tx.commit()?;
                return Ok(op_id);
            }
        }
        let op_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(op_id)
    }

    /// 按入队顺序读取账户全部未完成的持久化回写指令。
    pub fn list_pending_ops(&self, account_id: AccountId) -> Result<Vec<PendingOp>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, version, account_id, message_id, op_kind, folder_id, dest_folder_id,
                    uid, uidvalidity, flag_value, payload, snapshot_json
               FROM pending_ops
              WHERE account_id = ?1
              ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([account_id], |r| {
                let id: i64 = r.get(0)?;
                let version: i64 = r.get(1)?;
                let account_id: AccountId = r.get(2)?;
                let message_id: Option<MessageId> = r.get(3)?;
                let op_kind: String = r.get(4)?;
                let folder_id: Option<FolderId> = r.get(5)?;
                let dest_folder_id: Option<FolderId> = r.get(6)?;
                let uid: u32 = r.get(7)?;
                let uidvalidity: Option<u32> = r.get(8)?;
                let flag_value: bool = r.get::<_, i64>(9)? != 0;
                let payload: Option<Vec<u8>> = r.get(10)?;
                let snapshot_json: Option<String> = r.get(11)?;
                Ok((
                    id,
                    version,
                    account_id,
                    message_id,
                    op_kind,
                    folder_id,
                    dest_folder_id,
                    uid,
                    uidvalidity,
                    flag_value,
                    payload,
                    snapshot_json,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut ops = Vec::with_capacity(rows.len());
        for (
            id,
            version,
            account_id,
            message_id,
            op_kind,
            folder_id,
            dest_folder_id,
            uid,
            uidvalidity,
            flag_value,
            payload,
            snapshot_json,
        ) in rows
        {
            let kind = match op_kind.as_str() {
                "set_seen" => PendingOpKind::SetSeen {
                    folder_id: folder_id.unwrap_or(0),
                    uid,
                    uidvalidity,
                    seen: flag_value,
                    prev_seen: snapshot_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<bool>(s).ok())
                        .unwrap_or(!flag_value),
                },
                "set_flagged" => PendingOpKind::SetFlagged {
                    folder_id: folder_id.unwrap_or(0),
                    uid,
                    uidvalidity,
                    flagged: flag_value,
                    prev_flagged: snapshot_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<bool>(s).ok())
                        .unwrap_or(!flag_value),
                },
                "set_answered" => PendingOpKind::SetAnswered {
                    folder_id: folder_id.unwrap_or(0),
                    uid,
                    uidvalidity,
                    answered: flag_value,
                    prev_answered: snapshot_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<bool>(s).ok())
                        .unwrap_or(!flag_value),
                },
                "move" => PendingOpKind::Move {
                    from_folder_id: folder_id.unwrap_or(0),
                    dest_folder_id: dest_folder_id.unwrap_or(0),
                    uid,
                    uidvalidity,
                },
                "delete" => PendingOpKind::Delete {
                    folder_id: folder_id.unwrap_or(0),
                    dest_trash_id: dest_folder_id,
                    uid,
                    uidvalidity,
                },
                "append_sent" => PendingOpKind::AppendSent {
                    raw_rfc5322: payload.unwrap_or_default(),
                    message_id_hdr: snapshot_json.clone(),
                },
                "mark_folder_all_seen" => PendingOpKind::MarkFolderAllSeen {
                    folder_id: folder_id.unwrap_or(0),
                    prev_unread: snapshot_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<u32>(s).ok())
                        .unwrap_or(0),
                },
                _ => continue,
            };
            ops.push(PendingOp {
                id,
                version,
                account_id,
                message_id,
                kind,
                snapshot_json,
            });
        }
        Ok(ops)
    }

    /// 当一条待回写标记操作在入队时对应的是尚未绑定远端 UID 的占位行（`uidvalidity IS NULL`），
    /// 在执行前尝试重新读取已经被前序 `Move` / 同步绑定好的 `(folder_id, uid, uidvalidity)`。
    pub fn resolve_pending_op_target(
        &self,
        op_id: i64,
    ) -> Result<Option<(FolderId, u32, Option<u32>)>> {
        struct PendingOpTargetRow {
            folder_id: Option<FolderId>,
            uid: u32,
            uidvalidity: Option<u32>,
            message_id: Option<MessageId>,
        }
        let row = self
            .conn
            .query_row(
                "SELECT folder_id, uid, uidvalidity, message_id FROM pending_ops WHERE id = ?1",
                [op_id],
                |r| {
                    Ok(PendingOpTargetRow {
                        folder_id: r.get(0)?,
                        uid: r.get(1)?,
                        uidvalidity: r.get(2)?,
                        message_id: r.get(3)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(None);
        };
        if let (Some(fid), Some(uv)) = (row.folder_id, row.uidvalidity)
            && row.uid > 0
        {
            return Ok(Some((fid, row.uid, Some(uv))));
        }
        if let Some(mid) = row.message_id
            && let Some((fid, uid, uv)) = self
                .conn
                .query_row(
                    "SELECT folder_id, uid, uidvalidity FROM messages WHERE id = ?1",
                    [mid],
                    |r| {
                        Ok((
                            r.get::<_, FolderId>(0)?,
                            r.get::<_, u32>(1)?,
                            r.get::<_, Option<u32>>(2)?,
                        ))
                    },
                )
                .optional()?
            && uv.is_some()
            && uid > 0
        {
            return Ok(Some((fid, uid, uv)));
        }
        Ok(None)
    }

    /// 清理文件夹内已没有任何挂起 `pending_ops` 引用且非本地草稿的孤立幽灵占位行。
    pub fn cleanup_orphaned_placeholders(&mut self, folder_id: FolderId) -> Result<usize> {
        let tx = self.write_tx()?;
        let removed = tx.execute(
            "DELETE FROM messages
              WHERE folder_id = ?1
                AND uidvalidity IS NULL
                AND draft = 0
                AND NOT EXISTS (
                    SELECT 1 FROM pending_ops p WHERE p.message_id = messages.id
                )",
            [folder_id],
        )?;
        if removed > 0 {
            recount_folder_tx(&tx, folder_id)?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// 标记一条待办回写操作已完成并从持久化队列移除（按乐观版本号 `expected_version` 校验）。
    ///
    /// 若在同步线程执行该操作期间，界面把同一行合并改写成了更高版本（例如用户从已读又改回未读），
    /// 则不会删除该行并返回 `Ok(false)`，确保最新状态留在队列中由下一轮继续回写。
    pub fn complete_pending_op(&mut self, op_id: i64, expected_version: i64) -> Result<bool> {
        let tx = self.write_tx()?;
        let affected = tx.execute(
            "DELETE FROM pending_ops WHERE id = ?1 AND version = ?2",
            params![op_id, expected_version],
        )?;
        tx.commit()?;
        Ok(affected > 0)
    }

    /// 用服务器 `COPYUID` / `APPENDUID` 返回的真实 `(uid, uidvalidity)` 就地回填占位行，并按版本号清除待办操作。
    pub fn bind_remote_uid_and_complete_op(
        &mut self,
        op_id: i64,
        expected_version: i64,
        message_id: Option<MessageId>,
        dest_folder_id: FolderId,
        dest_uid: u32,
        dest_uidvalidity: u32,
    ) -> Result<bool> {
        let tx = self.write_tx()?;
        if let Some(mid) = message_id {
            bind_remote_uid_tx(&tx, mid, dest_folder_id, dest_uid, dest_uidvalidity)?;
        }
        let affected = tx.execute(
            "DELETE FROM pending_ops WHERE id = ?1 AND version = ?2",
            params![op_id, expected_version],
        )?;
        recount_folder_tx(&tx, dest_folder_id)?;
        tx.commit()?;
        Ok(affected > 0)
    }

    /// 当远端回写确定失败（服务器返回 `NO`/`BAD` 或 `UIDVALIDITY` 失配）时，回滚本地乐观修改并删除该待办记录。
    /// 若该行在执行期间已被新操作更新到更高版本，则放弃回滚并保留新版本等待重试。
    /// 返回需要界面刷新的文件夹 id。
    pub fn rollback_pending_op(
        &mut self,
        op_id: i64,
        expected_version: i64,
    ) -> Result<Option<FolderId>> {
        struct PendingOpRollbackRow {
            version: i64,
            message_id: Option<MessageId>,
            op_kind: String,
            folder_id: Option<FolderId>,
            dest_folder_id: Option<FolderId>,
            old_uid: u32,
            old_uv: Option<u32>,
            flag_value: bool,
            snapshot_json: Option<String>,
        }

        let tx = self.write_tx()?;
        let row = tx
            .query_row(
                "SELECT version, message_id, op_kind, folder_id, dest_folder_id, uid, uidvalidity, flag_value, snapshot_json
                   FROM pending_ops
                  WHERE id = ?1",
                [op_id],
                |r| {
                    Ok(PendingOpRollbackRow {
                        version: r.get(0)?,
                        message_id: r.get(1)?,
                        op_kind: r.get(2)?,
                        folder_id: r.get(3)?,
                        dest_folder_id: r.get(4)?,
                        old_uid: r.get(5)?,
                        old_uv: r.get(6)?,
                        flag_value: r.get::<_, i64>(7)? != 0,
                        snapshot_json: r.get(8)?,
                    })
                },
            )
            .optional()?;
        let Some(PendingOpRollbackRow {
            version,
            message_id,
            op_kind,
            folder_id,
            dest_folder_id,
            old_uid,
            old_uv,
            flag_value,
            snapshot_json,
        }) = row
        else {
            return Ok(None);
        };
        if version != expected_version {
            return Ok(None);
        }

        let mut affected_folder = folder_id;
        match op_kind.as_str() {
            "set_seen" => {
                if let Some(mid) = message_id {
                    let prev_seen = snapshot_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<bool>(s).ok())
                        .unwrap_or(!flag_value);
                    tx.execute(
                        "UPDATE messages SET seen = ?1 WHERE id = ?2",
                        params![i64::from(prev_seen), mid],
                    )?;
                    if let Some(fid) = folder_id {
                        recount_folder_tx(&tx, fid)?;
                    }
                }
            }
            "set_flagged" => {
                if let Some(mid) = message_id {
                    let prev = snapshot_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<bool>(s).ok())
                        .unwrap_or(!flag_value);
                    tx.execute(
                        "UPDATE messages SET flagged = ?1 WHERE id = ?2",
                        params![i64::from(prev), mid],
                    )?;
                }
            }
            "set_answered" => {
                if let Some(mid) = message_id {
                    let prev = snapshot_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<bool>(s).ok())
                        .unwrap_or(!flag_value);
                    tx.execute(
                        "UPDATE messages SET answered = ?1 WHERE id = ?2",
                        params![i64::from(prev), mid],
                    )?;
                }
            }
            "move" => {
                if let (Some(mid), Some(from_fid)) = (message_id, folder_id) {
                    let conflict: Option<MessageId> = tx
                        .query_row(
                            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2 AND id != ?3",
                            params![from_fid, old_uid, mid],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if conflict.is_none() {
                        tx.execute(
                            "UPDATE messages SET folder_id = ?1, uid = ?2, uidvalidity = ?3 WHERE id = ?4",
                            params![from_fid, old_uid, old_uv, mid],
                        )?;
                    }
                    recount_folder_tx(&tx, from_fid)?;
                    if let Some(dfid) = dest_folder_id {
                        recount_folder_tx(&tx, dfid)?;
                    }
                }
            }
            "delete" => {
                if let (Some(mid), Some(from_fid), Some(trash_fid)) =
                    (message_id, folder_id, dest_folder_id)
                {
                    let conflict: Option<MessageId> = tx
                        .query_row(
                            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2 AND id != ?3",
                            params![from_fid, old_uid, mid],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if conflict.is_none() {
                        tx.execute(
                            "UPDATE messages SET folder_id = ?1, uid = ?2, uidvalidity = ?3 WHERE id = ?4",
                            params![from_fid, old_uid, old_uv, mid],
                        )?;
                    }
                    recount_folder_tx(&tx, from_fid)?;
                    recount_folder_tx(&tx, trash_fid)?;
                } else if let Some(json) = snapshot_json.as_deref()
                    && let Ok(snap) = serde_json::from_str::<DeletedMessageSnapshot>(json)
                    // 服务器重置过编号、这个 UID 已经是另一封邮件时不恢复：原邮件会随同步以新编号回来。
                    && !uid_taken_by_newer_tx(&tx, &snap)?
                {
                    let (restored_id, _) = upsert_message_tx(&tx, &snap.summary, snap.uidvalidity)?;
                    if let Some(body) = snap.body {
                        let att_json = serde_json::to_string(&body.attachments)?;
                        let searchable =
                            extract_searchable_body(body.text.as_deref(), body.html.as_deref());
                        let searchable_atts = extract_searchable_attachments(&body.attachments);
                        save_body_inner_tx(&tx, restored_id, &body, &att_json)?;
                        sync_fts_row_with_body_tx(
                            &tx,
                            restored_id,
                            Some(&searchable),
                            Some(&searchable_atts),
                        )?;
                    }
                    recount_folder_tx(&tx, snap.summary.folder_id)?;
                    affected_folder = Some(snap.summary.folder_id);
                }
            }
            "mark_folder_all_seen" => {
                if let Some(fid) = folder_id {
                    let prev_unread = snapshot_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<u32>(s).ok())
                        .unwrap_or(0);
                    let uv: Option<u32> = tx
                        .query_row(
                            "SELECT uidvalidity FROM folders WHERE id = ?1",
                            [fid],
                            |r| r.get(0),
                        )
                        .optional()?
                        .flatten();
                    if uv.is_none() {
                        tx.execute(
                            "UPDATE folders SET unread = ?1 WHERE id = ?2",
                            params![prev_unread, fid],
                        )?;
                    } else {
                        recount_folder_tx(&tx, fid)?;
                    }
                    affected_folder = Some(fid);
                }
            }
            _ => {}
        }

        tx.execute(
            "DELETE FROM pending_ops WHERE id = ?1 AND version = ?2",
            params![op_id, expected_version],
        )?;
        tx.commit()?;
        Ok(affected_folder)
    }

    /// 为指定文件夹取下一个尚未使用的新本地 UID（本地模拟或草稿用）。
    pub fn next_local_uid(&self, folder_id: FolderId) -> Result<u32> {
        let next: u32 = self.conn.query_row(
            "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages WHERE folder_id = ?1",
            [folder_id],
            |r| r.get(0),
        )?;
        Ok(next)
    }

    // -----------------------------------------------------------------------
    // 附件二进制内容与内嵌 cid: 资源
    // -----------------------------------------------------------------------

    /// 保存某封邮件的全部附件与内嵌资源字节（覆盖旧记录；超限超大附件跳过 BLOB 落库）。
    pub fn save_attachments(
        &mut self,
        message_id: MessageId,
        items: &[AttachmentData],
    ) -> Result<()> {
        let tx = self.write_tx()?;
        save_attachments_inner_tx(&tx, message_id, items)?;
        tx.commit()?;
        Ok(())
    }

    /// 读取单个附件的完整字节内容（另存为用）。
    pub fn attachment_data(
        &self,
        message_id: MessageId,
        index: usize,
    ) -> Result<Option<AttachmentData>> {
        self.conn
            .query_row(
                "SELECT idx, filename, mime_type, content_id, inline, data
                   FROM message_attachments
                  WHERE message_id = ?1 AND idx = ?2",
                params![message_id, index as i64],
                |r| {
                    Ok(AttachmentData {
                        index: r.get::<_, i64>(0)? as usize,
                        filename: r.get(1)?,
                        mime_type: r.get(2)?,
                        content_id: r.get(3)?,
                        inline: r.get::<_, i64>(4)? != 0,
                        data: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// 本地存有数据的附件序号（不读附件内容）。超过缓存上限的附件没有落库，不在其中。
    pub fn stored_attachment_indexes(&self, message_id: MessageId) -> Result<Vec<usize>> {
        let mut stmt = self.conn.prepare(
            "SELECT idx FROM message_attachments WHERE message_id = ?1 ORDER BY idx ASC",
        )?;
        let rows = stmt
            .query_map([message_id], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().map(|i| i as usize).collect())
    }

    /// 读取某封邮件所有带 `Content-ID` 的内嵌资源，交给 Blitz 解析 `cid:` URL。
    pub fn inline_resources(&self, message_id: MessageId) -> Result<Vec<(String, Vec<u8>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT content_id, data
               FROM message_attachments
              WHERE message_id = ?1 AND content_id IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([message_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // 远程图片信任发件人列表
    // -----------------------------------------------------------------------

    /// 发件人是否已被用户允许自动加载远程图片（不区分大小写）。
    pub fn is_sender_trusted(&self, email: &str) -> Result<bool> {
        let normalized = normalize_email(email);
        if normalized.is_empty() {
            return Ok(false);
        }
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM trusted_senders WHERE email = ?1",
                [normalized],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    /// 将发件人加入或移出远程图片信任列表。
    pub fn set_sender_trusted(&mut self, email: &str, trusted: bool) -> Result<()> {
        let normalized = normalize_email(email);
        if normalized.is_empty() {
            return Ok(());
        }
        if trusted {
            let now = chrono::Utc::now().timestamp();
            self.conn.execute(
                "INSERT OR REPLACE INTO trusted_senders (email, created_at) VALUES (?1, ?2)",
                params![normalized, now],
            )?;
        } else {
            self.conn
                .execute("DELETE FROM trusted_senders WHERE email = ?1", [normalized])?;
        }
        Ok(())
    }

    /// 列出所有已信任远程图片的发件人地址。
    pub fn trusted_senders(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT email FROM trusted_senders ORDER BY created_at DESC, email ASC")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 聚合历史往来联系人（按邮箱去重，优先保留有姓名的记录，最近往来排前），用于写信自动补全。
    pub fn known_contacts(&self, limit: usize) -> Result<Vec<Address>> {
        let mut stmt = self.conn.prepare(
            "SELECT from_name, from_email, to_json, cc_json
               FROM messages
              ORDER BY date DESC, id DESC
              LIMIT 500",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;

        let mut out: Vec<Address> = Vec::new();
        let mut index_by_email: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let push = |out: &mut Vec<Address>,
                    index_by_email: &mut std::collections::HashMap<String, usize>,
                    name: Option<String>,
                    email: String| {
            let trimmed = email.trim();
            if trimmed.is_empty() || !trimmed.contains('@') {
                return;
            }
            let key = trimmed.to_ascii_lowercase();
            let clean_name = name
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(trimmed));
            if let Some(&idx) = index_by_email.get(&key) {
                if out[idx].name.is_none() && clean_name.is_some() {
                    out[idx].name = clean_name;
                }
                return;
            }
            if out.len() >= limit {
                return;
            }
            index_by_email.insert(key, out.len());
            out.push(Address {
                name: clean_name,
                email: trimmed.to_owned(),
            });
        };

        for row in rows {
            let (from_name, from_email, to_json, cc_json) = row?;
            if let Some(email) = from_email {
                push(&mut out, &mut index_by_email, from_name, email);
            }
            if let Ok(to_addrs) = serde_json::from_str::<Vec<Address>>(&to_json) {
                for a in to_addrs {
                    push(&mut out, &mut index_by_email, a.name, a.email);
                }
            }
            if let Ok(cc_addrs) = serde_json::from_str::<Vec<Address>>(&cc_json) {
                for a in cc_addrs {
                    push(&mut out, &mut index_by_email, a.name, a.email);
                }
            }
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // 草稿保存 / 加载与已发送落盘
    // -----------------------------------------------------------------------

    /// 保存或更新一封草稿到账户的“草稿箱”，返回草稿的 `MessageId`。
    pub fn save_draft(&mut self, draft: &SavedDraft) -> Result<MessageId> {
        self.save_draft_with(draft, DraftAttachments::Replace)
    }

    /// 更新一封已有的草稿，但**保留**已存的附件，不把附件数据重新写一遍（`draft.attachments` 不用）。
    ///
    /// 给写信时的自动保存用：附件没变时，每次停顿都把几十 MB 的附件删了重写既慢又磨损存储。
    /// `draft.message_id` 必须是 `draft.account_id` 草稿箱里已有的草稿（换了发件账户、草稿已删除时报错，改用 [`Self::save_draft`]）。
    pub fn save_draft_keep_attachments(&mut self, draft: &SavedDraft) -> Result<MessageId> {
        self.save_draft_with(draft, DraftAttachments::Keep)
    }

    fn save_draft_with(&mut self, draft: &SavedDraft, mode: DraftAttachments) -> Result<MessageId> {
        let account = self
            .account(draft.account_id)?
            .ok_or_else(|| anyhow!("草稿所属账户不存在（id={}）", draft.account_id))?;
        let drafts_folder =
            self.ensure_role_folder(draft.account_id, FolderRole::Drafts, "Drafts")?;

        let to_addrs = parse_recipient_input(&draft.to).unwrap_or_default();
        let cc_addrs = parse_recipient_input(&draft.cc).unwrap_or_default();
        let to_json = serde_json::to_string(&to_addrs)?;
        let cc_json = serde_json::to_string(&cc_addrs)?;
        let now = chrono::Utc::now().timestamp();

        let attachments_meta: Vec<Attachment> = match mode {
            DraftAttachments::Replace => draft
                .attachments
                .iter()
                .enumerate()
                .map(|(i, a)| Attachment {
                    index: i,
                    filename: a.filename.clone(),
                    mime_type: a.mime_type.clone(),
                    size: a.data.len(),
                    content_id: a.content_id.clone(),
                    inline: a.inline || a.content_id.is_some(),
                })
                .collect(),
            // 已存附件的清单（文件名、大小）在正文行里；草稿是否存在在下面的事务里核对
            DraftAttachments::Keep => {
                let id = draft
                    .message_id
                    .ok_or_else(|| anyhow!("还没有保存过的草稿不能只更新文字"))?;
                self.body(id)?
                    .map(|body| body.attachments)
                    .unwrap_or_default()
            }
        };
        let body = MessageBody {
            text: Some(draft.body.clone()),
            html: draft.body_html.clone(),
            attachments: attachments_meta,
        };
        let preview = build_preview(&body);
        let attachments_json = serde_json::to_string(&body.attachments)?;
        let total_size = (draft.body.len() + body.attachments.iter().map(|a| a.size).sum::<usize>())
            .min(u32::MAX as usize) as u32;

        let searchable_body = extract_searchable_body(body.text.as_deref(), body.html.as_deref());
        let tx = self.write_tx()?;
        let existing_id = if let Some(id) = draft.message_id {
            let found: Option<(AccountId, FolderId)> = tx
                .query_row(
                    "SELECT account_id, folder_id FROM messages WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match found {
                Some((acc_id, fid)) if acc_id == draft.account_id && fid == drafts_folder => {
                    Some(id)
                }
                Some(_) if mode == DraftAttachments::Keep => {
                    bail!("草稿已不在这个账户的草稿箱里，不能只更新文字")
                }
                Some((_, old_fid)) => {
                    // 切换了发件账户时，删掉旧草稿并在新账户草稿箱重建。
                    tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
                    recount_folder_tx(&tx, old_fid)?;
                    None
                }
                None if mode == DraftAttachments::Keep => {
                    bail!("草稿已不存在（id={id}），不能只更新文字")
                }
                None => None,
            }
        } else {
            None
        };

        let msg_id = if let Some(id) = existing_id {
            tx.execute(
                "UPDATE messages
                    SET subject = ?1, from_name = ?2, from_email = ?3,
                        to_json = ?4, cc_json = ?5, date = ?6, preview = ?7,
                        seen = 1, draft = 1, has_attachments = ?8, size = ?9
                  WHERE id = ?10",
                params![
                    draft.subject,
                    account.display_name,
                    account.email,
                    to_json,
                    cc_json,
                    now,
                    preview,
                    i64::from(!body.attachments.is_empty()),
                    total_size,
                    id,
                ],
            )?;
            id
        } else {
            let uid: u32 = tx.query_row(
                "SELECT MAX(COALESCE(MAX(uid), 0) + 1, ?2) FROM messages WHERE folder_id = ?1",
                params![drafts_folder, LOCAL_UID_BASE],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO messages (
                    account_id, folder_id, uid, uidvalidity, message_id,
                    subject, from_name, from_email, to_json, cc_json,
                    date, preview, seen, flagged, answered, draft,
                    has_attachments, size
                ) VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, 0, 0, 1, ?11, ?12)",
                params![
                    draft.account_id,
                    drafts_folder,
                    uid,
                    draft.subject,
                    account.display_name,
                    account.email,
                    to_json,
                    cc_json,
                    now,
                    preview,
                    i64::from(!body.attachments.is_empty()),
                    total_size,
                ],
            )?;
            tx.last_insert_rowid()
        };

        tx.execute(
            "INSERT INTO message_bodies (message_id, text, html, attachments_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(message_id) DO UPDATE SET
                text = excluded.text,
                html = excluded.html,
                attachments_json = excluded.attachments_json",
            params![msg_id, draft.body, draft.body_html, attachments_json],
        )?;

        if mode == DraftAttachments::Replace {
            tx.execute(
                "DELETE FROM message_attachments WHERE message_id = ?1",
                [msg_id],
            )?;
            for (i, att) in draft.attachments.iter().enumerate() {
                let is_inline = att.inline || att.content_id.is_some();
                tx.execute(
                    "INSERT INTO message_attachments
                        (message_id, idx, filename, mime_type, content_id, inline, data)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        msg_id,
                        i as i64,
                        att.filename,
                        att.mime_type,
                        att.content_id,
                        i64::from(is_inline),
                        att.data,
                    ],
                )?;
            }
        }

        let compose_fmt = compose_format_to_str(draft.compose_format);
        tx.execute(
            "INSERT INTO draft_meta
                (message_id, to_raw, cc_raw, bcc_raw, in_reply_to, references_header, reply_to_message, compose_format)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(message_id) DO UPDATE SET
                to_raw = excluded.to_raw,
                cc_raw = excluded.cc_raw,
                bcc_raw = excluded.bcc_raw,
                in_reply_to = excluded.in_reply_to,
                references_header = excluded.references_header,
                reply_to_message = excluded.reply_to_message,
                compose_format = excluded.compose_format",
            params![
                msg_id,
                draft.to,
                draft.cc,
                draft.bcc,
                draft.in_reply_to,
                draft.references,
                draft.reply_to_message,
                compose_fmt,
            ],
        )?;

        let searchable_atts = body
            .attachments
            .iter()
            .map(|a| a.filename.trim())
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        sync_fts_row_with_body_tx(&tx, msg_id, Some(&searchable_body), Some(&searchable_atts))?;
        recount_folder_tx(&tx, drafts_folder)?;
        tx.commit()?;
        Ok(msg_id)
    }

    /// 从草稿箱读取一封草稿（若来自 IMAP 同步且无 `draft_meta`，自动从邮件摘要与正文回填）。
    pub fn load_draft(&self, message_id: MessageId) -> Result<Option<SavedDraft>> {
        let Some(msg) = self.message(message_id)? else {
            return Ok(None);
        };
        let body = self.body(message_id)?.unwrap_or_default();
        struct DraftMetaRow {
            to_raw: String,
            cc_raw: String,
            bcc_raw: String,
            in_reply_to: Option<String>,
            references: Option<String>,
            reply_to_message: Option<MessageId>,
            compose_format: ComposeFormat,
        }
        let meta: Option<DraftMetaRow> = self
            .conn
            .query_row(
                "SELECT to_raw, cc_raw, bcc_raw, in_reply_to, references_header, reply_to_message, compose_format
                       FROM draft_meta
                      WHERE message_id = ?1",
                [message_id],
                |r| {
                    let fmt_raw: String = r.get(6)?;
                    Ok(DraftMetaRow {
                        to_raw: r.get(0)?,
                        cc_raw: r.get(1)?,
                        bcc_raw: r.get(2)?,
                        in_reply_to: r.get(3)?,
                        references: r.get(4)?,
                        reply_to_message: r.get(5)?,
                        compose_format: str_to_compose_format(&fmt_raw),
                    })
                },
            )
            .optional()?;

        let (to, cc, bcc, in_reply_to, references, reply_to_message, compose_format) = match meta {
            Some(m) => (
                m.to_raw,
                m.cc_raw,
                m.bcc_raw,
                m.in_reply_to,
                m.references,
                m.reply_to_message,
                m.compose_format,
            ),
            None => (
                msg.to
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                msg.cc
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                String::new(),
                None,
                None,
                None,
                ComposeFormat::Plain,
            ),
        };

        let mut stmt = self.conn.prepare(
            "SELECT idx, filename, mime_type, content_id, inline, data
               FROM message_attachments
              WHERE message_id = ?1
              ORDER BY idx ASC",
        )?;
        let attachments = stmt
            .query_map([message_id], |r| {
                Ok(AttachmentData {
                    index: r.get::<_, i64>(0)? as usize,
                    filename: r.get(1)?,
                    mime_type: r.get(2)?,
                    content_id: r.get(3)?,
                    inline: r.get::<_, i64>(4)? != 0,
                    data: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok(Some(SavedDraft {
            message_id: Some(message_id),
            account_id: msg.account_id,
            to,
            cc,
            bcc,
            subject: msg.subject,
            body: body.text.unwrap_or_default(),
            body_html: body.html,
            compose_format,
            in_reply_to,
            references,
            reply_to_message,
            attachments,
        }))
    }

    /// 彻底删除一封草稿（发出后或丢弃时调用）。
    pub fn delete_draft(&mut self, message_id: MessageId) -> Result<()> {
        let tx = self.write_tx()?;
        let folder: Option<FolderId> = tx
            .query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                [message_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(fid) = folder {
            tx.execute("DELETE FROM messages WHERE id = ?1", [message_id])?;
            recount_folder_tx(&tx, fid)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 发信成功后立刻写入本地“已发送”文件夹（单事务含摘要、正文与附件），让用户即时可见。
    pub fn record_sent_message(
        &mut self,
        account_id: AccountId,
        outgoing: &OutgoingMessage,
        message_id_hdr: &str,
    ) -> Result<MessageId> {
        let sent_folder = self.ensure_role_folder(account_id, FolderRole::Sent, "Sent")?;
        let attachments_meta: Vec<Attachment> = outgoing
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| Attachment {
                index: i,
                filename: a.filename.clone(),
                mime_type: a.mime_type.clone(),
                size: a.data.len(),
                content_id: a.content_id.clone(),
                inline: a.content_id.is_some(),
            })
            .collect();
        let body = MessageBody {
            text: Some(outgoing.body_text.clone()),
            html: outgoing.body_html.clone(),
            attachments: attachments_meta,
        };
        let preview = build_preview(&body);
        let searchable_body = extract_searchable_body(body.text.as_deref(), body.html.as_deref());
        let attachments_json = serde_json::to_string(&body.attachments)?;
        let size = (outgoing.body_text.len()
            + outgoing
                .attachments
                .iter()
                .map(|a| a.data.len())
                .sum::<usize>()) as u32;
        let att_data: Vec<AttachmentData> = outgoing
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| AttachmentData {
                index: i,
                filename: a.filename.clone(),
                mime_type: a.mime_type.clone(),
                content_id: a.content_id.clone(),
                inline: a.content_id.is_some(),
                data: a.data.clone(),
            })
            .collect();

        let tx = self.write_tx()?;
        let uid = alloc_local_placeholder_uid_tx(&tx, sent_folder)?;
        let summary = MessageSummary {
            id: 0,
            account_id,
            folder_id: sent_folder,
            uid,
            message_id: Some(message_id_hdr.to_owned()),
            subject: outgoing.subject.clone(),
            from: Some(outgoing.from.clone()),
            reply_to: Vec::new(),
            to: outgoing.to.clone(),
            cc: outgoing.cc.clone(),
            date: chrono::Utc::now().timestamp(),
            preview,
            flags: Flags {
                seen: true,
                ..Flags::default()
            },
            has_attachments: outgoing.attachments.iter().any(|a| a.content_id.is_none()),
            size,
            in_reply_to: outgoing.in_reply_to.clone(),
            references: outgoing.references.clone(),
            sender_auth_aligned: true,
            sender_auth_failed: false,
        };
        let (id, _) = upsert_message_tx(&tx, &summary, None)?;
        if !outgoing.bcc.is_empty() {
            // 密送不写进邮件头，只能在本地记下，「复制到写信」时才能带上。
            tx.execute(
                "UPDATE messages SET bcc_json = ?1 WHERE id = ?2",
                params![serde_json::to_string(&outgoing.bcc)?, id],
            )?;
        }
        save_body_inner_tx(&tx, id, &body, &attachments_json)?;
        if !att_data.is_empty() {
            save_attachments_inner_tx(&tx, id, &att_data)?;
        }
        let searchable_atts = extract_searchable_attachments(&body.attachments);
        sync_fts_row_with_body_tx(&tx, id, Some(&searchable_body), Some(&searchable_atts))?;
        recount_folder_tx(&tx, sent_folder)?;
        tx.commit()?;
        Ok(id)
    }

    /// 本地创建一个新文件夹（演示模式即时生效，真实模式由调用方同步发起 IMAP `CREATE`）。
    pub fn create_folder(
        &mut self,
        account_id: AccountId,
        path: &str,
        delimiter: Option<char>,
        role: FolderRole,
    ) -> Result<Folder> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("文件夹名称不能为空"));
        }
        let exists: Option<FolderId> = self
            .conn
            .query_row(
                "SELECT id FROM folders WHERE account_id = ?1 AND path = ?2",
                params![account_id, trimmed],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Err(anyhow!("文件夹「{trimmed}」已存在"));
        }
        let folder = Folder {
            id: 0,
            account_id,
            path: trimmed.to_owned(),
            delimiter: delimiter.or(Some('/')),
            role,
            selectable: true,
            unread: 0,
            total: 0,
        };
        let (id, _) = self.upsert_folder(&folder, None, None)?;
        self.folder(id)?
            .ok_or_else(|| anyhow!("创建文件夹后读取失败"))
    }

    /// 本地重命名自定义文件夹，并级联更新其所有子文件夹的路径前缀。
    pub fn rename_folder(&mut self, folder_id: FolderId, new_path: &str) -> Result<Folder> {
        let trimmed = new_path.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("新文件夹名称不能为空"));
        }
        let tx = self.write_tx()?;
        let row: Option<(AccountId, String, Option<String>, String)> = tx
            .query_row(
                "SELECT account_id, path, delimiter, role FROM folders WHERE id = ?1",
                [folder_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((account_id, old_path, delim, role_str)) = row else {
            return Err(anyhow!("文件夹不存在"));
        };
        let role = str_to_role(&role_str);
        if role.is_protected_system() {
            return Err(anyhow!("系统文件夹不可重命名"));
        }
        if old_path == trimmed {
            tx.commit()?;
            return self
                .folder(folder_id)?
                .ok_or_else(|| anyhow!("文件夹不存在"));
        }
        let conflict: Option<FolderId> = tx
            .query_row(
                "SELECT id FROM folders WHERE account_id = ?1 AND path = ?2 AND id != ?3",
                params![account_id, trimmed, folder_id],
                |r| r.get(0),
            )
            .optional()?;
        if conflict.is_some() {
            return Err(anyhow!("目标文件夹名称「{trimmed}」已存在"));
        }
        tx.execute(
            "UPDATE folders SET path = ?1 WHERE id = ?2",
            params![trimmed, folder_id],
        )?;
        let sep = delim.as_deref().unwrap_or("/");
        let prefix = format!("{old_path}{sep}");
        let children: Vec<(FolderId, String)> = {
            let mut stmt =
                tx.prepare("SELECT id, path FROM folders WHERE account_id = ?1 AND id != ?2")?;
            stmt.query_map(params![account_id, folder_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (cid, cpath) in children {
            if let Some(rest) = cpath.strip_prefix(&prefix) {
                let updated = format!("{trimmed}{sep}{rest}");
                tx.execute(
                    "UPDATE folders SET path = ?1 WHERE id = ?2",
                    params![updated, cid],
                )?;
            }
        }
        tx.commit()?;
        self.folder(folder_id)?
            .ok_or_else(|| anyhow!("重命名文件夹后读取失败"))
    }

    /// 本地删除自定义文件夹（系统默认文件夹禁止删除），返回被删文件夹路径供同步引擎执行 IMAP `DELETE`。
    pub fn delete_folder(&mut self, folder_id: FolderId) -> Result<String> {
        let tx = self.write_tx()?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT path, role FROM folders WHERE id = ?1",
                [folder_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((path, role_str)) = row else {
            return Err(anyhow!("文件夹不存在"));
        };
        let role = str_to_role(&role_str);
        if role.is_protected_system() {
            return Err(anyhow!("系统文件夹不可删除"));
        }
        tx.execute("DELETE FROM folders WHERE id = ?1", [folder_id])?;
        tx.commit()?;
        Ok(path)
    }

    fn ensure_role_folder(
        &mut self,
        account_id: AccountId,
        role: FolderRole,
        default_path: &str,
    ) -> Result<FolderId> {
        let existing: Option<FolderId> = self
            .conn
            .query_row(
                "SELECT id FROM folders WHERE account_id = ?1 AND role = ?2 LIMIT 1",
                params![account_id, role_to_str(role)],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok(id);
        }
        let (id, _) = self.upsert_folder(
            &Folder {
                id: 0,
                account_id,
                path: default_path.to_owned(),
                delimiter: Some('/'),
                role,
                selectable: true,
                unread: 0,
                total: 0,
            },
            None,
            None,
        )?;
        Ok(id)
    }
}

fn normalize_email(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

/// 规整服务器地址：去掉首尾空白与末尾的 `/`，同一服务器不会因写法不同而重复添加。
fn normalize_base_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_owned()
}

/// 规整证书指纹：去掉首尾空白，空串视为未设置（按公共 CA 校验）。
fn normalize_tls_pin(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 经服务器的账户写库前确认所属服务器存在，给出比外键报错更明确的提示。
fn ensure_mail_server_exists_tx(
    tx: &Transaction<'_>,
    server_id: Option<MailServerId>,
) -> Result<()> {
    let Some(sid) = server_id else {
        return Ok(());
    };
    let exists: Option<MailServerId> = tx
        .query_row("SELECT id FROM mail_servers WHERE id = ?1", [sid], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Err(anyhow!("未找到邮件服务器 id={sid}"));
    }
    Ok(())
}

fn ensure_column_tx(
    tx: &Transaction<'_>,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<()> {
    let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !existing.iter().any(|c| c.eq_ignore_ascii_case(column)) {
        tx.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )
        .with_context(|| format!("为表 {table} 添加列 {column} 失败"))?;
    }
    Ok(())
}

fn alloc_local_placeholder_uid_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
) -> rusqlite::Result<u32> {
    tx.query_row(
        "SELECT MAX(COALESCE(MAX(uid), 0) + 1, ?2) FROM messages WHERE folder_id = ?1",
        params![folder_id, LOCAL_UID_BASE],
        |r| r.get(0),
    )
}

fn folder_uidvalidity_tx(tx: &Transaction<'_>, folder_id: FolderId) -> Option<u32> {
    tx.query_row(
        "SELECT uidvalidity FROM folders WHERE id = ?1",
        [folder_id],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

#[allow(clippy::too_many_arguments)]
fn enqueue_flag_op_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    message_id: MessageId,
    op_kind: &str,
    folder_id: FolderId,
    uid: u32,
    uidvalidity: Option<u32>,
    next_value: bool,
    prev_value: bool,
) -> Result<()> {
    let existing: Option<i64> = tx
        .query_row(
            "SELECT id FROM pending_ops
              WHERE account_id = ?1 AND message_id = ?2 AND op_kind = ?3
              ORDER BY id DESC LIMIT 1",
            params![account_id, message_id, op_kind],
            |r| r.get(0),
        )
        .optional()?;
    let now = chrono::Utc::now().timestamp();
    if let Some(op_id) = existing {
        // 保留最早记录的原始 prev_value（snapshot_json），仅更新最终目标标记值并递增乐观版本号，
        // 防止同步线程执行旧版本完毕时把新修改一并删掉。
        tx.execute(
            "UPDATE pending_ops
                SET folder_id = ?1, uid = ?2, uidvalidity = ?3, flag_value = ?4, created_at = ?5,
                    version = version + 1
              WHERE id = ?6",
            params![
                folder_id,
                uid,
                uidvalidity,
                i64::from(next_value),
                now,
                op_id
            ],
        )?;
    } else {
        let snap = serde_json::to_string(&prev_value).ok();
        tx.execute(
            "INSERT INTO pending_ops
                (account_id, message_id, op_kind, folder_id, uid, uidvalidity, flag_value, snapshot_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                account_id,
                message_id,
                op_kind,
                folder_id,
                uid,
                uidvalidity,
                i64::from(next_value),
                snap,
                now
            ],
        )?;
    }
    Ok(())
}

fn folder_has_mark_all_seen_pending_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
) -> rusqlite::Result<bool> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM pending_ops
              WHERE folder_id = ?1 AND op_kind = 'mark_folder_all_seen'
              LIMIT 1",
            [folder_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn enqueue_mark_folder_all_seen_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    folder_id: FolderId,
    prev_unread: u32,
) -> Result<i64> {
    let existing: Option<i64> = tx
        .query_row(
            "SELECT id FROM pending_ops
              WHERE account_id = ?1 AND folder_id = ?2 AND op_kind = 'mark_folder_all_seen'
              ORDER BY id DESC LIMIT 1",
            params![account_id, folder_id],
            |r| r.get(0),
        )
        .optional()?;
    let now = chrono::Utc::now().timestamp();
    if let Some(op_id) = existing {
        tx.execute(
            "UPDATE pending_ops
                SET created_at = ?1, version = version + 1
              WHERE id = ?2",
            params![now, op_id],
        )?;
        Ok(op_id)
    } else {
        let snap = serde_json::to_string(&prev_unread).ok();
        tx.execute(
            "INSERT INTO pending_ops
                (account_id, message_id, op_kind, folder_id, uid, uidvalidity, flag_value, snapshot_json, created_at)
             VALUES (?1, NULL, 'mark_folder_all_seen', ?2, 0, NULL, 1, ?3, ?4)",
            params![account_id, folder_id, snap, now],
        )?;
        Ok(tx.last_insert_rowid())
    }
}

fn pending_targets_in_folder_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
) -> rusqlite::Result<(HashSet<u32>, HashSet<MessageId>)> {
    let mut uids = HashSet::new();
    let mut msg_ids = HashSet::new();
    let mut stmt = tx.prepare(
        "SELECT uid, message_id FROM pending_ops
          WHERE folder_id = ?1 OR dest_folder_id = ?1",
    )?;
    let rows = stmt.query_map([folder_id], |r| {
        Ok((r.get::<_, u32>(0)?, r.get::<_, Option<MessageId>>(1)?))
    })?;
    for row in rows {
        let (uid, mid) = row?;
        if uid > 0 {
            uids.insert(uid);
        }
        if let Some(id) = mid {
            msg_ids.insert(id);
        }
    }
    Ok((uids, msg_ids))
}

fn has_pending_origin_tx(tx: &Transaction<'_>, message_id: MessageId) -> rusqlite::Result<bool> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT id FROM pending_ops
              WHERE message_id = ?1 AND op_kind IN ('move', 'delete', 'append_sent')
              LIMIT 1",
            [message_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

#[derive(Clone, Copy)]
struct PendingRelocation {
    op_id: i64,
    from_folder: FolderId,
    uid: u32,
    uidvalidity: Option<u32>,
}

fn find_pending_relocation_tx(
    tx: &Transaction<'_>,
    message_id: MessageId,
) -> rusqlite::Result<Option<PendingRelocation>> {
    tx.query_row(
        "SELECT id, folder_id, uid, uidvalidity
           FROM pending_ops
          WHERE message_id = ?1
            AND op_kind IN ('move', 'delete')
            AND dest_folder_id IS NOT NULL
          ORDER BY id DESC LIMIT 1",
        [message_id],
        |r| {
            Ok(PendingRelocation {
                op_id: r.get(0)?,
                from_folder: r.get(1)?,
                uid: r.get(2)?,
                uidvalidity: r.get(3)?,
            })
        },
    )
    .optional()
}

fn backfill_pending_flag_ops_tx(
    tx: &Transaction<'_>,
    message_id: MessageId,
    folder_id: FolderId,
    uid: u32,
    uidvalidity: u32,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE pending_ops
            SET folder_id = ?1, uid = ?2, uidvalidity = ?3
          WHERE message_id = ?4
            AND uidvalidity IS NULL
            AND op_kind IN ('set_seen', 'set_flagged', 'set_answered')",
        params![folder_id, uid, uidvalidity, message_id],
    )?;
    Ok(())
}

/// 文件夹的 `UIDVALIDITY` 从 `old` 变成 `new` 时，清掉编号作废的真实邮件（占位行保留），
/// 返回是否要按首次同步重新拉取。
///
/// `old` 为 `None`（从没同步过）时也可能有要清的：移动、删除、搜索会先写入零星几封带编号的邮件。
fn drop_outdated_messages_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
    old: Option<u32>,
    new: u32,
) -> rusqlite::Result<bool> {
    let changed = old.is_some_and(|old| old != new);
    let removed = if changed {
        tx.execute(
            "DELETE FROM messages WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
            [folder_id],
        )?
    } else {
        tx.execute(
            "DELETE FROM messages
              WHERE folder_id = ?1 AND uidvalidity IS NOT NULL AND uidvalidity != ?2",
            params![folder_id, new],
        )?
    };
    Ok(changed || removed > 0)
}

/// 删掉占着 `(folder_id, uid)`、但 `UIDVALIDITY` 与服务器当前值不同的旧记录，返回是否删了。
///
/// 服务器重置编号后，同一个 UID 指的是另一封邮件。写入之前不先删掉，新邮件就会接在旧记录上，
/// 显示成「新标题配旧正文」。
fn drop_outdated_uid_row_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
    uid: u32,
    uidvalidity: u32,
) -> rusqlite::Result<bool> {
    let removed = tx.execute(
        "DELETE FROM messages
          WHERE folder_id = ?1 AND uid = ?2 AND uidvalidity IS NOT NULL AND uidvalidity != ?3",
        params![folder_id, uid, uidvalidity],
    )?;
    Ok(removed > 0)
}

/// 被删邮件原来的 `(文件夹, UID)` 上，现在是不是另一套 `UIDVALIDITY` 下的邮件。
fn uid_taken_by_newer_tx(
    tx: &Transaction<'_>,
    snap: &DeletedMessageSnapshot,
) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM messages
             WHERE folder_id = ?1 AND uid = ?2 AND uidvalidity IS NOT NULL AND uidvalidity IS NOT ?3
         )",
        params![snap.summary.folder_id, snap.summary.uid, snap.uidvalidity],
        |r| r.get(0),
    )
}

fn bind_remote_uid_tx(
    tx: &Transaction<'_>,
    message_id: MessageId,
    dest_folder_id: FolderId,
    dest_uid: u32,
    dest_uidvalidity: u32,
) -> rusqlite::Result<()> {
    drop_outdated_uid_row_tx(tx, dest_folder_id, dest_uid, dest_uidvalidity)?;
    let existing_real: Option<MessageId> = tx
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2 AND id != ?3",
            params![dest_folder_id, dest_uid, message_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(real_id) = existing_real {
        tx.execute(
            "UPDATE pending_ops
                SET message_id = ?1, folder_id = ?2, uid = ?3, uidvalidity = ?4
              WHERE message_id = ?5
                AND uidvalidity IS NULL
                AND op_kind IN ('set_seen', 'set_flagged', 'set_answered')",
            params![
                real_id,
                dest_folder_id,
                dest_uid,
                dest_uidvalidity,
                message_id
            ],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE id = ?1 AND uidvalidity IS NULL",
            [message_id],
        )?;
    } else {
        tx.execute(
            "UPDATE messages
                SET folder_id = ?1, uid = ?2, uidvalidity = ?3
              WHERE id = ?4",
            params![dest_folder_id, dest_uid, dest_uidvalidity, message_id],
        )?;
        backfill_pending_flag_ops_tx(tx, message_id, dest_folder_id, dest_uid, dest_uidvalidity)?;
    }
    Ok(())
}

fn load_delete_snapshot_tx(
    tx: &Transaction<'_>,
    id: MessageId,
    uidvalidity: Option<u32>,
) -> Result<Option<DeletedMessageSnapshot>> {
    let summary: Option<MessageSummary> = tx
        .query_row(
            "SELECT id, account_id, folder_id, uid, message_id, subject,
                    from_name, from_email, reply_to_json, to_json, cc_json, date, preview,
                    seen, flagged, answered, draft, has_attachments, size,
                    in_reply_to, references_header, sender_auth_aligned, sender_auth_failed
               FROM messages
              WHERE id = ?1",
            [id],
            map_message,
        )
        .optional()?;
    let Some(summary) = summary else {
        return Ok(None);
    };
    let body: Option<MessageBody> = tx
        .query_row(
            "SELECT text, html, attachments_json FROM message_bodies WHERE message_id = ?1",
            [id],
            |r| {
                let text: Option<String> = r.get(0)?;
                let html: Option<String> = r.get(1)?;
                let att_json: String = r.get(2)?;
                let attachments: Vec<Attachment> =
                    serde_json::from_str(&att_json).unwrap_or_default();
                Ok(MessageBody {
                    text,
                    html,
                    attachments,
                })
            },
        )
        .optional()?;
    Ok(Some(DeletedMessageSnapshot {
        summary,
        uidvalidity,
        body,
    }))
}

fn upsert_message_tx(
    tx: &Transaction<'_>,
    msg: &MessageSummary,
    uidvalidity: Option<u32>,
) -> Result<(MessageId, bool)> {
    let reply_to_json = serde_json::to_string(&msg.reply_to)?;
    let to_json = serde_json::to_string(&msg.to)?;
    let cc_json = serde_json::to_string(&msg.cc)?;
    let from_name = msg.from.as_ref().and_then(|a| a.name.as_deref());
    let from_email = msg.from.as_ref().map(|a| a.email.as_str());

    // 若即将落库的是远端真实邮件（uidvalidity IS NOT NULL），优先检查是否已有同文件夹的本地占位行
    // （乐观移动、删除移入垃圾箱、乐观已发送）。若目标 `(folder_id, uid)` 尚不存在，就地把占位行升级为真实 UID，
    // 保留主键 id 以及已缓存的正文与附件；若目标行已存在，则清理冗余占位行避免重复。
    if let Some(uv) = uidvalidity {
        drop_outdated_uid_row_tx(tx, msg.folder_id, msg.uid, uv)?;
        let placeholder_id: Option<MessageId> =
            if let Some(mid) = msg.message_id.as_deref().filter(|s| !s.is_empty()) {
                tx.query_row(
                    "SELECT id FROM messages
                  WHERE folder_id = ?1 AND uidvalidity IS NULL AND message_id = ?2
                  ORDER BY id ASC LIMIT 1",
                    params![msg.folder_id, mid],
                    |r| r.get(0),
                )
                .optional()?
            } else {
                tx.query_row(
                    "SELECT id FROM messages
                  WHERE folder_id = ?1 AND uidvalidity IS NULL
                    AND subject = ?2 AND COALESCE(from_email, '') = COALESCE(?3, '') AND date = ?4
                  ORDER BY id ASC LIMIT 1",
                    params![msg.folder_id, &msg.subject, from_email, msg.date],
                    |r| r.get(0),
                )
                .optional()?
            };

        if let Some(pid) = placeholder_id {
            let real_exists: Option<MessageId> = tx
                .query_row(
                    "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                    params![msg.folder_id, msg.uid],
                    |r| r.get(0),
                )
                .optional()?;
            if real_exists.is_none() {
                tx.execute(
                    "UPDATE messages
                        SET uid = ?1,
                            uidvalidity = ?2,
                            message_id = COALESCE(?3, message_id),
                            subject = ?4,
                            from_name = ?5,
                            from_email = ?6,
                            reply_to_json = ?7,
                            to_json = ?8,
                            cc_json = ?9,
                            date = ?10,
                            preview = CASE WHEN ?11 != '' THEN ?11 ELSE preview END,
                            seen = ?12,
                            flagged = ?13,
                            answered = ?14,
                            draft = ?15,
                            has_attachments = CASE WHEN has_attachments != 0 THEN 1 ELSE ?16 END,
                            size = ?17,
                            in_reply_to = COALESCE(?18, in_reply_to),
                            references_header = COALESCE(?19, references_header),
                            sender_auth_aligned = CASE WHEN ?20 != 0 THEN 1 ELSE sender_auth_aligned END,
                            sender_auth_failed = CASE WHEN ?20 != 0 THEN 0 WHEN ?21 != 0 THEN 1 ELSE sender_auth_failed END
                      WHERE id = ?22",
                    params![
                        msg.uid,
                        uv,
                        msg.message_id.as_deref(),
                        &msg.subject,
                        from_name,
                        from_email,
                        reply_to_json,
                        to_json,
                        cc_json,
                        msg.date,
                        &msg.preview,
                        i64::from(msg.flags.seen),
                        i64::from(msg.flags.flagged),
                        i64::from(msg.flags.answered),
                        i64::from(msg.flags.draft),
                        i64::from(msg.has_attachments),
                        msg.size,
                        msg.in_reply_to.as_deref(),
                        msg.references.as_deref(),
                        i64::from(msg.sender_auth_aligned),
                        i64::from(msg.sender_auth_failed),
                        pid,
                    ],
                )?;
                sync_fts_row_with_body_tx(tx, pid, None, None)?;
                backfill_pending_flag_ops_tx(tx, pid, msg.folder_id, msg.uid, uv)?;
                return Ok((pid, false));
            } else {
                if let Some(real_id) = real_exists {
                    tx.execute(
                        "UPDATE pending_ops
                            SET message_id = ?1, folder_id = ?2, uid = ?3, uidvalidity = ?4
                          WHERE message_id = ?5
                            AND uidvalidity IS NULL
                            AND op_kind IN ('set_seen', 'set_flagged', 'set_answered')",
                        params![real_id, msg.folder_id, msg.uid, uv, pid],
                    )?;
                    // 占位行（本机刚发出的邮件）记下的密送挪给真实行，服务器副本里没有 Bcc 头。
                    tx.execute(
                        "UPDATE messages
                            SET bcc_json = (SELECT bcc_json FROM messages WHERE id = ?1)
                          WHERE id = ?2 AND bcc_json = '[]'",
                        params![pid, real_id],
                    )?;
                }
                tx.execute("DELETE FROM messages WHERE id = ?1", [pid])?;
            }
        }
    }

    let existed: Option<MessageId> = tx
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
            params![msg.folder_id, msg.uid],
            |r| r.get(0),
        )
        .optional()?;

    tx.execute(
        "INSERT INTO messages (
            account_id, folder_id, uid, uidvalidity, message_id, subject,
            from_name, from_email, reply_to_json, to_json, cc_json, date, preview,
            seen, flagged, answered, draft, has_attachments, size,
            in_reply_to, references_header, sender_auth_aligned, sender_auth_failed
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10, ?11, ?12, ?13,
            ?14, ?15, ?16, ?17, ?18, ?19,
            ?20, ?21, ?22, ?23
         )
         ON CONFLICT(folder_id, uid) DO UPDATE SET
            uidvalidity = COALESCE(excluded.uidvalidity, messages.uidvalidity),
            message_id = excluded.message_id,
            subject = excluded.subject,
            from_name = excluded.from_name,
            from_email = excluded.from_email,
            reply_to_json = excluded.reply_to_json,
            to_json = excluded.to_json,
            cc_json = excluded.cc_json,
            date = excluded.date,
            preview = CASE
                WHEN excluded.preview != '' THEN excluded.preview
                ELSE messages.preview
            END,
            seen = excluded.seen,
            flagged = excluded.flagged,
            answered = excluded.answered,
            draft = excluded.draft,
            has_attachments = excluded.has_attachments,
            size = excluded.size,
            in_reply_to = COALESCE(excluded.in_reply_to, messages.in_reply_to),
            references_header = COALESCE(excluded.references_header, messages.references_header),
            sender_auth_aligned = CASE
                WHEN excluded.sender_auth_aligned != 0 THEN 1
                ELSE messages.sender_auth_aligned
            END,
            sender_auth_failed = CASE
                WHEN excluded.sender_auth_aligned != 0 THEN 0
                WHEN excluded.sender_auth_failed != 0 THEN 1
                ELSE messages.sender_auth_failed
            END",
        params![
            msg.account_id,
            msg.folder_id,
            msg.uid,
            uidvalidity,
            msg.message_id.as_deref(),
            &msg.subject,
            from_name,
            from_email,
            reply_to_json,
            to_json,
            cc_json,
            msg.date,
            &msg.preview,
            i64::from(msg.flags.seen),
            i64::from(msg.flags.flagged),
            i64::from(msg.flags.answered),
            i64::from(msg.flags.draft),
            i64::from(msg.has_attachments),
            msg.size,
            msg.in_reply_to.as_deref(),
            msg.references.as_deref(),
            i64::from(msg.sender_auth_aligned),
            i64::from(msg.sender_auth_failed),
        ],
    )?;
    let id: MessageId = tx.query_row(
        "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
        params![msg.folder_id, msg.uid],
        |r| r.get(0),
    )?;
    sync_fts_row_with_body_tx(tx, id, None, None)?;
    Ok((id, existed.is_none()))
}

fn save_body_inner_tx(
    tx: &Transaction<'_>,
    id: MessageId,
    body: &MessageBody,
    attachments_json: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO message_bodies (message_id, text, html, attachments_json)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(message_id) DO UPDATE SET
            text = excluded.text,
            html = excluded.html,
            attachments_json = excluded.attachments_json",
        params![
            id,
            body.text.as_deref(),
            body.html.as_deref(),
            attachments_json
        ],
    )?;
    let has_downloadable = body
        .attachments
        .iter()
        .any(|a| !a.inline || a.content_id.is_none());
    tx.execute(
        "UPDATE messages SET has_attachments = ?1 WHERE id = ?2",
        params![i64::from(has_downloadable), id],
    )?;
    Ok(())
}

fn save_attachments_inner_tx(
    tx: &Transaction<'_>,
    message_id: MessageId,
    items: &[AttachmentData],
) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM message_attachments WHERE message_id = ?1",
        [message_id],
    )?;
    let mut total_bytes = 0usize;
    for item in items {
        if item.data.len() > MAX_CACHED_ATTACHMENT_BYTES {
            log::warn!(
                "附件「{}」体积（{} 字节）超过本地数据库单附件缓存上限，跳过 BLOB 缓存",
                item.filename,
                item.data.len()
            );
            continue;
        }
        if total_bytes.saturating_add(item.data.len()) > MAX_CACHED_MESSAGE_ATTACHMENTS_BYTES {
            log::warn!(
                "邮件 id={message_id} 附件总体积超过本地缓存上限，跳过后续附件「{}」的 BLOB 缓存",
                item.filename
            );
            continue;
        }
        total_bytes += item.data.len();
        tx.execute(
            "INSERT INTO message_attachments
                (message_id, idx, filename, mime_type, content_id, inline, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                message_id,
                item.index as i64,
                item.filename,
                item.mime_type,
                item.content_id,
                i64::from(item.inline),
                item.data,
            ],
        )?;
    }
    Ok(())
}

fn recount_folder_tx(tx: &Transaction<'_>, folder_id: FolderId) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE folders
            SET total = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1),
                unread = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND seen = 0)
          WHERE id = ?1",
        [folder_id],
    )?;
    Ok(())
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// 从纯文本或 HTML 正文提取可供 FTS5 检索的纯文本，并限制最大长度（供事务外调用）。
pub(crate) fn extract_searchable_body(text: Option<&str>, html: Option<&str>) -> String {
    if let Some(t) = text
        && !t.trim().is_empty()
    {
        return truncate_utf8_bytes(t, MAX_FTS_BODY_BYTES);
    }
    if let Some(h) = html
        && !h.trim().is_empty()
    {
        // 先截断超大 HTML 防止解析器耗时过长，再对提取出的纯文本按字节上限截断。
        let clipped_html = truncate_utf8_bytes(h, MAX_FTS_BODY_BYTES * 4);
        let plain = Document::from_html(&clipped_html).plain_text();
        return truncate_utf8_bytes(&plain, MAX_FTS_BODY_BYTES);
    }
    String::new()
}

/// 提取可下载（非内嵌 `cid:`）附件的文件名列表，按行连接供 FTS5 索引与搜索命中定位。
fn extract_searchable_attachments(attachments: &[Attachment]) -> String {
    attachments
        .iter()
        .filter(|a| !a.inline || a.content_id.is_none())
        .map(|a| a.filename.trim())
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_searchable_attachments_json(json: Option<&str>) -> String {
    let Some(raw) = json else {
        return String::new();
    };
    let parsed: Vec<Attachment> = serde_json::from_str(raw).unwrap_or_default();
    extract_searchable_attachments(&parsed)
}

struct FtsHeaderRow {
    subject: String,
    from_name: String,
    from_email: String,
    to_json: String,
    cc_json: String,
    preview: String,
    existing_body_text: Option<String>,
    existing_attachments: Option<String>,
}

/// 刷新单封邮件的 FTS5 索引行；若外部已提前计算好 `precomputed_body` / `precomputed_attachments` 则直接复用，
/// 不在 SQLite 写事务内重复解析 HTML 或 JSON。
fn sync_fts_row_with_body_tx(
    tx: &Transaction<'_>,
    message_id: MessageId,
    precomputed_body: Option<&str>,
    precomputed_attachments: Option<&str>,
) -> rusqlite::Result<()> {
    let row: Option<FtsHeaderRow> = tx
        .query_row(
            "SELECT m.subject,
                    COALESCE(m.from_name, ''),
                    COALESCE(m.from_email, ''),
                    m.to_json,
                    m.cc_json,
                    m.preview,
                    f.body_text,
                    f.attachments
               FROM messages m
               LEFT JOIN messages_fts f ON f.rowid = m.id
              WHERE m.id = ?1",
            [message_id],
            |r| {
                Ok(FtsHeaderRow {
                    subject: r.get(0)?,
                    from_name: r.get(1)?,
                    from_email: r.get(2)?,
                    to_json: r.get(3)?,
                    cc_json: r.get(4)?,
                    preview: r.get(5)?,
                    existing_body_text: r.get(6)?,
                    existing_attachments: r.get(7)?,
                })
            },
        )
        .optional()?;
    tx.execute("DELETE FROM messages_fts WHERE rowid = ?1", [message_id])?;
    if let Some(row) = row {
        let sender = format!("{} {}", row.from_name, row.from_email)
            .trim()
            .to_owned();
        let to_addrs: Vec<Address> = serde_json::from_str(&row.to_json).unwrap_or_default();
        let cc_addrs: Vec<Address> = serde_json::from_str(&row.cc_json).unwrap_or_default();
        let to_text = format_addresses(&to_addrs);
        let cc_text = format_addresses(&cc_addrs);
        let recipients = match (to_text.is_empty(), cc_text.is_empty()) {
            (true, true) => String::new(),
            (false, true) => to_text,
            (true, false) => cc_text,
            (false, false) => format!("{to_text} {cc_text}"),
        };
        let body_text = match precomputed_body {
            Some(pre) => pre.to_owned(),
            None => row.existing_body_text.unwrap_or_default(),
        };
        let attachments = match precomputed_attachments {
            Some(pre) => pre.to_owned(),
            None => row.existing_attachments.unwrap_or_default(),
        };
        tx.execute(
            "INSERT INTO messages_fts (rowid, subject, sender, recipients, preview, body_text, attachments)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                message_id,
                row.subject,
                sender,
                recipients,
                row.preview,
                body_text,
                attachments
            ],
        )?;
    }
    Ok(())
}

struct FtsRebuildRow {
    id: MessageId,
    text: Option<String>,
    html: Option<String>,
    att_json: Option<String>,
}

fn rebuild_fts_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM messages_fts", [])?;
    let rows: Vec<FtsRebuildRow> = {
        let mut stmt = tx.prepare(
            "SELECT m.id, b.text, b.html, b.attachments_json
               FROM messages m
               LEFT JOIN message_bodies b ON b.message_id = m.id",
        )?;
        let res = stmt
            .query_map([], |r| {
                Ok(FtsRebuildRow {
                    id: r.get(0)?,
                    text: r.get(1)?,
                    html: r.get(2)?,
                    att_json: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>();
        res?
    };
    for row in rows {
        let body_text = extract_searchable_body(row.text.as_deref(), row.html.as_deref());
        let attachments = extract_searchable_attachments_json(row.att_json.as_deref());
        sync_fts_row_with_body_tx(tx, row.id, Some(&body_text), Some(&attachments))?;
    }
    Ok(())
}

/// 判断关键词是否可以安全下推到 SQLite 的 `instr(lower(...), ?)`：
/// SQLite 内建 `lower()` 仅转换 ASCII 大小写，对于纯 ASCII 或不含大小写映射的非 ASCII 字符（如中文/数字/标点）完全等价。
fn can_pushdown_sqlite_lower(value: &str) -> bool {
    value.chars().all(|c| {
        c.is_ascii()
            || (!c.is_uppercase()
                && c.to_uppercase().count() == 1
                && c.to_uppercase().next() == Some(c))
    })
}

fn build_fts_query(terms: &[&str]) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(terms.len());
    for term in terms {
        // 仅在纯 ASCII 字母数字词时用 FTS5 前缀语法，避免特殊符号或 CJK 短子串误判。
        if !term.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        parts.push(format!("\"{term}\"*"));
    }
    Some(parts.join(" "))
}

fn map_message_for_search(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(MessageSummary, String, String, FolderRole)> {
    let msg = map_message(row)?;
    let body_text: String = row.get(23)?;
    let attachments: String = row.get(24)?;
    let role_str: String = row.get(25)?;
    Ok((msg, body_text, attachments, str_to_role(&role_str)))
}

fn map_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
    let imap_sec: String = row.get(6)?;
    let smtp_sec: String = row.get(9)?;
    let auth: String = row.get(10)?;
    Ok(Account {
        id: row.get(0)?,
        display_name: row.get(1)?,
        email: row.get(2)?,
        login: row.get(3)?,
        imap: ServerConfig {
            host: row.get(4)?,
            port: row.get::<_, u16>(5)?,
            security: str_to_security(&imap_sec),
        },
        smtp: ServerConfig {
            host: row.get(7)?,
            port: row.get::<_, u16>(8)?,
            security: str_to_security(&smtp_sec),
        },
        auth: str_to_auth(&auth),
        signature: row.get(11)?,
        note: row.get(12)?,
        group_id: row.get(13)?,
        sort_order: row.get(14)?,
        source: columns_to_source(
            row.get(0)?,
            &row.get::<_, String>(15)?,
            row.get(16)?,
            row.get(17)?,
        ),
    })
}

fn map_mail_server(row: &rusqlite::Row<'_>) -> rusqlite::Result<MailServer> {
    Ok(MailServer {
        id: row.get(0)?,
        name: row.get(1)?,
        base_url: row.get(2)?,
        tls_pin: row.get(3)?,
        device_id: row.get(4)?,
        server_epoch: row.get(5)?,
        change_cursor: row.get(6)?,
        sort_order: row.get(7)?,
        created_at: row.get(8)?,
    })
}

/// 账户来源拆成 `accounts` 表的 `(source, server_id, remote_account_id)` 三列。
fn source_to_columns(source: AccountSource) -> (&'static str, Option<MailServerId>, Option<i64>) {
    match source {
        AccountSource::Direct => ("direct", None, None),
        AccountSource::Relay {
            server_id,
            remote_account_id,
        } => ("relay", Some(server_id), Some(remote_account_id)),
    }
}

/// 由 `accounts` 表的三列还原账户来源。
///
/// `relay` 却缺少服务器 id 或服务器账户 id 的行只可能来自手工改库：按直连处理并记日志，
/// 不让整张账户列表读取失败。
fn columns_to_source(
    account_id: AccountId,
    source: &str,
    server_id: Option<MailServerId>,
    remote_account_id: Option<i64>,
) -> AccountSource {
    match (source, server_id, remote_account_id) {
        ("relay", Some(server_id), Some(remote_account_id)) => AccountSource::Relay {
            server_id,
            remote_account_id,
        },
        ("direct", _, _) => AccountSource::Direct,
        _ => {
            log::warn!("账户 id={account_id} 的来源列不完整（source={source}），按直连处理");
            AccountSource::Direct
        }
    }
}

fn apply_account_order_tx(tx: &Transaction<'_>, ordered_ids: &[AccountId]) -> Result<()> {
    let existing: Vec<AccountId> = {
        let mut stmt = tx.prepare("SELECT id FROM accounts ORDER BY sort_order ASC, id ASC")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let existing_set: HashSet<AccountId> = existing.iter().copied().collect();
    let mut final_order = Vec::with_capacity(existing.len());
    let mut seen = HashSet::with_capacity(existing.len());
    for &id in ordered_ids {
        if existing_set.contains(&id) && seen.insert(id) {
            final_order.push(id);
        }
    }
    for id in existing {
        if seen.insert(id) {
            final_order.push(id);
        }
    }
    for (idx, id) in final_order.into_iter().enumerate() {
        tx.execute(
            "UPDATE accounts SET sort_order = ?1 WHERE id = ?2",
            params![idx as i64, id],
        )?;
    }
    Ok(())
}

fn map_account_group(row: &rusqlite::Row<'_>) -> rusqlite::Result<AccountGroup> {
    Ok(AccountGroup {
        id: row.get(0)?,
        name: row.get(1)?,
        sort_order: row.get(2)?,
        collapsed: row.get::<_, i64>(3)? != 0,
    })
}

fn map_folder(row: &rusqlite::Row<'_>) -> rusqlite::Result<Folder> {
    let delimiter: Option<String> = row.get(3)?;
    let role: String = row.get(4)?;
    Ok(Folder {
        id: row.get(0)?,
        account_id: row.get(1)?,
        path: row.get(2)?,
        delimiter: delimiter.and_then(|s| s.chars().next()),
        role: str_to_role(&role),
        selectable: row.get::<_, i64>(5)? != 0,
        unread: row.get(6)?,
        total: row.get(7)?,
    })
}

fn map_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageSummary> {
    let from_name: Option<String> = row.get(6)?;
    let from_email: Option<String> = row.get(7)?;
    let from = from_email.map(|email| Address {
        name: from_name.filter(|s| !s.trim().is_empty()),
        email,
    });
    let reply_to_json: String = row.get(8)?;
    let to_json: String = row.get(9)?;
    let cc_json: String = row.get(10)?;
    let reply_to: Vec<Address> = serde_json::from_str(&reply_to_json).unwrap_or_default();
    let to: Vec<Address> = serde_json::from_str(&to_json).unwrap_or_default();
    let cc: Vec<Address> = serde_json::from_str(&cc_json).unwrap_or_default();
    Ok(MessageSummary {
        id: row.get(0)?,
        account_id: row.get(1)?,
        folder_id: row.get(2)?,
        uid: row.get(3)?,
        message_id: row.get(4)?,
        subject: row.get(5)?,
        from,
        reply_to,
        to,
        cc,
        date: row.get(11)?,
        preview: row.get(12)?,
        flags: Flags {
            seen: row.get::<_, i64>(13)? != 0,
            flagged: row.get::<_, i64>(14)? != 0,
            answered: row.get::<_, i64>(15)? != 0,
            draft: row.get::<_, i64>(16)? != 0,
        },
        has_attachments: row.get::<_, i64>(17)? != 0,
        size: row.get(18)?,
        in_reply_to: row.get(19)?,
        references: row.get(20)?,
        sender_auth_aligned: row.get::<_, i64>(21)? != 0,
        sender_auth_failed: row.get::<_, i64>(22)? != 0,
    })
}

fn security_to_str(s: Security) -> &'static str {
    match s {
        Security::Tls => "tls",
        Security::StartTls => "starttls",
        Security::None => "none",
    }
}

fn str_to_security(s: &str) -> Security {
    match s {
        "starttls" => Security::StartTls,
        "none" => Security::None,
        _ => Security::Tls,
    }
}

fn auth_to_str(a: AuthMethod) -> &'static str {
    match a {
        AuthMethod::Password => "password",
        AuthMethod::OAuth2(OAuthProvider::Google) => "oauth2:google",
        AuthMethod::OAuth2(OAuthProvider::Microsoft) => "oauth2:microsoft",
    }
}

fn str_to_auth(s: &str) -> AuthMethod {
    match s {
        "oauth2:google" => AuthMethod::OAuth2(OAuthProvider::Google),
        "oauth2:microsoft" => AuthMethod::OAuth2(OAuthProvider::Microsoft),
        _ => AuthMethod::Password,
    }
}

/// 保存草稿时附件怎样处理（[`Store::save_draft`] / [`Store::save_draft_keep_attachments`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DraftAttachments {
    /// 换成 `SavedDraft::attachments`：删掉旧的附件行再写入
    Replace,
    /// 保留已存的附件行不动
    Keep,
}

fn compose_format_to_str(fmt: ComposeFormat) -> &'static str {
    match fmt {
        ComposeFormat::Plain => "plain",
        ComposeFormat::Markdown => "markdown",
    }
}

fn str_to_compose_format(raw: &str) -> ComposeFormat {
    match raw {
        "markdown" => ComposeFormat::Markdown,
        _ => ComposeFormat::Plain,
    }
}

fn role_to_str(r: FolderRole) -> &'static str {
    match r {
        FolderRole::Inbox => "inbox",
        FolderRole::Sent => "sent",
        FolderRole::Drafts => "drafts",
        FolderRole::Trash => "trash",
        FolderRole::Junk => "junk",
        FolderRole::Archive => "archive",
        FolderRole::Flagged => "flagged",
        FolderRole::All => "all",
        FolderRole::Important => "important",
        FolderRole::Other => "other",
    }
}

fn str_to_role(s: &str) -> FolderRole {
    match s {
        "inbox" => FolderRole::Inbox,
        "sent" => FolderRole::Sent,
        "drafts" => FolderRole::Drafts,
        "trash" => FolderRole::Trash,
        "junk" => FolderRole::Junk,
        "archive" => FolderRole::Archive,
        "flagged" => FolderRole::Flagged,
        "all" => FolderRole::All,
        "important" => FolderRole::Important,
        _ => FolderRole::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_account(email: &str) -> Account {
        Account {
            id: 0,
            display_name: "测试用户".into(),
            email: email.into(),
            login: email.into(),
            imap: ServerConfig {
                host: "imap.example.com".into(),
                port: 993,
                security: Security::Tls,
            },
            smtp: ServerConfig {
                host: "smtp.example.com".into(),
                port: 465,
                security: Security::Tls,
            },
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        }
    }

    fn sample_server(base_url: &str) -> MailServer {
        MailServer {
            id: 0,
            name: "境外 VPS".into(),
            base_url: base_url.into(),
            tls_pin: Some("sha256:abcdef".into()),
            device_id: "dev-1".into(),
            server_epoch: "epoch-1".into(),
            change_cursor: 0,
            sort_order: 0,
            created_at: 0,
        }
    }

    fn sample_message(account_id: AccountId, folder_id: FolderId, uid: u32) -> MessageSummary {
        MessageSummary {
            id: 0,
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("msg-{uid}@example.com")),
            subject: format!("主题 #{uid}"),
            from: Some(Address::new("发件人", "sender@example.com")),
            reply_to: Vec::new(),
            to: vec![Address::new("", "me@example.com")],
            cc: Vec::new(),
            date: 1_700_000_000 + i64::from(uid) * 60,
            preview: format!("预览内容 {uid}"),
            flags: Flags::default(),
            has_attachments: false,
            size: 128,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
            sender_auth_failed: false,
        }
    }

    #[test]
    fn account_lifecycle_and_default_folders() {
        let mut store = Store::open_in_memory().unwrap();
        let saved = store.add_account(&sample_account("alice@qq.com")).unwrap();
        assert!(saved.id > 0);
        // 重复邮箱应当报错。
        assert!(store.add_account(&sample_account("ALICE@qq.com")).is_err());

        let accounts = store.list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, "alice@qq.com");

        let folders = store.folders_of(saved.id).unwrap();
        assert_eq!(folders.len(), 5);
        assert_eq!(folders[0].role, FolderRole::Inbox);

        store.delete_account(saved.id).unwrap();
        assert!(store.list_accounts().unwrap().is_empty());
        assert!(store.list_folders().unwrap().is_empty());
    }

    #[test]
    fn messages_flags_body_and_trash_flow() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("bob@163.com")).unwrap();
        let folders = store.folders_of(acc.id).unwrap();
        let inbox = folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let trash = folders
            .iter()
            .find(|f| f.role == FolderRole::Trash)
            .unwrap()
            .id;

        let id1 = store
            .upsert_message(&sample_message(acc.id, inbox, 10), Some(1001))
            .unwrap();
        let id2 = store
            .upsert_message(&sample_message(acc.id, inbox, 11), Some(1001))
            .unwrap();
        assert_eq!(store.inbox_unread().unwrap(), 2);

        store
            .save_body(
                id1,
                &MessageBody {
                    text: Some("你好，世界".into()),
                    html: None,
                    attachments: vec![Attachment {
                        index: 0,
                        filename: "report.pdf".into(),
                        mime_type: "application/pdf".into(),
                        size: 4096,
                        content_id: None,
                        inline: false,
                    }],
                },
            )
            .unwrap();
        assert!(store.message(id1).unwrap().unwrap().has_attachments);
        assert_eq!(
            store.body(id1).unwrap().unwrap().text.as_deref(),
            Some("你好，世界")
        );

        // 搜索与排序（新的在前）。
        let all = store.list_messages(inbox, "").unwrap();
        assert_eq!(all.iter().map(|m| m.id).collect::<Vec<_>>(), vec![id2, id1]);
        let hit = store.list_messages(inbox, "#10").unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].id, id1);

        // 标已读、星标。
        store.set_seen(id1, true).unwrap();
        assert_eq!(store.inbox_unread().unwrap(), 1);
        assert!(store.toggle_flagged(id2).unwrap());
        assert!(!store.toggle_flagged(id2).unwrap());

        // 第一次删除移入已删除，第二次彻底删除。
        store.delete_message(id2).unwrap();
        assert_eq!(store.list_messages(inbox, "").unwrap().len(), 1);
        assert_eq!(store.list_messages(trash, "").unwrap().len(), 1);
        assert_eq!(store.inbox_unread().unwrap(), 0);

        store.delete_message(id2).unwrap();
        assert!(store.list_messages(trash, "").unwrap().is_empty());
        assert!(store.message(id2).unwrap().is_none());
    }

    #[test]
    fn uidvalidity_change_invalidates_cached_messages() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store
            .add_account(&sample_account("carol@gmail.com"))
            .unwrap();
        let inbox_folder = store
            .folders_of(acc.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap();

        let (fid, invalidated) = store
            .upsert_folder(&inbox_folder, Some(42), Some(100))
            .unwrap();
        assert!(!invalidated);
        store
            .upsert_message(&sample_message(acc.id, fid, 1), Some(42))
            .unwrap();
        assert_eq!(store.list_messages(fid, "").unwrap().len(), 1);
        assert_eq!(store.folder_sync_state(fid).unwrap().unwrap().max_uid, 1);

        // 相同的 UIDVALIDITY 不清空。
        let (_, invalidated) = store
            .upsert_folder(&inbox_folder, Some(42), Some(101))
            .unwrap();
        assert!(!invalidated);
        assert_eq!(store.list_messages(fid, "").unwrap().len(), 1);

        // UIDVALIDITY 变更后旧邮件缓存被清空。
        let (_, invalidated) = store
            .upsert_folder(&inbox_folder, Some(99), Some(1))
            .unwrap();
        assert!(invalidated);
        assert!(store.list_messages(fid, "").unwrap().is_empty());
        assert_eq!(store.folder(fid).unwrap().unwrap().total, 0);
    }

    /// 收件箱（UIDVALIDITY 7）加一个从没同步过的「已删除」，返回 `(账户, 收件箱, 已删除)`。
    fn inbox_and_unsynced_trash(store: &mut Store) -> (AccountId, FolderId, FolderId) {
        let acc = store.add_account(&sample_account("reset@ex.com")).unwrap();
        let folders = store.folders_of(acc.id).unwrap();
        let of = |role| folders.iter().find(|f| f.role == role).unwrap().id;
        let (inbox, trash) = (of(FolderRole::Inbox), of(FolderRole::Trash));
        store
            .update_folder_sync_state(inbox, Some(7), None)
            .unwrap();
        (acc.id, inbox, trash)
    }

    /// 收件箱里放一封带正文的邮件，删进「已删除」，按服务器返回的新编号回填。
    fn delete_and_bind(
        store: &mut Store,
        (account, inbox, trash): (AccountId, FolderId, FolderId),
        name: &str,
        inbox_uid: u32,
        (uid, uidvalidity): (u32, u32),
    ) -> MessageId {
        let mut msg = sample_message(account, inbox, inbox_uid);
        msg.subject = format!("{name}标题");
        msg.message_id = Some(format!("{name}@ex.com"));
        let id = store.upsert_message(&msg, Some(7)).unwrap();
        let body = MessageBody {
            text: Some(format!("{name}正文")),
            ..MessageBody::default()
        };
        store.save_body(id, &body).unwrap();
        assert!(store.queue_delete_message(id).unwrap());
        let op = store.list_pending_ops(account).unwrap().pop().unwrap();
        assert!(
            store
                .bind_remote_uid_and_complete_op(
                    op.id,
                    op.version,
                    Some(id),
                    trash,
                    uid,
                    uidvalidity
                )
                .unwrap()
        );
        id
    }

    /// 文件夹里每封邮件的 `(UID, 标题, 正文)`，按 UID 排序。
    fn contents(store: &Store, folder: FolderId) -> Vec<(u32, String, Option<String>)> {
        let mut out: Vec<_> = store
            .list_messages(folder, "")
            .unwrap()
            .into_iter()
            .map(|m| {
                let text = store.body(m.id).unwrap().and_then(|b| b.text);
                (m.uid, m.subject, text)
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn bind_does_not_mistake_a_mail_from_before_uid_reset() {
        let mut store = Store::open_in_memory().unwrap();
        let ids = inbox_and_unsynced_trash(&mut store);
        delete_and_bind(&mut store, ids, "旧信", 1, (3, 100));
        // 服务器重置了「已删除」的编号，下一封又分到 UID 3。
        delete_and_bind(&mut store, ids, "新信", 2, (3, 200));
        let expected = [(3, "新信标题".to_owned(), Some("新信正文".to_owned()))];
        assert_eq!(contents(&store, ids.2), expected);

        // 首次同步这个文件夹：同一封邮件保留已下载的正文。
        store
            .update_folder_sync_state(ids.2, Some(200), None)
            .unwrap();
        assert_eq!(contents(&store, ids.2), expected);
    }

    #[test]
    fn first_sync_drops_mails_from_before_uid_reset() {
        let mut store = Store::open_in_memory().unwrap();
        let ids = inbox_and_unsynced_trash(&mut store);
        delete_and_bind(&mut store, ids, "旧信", 1, (3, 100));
        delete_and_bind(&mut store, ids, "新信", 2, (1, 200));
        assert!(
            store
                .update_folder_sync_state(ids.2, Some(200), None)
                .unwrap(),
            "清掉了旧邮件，要通知界面刷新"
        );
        assert_eq!(
            contents(&store, ids.2),
            [(1, "新信标题".to_owned(), Some("新信正文".to_owned()))]
        );
        assert!(
            !store
                .update_folder_sync_state(ids.2, Some(200), None)
                .unwrap()
        );
    }

    #[test]
    fn upsert_after_uid_reset_does_not_keep_the_old_body() {
        let mut store = Store::open_in_memory().unwrap();
        let ids = inbox_and_unsynced_trash(&mut store);
        delete_and_bind(&mut store, ids, "旧信", 1, (3, 100));
        let mut msg = sample_message(ids.0, ids.2, 3);
        msg.subject = "新信标题".into();
        msg.message_id = Some("new@ex.com".into());
        store.upsert_message(&msg, Some(200)).unwrap();
        assert_eq!(
            contents(&store, ids.2),
            [(3, "新信标题".to_owned(), None)],
            "正文要重新下载"
        );
    }

    #[test]
    fn rolled_back_delete_does_not_overwrite_a_mail_from_after_uid_reset() {
        let mut store = Store::open_in_memory().unwrap();
        let (account, _, trash) = inbox_and_unsynced_trash(&mut store);
        let old = sample_message(account, trash, 3);
        let id = store.upsert_message(&old, Some(100)).unwrap();
        // 在「已删除」里彻底删除，还没回写，服务器就重置了编号。
        assert!(store.queue_delete_message(id).unwrap());
        store
            .update_folder_sync_state(trash, Some(200), None)
            .unwrap();
        let mut msg = sample_message(account, trash, 3);
        msg.subject = "新信标题".into();
        msg.message_id = Some("new@ex.com".into());
        store.upsert_message(&msg, Some(200)).unwrap();

        let op = store.list_pending_ops(account).unwrap().pop().unwrap();
        store.rollback_pending_op(op.id, op.version).unwrap();
        assert_eq!(contents(&store, trash), [(3, "新信标题".to_owned(), None)]);
        assert!(store.list_pending_ops(account).unwrap().is_empty());
    }

    #[test]
    fn disk_store_reopens_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("mail.db");
        {
            let mut store = Store::open(&db).unwrap();
            store.add_account(&sample_account("disk@126.com")).unwrap();
        }
        let store = Store::open(&db).unwrap();
        assert_eq!(store.list_accounts().unwrap().len(), 1);
    }

    #[test]
    fn attachments_inline_resources_and_trusted_senders_roundtrip() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("m3@qq.com")).unwrap();
        let inbox = store
            .folders_of(acc.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let msg_id = store
            .upsert_message(&sample_message(acc.id, inbox, 1), Some(1))
            .unwrap();

        store
            .save_attachments(
                msg_id,
                &[
                    AttachmentData {
                        index: 0,
                        filename: "invoice.pdf".into(),
                        mime_type: "application/pdf".into(),
                        content_id: None,
                        inline: false,
                        data: b"%PDF-1.4 demo".to_vec(),
                    },
                    AttachmentData {
                        index: 1,
                        filename: "logo.png".into(),
                        mime_type: "image/png".into(),
                        content_id: Some("logo@mini-mail".into()),
                        inline: true,
                        data: vec![0x89, 0x50, 0x4E, 0x47],
                    },
                ],
            )
            .unwrap();

        let pdf = store.attachment_data(msg_id, 0).unwrap().unwrap();
        assert_eq!(pdf.filename, "invoice.pdf");
        assert_eq!(pdf.data, b"%PDF-1.4 demo");
        assert_eq!(store.stored_attachment_indexes(msg_id).unwrap(), vec![0, 1]);
        assert!(
            store
                .stored_attachment_indexes(msg_id + 999)
                .unwrap()
                .is_empty()
        );

        let inlines = store.inline_resources(msg_id).unwrap();
        assert_eq!(inlines.len(), 1);
        assert_eq!(inlines[0].0, "logo@mini-mail");
        assert_eq!(inlines[0].1, vec![0x89, 0x50, 0x4E, 0x47]);

        assert!(!store.is_sender_trusted("News@Example.COM").unwrap());
        store.set_sender_trusted("News@Example.COM", true).unwrap();
        assert!(store.is_sender_trusted("news@example.com").unwrap());
        assert_eq!(store.trusted_senders().unwrap(), vec!["news@example.com"]);
        store.set_sender_trusted("news@example.com", false).unwrap();
        assert!(!store.is_sender_trusted("news@example.com").unwrap());
    }

    #[test]
    fn drafts_and_sent_messages_roundtrip_with_attachments() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store
            .add_account(&sample_account("compose@qq.com"))
            .unwrap();

        let draft = SavedDraft {
            message_id: None,
            account_id: acc.id,
            to: "alice@example.com".into(),
            cc: "bob@example.com".into(),
            bcc: "secret@example.com".into(),
            subject: "草稿主题".into(),
            body: "这是一封未完成的草稿正文。".into(),
            body_html: None,
            compose_format: ComposeFormat::Markdown,
            in_reply_to: Some("orig-42@example.com".into()),
            references: Some("<orig-42@example.com>".into()),
            reply_to_message: None,
            attachments: vec![AttachmentData {
                index: 0,
                filename: "notes.txt".into(),
                mime_type: "text/plain".into(),
                content_id: None,
                inline: false,
                data: b"hello draft".to_vec(),
            }],
        };

        let id1 = store.save_draft(&draft).unwrap();
        let mut updated = draft.clone();
        updated.message_id = Some(id1);
        updated.subject = "草稿主题（已更新）".into();
        let id2 = store.save_draft(&updated).unwrap();
        assert_eq!(id1, id2);

        let loaded = store.load_draft(id1).unwrap().unwrap();
        assert_eq!(loaded.subject, "草稿主题（已更新）");
        assert_eq!(loaded.bcc, "secret@example.com");
        assert_eq!(loaded.in_reply_to.as_deref(), Some("orig-42@example.com"));
        assert_eq!(loaded.attachments.len(), 1);
        assert_eq!(loaded.attachments[0].data, b"hello draft");

        // 只更新文字：附件行原样保留（传进来的附件不用），附件清单、大小与搜索都照旧
        let mut text_only = updated.clone();
        text_only.subject = "只改了主题".into();
        text_only.body = "改过的正文".into();
        text_only.attachments.clear();
        assert_eq!(store.save_draft_keep_attachments(&text_only).unwrap(), id1);
        let loaded = store.load_draft(id1).unwrap().unwrap();
        assert_eq!(loaded.subject, "只改了主题");
        assert_eq!(loaded.body, "改过的正文");
        assert_eq!(loaded.attachments.len(), 1);
        assert_eq!(loaded.attachments[0].data, b"hello draft");
        let summary = store.message(id1).unwrap().unwrap();
        assert!(summary.has_attachments);
        assert_eq!(
            summary.size as usize,
            "改过的正文".len() + b"hello draft".len()
        );
        let body = store.body(id1).unwrap().unwrap();
        assert_eq!(body.attachments.len(), 1);
        assert_eq!(body.attachments[0].filename, "notes.txt");
        // 没保存过、已删除、换了账户的草稿不能只更新文字
        let mut unsaved = text_only.clone();
        unsaved.message_id = None;
        assert!(store.save_draft_keep_attachments(&unsaved).is_err());
        let other = store.add_account(&sample_account("other@qq.com")).unwrap();
        let mut moved = text_only.clone();
        moved.account_id = other.id;
        assert!(store.save_draft_keep_attachments(&moved).is_err());
        assert_eq!(
            store.load_draft(id1).unwrap().unwrap().attachments.len(),
            1,
            "出错时什么也没改"
        );

        // 发出后删草稿并记入已发送。
        store.delete_draft(id1).unwrap();
        assert!(store.load_draft(id1).unwrap().is_none());

        let outgoing = OutgoingMessage {
            from: Address::new(&acc.display_name, &acc.email),
            to: vec![Address::new("", "alice@example.com")],
            cc: vec![Address::new("", "bob@example.com")],
            bcc: vec![],
            subject: "已发出主题".into(),
            body_text: "已发出正文".into(),
            body_html: None,
            in_reply_to: None,
            references: None,
            attachments: vec![crate::smtp::OutgoingAttachment {
                filename: "notes.txt".into(),
                mime_type: "text/plain".into(),
                data: b"hello sent".to_vec(),
                content_id: None,
            }],
            calendar_part: None,
        };
        let sent_id = store
            .record_sent_message(acc.id, &outgoing, "sent-1@qq.com")
            .unwrap();
        let sent = store.message(sent_id).unwrap().unwrap();
        assert_eq!(sent.subject, "已发出主题");
        assert!(sent.has_attachments);
        assert_eq!(
            store.attachment_data(sent_id, 0).unwrap().unwrap().data,
            b"hello sent"
        );

        // 远端剪枝不得误删本地未同步的乐观已发送记录；远端同步回同 Message-ID 后自动去重替换。
        let sent_fid = sent.folder_id;
        assert_eq!(store.prune_missing_uids(sent_fid, 1, None, &[]).unwrap(), 0);
        assert_eq!(store.list_messages(sent_fid, "").unwrap().len(), 1);
        assert_eq!(
            store.folder_sync_state(sent_fid).unwrap().unwrap().max_uid,
            0
        );

        let mut synced = sent.clone();
        synced.uid = 10;
        store.upsert_message(&synced, Some(77)).unwrap();
        let list = store.list_messages(sent_fid, "").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].uid, 10);
    }

    fn outgoing_with_bcc(acc: &Account, subject: &str) -> OutgoingMessage {
        OutgoingMessage {
            from: Address::new(&acc.display_name, &acc.email),
            to: vec![Address::new("", "alice@example.com")],
            cc: vec![],
            bcc: vec![
                Address::new("归档", "archive@example.com"),
                Address::new("", "boss@example.com"),
            ],
            subject: subject.into(),
            body_text: "正文".into(),
            ..OutgoingMessage::default()
        }
    }

    #[test]
    fn sent_message_bcc_is_recorded_and_survives_server_copy_sync() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("bcc@qq.com")).unwrap();
        let outgoing = outgoing_with_bcc(&acc, "带密送");
        let sent_id = store
            .record_sent_message(acc.id, &outgoing, "bcc-1@qq.com")
            .unwrap();
        assert_eq!(store.message_bcc(sent_id).unwrap(), outgoing.bcc);

        // 服务器上的副本没有 Bcc 头：占位行原地升级成真实 UID，密送仍在。
        let mut synced = store.message(sent_id).unwrap().unwrap();
        synced.uid = 10;
        let synced_id = store.upsert_message(&synced, Some(77)).unwrap();
        assert_eq!(synced_id, sent_id);
        assert_eq!(store.message_bcc(sent_id).unwrap(), outgoing.bcc);
        // 正文下载回来时 Bcc 头为空，不能把本地记下的密送冲掉。
        store.save_message_bcc(sent_id, &[]).unwrap();
        assert_eq!(store.message_bcc(sent_id).unwrap(), outgoing.bcc);

        // 真实行先到、占位行后被清掉时，密送挪给真实行。
        let second = outgoing_with_bcc(&acc, "带密送 2");
        let placeholder = store
            .record_sent_message(acc.id, &second, "bcc-2@qq.com")
            .unwrap();
        let mut real = store.message(placeholder).unwrap().unwrap();
        real.uid = 20;
        real.message_id = Some("other@qq.com".into());
        let real_id = store.upsert_message(&real, Some(77)).unwrap();
        assert_ne!(real_id, placeholder);
        assert!(store.message_bcc(real_id).unwrap().is_empty());
        real.message_id = Some("bcc-2@qq.com".into());
        let merged_id = store.upsert_message(&real, Some(77)).unwrap();
        assert_eq!(merged_id, real_id);
        assert!(store.message(placeholder).unwrap().is_none());
        assert_eq!(store.message_bcc(real_id).unwrap(), second.bcc);
    }

    #[test]
    fn message_bcc_from_server_header_and_defaults_to_empty() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("hdr@qq.com")).unwrap();
        let sent = store
            .folders_of(acc.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Sent)
            .unwrap()
            .id;
        let id = store
            .upsert_message(&sample_message(acc.id, sent, 3), Some(1))
            .unwrap();
        assert!(store.message_bcc(id).unwrap().is_empty());
        assert!(store.message_bcc(9_999).unwrap().is_empty());

        let bcc = vec![Address::new("", "hidden@example.com")];
        store.save_message_bcc(id, &bcc).unwrap();
        assert_eq!(store.message_bcc(id).unwrap(), bcc);
        // 之后重新同步信头（摘要里没有密送）不影响已记下的密送。
        store
            .upsert_message(&sample_message(acc.id, sent, 3), Some(1))
            .unwrap();
        assert_eq!(store.message_bcc(id).unwrap(), bcc);
    }

    #[test]
    fn fts5_searches_html_body_chinese_and_global_folders_and_settings_roundtrip() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("fts@qq.com")).unwrap();
        let folders = store.folders_of(acc.id).unwrap();
        let inbox = folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let sent = folders
            .iter()
            .find(|f| f.role == FolderRole::Sent)
            .unwrap()
            .id;

        let id_inbox = store
            .upsert_message(&sample_message(acc.id, inbox, 1), Some(1))
            .unwrap();
        store
            .save_body(
                id_inbox,
                &MessageBody {
                    text: None,
                    html: Some(
                        "<p>请查收第四季度<b>预算审批清单</b>与 QuarterlyReview 文档。</p>".into(),
                    ),
                    attachments: Vec::new(),
                },
            )
            .unwrap();

        let id_sent = store
            .upsert_message(&sample_message(acc.id, sent, 2), Some(1))
            .unwrap();
        store
            .save_body(
                id_sent,
                &MessageBody {
                    text: Some("这是跨文件夹搜索独有的密码箱审计条目 alphaomega。".into()),
                    html: None,
                    attachments: Vec::new(),
                },
            )
            .unwrap();

        // 正文 HTML 里的中文子串（主题与预览都不包含）。
        let cn_hits = store.list_messages(inbox, "预算审批").unwrap();
        assert_eq!(cn_hits.len(), 1);
        assert_eq!(cn_hits[0].id, id_inbox);

        // 英文前缀走 FTS5 索引命中 HTML 正文。
        let en_hits = store.search_messages(Some(inbox), "Quarterly").unwrap();
        assert_eq!(en_hits.len(), 1);
        assert_eq!(en_hits[0].id, id_inbox);

        // 全局跨文件夹搜索可从收件箱外找到“已发送”正文里的关键字。
        let global_hits = store.search_messages(None, "密码箱审计 alpha").unwrap();
        assert_eq!(global_hits.len(), 1);
        assert_eq!(global_hits[0].id, id_sent);

        // 账户档案与签名更新。
        store
            .update_account_profile(acc.id, "林小满", "--\n来自 mini-mail")
            .unwrap();
        let updated_acc = store.account(acc.id).unwrap().unwrap();
        assert_eq!(updated_acc.display_name, "林小满");
        assert_eq!(updated_acc.signature, "--\n来自 mini-mail");

        // 账户备注更新、规整与清空（不影响发件人名称与签名）。
        let saved_note = store.update_account_note(acc.id, "  工作\n主号  ").unwrap();
        assert_eq!(saved_note, "工作 主号");
        let noted_acc = store.account(acc.id).unwrap().unwrap();
        assert_eq!(noted_acc.note, "工作 主号");
        assert_eq!(noted_acc.display_name, "林小满");
        assert_eq!(noted_acc.signature, "--\n来自 mini-mail");

        let cleared_note = store.update_account_note(acc.id, "   ").unwrap();
        assert!(cleared_note.is_empty());
        assert_eq!(store.account(acc.id).unwrap().unwrap().note, "");
        assert!(store.update_account_note(999_999, "不存在").is_err());

        // 应用设置读写往返。
        let mut settings = store.load_settings().unwrap();
        assert!(settings.close_to_tray);
        assert_eq!(
            settings.motion,
            crate::model::MotionPreference::Standard,
            "未保存过设置时应默认使用标准动效"
        );
        settings.close_to_tray = false;
        settings.poll_interval_mins = 15;
        settings.theme = crate::model::ThemeMode::Dark;
        settings.motion = crate::model::MotionPreference::Reduced;
        settings.notifications_enabled = false;
        settings.custom_notifications = false;
        settings.mark_read_on_copy_otp = true;
        settings.default_plain_text = true;
        store.save_settings(&settings).unwrap();
        assert_eq!(store.load_settings().unwrap(), settings);

        // 删除账户后 FTS5 索引也同步清空，不留孤儿行。
        store.delete_account(acc.id).unwrap();
        assert!(store.search_messages(None, "Quarterly").unwrap().is_empty());
    }

    #[test]
    fn known_contacts_deduplicates_and_prefers_named_entries() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store
            .add_account(&sample_account("me@example.com"))
            .unwrap();
        let inbox = store.folders_of(acc.id).unwrap()[0].id;

        // 较新的邮件只有邮箱没有姓名。
        store
            .upsert_message(
                &MessageSummary {
                    id: 0,
                    account_id: acc.id,
                    folder_id: inbox,
                    uid: 2,
                    message_id: None,
                    subject: "new".into(),
                    from: Some(Address::new("", "HAN@Example.com")),
                    reply_to: vec![],
                    to: vec![Address::new("张伟", "zw@example.com")],
                    cc: vec![],
                    date: 200,
                    preview: String::new(),
                    flags: Flags::default(),
                    has_attachments: false,
                    size: 10,
                    in_reply_to: None,
                    references: None,
                    sender_auth_aligned: true,
                    sender_auth_failed: false,
                },
                Some(1),
            )
            .unwrap();
        // 较旧的邮件带了姓名，应回填到同一联系人记录上。
        store
            .upsert_message(
                &MessageSummary {
                    id: 0,
                    account_id: acc.id,
                    folder_id: inbox,
                    uid: 1,
                    message_id: None,
                    subject: "old".into(),
                    from: Some(Address::new("韩梅梅", "han@example.com")),
                    reply_to: vec![],
                    to: vec![],
                    cc: vec![Address::new("王芳", "wf@example.com")],
                    date: 100,
                    preview: String::new(),
                    flags: Flags::default(),
                    has_attachments: false,
                    size: 10,
                    in_reply_to: None,
                    references: None,
                    sender_auth_aligned: true,
                    sender_auth_failed: false,
                },
                Some(1),
            )
            .unwrap();

        let contacts = store.known_contacts(50).unwrap();
        assert_eq!(contacts.len(), 3);
        assert_eq!(contacts[0].email, "HAN@Example.com");
        assert_eq!(contacts[0].name.as_deref(), Some("韩梅梅"));
        assert_eq!(contacts[1].email, "zw@example.com");
        assert_eq!(contacts[2].email, "wf@example.com");
    }

    #[test]
    fn migrates_legacy_v1_database_cleanly_to_latest_schema() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy_v1.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    display_name TEXT NOT NULL,
                    email TEXT NOT NULL UNIQUE,
                    login TEXT NOT NULL,
                    imap_host TEXT NOT NULL,
                    imap_port INTEGER NOT NULL,
                    imap_security TEXT NOT NULL,
                    smtp_host TEXT NOT NULL,
                    smtp_port INTEGER NOT NULL,
                    smtp_security TEXT NOT NULL,
                    auth_method TEXT NOT NULL,
                    signature TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE folders (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                    path TEXT NOT NULL,
                    delimiter TEXT,
                    role TEXT NOT NULL,
                    selectable INTEGER NOT NULL DEFAULT 1,
                    uidvalidity INTEGER,
                    uidnext INTEGER,
                    unread INTEGER NOT NULL DEFAULT 0,
                    total INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(account_id, path)
                );
                CREATE TABLE messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
                    uid INTEGER NOT NULL,
                    uidvalidity INTEGER,
                    message_id TEXT,
                    subject TEXT NOT NULL DEFAULT '',
                    from_name TEXT,
                    from_email TEXT,
                    to_json TEXT NOT NULL DEFAULT '[]',
                    cc_json TEXT NOT NULL DEFAULT '[]',
                    date INTEGER NOT NULL DEFAULT 0,
                    preview TEXT NOT NULL DEFAULT '',
                    seen INTEGER NOT NULL DEFAULT 0,
                    flagged INTEGER NOT NULL DEFAULT 0,
                    answered INTEGER NOT NULL DEFAULT 0,
                    draft INTEGER NOT NULL DEFAULT 0,
                    has_attachments INTEGER NOT NULL DEFAULT 0,
                    size INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(folder_id, uid)
                );
                CREATE TABLE message_bodies (
                    message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
                    text TEXT,
                    html TEXT,
                    attachments_json TEXT NOT NULL DEFAULT '[]'
                );
                INSERT INTO accounts VALUES (1,'老用户','old@ex.com','old@ex.com','imap.ex.com',993,'tls','smtp.ex.com',465,'tls','password','',1700000000);
                INSERT INTO folders VALUES (1,1,'INBOX','/','inbox',1,77,2,1,1);
                INSERT INTO messages VALUES (1,1,1,1,77,'m1@ex.com','老邮件主题','张三','z@ex.com','[]','[]',1700000100,'旧预览',0,0,0,0,0,64);
                INSERT INTO message_bodies VALUES (1,'历史正文内容关键字legacyok',NULL,'[]');
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let store = Store::open(&db).unwrap();
        let ver: i32 = store
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        let hits = store.search_messages(None, "legacyok").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].subject, "老邮件主题");
        // 再次打开验证幂等，并验证迁移后可正常更新备注。
        drop(store);
        let mut reopened = Store::open(&db).unwrap();
        let accounts = reopened.list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].note, "");
        assert_eq!(accounts[0].group_id, None);
        reopened
            .update_account_note(accounts[0].id, "老邮箱")
            .unwrap();
        assert_eq!(
            reopened.account(accounts[0].id).unwrap().unwrap().note,
            "老邮箱"
        );
        let group = reopened.create_account_group("工作").unwrap();
        reopened
            .set_account_group(accounts[0].id, Some(group.id))
            .unwrap();
        assert_eq!(
            reopened.account(accounts[0].id).unwrap().unwrap().group_id,
            Some(group.id)
        );
    }

    #[test]
    fn reconcile_folders_migrates_local_drafts_instead_of_cascade_deleting() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store
            .add_account(&sample_account("drafts@163.com"))
            .unwrap();
        let draft_id = store
            .save_draft(&SavedDraft {
                message_id: None,
                account_id: acc.id,
                to: "bob@example.com".into(),
                subject: "绝不能丢失的本地草稿".into(),
                body: "草稿正文内容".into(),
                ..SavedDraft::default()
            })
            .unwrap();

        // 服务器返回的文件夹列表把草稿箱命名为中文“草稿箱”，不含默认的 “Drafts”。
        let folders = store
            .reconcile_folders(
                acc.id,
                &[
                    RemoteFolder {
                        path: "INBOX".into(),
                        delimiter: Some('/'),
                        role: FolderRole::Inbox,
                        selectable: true,
                    },
                    RemoteFolder {
                        path: "草稿箱".into(),
                        delimiter: Some('/'),
                        role: FolderRole::Drafts,
                        selectable: true,
                    },
                ],
            )
            .unwrap();
        let cn_drafts = folders
            .iter()
            .find(|f| f.path == "草稿箱")
            .expect("应存在服务器草稿箱");
        let loaded = store
            .load_draft(draft_id)
            .unwrap()
            .expect("草稿应迁移到中文草稿箱而不能被级联删掉");
        assert_eq!(loaded.subject, "绝不能丢失的本地草稿");
        let list = store.list_messages(cn_drafts.id, "").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, draft_id);
    }

    #[test]
    fn optimistic_move_uses_placeholder_uid_and_never_pollutes_dest_max_uid() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("move@qq.com")).unwrap();
        let folders = store.folders_of(acc.id).unwrap();
        let inbox = folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let trash = folders
            .iter()
            .find(|f| f.role == FolderRole::Trash)
            .unwrap()
            .id;

        let msg_id = store
            .upsert_message(&sample_message(acc.id, inbox, 50), Some(1001))
            .unwrap();
        assert!(store.queue_delete_message(msg_id).unwrap());

        // Trash 还没同步过，乐观移入的占位行不得污染 Trash 的 max_uid（必须仍为 0）！
        let trash_state = store.folder_sync_state(trash).unwrap().unwrap();
        assert_eq!(trash_state.max_uid, 0);
        let moved = store.message(msg_id).unwrap().unwrap();
        assert_eq!(moved.folder_id, trash);
        assert!(moved.uid >= LOCAL_UID_BASE);

        // 服务器随后在 Trash 同步回真实邮件 UID 1（别人的信）和 UID 2（刚删过去的这封，同 Message-ID）。
        let mut other = sample_message(acc.id, trash, 1);
        other.message_id = Some("other-trash-1@example.com".into());
        store.upsert_message(&other, Some(2002)).unwrap();

        let mut synced_moved = sample_message(acc.id, trash, 2);
        synced_moved.message_id = Some("msg-50@example.com".into());
        let upgraded_id = store.upsert_message(&synced_moved, Some(2002)).unwrap();
        assert_eq!(upgraded_id, msg_id, "应就地升级占位行保留原 MessageId");

        let list = store.list_messages(trash, "").unwrap();
        assert_eq!(list.len(), 2, "两封信都应完好存在，无重复无丢信");
        assert_eq!(store.folder_sync_state(trash).unwrap().unwrap().max_uid, 2);
    }

    #[test]
    fn delete_account_cleans_all_tables_and_settings_serde_default_is_backward_compatible() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cleanup.db");
        let mut store = Store::open(&db).unwrap();
        let acc = store.add_account(&sample_account("del@ex.com")).unwrap();
        let inbox = store
            .folders_of(acc.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let msg_id = store
            .upsert_message(&sample_message(acc.id, inbox, 1), Some(10))
            .unwrap();
        store
            .save_message_content(
                msg_id,
                &MessageBody {
                    text: Some("敏感正文".into()),
                    html: None,
                    attachments: vec![Attachment {
                        index: 0,
                        filename: "a.bin".into(),
                        mime_type: "application/octet-stream".into(),
                        size: 4,
                        content_id: None,
                        inline: false,
                    }],
                },
                &[AttachmentData {
                    index: 0,
                    filename: "a.bin".into(),
                    mime_type: "application/octet-stream".into(),
                    content_id: None,
                    inline: false,
                    data: vec![1, 2, 3, 4],
                }],
                "敏感正文",
                Some(SenderAuthStatus::Passed),
            )
            .unwrap();
        store.queue_set_seen(msg_id, true).unwrap();

        store.delete_account(acc.id).unwrap();
        for table in [
            "accounts",
            "folders",
            "messages",
            "message_bodies",
            "message_attachments",
            "pending_ops",
            "messages_fts",
        ] {
            let count: i64 = store
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0, "删除账户后表 {table} 必须清空");
        }

        // AppSettings 缺少字段的老版本 JSON 反序列化不应报错或整体重置。
        let partial: AppSettings = serde_json::from_str(r#"{"close_to_tray": false}"#).unwrap();
        assert!(!partial.close_to_tray);
        assert_eq!(partial.poll_interval_mins, 5);
        assert!(partial.notifications_enabled);
        assert!(partial.custom_notifications);
        assert!(!partial.mark_read_on_copy_otp);
    }

    #[test]
    fn concurrent_writers_succeed_without_busy_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("concurrent.db");
        let (acc_id, inbox_id) = {
            let mut store = Store::open(&db).unwrap();
            let acc = store.add_account(&sample_account("conc@ex.com")).unwrap();
            let inbox = store
                .folders_of(acc.id)
                .unwrap()
                .into_iter()
                .find(|f| f.role == FolderRole::Inbox)
                .unwrap()
                .id;
            (acc.id, inbox)
        };

        let handles: Vec<_> = (0u32..6)
            .map(|worker| {
                let db_path = db.clone();
                std::thread::spawn(move || {
                    let mut store = Store::open(&db_path).unwrap();
                    for i in 1..=20 {
                        let uid = worker * 100 + i;
                        let id = store
                            .upsert_message(&sample_message(acc_id, inbox_id, uid), Some(1))
                            .unwrap();
                        store.queue_set_seen(id, i % 2 == 0).unwrap();
                        store.queue_toggle_flagged(id).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let store = Store::open(&db).unwrap();
        assert_eq!(store.list_messages(inbox_id, "").unwrap().len(), 120);
    }

    #[test]
    fn structured_search_covers_recipients_attachments_dates_status_and_negation() {
        use crate::search::local_day_start_timestamp;
        use chrono::NaiveDate;

        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("adv@ex.com")).unwrap();
        let inbox = store
            .folders_of(acc.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;

        let mut m1 = sample_message(acc.id, inbox, 1);
        m1.subject = "第四季度财务对账单".into();
        m1.from = Some(Address::new("财务部", "finance@corp.com"));
        m1.to = vec![Address::new("王小明", "wang@corp.com")];
        m1.cc = vec![Address::new("审计组", "audit@corp.com")];
        m1.date = local_day_start_timestamp(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()) + 3600;
        m1.flags = Flags {
            seen: false,
            flagged: true,
            ..Flags::default()
        };
        let id1 = store.upsert_message(&m1, Some(1)).unwrap();
        store
            .save_body(
                id1,
                &MessageBody {
                    text: Some("请核对本季度的预算明细与电子发票。".into()),
                    html: None,
                    attachments: vec![
                        Attachment {
                            index: 0,
                            filename: "电子发票-Q4.pdf".into(),
                            mime_type: "application/pdf".into(),
                            size: 1024,
                            content_id: None,
                            inline: false,
                        },
                        Attachment {
                            index: 1,
                            filename: "company-logo.png".into(),
                            mime_type: "image/png".into(),
                            size: 512,
                            content_id: Some("logo@corp".into()),
                            inline: true,
                        },
                    ],
                },
            )
            .unwrap();

        let mut m2 = sample_message(acc.id, inbox, 2);
        m2.subject = "促销活动推广通知".into();
        m2.from = Some(Address::new("营销中心", "promo@shop.com"));
        m2.to = vec![Address::new("普通用户", "user@ex.com")];
        m2.date = local_day_start_timestamp(NaiveDate::from_ymd_opt(2026, 11, 20).unwrap()) + 3600;
        m2.flags = Flags {
            seen: true,
            flagged: false,
            ..Flags::default()
        };
        let id2 = store.upsert_message(&m2, Some(1)).unwrap();
        store
            .save_body(
                id2,
                &MessageBody {
                    text: Some("限时促销，点击领取优惠券。".into()),
                    html: None,
                    attachments: Vec::new(),
                },
            )
            .unwrap();

        // 按附件名与自由词均可搜到非内嵌附件，且内嵌 cid: 图片不被当作可下载附件命中。
        let att_hits = store.search_hits(Some(inbox), "filename:pdf").unwrap();
        assert_eq!(att_hits.len(), 1);
        assert_eq!(att_hits[0].message.id, id1);
        assert_eq!(
            att_hits[0].snippet.as_deref(),
            Some("附件：电子发票-Q4.pdf")
        );
        assert!(
            store
                .search_messages(Some(inbox), "filename:company-logo")
                .unwrap()
                .is_empty()
        );

        // 按收件人与抄送搜索，并验证 snippet 说明命中位置。
        let to_hits = store.search_hits(Some(inbox), "to:wang@corp.com").unwrap();
        assert_eq!(to_hits.len(), 1);
        assert_eq!(to_hits[0].message.id, id1);
        let cc_hits = store.search_hits(Some(inbox), "cc:审计组").unwrap();
        assert_eq!(cc_hits.len(), 1);
        assert_eq!(cc_hits[0].message.id, id1);
        assert_eq!(
            cc_hits[0].snippet.as_deref(),
            Some("抄送：审计组 <audit@corp.com>")
        );

        // 状态 + 日期 + 排除组合下推。
        let combo = store
            .search_messages(
                Some(inbox),
                "has:attachment is:unread is:flagged after:2026-12-01 before:2026-12-12 -促销",
            )
            .unwrap();
        assert_eq!(combo.len(), 1);
        assert_eq!(combo[0].id, id1);

        // 排除词能准确滤掉命中的邮件。
        assert!(
            store
                .search_messages(Some(inbox), "财务 -电子发票")
                .unwrap()
                .is_empty()
        );
        // 矛盾条件（同为已读与未读）直接短路为空。
        assert!(
            store
                .search_messages(Some(inbox), "is:read is:unread")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pending_ops_version_prevents_in_flight_complete_from_dropping_newer_flag() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("race@ex.com")).unwrap();
        let inbox = store
            .folders_of(acc.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let msg_id = store
            .upsert_message(&sample_message(acc.id, inbox, 10), Some(100))
            .unwrap();

        // 1. 用户标已读 -> 入队 version=1。
        assert!(store.queue_set_seen(msg_id, true).unwrap());
        let ops_v1 = store.list_pending_ops(acc.id).unwrap();
        assert_eq!(ops_v1.len(), 1);
        assert_eq!(ops_v1[0].version, 1);
        let op_id = ops_v1[0].id;

        // 2. 同步线程正在回写 version=1（seen=true）期间，用户立刻又改回未读 -> 合并行且 version 递增为 2。
        assert!(store.queue_set_seen(msg_id, false).unwrap());

        // 3. 同步线程完成旧版本 version=1 并调用 complete_pending_op(op_id, 1) -> 不得删掉 version=2！
        let deleted = store.complete_pending_op(op_id, 1).unwrap();
        assert!(!deleted, "旧版本号完成时不得误删已更新的新指令");

        let remaining = store.list_pending_ops(acc.id).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, op_id);
        assert_eq!(remaining[0].version, 2);
        assert!(matches!(
            remaining[0].kind,
            PendingOpKind::SetSeen { seen: false, .. }
        ));

        // 4. 同样，若旧版本 version=1 尝试回滚，也不得覆盖用户已改成的 version=2 状态。
        assert!(store.rollback_pending_op(op_id, 1).unwrap().is_none());
        assert!(!store.message(msg_id).unwrap().unwrap().flags.seen);

        // 5. 同步线程下一轮执行完 version=2 后按版本号 2 完成 -> 正确移除。
        assert!(store.complete_pending_op(op_id, 2).unwrap());
        assert!(store.list_pending_ops(acc.id).unwrap().is_empty());
    }

    #[test]
    fn placeholder_row_queues_followup_flags_chains_moves_and_upgrades_to_expunge() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("chain@ex.com")).unwrap();
        let folders = store
            .reconcile_folders(
                acc.id,
                &[
                    RemoteFolder {
                        path: "INBOX".into(),
                        delimiter: Some('/'),
                        role: FolderRole::Inbox,
                        selectable: true,
                    },
                    RemoteFolder {
                        path: "Archive".into(),
                        delimiter: Some('/'),
                        role: FolderRole::Archive,
                        selectable: true,
                    },
                    RemoteFolder {
                        path: "Trash".into(),
                        delimiter: Some('/'),
                        role: FolderRole::Trash,
                        selectable: true,
                    },
                ],
            )
            .unwrap();
        let inbox = folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let archive = folders
            .iter()
            .find(|f| f.role == FolderRole::Archive)
            .unwrap()
            .id;
        let trash = folders
            .iter()
            .find(|f| f.role == FolderRole::Trash)
            .unwrap()
            .id;

        // 场景 A：移动 A -> B 后立刻标已读、加星标，随后 COPYUID 绑定真实 UID 后所有后续操作自动回填。
        let m1 = store
            .upsert_message(&sample_message(acc.id, inbox, 11), Some(77))
            .unwrap();
        assert!(store.queue_move_message(m1, archive).unwrap());
        assert!(
            store.queue_set_seen(m1, true).unwrap(),
            "占位行标已读必须入队"
        );
        assert!(
            store.queue_toggle_flagged(m1).unwrap().unwrap().1,
            "占位行加星标必须入队"
        );
        let ops = store.list_pending_ops(acc.id).unwrap();
        assert_eq!(ops.len(), 3);
        let move_op = &ops[0];
        assert!(
            store
                .bind_remote_uid_and_complete_op(
                    move_op.id,
                    move_op.version,
                    Some(m1),
                    archive,
                    501,
                    88
                )
                .unwrap()
        );
        let after_bind = store.list_pending_ops(acc.id).unwrap();
        assert_eq!(after_bind.len(), 2);
        for op in &after_bind {
            let resolved = store.resolve_pending_op_target(op.id).unwrap().unwrap();
            assert_eq!(resolved, (archive, 501, Some(88)));
        }
        for op in after_bind {
            store.complete_pending_op(op.id, op.version).unwrap();
        }

        // 场景 B：离线连续移动 inbox -> archive -> trash，应合并为一条 inbox -> trash。
        let m2 = store
            .upsert_message(&sample_message(acc.id, inbox, 12), Some(77))
            .unwrap();
        assert!(store.queue_move_message(m2, archive).unwrap());
        assert!(store.queue_move_message(m2, trash).unwrap());
        let ops_b = store.list_pending_ops(acc.id).unwrap();
        assert_eq!(ops_b.len(), 1);
        assert!(matches!(
            ops_b[0].kind,
            PendingOpKind::Move {
                from_folder_id,
                dest_folder_id,
                uid: 12,
                uidvalidity: Some(77),
            } if from_folder_id == inbox && dest_folder_id == trash
        ));

        // 场景 C：在垃圾箱里的占位行立刻彻底删除，应升级为对原文件夹 UID 12 的彻底删除，不复活。
        assert!(store.queue_delete_message(m2).unwrap());
        assert!(store.message(m2).unwrap().is_none());
        let ops_c = store.list_pending_ops(acc.id).unwrap();
        assert_eq!(ops_c.len(), 1);
        assert!(matches!(
            ops_c[0].kind,
            PendingOpKind::Delete {
                folder_id,
                dest_trash_id: None,
                uid: 12,
                uidvalidity: Some(77),
            } if folder_id == inbox
        ));
        store
            .complete_pending_op(ops_c[0].id, ops_c[0].version)
            .unwrap();

        // 场景 D：无 COPYUID 孤立占位行可被清理。
        let m3 = store
            .upsert_message(&sample_message(acc.id, inbox, 13), Some(77))
            .unwrap();
        store.move_message(m3, archive).unwrap();
        assert_eq!(store.cleanup_orphaned_placeholders(archive).unwrap(), 1);
        assert!(store.message(m3).unwrap().is_none());
    }

    #[test]
    fn folder_management_mark_all_seen_and_html_draft_roundtrip() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("mgr@ex.com")).unwrap();
        let inbox = store
            .folders_of(acc.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;

        // 1. 全部标为已读并入队 pending_ops。
        let _m1 = store
            .upsert_message(&sample_message(acc.id, inbox, 1), Some(99))
            .unwrap();
        let _m2 = store
            .upsert_message(&sample_message(acc.id, inbox, 2), Some(99))
            .unwrap();
        assert_eq!(store.inbox_unread().unwrap(), 2);
        let (marked, queued) = store.queue_mark_folder_all_seen(inbox).unwrap();
        assert_eq!(marked, 2);
        assert!(queued);
        assert_eq!(store.inbox_unread().unwrap(), 0);
        assert_eq!(store.list_pending_ops(acc.id).unwrap().len(), 2);

        // 2. 自定义文件夹创建、重命名（含子文件夹级联）、删除，以及系统文件夹保护。
        let work = store
            .create_folder(acc.id, "工作", Some('/'), FolderRole::Other)
            .unwrap();
        let sub = store
            .create_folder(acc.id, "工作/项目A", Some('/'), FolderRole::Other)
            .unwrap();
        let renamed = store.rename_folder(work.id, "研发").unwrap();
        assert_eq!(renamed.path, "研发");
        assert_eq!(store.folder(sub.id).unwrap().unwrap().path, "研发/项目A");
        assert!(store.rename_folder(inbox, "NewInbox").is_err());
        assert!(store.delete_folder(inbox).is_err());
        assert_eq!(store.delete_folder(sub.id).unwrap(), "研发/项目A");
        assert!(store.folder(sub.id).unwrap().is_none());

        // 3. 草稿与已发送邮件的 HTML 正文持久化和回读。
        let draft_id = store
            .save_draft(&SavedDraft {
                account_id: acc.id,
                to: "bob@ex.com".into(),
                subject: "Re: 测试".into(),
                body: "收到".into(),
                body_html: Some("<p>收到</p><blockquote>原内容</blockquote>".into()),
                ..SavedDraft::default()
            })
            .unwrap();
        let loaded = store.load_draft(draft_id).unwrap().unwrap();
        assert_eq!(
            loaded.body_html.as_deref(),
            Some("<p>收到</p><blockquote>原内容</blockquote>")
        );
    }

    #[test]
    fn account_groups_crud_reorder_and_delete_preserves_accounts() {
        let mut store = Store::open_in_memory().unwrap();
        let a1 = store.add_account(&sample_account("work@ex.com")).unwrap();
        let a2 = store.add_account(&sample_account("life@ex.com")).unwrap();
        assert_eq!(a1.group_id, None);
        assert!(store.list_account_groups().unwrap().is_empty());

        // 空名称与重名（大小写不敏感）均应拒绝。
        assert!(store.create_account_group("   \n\t ").is_err());
        let g_work = store.create_account_group("  工作 \t 邮箱 ").unwrap();
        assert_eq!(g_work.name, "工作 邮箱");
        assert_eq!(g_work.sort_order, 0);
        assert!(!g_work.collapsed);
        assert!(store.create_account_group("工作 邮箱").is_err());

        let g_personal = store.create_account_group("Personal").unwrap();
        assert_eq!(g_personal.sort_order, 1);
        assert!(store.create_account_group("personal").is_err());

        // 分配账户、折叠与重命名。
        store.set_account_group(a1.id, Some(g_work.id)).unwrap();
        store.set_account_group(a2.id, Some(g_personal.id)).unwrap();
        assert!(store.set_account_group(a1.id, Some(999_999)).is_err());
        assert!(store.set_account_group(999_999, Some(g_work.id)).is_err());
        assert_eq!(
            store.account(a1.id).unwrap().unwrap().group_id,
            Some(g_work.id)
        );

        let renamed = store.rename_account_group(g_work.id, "公司项目").unwrap();
        assert_eq!(renamed, "公司项目");
        assert!(store.rename_account_group(g_work.id, "personal").is_err());
        assert!(store.rename_account_group(g_work.id, "   ").is_err());

        store.set_account_group_collapsed(g_work.id, true).unwrap();
        assert!(
            store
                .list_account_groups()
                .unwrap()
                .into_iter()
                .find(|g| g.id == g_work.id)
                .unwrap()
                .collapsed
        );

        // 重排分组顺序。
        store
            .reorder_account_groups(&[g_personal.id, g_work.id])
            .unwrap();
        let ordered: Vec<AccountGroupId> = store
            .list_account_groups()
            .unwrap()
            .into_iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(ordered, vec![g_personal.id, g_work.id]);

        // 删除分组不会删除账户，原组内账户回到未分组；更新账户常规设置不丢失分组归属。
        let mut updated_a2 = store.account(a2.id).unwrap().unwrap();
        updated_a2.display_name = "改名后的用户".into();
        store.update_account(&updated_a2).unwrap();
        assert_eq!(
            store.account(a2.id).unwrap().unwrap().group_id,
            Some(g_personal.id)
        );

        store.delete_account_group(g_work.id).unwrap();
        assert_eq!(store.account(a1.id).unwrap().unwrap().group_id, None);
        assert_eq!(
            store.account(a2.id).unwrap().unwrap().group_id,
            Some(g_personal.id)
        );
        assert_eq!(store.list_account_groups().unwrap().len(), 1);

        // 账户排序与原子跨组定位。
        let a3 = store.add_account(&sample_account("third@ex.com")).unwrap();
        store.reorder_accounts(&[a3.id, a2.id, a1.id]).unwrap();
        let acc_order: Vec<AccountId> = store
            .list_accounts()
            .unwrap()
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(acc_order, vec![a3.id, a2.id, a1.id]);

        store
            .move_account_to_group_and_reorder(a1.id, Some(g_personal.id), &[a1.id, a2.id, a3.id])
            .unwrap();
        let after = store.list_accounts().unwrap();
        let after_ids: Vec<AccountId> = after.iter().map(|a| a.id).collect();
        assert_eq!(after_ids, vec![a1.id, a2.id, a3.id]);
        assert_eq!(after[0].group_id, Some(g_personal.id));
    }

    #[test]
    fn unified_role_listing_and_scoped_search_aggregate_across_accounts() {
        let mut store = Store::open_in_memory().unwrap();
        let a1 = store.add_account(&sample_account("a1@ex.com")).unwrap();
        let a2 = store.add_account(&sample_account("a2@ex.com")).unwrap();
        let a1_folders = store.folders_of(a1.id).unwrap();
        let a2_folders = store.folders_of(a2.id).unwrap();
        let a1_inbox = a1_folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let a1_sent = a1_folders
            .iter()
            .find(|f| f.role == FolderRole::Sent)
            .unwrap()
            .id;
        let a2_inbox = a2_folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;

        let make_msg = |account_id, folder_id, uid, subject: &str, date| MessageSummary {
            id: 0,
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("m-{uid}@ex.com")),
            subject: subject.into(),
            from: Some(Address::new("测试", "sender@ex.com")),
            reply_to: Vec::new(),
            to: vec![Address::new("", "me@ex.com")],
            cc: Vec::new(),
            date,
            preview: subject.into(),
            flags: Flags::default(),
            has_attachments: false,
            size: 128,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
            sender_auth_failed: false,
        };
        store
            .upsert_message(&make_msg(a1.id, a1_inbox, 1, "项目报告 Alpha", 100), None)
            .unwrap();
        store
            .upsert_message(&make_msg(a2.id, a2_inbox, 2, "项目报告 Beta", 200), None)
            .unwrap();
        store
            .upsert_message(&make_msg(a1.id, a1_sent, 3, "项目报告 已发", 300), None)
            .unwrap();

        let unified_inbox = store
            .list_messages_by_role_limited(FolderRole::Inbox, None)
            .unwrap();
        assert_eq!(unified_inbox.len(), 2);
        assert_eq!(unified_inbox[0].subject, "项目报告 Beta");
        assert_eq!(unified_inbox[1].subject, "项目报告 Alpha");

        let limited = store
            .list_messages_by_role_limited(FolderRole::Inbox, Some(1))
            .unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].subject, "项目报告 Beta");

        let hits = store
            .search_hits_in_scope(SearchScope::UnifiedRole(FolderRole::Inbox), "项目报告")
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.message.folder_id != a1_sent));

        let sent_hits = store
            .search_hits_in_scope(SearchScope::UnifiedRole(FolderRole::Sent), "项目报告")
            .unwrap();
        assert_eq!(sent_hits.len(), 1);
        assert_eq!(sent_hits[0].message.folder_id, a1_sent);
    }

    #[test]
    fn unsynced_folder_mark_all_seen_queues_remote_and_supports_rollback_and_reconcile() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("badge@ex.com")).unwrap();
        let work = store
            .create_folder(acc.id, "工作/项目A", Some('/'), FolderRole::Other)
            .unwrap();

        // 模拟从未同步过（uidvalidity = None）的文件夹收到 STATUS 远端未读数。
        assert!(store.update_folder_remote_counts(work.id, 12, 5).unwrap());
        assert_eq!(store.folder(work.id).unwrap().unwrap().unread, 5);
        assert_eq!(store.folder(work.id).unwrap().unwrap().total, 12);

        // 对未同步文件夹执行「全部标为已读」：立即清零本地 unread、保留 total，并入队 MarkFolderAllSeen。
        let (marked, queued) = store.queue_mark_folder_all_seen(work.id).unwrap();
        assert_eq!(marked, 5);
        assert!(queued);
        let after = store.folder(work.id).unwrap().unwrap();
        assert_eq!(after.unread, 0);
        assert_eq!(after.total, 12);
        assert!(store.folder_has_pending_ops(work.id).unwrap());

        let ops = store.list_pending_ops(acc.id).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(
            ops[0].kind,
            PendingOpKind::MarkFolderAllSeen {
                folder_id: work.id,
                prev_unread: 5,
            }
        );

        // 再次调用应无事发生。
        assert_eq!(
            store.queue_mark_folder_all_seen(work.id).unwrap(),
            (0, false)
        );

        // 服务端拒绝回滚：未同步文件夹应恢复原 unread 计数。
        let rolled = store
            .rollback_pending_op(ops[0].id, ops[0].version)
            .unwrap();
        assert_eq!(rolled, Some(work.id));
        assert_eq!(store.folder(work.id).unwrap().unwrap().unread, 5);
        assert!(!store.folder_has_pending_ops(work.id).unwrap());

        // 若文件夹实际同步为空或本地无未读，reconcile_folder_counts 应清理残留的 STATUS 计数。
        assert!(store.reconcile_folder_counts(work.id).unwrap());
        let reconciled = store.folder(work.id).unwrap().unwrap();
        assert_eq!(reconciled.unread, 0);
        assert_eq!(reconciled.total, 0);
        assert!(!store.reconcile_folder_counts(work.id).unwrap());

        // All / Important 角色序列化往返与系统保护。
        let all_f = store
            .create_folder(acc.id, "[Gmail]/All Mail", Some('/'), FolderRole::All)
            .unwrap();
        let imp_f = store
            .create_folder(
                acc.id,
                "[Gmail]/Important",
                Some('/'),
                FolderRole::Important,
            )
            .unwrap();
        assert_eq!(
            store.folder(all_f.id).unwrap().unwrap().role,
            FolderRole::All
        );
        assert_eq!(
            store.folder(imp_f.id).unwrap().unwrap().role,
            FolderRole::Important
        );
        assert!(store.rename_folder(all_f.id, "X").is_err());
        assert!(store.delete_folder(all_f.id).is_err());
        assert!(store.rename_folder(imp_f.id, "Y").is_err());
        assert!(store.delete_folder(imp_f.id).is_err());
    }

    #[test]
    fn mail_server_crud_and_relay_accounts() {
        let mut store = Store::open_in_memory().unwrap();
        let a = store
            .add_mail_server(&sample_server("  https://1.2.3.4:8443/ "))
            .unwrap();
        assert!(a.id > 0);
        assert_eq!(a.base_url, "https://1.2.3.4:8443");
        assert_eq!(a.sort_order, 0);
        assert!(a.created_at > 0);
        // 同一地址（只差末尾斜杠或大小写）不能重复添加。
        assert!(
            store
                .add_mail_server(&sample_server("HTTPS://1.2.3.4:8443"))
                .is_err()
        );
        let mut nameless = sample_server("https://b.example.com");
        nameless.name = " \t ".into();
        assert!(store.add_mail_server(&nameless).is_err());
        let mut b = sample_server("https://b.example.com");
        b.tls_pin = Some("  ".into());
        let b = store.add_mail_server(&b).unwrap();
        assert_eq!(b.tls_pin, None);
        assert_eq!(b.sort_order, 1);
        assert_eq!(store.mail_server(a.id).unwrap().as_ref(), Some(&a));
        assert_eq!(store.mail_server(9_999).unwrap(), None);

        // 改名、排序、指纹、重新配对后的设备 id 与 epoch。
        let mut renamed = a.clone();
        renamed.name = "  香港\t节点 ".into();
        renamed.sort_order = 5;
        renamed.tls_pin = None;
        renamed.device_id = "dev-2".into();
        renamed.server_epoch = "epoch-2".into();
        store.update_mail_server(&renamed).unwrap();
        let loaded = store.mail_server(a.id).unwrap().unwrap();
        assert_eq!(loaded.name, "香港 节点");
        assert_eq!(loaded.sort_order, 5);
        assert_eq!(loaded.tls_pin, None);
        assert_eq!(loaded.device_id, "dev-2");
        assert_eq!(loaded.server_epoch, "epoch-2");
        assert_eq!(loaded.base_url, a.base_url);
        let ids: Vec<MailServerId> = store
            .list_mail_servers()
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, vec![b.id, a.id]);

        store.set_server_change_cursor(a.id, 1532).unwrap();
        assert_eq!(
            store.mail_server(a.id).unwrap().unwrap().change_cursor,
            1532
        );
        assert!(store.set_server_change_cursor(9_999, 1).is_err());
        let mut missing = renamed.clone();
        missing.id = 9_999;
        assert!(store.update_mail_server(&missing).is_err());

        // 经服务器的账户：来源随增删改查往返。
        let direct = store.add_account(&sample_account("qq@qq.com")).unwrap();
        let mut relay = sample_account("gmail@gmail.com");
        relay.source = AccountSource::Relay {
            server_id: a.id,
            remote_account_id: 42,
        };
        let relay = store.add_account(&relay).unwrap();
        let mut on_b = sample_account("work@corp.com");
        on_b.source = AccountSource::Relay {
            server_id: b.id,
            remote_account_id: 7,
        };
        let on_b = store.add_account(&on_b).unwrap();
        let mut orphan = sample_account("orphan@ex.com");
        orphan.source = AccountSource::Relay {
            server_id: 9_999,
            remote_account_id: 1,
        };
        assert!(store.add_account(&orphan).is_err());

        let listed = store.list_accounts().unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].source, AccountSource::Direct);
        assert_eq!(listed[1], relay);
        assert_eq!(store.account(on_b.id).unwrap().unwrap().source, on_b.source);
        let of_a: Vec<AccountId> = store
            .accounts_of_server(a.id)
            .unwrap()
            .iter()
            .map(|acc| acc.id)
            .collect();
        assert_eq!(of_a, vec![relay.id]);

        // update_account 也能切换来源。
        let mut moved = store.account(on_b.id).unwrap().unwrap();
        moved.source = AccountSource::Relay {
            server_id: a.id,
            remote_account_id: 8,
        };
        store.update_account(&moved).unwrap();
        assert_eq!(store.accounts_of_server(a.id).unwrap().len(), 2);
        assert!(store.accounts_of_server(b.id).unwrap().is_empty());
        moved.source = AccountSource::Relay {
            server_id: 9_999,
            remote_account_id: 8,
        };
        assert!(store.update_account(&moved).is_err());

        // 删除服务器：级联删除名下账户及其文件夹、邮件与全文索引，直连账户不受影响。
        let relay_inbox = store
            .folders_of(relay.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let relay_msg = store
            .upsert_message(&sample_message(relay.id, relay_inbox, 1), Some(3))
            .unwrap();
        assert_eq!(store.search_messages(None, "主题").unwrap().len(), 1);
        store.delete_mail_server(a.id).unwrap();
        assert!(store.mail_server(a.id).unwrap().is_none());
        let remaining: Vec<AccountId> = store
            .list_accounts()
            .unwrap()
            .iter()
            .map(|acc| acc.id)
            .collect();
        assert_eq!(remaining, vec![direct.id]);
        assert!(store.folders_of(relay.id).unwrap().is_empty());
        assert!(store.message(relay_msg).unwrap().is_none());
        assert!(store.search_messages(None, "主题").unwrap().is_empty());
        let fts_rows: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_rows, 0);
        assert!(store.delete_mail_server(a.id).is_err());
        assert_eq!(store.list_mail_servers().unwrap(), vec![b]);
    }

    #[test]
    fn same_email_cannot_be_added_twice_across_sources() {
        let mut store = Store::open_in_memory().unwrap();
        let server = store
            .add_mail_server(&sample_server("https://relay.example.com"))
            .unwrap();
        store.add_account(&sample_account("dup@gmail.com")).unwrap();
        let mut relay = sample_account("DUP@gmail.com");
        relay.source = AccountSource::Relay {
            server_id: server.id,
            remote_account_id: 1,
        };
        let err = store.add_account(&relay).unwrap_err();
        assert!(err.to_string().contains("已存在"), "{err:#}");
        // 绕过应用层检查直接写库，也会被 accounts.email 的 UNIQUE 约束拦下。
        let raw = store.conn.execute(
            "INSERT INTO accounts (
                display_name, email, login, imap_host, imap_port, imap_security,
                smtp_host, smtp_port, smtp_security, auth_method, created_at,
                source, server_id, remote_account_id
             ) VALUES ('x', 'dup@gmail.com', 'x', 'h', 993, 'tls', 'h', 465, 'tls',
                       'password', 0, 'relay', ?1, 1)",
            [server.id],
        );
        assert!(raw.is_err());
        assert_eq!(store.list_accounts().unwrap().len(), 1);
    }

    #[test]
    fn message_and_folder_lookup_by_location() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.add_account(&sample_account("loc@ex.com")).unwrap();
        let inbox = store.folder_by_path(acc.id, "INBOX").unwrap().unwrap();
        assert_eq!(inbox.role, FolderRole::Inbox);
        assert!(store.folder_by_path(acc.id, "inbox").unwrap().is_none());
        assert!(store.folder_by_path(acc.id + 1, "INBOX").unwrap().is_none());

        store
            .upsert_message(&sample_message(acc.id, inbox.id, 9), Some(4))
            .unwrap();
        let found = store
            .message_by_location(acc.id, "INBOX", 9)
            .unwrap()
            .unwrap();
        assert_eq!(found.uid, 9);
        assert_eq!(found.subject, "主题 #9");
        assert!(
            store
                .message_by_location(acc.id, "Sent", 9)
                .unwrap()
                .is_none()
        );

        // 乐观移动后的占位行没有服务器上的定位，按定位查不到。
        let trash = store.folder_by_path(acc.id, "Trash").unwrap().unwrap();
        store.move_message(found.id, trash.id).unwrap();
        let placeholder = store.message(found.id).unwrap().unwrap();
        assert!(placeholder.uid >= LOCAL_UID_BASE);
        assert!(
            store
                .message_by_location(acc.id, "INBOX", 9)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .message_by_location(acc.id, "Trash", placeholder.uid)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn migrates_v13_database_to_v14_with_direct_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy_v13.db");
        {
            let conn = Connection::open(&db).unwrap();
            // v13 时 accounts 表的完整结构（v1 原始列 + v6 备注 + v9 分组 + v10 排序），没有 mail_servers 表。
            conn.execute_batch(
                "CREATE TABLE account_groups (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL,
                    sort_order INTEGER NOT NULL DEFAULT 0,
                    collapsed INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE accounts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    display_name TEXT NOT NULL,
                    email TEXT NOT NULL UNIQUE,
                    login TEXT NOT NULL,
                    imap_host TEXT NOT NULL,
                    imap_port INTEGER NOT NULL,
                    imap_security TEXT NOT NULL,
                    smtp_host TEXT NOT NULL,
                    smtp_port INTEGER NOT NULL,
                    smtp_security TEXT NOT NULL,
                    auth_method TEXT NOT NULL,
                    signature TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL,
                    note TEXT NOT NULL DEFAULT '',
                    group_id INTEGER REFERENCES account_groups(id) ON DELETE SET NULL,
                    sort_order INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE folders (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                    path TEXT NOT NULL,
                    delimiter TEXT,
                    role TEXT NOT NULL,
                    selectable INTEGER NOT NULL DEFAULT 1,
                    uidvalidity INTEGER,
                    uidnext INTEGER,
                    unread INTEGER NOT NULL DEFAULT 0,
                    total INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(account_id, path)
                );
                INSERT INTO accounts VALUES (1,'老用户','old@ex.com','old@ex.com','imap.ex.com',993,'tls','smtp.ex.com',465,'tls','password','',1700000000,'老备注',NULL,3);
                INSERT INTO folders VALUES (1,1,'INBOX','/','inbox',1,77,2,0,0);
                PRAGMA user_version = 13;",
            )
            .unwrap();
        }
        let mut store = Store::open(&db).unwrap();
        let ver: i32 = store
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 14);
        let accounts = store.list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].source, AccountSource::Direct);
        assert_eq!(accounts[0].note, "老备注");
        assert_eq!(accounts[0].sort_order, 3);
        assert!(store.list_mail_servers().unwrap().is_empty());
        // 迁移后可以添加服务器，并把老账户改成经服务器。
        let server = store
            .add_mail_server(&sample_server("https://relay.example.com"))
            .unwrap();
        let mut old = accounts[0].clone();
        old.source = AccountSource::Relay {
            server_id: server.id,
            remote_account_id: 5,
        };
        store.update_account(&old).unwrap();
        drop(store);

        // 再次打开不重复迁移，数据保持。
        let reopened = Store::open(&db).unwrap();
        let accounts = reopened.list_accounts().unwrap();
        assert_eq!(accounts[0].source, old.source);
        assert_eq!(
            reopened.accounts_of_server(server.id).unwrap()[0].email,
            "old@ex.com"
        );
    }
}
