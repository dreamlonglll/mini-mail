//! 本地 SQLite 缓存：账户、文件夹、邮件摘要与正文。
//!
//! 本模块不依赖任何界面库。默认数据目录是 `dirs::data_dir()/mini-mail`
//! （设置 `MINI_MAIL_DATA_DIR` 可覆盖，便于隔离测试）。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::imap::RemoteFolder;
use crate::model::{
    Account, AccountId, Address, Attachment, AttachmentData, AuthMethod, Flags, Folder, FolderId,
    FolderRole, MessageBody, MessageId, MessageSummary, OAuthProvider, Security, ServerConfig,
};

const SCHEMA_VERSION: i32 = 2;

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

    /// 删除账户及其全部本地缓存文件夹与邮件。
    pub fn delete_account(&mut self, id: AccountId) -> Result<()> {
        self.conn
            .execute("DELETE FROM accounts WHERE id = ?1", [id])
            .context("删除账户失败")?;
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
                    tx.execute("DELETE FROM messages WHERE folder_id = ?1", [id])?;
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
            "SELECT COALESCE(MAX(uid), 0) FROM messages WHERE folder_id = ?1",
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
            tx.execute("DELETE FROM messages WHERE folder_id = ?1", [folder_id])?;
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

    /// 列出文件夹里的邮件摘要，新的在前；`query` 非空时按主题、发件人、预览过滤。
    pub fn list_messages(&self, folder: FolderId, query: &str) -> Result<Vec<MessageSummary>> {
        let needle = query.trim().to_lowercase();
        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, folder_id, uid, message_id, subject,
                    from_name, from_email, to_json, cc_json, date, preview,
                    seen, flagged, answered, draft, has_attachments, size
               FROM messages
              WHERE folder_id = ?1
              ORDER BY date DESC, id DESC",
        )?;
        let rows = stmt
            .query_map([folder], map_message)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("读取邮件列表失败")?;
        if needle.is_empty() {
            return Ok(rows);
        }
        Ok(rows
            .into_iter()
            .filter(|m| matches_query(m, &needle))
            .collect())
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
        recount_folder_tx(&tx, msg.folder_id)?;
        tx.commit()?;
        Ok(id)
    }

    /// 写入或覆盖邮件正文与附件信息。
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

    /// 更新邮件列表预览文本（正文首次下载后补充）。
    pub fn update_preview(&mut self, id: MessageId, preview: &str) -> Result<()> {
        if preview.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE messages SET preview = ?1 WHERE id = ?2 AND (preview = '' OR preview IS NULL)",
            params![preview, id],
        )?;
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
                    "SELECT id, uid FROM messages WHERE folder_id = ?1 AND uid >= ?2 AND uid <= ?3",
                )?;
                let result = stmt
                    .query_map(params![folder_id, min_uid, upper], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>();
                result?
            }
            None => {
                let mut stmt =
                    tx.prepare("SELECT id, uid FROM messages WHERE folder_id = ?1 AND uid >= ?2")?;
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

fn matches_query(m: &MessageSummary, query: &str) -> bool {
    let from = m
        .from
        .as_ref()
        .map(|a| a.to_string().to_lowercase())
        .unwrap_or_default();
    m.subject.to_lowercase().contains(query)
        || from.contains(query)
        || m.preview.to_lowercase().contains(query)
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
}
