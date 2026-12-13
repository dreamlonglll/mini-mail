//! 本地 SQLite 缓存：账户、文件夹、邮件摘要与正文。
//!
//! 本模块不依赖任何界面库。默认数据目录是 `dirs::data_dir()/mini-mail`
//! （设置 `MINI_MAIL_DATA_DIR` 可覆盖，便于隔离测试）。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::content::Document;
use crate::imap::RemoteFolder;
use crate::mime::build_preview;
use crate::model::{
    Account, AccountId, Address, AppSettings, Attachment, AttachmentData, AuthMethod, Flags,
    Folder, FolderId, FolderRole, MessageBody, MessageId, MessageSummary, OAuthProvider,
    SavedDraft, Security, ServerConfig,
};
use crate::smtp::{OutgoingMessage, parse_recipient_input};

const SCHEMA_VERSION: i32 = 4;
/// 本地暂存记录（未同步草稿、发信乐观写入的已发送）使用的临时 UID 起点，避免与 IMAP 服务器 UID 冲突。
const LOCAL_UID_BASE: u32 = 2_000_000_000;

/// 文件夹的 IMAP 同步水位。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FolderSyncState {
    pub uidvalidity: Option<u32>,
    pub uidnext: Option<u32>,
    pub max_uid: u32,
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
             PRAGMA busy_timeout = 5000;",
        )
        .context("配置 SQLite PRAGMA 失败")?;
        let mut store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    /// 打开内存数据库（测试与演示模式用）。
    pub fn open_in_memory() -> Result<Store> {
        let conn = Connection::open_in_memory().context("打开内存 SQLite 失败")?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .context("配置内存 SQLite PRAGMA 失败")?;
        let mut store = Store { conn };
        store.migrate()?;
        Ok(store)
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

        let tx = self.conn.transaction().context("开启迁移事务失败")?;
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
                );

                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    subject,
                    sender,
                    preview,
                    body_text,
                    tokenize='unicode61'
                );

                CREATE TRIGGER IF NOT EXISTS messages_fts_ad
                AFTER DELETE ON messages BEGIN
                    DELETE FROM messages_fts WHERE rowid = old.id;
                END;",
            )
            .context("迁移数据库至 v4 失败")?;
            rebuild_fts_tx(&tx)?;
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .context("更新数据库版本号失败")?;
        tx.commit().context("提交迁移事务失败")?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 账户
    // -----------------------------------------------------------------------

    /// 列出所有账户，按 id 升序。
    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, display_name, email, login,
                    imap_host, imap_port, imap_security,
                    smtp_host, smtp_port, smtp_security,
                    auth_method, signature
               FROM accounts
              ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], map_account)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取账户列表失败")
    }

    /// 按 id 读取单个账户。
    pub fn account(&self, id: AccountId) -> Result<Option<Account>> {
        self.conn
            .query_row(
                "SELECT id, display_name, email, login,
                        imap_host, imap_port, imap_security,
                        smtp_host, smtp_port, smtp_security,
                        auth_method, signature
                   FROM accounts
                  WHERE id = ?1",
                [id],
                map_account,
            )
            .optional()
            .context("读取账户失败")
    }

    /// 新增账户，并预建标准初始文件夹（收件箱、草稿箱、已发送、垃圾邮件、已删除）。
    pub fn add_account(&mut self, account: &Account) -> Result<Account> {
        let email = account.email.trim();
        if email.is_empty() {
            return Err(anyhow!("邮箱地址不能为空"));
        }
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM accounts WHERE lower(email) = lower(?1)",
                [email],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Err(anyhow!("邮箱账户 {email} 已存在"));
        }

        let tx = self.conn.transaction()?;
        let now = chrono::Utc::now().timestamp();
        tx.execute(
            "INSERT INTO accounts (
                display_name, email, login,
                imap_host, imap_port, imap_security,
                smtp_host, smtp_port, smtp_security,
                auth_method, signature, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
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
                now,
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
        Ok(saved)
    }

    /// 更新已有账户的配置。
    pub fn update_account(&mut self, account: &Account) -> Result<()> {
        let affected = self.conn.execute(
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
                    signature = ?11
              WHERE id = ?12",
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
                account.id,
            ],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到账户 id={}", account.id));
        }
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

    /// 删除账户及其全部本地缓存文件夹与邮件（并同步清理 FTS5 索引）。
    pub fn delete_account(&mut self, id: AccountId) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE account_id = ?1)",
            [id],
        )?;
        tx.execute("DELETE FROM accounts WHERE id = ?1", [id])
            .context("删除账户失败")?;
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

    /// 插入或更新文件夹，并按 RFC 3501 检查 `UIDVALIDITY`：
    /// 若已记录的 `uidvalidity` 发生变化，会清空该文件夹下的旧缓存邮件并返回 `invalidated = true`。
    pub fn upsert_folder(
        &mut self,
        folder: &Folder,
        uidvalidity: Option<u32>,
        uidnext: Option<u32>,
    ) -> Result<(FolderId, bool)> {
        let tx = self.conn.transaction()?;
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
                if let (Some(old), Some(new)) = (old_uv, uidvalidity)
                    && old != new
                {
                    tx.execute(
                        "DELETE FROM messages WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
                        [id],
                    )?;
                    invalidated = true;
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

    /// 读取文件夹的同步水位（UIDVALIDITY / UIDNEXT / 本地最大 UID）。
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
        let max_uid: u32 = self.conn.query_row(
            "SELECT COALESCE(MAX(uid), 0) FROM messages WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
            [folder_id],
            |r| r.get(0),
        )?;
        Ok(Some(FolderSyncState {
            uidvalidity,
            uidnext,
            max_uid,
        }))
    }

    /// 更新指定文件夹的 `UIDVALIDITY` / `UIDNEXT`；若 `UIDVALIDITY` 发生变化则清空旧缓存邮件并返回 `true`。
    pub fn update_folder_sync_state(
        &mut self,
        folder_id: FolderId,
        uidvalidity: Option<u32>,
        uidnext: Option<u32>,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let old_uv: Option<u32> = tx
            .query_row(
                "SELECT uidvalidity FROM folders WHERE id = ?1",
                [folder_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let mut invalidated = false;
        if let (Some(old), Some(new)) = (old_uv, uidvalidity)
            && old != new
        {
            tx.execute(
                "DELETE FROM messages WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
                [folder_id],
            )?;
            invalidated = true;
        }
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
    pub fn reconcile_folders(
        &mut self,
        account_id: AccountId,
        remote: &[RemoteFolder],
    ) -> Result<Vec<Folder>> {
        if remote.is_empty() {
            return self.folders_of(account_id);
        }
        let tx = self.conn.transaction()?;
        let remote_paths: std::collections::HashSet<&str> =
            remote.iter().map(|f| f.path.as_str()).collect();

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

        let local_paths: Vec<(FolderId, String)> = {
            let mut stmt = tx.prepare("SELECT id, path FROM folders WHERE account_id = ?1")?;
            let result = stmt
                .query_map([account_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>();
            result?
        };
        for (id, path) in local_paths {
            if !remote_paths.contains(path.as_str()) {
                tx.execute(
                    "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE folder_id = ?1)",
                    [id],
                )?;
                tx.execute("DELETE FROM folders WHERE id = ?1", [id])?;
            }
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

    /// 列出文件夹里的邮件摘要，新的在前；`query` 非空时经 FTS5 + 正文全文过滤。
    pub fn list_messages(&self, folder: FolderId, query: &str) -> Result<Vec<MessageSummary>> {
        if !query.trim().is_empty() {
            return self.search_messages(Some(folder), query);
        }
        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, folder_id, uid, message_id, subject,
                    from_name, from_email, to_json, cc_json, date, preview,
                    seen, flagged, answered, draft, has_attachments, size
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
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if terms.is_empty() {
            return match folder {
                Some(fid) => self.list_messages(fid, ""),
                None => Ok(Vec::new()),
            };
        }

        // 先尝试通过 FTS5 倒排索引拿到候选 rowid（所有词均为纯 ASCII 词时直接走前缀索引）。
        let mut fts_ids = std::collections::HashSet::<MessageId>::new();
        if let Some(fts_expr) = build_fts_query(&terms) {
            let sql = match folder {
                Some(_) => {
                    "SELECT f.rowid
                       FROM messages_fts f
                       JOIN messages m ON m.id = f.rowid
                      WHERE m.folder_id = ?1 AND messages_fts MATCH ?2"
                }
                None => "SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1",
            };
            if let Ok(mut stmt) = self.conn.prepare(sql) {
                let ids: rusqlite::Result<Vec<MessageId>> = match folder {
                    Some(fid) => stmt
                        .query_map(params![fid, fts_expr], |r| r.get(0))?
                        .collect(),
                    None => stmt.query_map(params![fts_expr], |r| r.get(0))?.collect(),
                };
                if let Ok(list) = ids {
                    fts_ids.extend(list);
                }
            }
        }

        // 兜底子串扫描（命中中文短语、符号片段、子串邮箱地址等 unicode61 不会拆词的场景）。
        let mut sql = String::from(
            "SELECT m.id, m.account_id, m.folder_id, m.uid, m.message_id, m.subject,
                    m.from_name, m.from_email, m.to_json, m.cc_json, m.date, m.preview,
                    m.seen, m.flagged, m.answered, m.draft, m.has_attachments, m.size,
                    COALESCE(f.body_text, '')
               FROM messages m
               LEFT JOIN messages_fts f ON f.rowid = m.id",
        );
        let mut results = Vec::new();
        if let Some(fid) = folder {
            sql.push_str(" WHERE m.folder_id = ?1 ORDER BY m.date DESC, m.id DESC");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map([fid], map_message_with_body)?;
            for row in rows {
                let (msg, body_text) = row?;
                if fts_ids.contains(&msg.id) || matches_all_terms(&msg, &body_text, &terms) {
                    results.push(msg);
                }
            }
        } else {
            sql.push_str(" ORDER BY m.date DESC, m.id DESC");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map([], map_message_with_body)?;
            for row in rows {
                let (msg, body_text) = row?;
                if fts_ids.contains(&msg.id) || matches_all_terms(&msg, &body_text, &terms) {
                    results.push(msg);
                }
            }
        }
        Ok(results)
    }

    /// 按 id 读取单封邮件摘要。
    pub fn message(&self, id: MessageId) -> Result<Option<MessageSummary>> {
        self.conn
            .query_row(
                "SELECT id, account_id, folder_id, uid, message_id, subject,
                        from_name, from_email, to_json, cc_json, date, preview,
                        seen, flagged, answered, draft, has_attachments, size
                   FROM messages
                  WHERE id = ?1",
                [id],
                map_message,
            )
            .optional()
            .context("读取邮件摘要失败")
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

    /// 按 `(folder_id, uid)` 插入或更新一封邮件摘要，并刷新文件夹计数。
    pub fn upsert_message(
        &mut self,
        msg: &MessageSummary,
        uidvalidity: Option<u32>,
    ) -> Result<MessageId> {
        let tx = self.conn.transaction()?;
        // 远端同步回来的正式邮件若与本地乐观写入（uidvalidity IS NULL）同属一封（Message-ID 相同），
        // 先删掉临时占位行，避免“已发送”里出现两份重复记录。
        if uidvalidity.is_some()
            && let Some(mid) = msg.message_id.as_deref().filter(|s| !s.is_empty())
        {
            tx.execute(
                "DELETE FROM messages
                  WHERE folder_id = ?1 AND uidvalidity IS NULL AND message_id = ?2",
                params![msg.folder_id, mid],
            )?;
        }
        let to_json = serde_json::to_string(&msg.to)?;
        let cc_json = serde_json::to_string(&msg.cc)?;
        let from_name = msg.from.as_ref().and_then(|a| a.name.as_deref());
        let from_email = msg.from.as_ref().map(|a| a.email.as_str());

        tx.execute(
            "INSERT INTO messages (
                account_id, folder_id, uid, uidvalidity, message_id, subject,
                from_name, from_email, to_json, cc_json, date, preview,
                seen, flagged, answered, draft, has_attachments, size
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17, ?18
             )
             ON CONFLICT(folder_id, uid) DO UPDATE SET
                uidvalidity = COALESCE(excluded.uidvalidity, messages.uidvalidity),
                message_id = excluded.message_id,
                subject = excluded.subject,
                from_name = excluded.from_name,
                from_email = excluded.from_email,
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
                size = excluded.size",
            params![
                msg.account_id,
                msg.folder_id,
                msg.uid,
                uidvalidity,
                msg.message_id.as_deref(),
                &msg.subject,
                from_name,
                from_email,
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
            ],
        )?;
        let id: MessageId = tx.query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
            params![msg.folder_id, msg.uid],
            |r| r.get(0),
        )?;
        sync_fts_row_tx(&tx, id)?;
        recount_folder_tx(&tx, msg.folder_id)?;
        tx.commit()?;
        Ok(id)
    }

    /// 写入或覆盖邮件正文与附件信息，并同步刷新 FTS5 正文全文索引。
    pub fn save_body(&mut self, id: MessageId, body: &MessageBody) -> Result<()> {
        let tx = self.conn.transaction()?;
        let attachments_json = serde_json::to_string(&body.attachments)?;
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
        sync_fts_row_tx(&tx, id)?;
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
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE messages SET preview = ?1 WHERE id = ?2 AND (preview = '' OR preview IS NULL)",
            params![preview, id],
        )?;
        if changed > 0 {
            sync_fts_row_tx(&tx, id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 按远端同步回来的标记更新 `(folder_id, uid)` 的 flags，返回是否有变更。
    pub fn sync_flags_batch(
        &mut self,
        folder_id: FolderId,
        updates: &[(u32, Flags)],
    ) -> Result<bool> {
        if updates.is_empty() {
            return Ok(false);
        }
        let tx = self.conn.transaction()?;
        let mut changed = false;
        for &(uid, flags) in updates {
            let affected = tx.execute(
                "UPDATE messages
                    SET seen = ?1, flagged = ?2, answered = ?3, draft = ?4
                  WHERE folder_id = ?5 AND uid = ?6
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
        let live: std::collections::HashSet<u32> = live_uids.iter().copied().collect();
        let tx = self.conn.transaction()?;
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

    /// 将邮件移动到同账户下的另一个文件夹（本地乐观更新，下次同步后按远端 UID 对齐）。
    pub fn move_message(&mut self, id: MessageId, dest_folder: FolderId) -> Result<()> {
        let tx = self.conn.transaction()?;
        let current: Option<FolderId> = tx
            .query_row("SELECT folder_id FROM messages WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(from_folder) = current else {
            return Ok(());
        };
        if from_folder == dest_folder {
            return Ok(());
        }
        let next_uid: u32 = tx.query_row(
            "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages WHERE folder_id = ?1",
            [dest_folder],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE messages SET folder_id = ?1, uid = ?2 WHERE id = ?3",
            params![dest_folder, next_uid, id],
        )?;
        recount_folder_tx(&tx, from_folder)?;
        recount_folder_tx(&tx, dest_folder)?;
        tx.commit()?;
        Ok(())
    }

    /// 修改已读状态，并同步更新所在文件夹的未读数。
    pub fn set_seen(&mut self, id: MessageId, seen: bool) -> Result<()> {
        let tx = self.conn.transaction()?;
        let folder: Option<FolderId> = tx
            .query_row("SELECT folder_id FROM messages WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(folder_id) = folder {
            tx.execute(
                "UPDATE messages SET seen = ?1 WHERE id = ?2",
                params![i64::from(seen), id],
            )?;
            recount_folder_tx(&tx, folder_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 切换星标状态，返回切换后的值。
    pub fn toggle_flagged(&mut self, id: MessageId) -> Result<bool> {
        let current: Option<bool> = self
            .conn
            .query_row(
                "SELECT flagged != 0 FROM messages WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(flagged) = current else {
            return Ok(false);
        };
        let next = !flagged;
        self.conn.execute(
            "UPDATE messages SET flagged = ?1 WHERE id = ?2",
            params![i64::from(next), id],
        )?;
        Ok(next)
    }

    /// 修改已回复标记（`\Answered`）。
    pub fn set_answered(&mut self, id: MessageId, answered: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET answered = ?1 WHERE id = ?2",
            params![i64::from(answered), id],
        )?;
        Ok(())
    }

    /// 删除邮件：不在“已删除”里时移入同账户的“已删除”，已在其中则彻底删除。
    pub fn delete_message(&mut self, id: MessageId) -> Result<()> {
        let tx = self.conn.transaction()?;
        let info: Option<(AccountId, FolderId)> = tx
            .query_row(
                "SELECT account_id, folder_id FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((account_id, folder_id)) = info else {
            return Ok(());
        };
        let trash: Option<FolderId> = tx
            .query_row(
                "SELECT id FROM folders WHERE account_id = ?1 AND role = ?2 LIMIT 1",
                params![account_id, role_to_str(FolderRole::Trash)],
                |r| r.get(0),
            )
            .optional()?;
        match trash {
            Some(trash_id) if trash_id != folder_id => {
                // 避免与已删除文件夹里现有的 UID 冲突。
                let next_uid: u32 = tx.query_row(
                    "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages WHERE folder_id = ?1",
                    [trash_id],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "UPDATE messages SET folder_id = ?1, uid = ?2 WHERE id = ?3",
                    params![trash_id, next_uid, id],
                )?;
                recount_folder_tx(&tx, folder_id)?;
                recount_folder_tx(&tx, trash_id)?;
            }
            _ => {
                tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
                recount_folder_tx(&tx, folder_id)?;
            }
        }
        tx.commit()?;
        Ok(())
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

    /// 保存某封邮件的全部附件与内嵌资源字节（覆盖旧记录）。
    pub fn save_attachments(
        &mut self,
        message_id: MessageId,
        items: &[AttachmentData],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM message_attachments WHERE message_id = ?1",
            [message_id],
        )?;
        for item in items {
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

        let attachments_meta: Vec<Attachment> = draft
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| Attachment {
                index: i,
                filename: a.filename.clone(),
                mime_type: a.mime_type.clone(),
                size: a.data.len(),
                content_id: a.content_id.clone(),
                inline: false,
            })
            .collect();
        let body = MessageBody {
            text: Some(draft.body.clone()),
            html: None,
            attachments: attachments_meta,
        };
        let preview = build_preview(&body);
        let attachments_json = serde_json::to_string(&body.attachments)?;
        let total_size = (draft.body.len()
            + draft
                .attachments
                .iter()
                .map(|a| a.data.len())
                .sum::<usize>()) as u32;

        let tx = self.conn.transaction()?;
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
                Some((_, old_fid)) => {
                    // 切换了发件账户时，删掉旧草稿并在新账户草稿箱重建。
                    tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
                    recount_folder_tx(&tx, old_fid)?;
                    None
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
                    i64::from(!draft.attachments.is_empty()),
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
                    i64::from(!draft.attachments.is_empty()),
                    total_size,
                ],
            )?;
            tx.last_insert_rowid()
        };

        tx.execute(
            "INSERT INTO message_bodies (message_id, text, html, attachments_json)
             VALUES (?1, ?2, NULL, ?3)
             ON CONFLICT(message_id) DO UPDATE SET
                text = excluded.text,
                html = NULL,
                attachments_json = excluded.attachments_json",
            params![msg_id, draft.body, attachments_json],
        )?;

        tx.execute(
            "DELETE FROM message_attachments WHERE message_id = ?1",
            [msg_id],
        )?;
        for (i, att) in draft.attachments.iter().enumerate() {
            tx.execute(
                "INSERT INTO message_attachments
                    (message_id, idx, filename, mime_type, content_id, inline, data)
                 VALUES (?1, ?2, ?3, ?4, NULL, 0, ?5)",
                params![msg_id, i as i64, att.filename, att.mime_type, att.data],
            )?;
        }

        tx.execute(
            "INSERT INTO draft_meta
                (message_id, to_raw, cc_raw, bcc_raw, in_reply_to, references_header, reply_to_message)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(message_id) DO UPDATE SET
                to_raw = excluded.to_raw,
                cc_raw = excluded.cc_raw,
                bcc_raw = excluded.bcc_raw,
                in_reply_to = excluded.in_reply_to,
                references_header = excluded.references_header,
                reply_to_message = excluded.reply_to_message",
            params![
                msg_id,
                draft.to,
                draft.cc,
                draft.bcc,
                draft.in_reply_to,
                draft.references,
                draft.reply_to_message,
            ],
        )?;

        sync_fts_row_tx(&tx, msg_id)?;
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
        }
        let meta: Option<DraftMetaRow> = self
            .conn
            .query_row(
                "SELECT to_raw, cc_raw, bcc_raw, in_reply_to, references_header, reply_to_message
                       FROM draft_meta
                      WHERE message_id = ?1",
                [message_id],
                |r| {
                    Ok(DraftMetaRow {
                        to_raw: r.get(0)?,
                        cc_raw: r.get(1)?,
                        bcc_raw: r.get(2)?,
                        in_reply_to: r.get(3)?,
                        references: r.get(4)?,
                        reply_to_message: r.get(5)?,
                    })
                },
            )
            .optional()?;

        let (to, cc, bcc, in_reply_to, references, reply_to_message) = match meta {
            Some(m) => (
                m.to_raw,
                m.cc_raw,
                m.bcc_raw,
                m.in_reply_to,
                m.references,
                m.reply_to_message,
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
            in_reply_to,
            references,
            reply_to_message,
            attachments,
        }))
    }

    /// 彻底删除一封草稿（发出后或丢弃时调用）。
    pub fn delete_draft(&mut self, message_id: MessageId) -> Result<()> {
        let tx = self.conn.transaction()?;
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

    /// 发信成功后立刻写入本地“已发送”文件夹（含正文与附件），让用户即时可见。
    pub fn record_sent_message(
        &mut self,
        account_id: AccountId,
        outgoing: &OutgoingMessage,
        message_id_hdr: &str,
    ) -> Result<MessageId> {
        let sent_folder = self.ensure_role_folder(account_id, FolderRole::Sent, "Sent")?;
        let uid: u32 = self.conn.query_row(
            "SELECT MAX(COALESCE(MAX(uid), 0) + 1, ?2) FROM messages WHERE folder_id = ?1",
            params![sent_folder, LOCAL_UID_BASE],
            |r| r.get(0),
        )?;
        let attachments_meta: Vec<Attachment> = outgoing
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| Attachment {
                index: i,
                filename: a.filename.clone(),
                mime_type: a.mime_type.clone(),
                size: a.data.len(),
                content_id: None,
                inline: false,
            })
            .collect();
        let body = MessageBody {
            text: Some(outgoing.body_text.clone()),
            html: None,
            attachments: attachments_meta,
        };
        let preview = build_preview(&body);
        let size = (outgoing.body_text.len()
            + outgoing
                .attachments
                .iter()
                .map(|a| a.data.len())
                .sum::<usize>()) as u32;

        let id = self.upsert_message(
            &MessageSummary {
                id: 0,
                account_id,
                folder_id: sent_folder,
                uid,
                message_id: Some(message_id_hdr.to_owned()),
                subject: outgoing.subject.clone(),
                from: Some(outgoing.from.clone()),
                to: outgoing.to.clone(),
                cc: outgoing.cc.clone(),
                date: chrono::Utc::now().timestamp(),
                preview,
                flags: Flags {
                    seen: true,
                    ..Flags::default()
                },
                has_attachments: !outgoing.attachments.is_empty(),
                size,
            },
            None,
        )?;
        self.save_body(id, &body)?;
        let att_data: Vec<AttachmentData> = outgoing
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| AttachmentData {
                index: i,
                filename: a.filename.clone(),
                mime_type: a.mime_type.clone(),
                content_id: None,
                inline: false,
                data: a.data.clone(),
            })
            .collect();
        if !att_data.is_empty() {
            self.save_attachments(id, &att_data)?;
        }
        Ok(id)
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

fn extract_searchable_body(text: Option<&str>, html: Option<&str>) -> String {
    if let Some(t) = text
        && !t.trim().is_empty()
    {
        return t.to_owned();
    }
    if let Some(h) = html
        && !h.trim().is_empty()
    {
        return Document::from_html(h).plain_text();
    }
    String::new()
}

struct FtsSourceRow {
    subject: String,
    from_name: String,
    from_email: String,
    preview: String,
    text: Option<String>,
    html: Option<String>,
}

fn sync_fts_row_tx(tx: &Transaction<'_>, message_id: MessageId) -> rusqlite::Result<()> {
    let row: Option<FtsSourceRow> = tx
        .query_row(
            "SELECT m.subject,
                    COALESCE(m.from_name, ''),
                    COALESCE(m.from_email, ''),
                    m.preview,
                    b.text,
                    b.html
               FROM messages m
               LEFT JOIN message_bodies b ON b.message_id = m.id
              WHERE m.id = ?1",
            [message_id],
            |r| {
                Ok(FtsSourceRow {
                    subject: r.get(0)?,
                    from_name: r.get(1)?,
                    from_email: r.get(2)?,
                    preview: r.get(3)?,
                    text: r.get(4)?,
                    html: r.get(5)?,
                })
            },
        )
        .optional()?;
    tx.execute("DELETE FROM messages_fts WHERE rowid = ?1", [message_id])?;
    if let Some(row) = row {
        let sender = format!("{} {}", row.from_name, row.from_email)
            .trim()
            .to_owned();
        let body_text = extract_searchable_body(row.text.as_deref(), row.html.as_deref());
        tx.execute(
            "INSERT INTO messages_fts (rowid, subject, sender, preview, body_text)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![message_id, row.subject, sender, row.preview, body_text],
        )?;
    }
    Ok(())
}

fn rebuild_fts_tx(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM messages_fts", [])?;
    let ids: Vec<MessageId> = {
        let mut stmt = tx.prepare("SELECT id FROM messages")?;
        let res = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>();
        res?
    };
    for id in ids {
        sync_fts_row_tx(tx, id)?;
    }
    Ok(())
}

fn build_fts_query(terms: &[String]) -> Option<String> {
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

fn matches_all_terms(m: &MessageSummary, body_text: &str, terms: &[String]) -> bool {
    let from = m
        .from
        .as_ref()
        .map(|a| a.to_string().to_lowercase())
        .unwrap_or_default();
    let subject = m.subject.to_lowercase();
    let preview = m.preview.to_lowercase();
    let body = body_text.to_lowercase();
    terms.iter().all(|term| {
        subject.contains(term)
            || from.contains(term)
            || preview.contains(term)
            || body.contains(term)
    })
}

fn map_message_with_body(row: &rusqlite::Row<'_>) -> rusqlite::Result<(MessageSummary, String)> {
    let msg = map_message(row)?;
    let body_text: String = row.get(18)?;
    Ok((msg, body_text))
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
    let to_json: String = row.get(8)?;
    let cc_json: String = row.get(9)?;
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
        to,
        cc,
        date: row.get(10)?,
        preview: row.get(11)?,
        flags: Flags {
            seen: row.get::<_, i64>(12)? != 0,
            flagged: row.get::<_, i64>(13)? != 0,
            answered: row.get::<_, i64>(14)? != 0,
            draft: row.get::<_, i64>(15)? != 0,
        },
        has_attachments: row.get::<_, i64>(16)? != 0,
        size: row.get(17)?,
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

fn role_to_str(r: FolderRole) -> &'static str {
    match r {
        FolderRole::Inbox => "inbox",
        FolderRole::Sent => "sent",
        FolderRole::Drafts => "drafts",
        FolderRole::Trash => "trash",
        FolderRole::Junk => "junk",
        FolderRole::Archive => "archive",
        FolderRole::Flagged => "flagged",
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
            to: vec![Address::new("", "me@example.com")],
            cc: Vec::new(),
            date: 1_700_000_000 + i64::from(uid) * 60,
            preview: format!("预览内容 {uid}"),
            flags: Flags::default(),
            has_attachments: false,
            size: 128,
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
            in_reply_to: None,
            references: None,
            attachments: vec![crate::smtp::OutgoingAttachment {
                filename: "notes.txt".into(),
                mime_type: "text/plain".into(),
                data: b"hello sent".to_vec(),
            }],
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

        // 应用设置读写往返。
        let mut settings = store.load_settings().unwrap();
        assert!(settings.close_to_tray);
        settings.close_to_tray = false;
        settings.poll_interval_mins = 15;
        settings.theme = crate::model::ThemeMode::Dark;
        settings.motion = crate::model::MotionPreference::Reduced;
        settings.notifications_enabled = false;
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
                    to: vec![Address::new("张伟", "zw@example.com")],
                    cc: vec![],
                    date: 200,
                    preview: String::new(),
                    flags: Flags::default(),
                    has_attachments: false,
                    size: 10,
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
                    to: vec![],
                    cc: vec![Address::new("王芳", "wf@example.com")],
                    date: 100,
                    preview: String::new(),
                    flags: Flags::default(),
                    has_attachments: false,
                    size: 10,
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
}
