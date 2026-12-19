//! 服务器自己的数据库 `server.db`：设备、配对码、幂等记录、元数据。
//!
//! 与邮件数据 `mail.db`（mail-core 的 `Store`）分开存放，用 `PRAGMA user_version` 做版本迁移。
//! `serve` 进程和 `pair` / `devices` 等管理命令会同时打开它，靠 WAL 与 `busy_timeout` 协调。
//!
//! 令牌和配对码只存 SHA-256；校验时把所有候选逐个做恒定时间比较，不在 SQL 里按哈希查找。

use std::path::Path;

use anyhow::{Context, Result, bail};
use mail_core::model::AccountId;
use mail_core::relay::proto::{DeviceInfo, Scope};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::secret;

/// 当前库版本。
pub const SCHEMA_VERSION: i32 = 1;

/// 迁移脚本：第 i 项把库从第 i 版升到第 i+1 版。只能追加，不能改已发布的脚本。
const MIGRATIONS: &[&str] = &[MIGRATION_V1];

const _: () = assert!(MIGRATIONS.len() == SCHEMA_VERSION as usize);

const MIGRATION_V1: &str = "
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE devices (
    id                    TEXT    PRIMARY KEY,
    name                  TEXT    NOT NULL,
    platform              TEXT    NOT NULL DEFAULT '',
    token_hash            BLOB    NOT NULL UNIQUE,   -- 设备令牌原始 32 字节的 SHA-256
    scopes                TEXT    NOT NULL,          -- 逗号分隔：read,write,send,admin
    allowed_accounts_json TEXT,                      -- 账户 id 的 JSON 数组；NULL 表示全部账户
    created_at            INTEGER NOT NULL,
    last_seen_at          INTEGER,
    revoked_at            INTEGER                    -- 有值即已吊销
);

CREATE TABLE pairing_codes (
    code_hash             BLOB    PRIMARY KEY,       -- 规整后配对码的 SHA-256
    device_name           TEXT    NOT NULL,
    scopes                TEXT    NOT NULL,
    allowed_accounts_json TEXT,
    created_at            INTEGER NOT NULL,
    expires_at            INTEGER NOT NULL
);

-- 发信与写操作去重，保留 7 天。response_json 为 NULL 表示还在处理。
CREATE TABLE idempotency (
    device_id     TEXT    NOT NULL,
    key           TEXT    NOT NULL,
    request_hash  BLOB,
    response_json TEXT,
    created_at    INTEGER NOT NULL,
    PRIMARY KEY (device_id, key)
);
CREATE INDEX idx_idempotency_created ON idempotency(created_at);
";

/// `meta` 表的键。
pub mod meta_key {
    /// 首次启动时生成的随机 id，变化即客户端全量重同步。
    pub const SERVER_EPOCH: &str = "server_epoch";
    /// 显示给客户端的服务器名称（`serve --name`）。
    pub const SERVER_NAME: &str = "server_name";
    /// 客户端访问的地址（`serve --public-url`，或首次 `serve` 之前 `pair --public-url` 记下的），
    /// `pair` 拼链接用。
    pub const PUBLIC_URL: &str = "public_url";
    /// 自签名证书的指纹（`sha256:<hex>`）；用公共证书或明文 HTTP 时没有。
    pub const TLS_PIN: &str = "tls_pin";
    /// 上次 `serve` 用的 TLS 方式：`self_signed`、`provided` 或 `plain_http`；还没 `serve` 过时没有。
    /// `pair` 据此决定配对链接带不带证书指纹。
    pub const TLS_MODE: &str = "tls_mode";
}

/// `last_seen_at` 只在与上次相隔超过这么多秒时才更新，避免每个请求都写库。
const LAST_SEEN_RESOLUTION_SECS: i64 = 60;

const DEVICE_COLUMNS: &str = "id, name, platform, scopes, allowed_accounts_json,
                              created_at, last_seen_at, revoked_at";

/// 配对码授予的内容（`mail-server pair` 的参数）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingGrant {
    pub device_name: String,
    pub scopes: Vec<Scope>,
    /// `None` 表示全部账户。
    pub allowed_accounts: Option<Vec<AccountId>>,
}

/// 配对成功时新建设备所需的信息。
#[derive(Clone, Copy, Debug)]
pub struct NewDevice<'a> {
    pub id: &'a str,
    /// 客户端自报的名字；配对码里没指定名字时才用。
    pub requested_name: &'a str,
    pub platform: &'a str,
    pub token_hash: &'a [u8; 32],
}

/// 幂等键的状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdempotencyState {
    /// 第一次见到，已占位，调用方处理完后调 [`ServerDb::idempotency_finish`]。
    New,
    /// 之前的同一请求还没处理完（`since` 是占位时间）。
    InProgress { since: i64 },
    /// 之前已处理完，直接返回当时的响应。
    Done(String),
    /// 同一个键配了不同的请求内容。
    Mismatch,
}

/// `server.db` 连接。
pub struct ServerDb {
    conn: Connection,
}

impl ServerDb {
    /// 打开（不存在则创建）并迁移到当前版本；首次创建时生成 `server_epoch`。
    pub fn open(path: &Path) -> Result<ServerDb> {
        let conn = Connection::open(path)
            .with_context(|| format!("打开 server.db 失败：{}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA secure_delete = ON;",
        )
        .context("配置 server.db 失败")?;
        let mut db = ServerDb { conn };
        db.migrate()?;
        Ok(db)
    }

    /// 内存数据库（测试用）。
    pub fn open_in_memory() -> Result<ServerDb> {
        let conn = Connection::open_in_memory().context("打开内存 server.db 失败")?;
        let mut db = ServerDb { conn };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&mut self) -> Result<()> {
        // 在写事务里读版本号：serve 与 pair 同时首次启动时，第二个会等第一个迁移完再读。
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("开启 server.db 迁移事务失败")?;
        let version: i32 = tx
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("读取 server.db 版本号失败")?;
        if version > SCHEMA_VERSION {
            bail!(
                "server.db 的版本（{version}）高于当前程序支持的版本（{SCHEMA_VERSION}），请升级 mail-server"
            );
        }
        let applied = usize::try_from(version).unwrap_or(0);
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(applied) {
            tx.execute_batch(sql)
                .with_context(|| format!("server.db 升级到第 {} 版失败", index + 1))?;
        }
        if version != SCHEMA_VERSION {
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .context("写入 server.db 版本号失败")?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)",
            params![meta_key::SERVER_EPOCH, secret::random_hex(16)?],
        )
        .context("生成 server_epoch 失败")?;
        tx.commit().context("提交 server.db 迁移失败")?;
        Ok(())
    }

    pub fn schema_version(&self) -> Result<i32> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    // -----------------------------------------------------------------------
    // 元数据
    // -----------------------------------------------------------------------

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()
            .with_context(|| format!("读取元数据 {key} 失败"))
    }

    /// 写入元数据；`None` 表示删除。
    pub fn set_meta(&self, key: &str, value: Option<&str>) -> Result<()> {
        match value {
            Some(value) => self.conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            ),
            None => self.conn.execute("DELETE FROM meta WHERE key = ?1", [key]),
        }
        .with_context(|| format!("写入元数据 {key} 失败"))?;
        Ok(())
    }

    pub fn server_epoch(&self) -> Result<String> {
        self.meta(meta_key::SERVER_EPOCH)?
            .context("server.db 缺少 server_epoch")
    }

    /// 换一个新的 `server_epoch` 并返回它。邮件数据 `mail.db` 重建时调用：变更序号从头开始，
    /// 客户端手里的旧游标全部作废，看到新 epoch 后全量重同步。
    pub fn rotate_server_epoch(&self) -> Result<String> {
        let epoch = secret::random_hex(16)?;
        self.set_meta(meta_key::SERVER_EPOCH, Some(&epoch))?;
        Ok(epoch)
    }

    // -----------------------------------------------------------------------
    // 配对码
    // -----------------------------------------------------------------------

    pub fn insert_pairing_code(
        &self,
        code_hash: &[u8; 32],
        grant: &PairingGrant,
        created_at: i64,
        expires_at: i64,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO pairing_codes
                    (code_hash, device_name, scopes, allowed_accounts_json, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    code_hash.as_slice(),
                    grant.device_name,
                    Scope::join_list(&grant.scopes),
                    accounts_to_json(grant.allowed_accounts.as_deref())?,
                    created_at,
                    expires_at,
                ],
            )
            .context("保存配对码失败")?;
        Ok(())
    }

    /// 用配对码换设备：配对码有效则删除它（一次性）并新建设备，返回新设备；
    /// 无效、已用过或已过期返回 `None`。顺带清掉所有过期的配对码。
    pub fn redeem_pairing_code(
        &mut self,
        code_hash: &[u8; 32],
        device: &NewDevice<'_>,
        now: i64,
    ) -> Result<Option<DeviceInfo>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("开启配对事务失败")?;
        tx.execute("DELETE FROM pairing_codes WHERE expires_at <= ?1", [now])?;
        let matched = {
            let mut stmt = tx.prepare(
                "SELECT code_hash, device_name, scopes, allowed_accounts_json FROM pairing_codes",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            let mut matched = None;
            // 逐个恒定时间比较，命中后也不提前退出。
            for row in rows {
                let row = row?;
                if secret::ct_eq(&row.0, code_hash) {
                    matched = Some(row);
                }
            }
            matched
        };
        let Some((stored_hash, granted_name, scopes, accounts_json)) = matched else {
            tx.commit()?;
            return Ok(None);
        };
        tx.execute(
            "DELETE FROM pairing_codes WHERE code_hash = ?1",
            [&stored_hash],
        )?;
        let name = if granted_name.trim().is_empty() {
            device.requested_name
        } else {
            granted_name.as_str()
        };
        tx.execute(
            "INSERT INTO devices
                (id, name, platform, token_hash, scopes, allowed_accounts_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                device.id,
                name,
                device.platform,
                device.token_hash.as_slice(),
                scopes,
                accounts_json,
                now,
            ],
        )
        .context("保存新设备失败")?;
        tx.commit().context("提交配对事务失败")?;
        self.device(device.id)
    }

    /// 清掉过期的配对码，返回清掉的条数。
    pub fn purge_expired_pairing_codes(&self, now: i64) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM pairing_codes WHERE expires_at <= ?1", [now])?)
    }

    /// 作废全部还没用掉的配对码（疑似有人暴力猜测时调用），返回作废的条数。
    pub fn revoke_unused_pairing_codes(&self) -> Result<usize> {
        self.conn
            .execute("DELETE FROM pairing_codes", [])
            .context("作废未使用的配对码失败")
    }

    // -----------------------------------------------------------------------
    // 设备
    // -----------------------------------------------------------------------

    /// 按令牌哈希找未吊销的设备，并更新 `last_seen_at`。
    pub fn authenticate_device(
        &self,
        token_hash: &[u8; 32],
        now: i64,
    ) -> Result<Option<DeviceInfo>> {
        let matched = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, token_hash FROM devices WHERE revoked_at IS NULL")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            let mut matched = None;
            for row in rows {
                let (id, hash) = row?;
                if secret::ct_eq(&hash, token_hash) {
                    matched = Some(id);
                }
            }
            matched
        };
        let Some(id) = matched else {
            return Ok(None);
        };
        self.conn.execute(
            "UPDATE devices SET last_seen_at = ?2
              WHERE id = ?1 AND (last_seen_at IS NULL OR last_seen_at <= ?3)",
            params![id, now, now - LAST_SEEN_RESOLUTION_SECS],
        )?;
        // 管理命令可能在另一个进程里刚好吊销了它，再确认一次。
        Ok(self.device(&id)?.filter(|d| d.revoked_at.is_none()))
    }

    pub fn device(&self, id: &str) -> Result<Option<DeviceInfo>> {
        self.conn
            .query_row(
                &format!("SELECT {DEVICE_COLUMNS} FROM devices WHERE id = ?1"),
                [id],
                map_device,
            )
            .optional()
            .context("读取设备失败")
    }

    /// 全部设备（含已吊销的），按创建时间排列。
    pub fn list_devices(&self) -> Result<Vec<DeviceInfo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {DEVICE_COLUMNS} FROM devices ORDER BY created_at, id"
        ))?;
        let rows = stmt.query_map([], map_device)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取设备列表失败")
    }

    /// 吊销设备，令牌立即失效；返回吊销后的设备，设备不存在时返回 `None`。
    /// 已吊销的设备保持原来的吊销时间。
    pub fn revoke_device(&self, id: &str, now: i64) -> Result<Option<DeviceInfo>> {
        self.conn
            .execute(
                "UPDATE devices SET revoked_at = COALESCE(revoked_at, ?2) WHERE id = ?1",
                params![id, now],
            )
            .context("吊销设备失败")?;
        self.device(id)
    }

    /// 邮件数据 `mail.db` 重建后，账户按重新导入的顺序重新编号，按旧 id 记的账户白名单不能再生效：
    /// 吊销所有限定了账户（`allowed_accounts` 不是「全部」）的设备，删掉限定了账户的配对码，
    /// 返回这次被吊销的设备。
    ///
    /// 不限账户的设备本来就能访问全部账户，保留；它们手里按旧 id 记的账户由客户端核对邮箱后自行停用。
    pub fn revoke_account_scoped_grants(&self, now: i64) -> Result<Vec<DeviceInfo>> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .context("开启吊销事务失败")?;
        let ids = {
            let mut stmt = tx.prepare(
                "SELECT id FROM devices
                  WHERE revoked_at IS NULL AND allowed_accounts_json IS NOT NULL",
            )?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute(
            "UPDATE devices SET revoked_at = ?1
              WHERE revoked_at IS NULL AND allowed_accounts_json IS NOT NULL",
            [now],
        )
        .context("吊销限定账户的设备失败")?;
        tx.execute(
            "DELETE FROM pairing_codes WHERE allowed_accounts_json IS NOT NULL",
            [],
        )
        .context("删除限定账户的配对码失败")?;
        tx.commit().context("提交吊销事务失败")?;
        let mut revoked = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(device) = self.device(&id)? {
                revoked.push(device);
            }
        }
        Ok(revoked)
    }

    // -----------------------------------------------------------------------
    // 幂等记录
    // -----------------------------------------------------------------------

    /// 登记一个幂等键。第一次见到时占位并返回 [`IdempotencyState::New`]。
    pub fn idempotency_begin(
        &mut self,
        device_id: &str,
        key: &str,
        request_hash: &[u8],
        now: i64,
    ) -> Result<IdempotencyState> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT request_hash, response_json, created_at FROM idempotency
                  WHERE device_id = ?1 AND key = ?2",
                params![device_id, key],
                |row| {
                    Ok((
                        row.get::<_, Option<Vec<u8>>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let state = match existing {
            None => {
                tx.execute(
                    "INSERT INTO idempotency (device_id, key, request_hash, response_json, created_at)
                     VALUES (?1, ?2, ?3, NULL, ?4)",
                    params![device_id, key, request_hash, now],
                )?;
                IdempotencyState::New
            }
            Some((stored, _, _)) if stored.as_deref() != Some(request_hash) => {
                IdempotencyState::Mismatch
            }
            Some((_, Some(response), _)) => IdempotencyState::Done(response),
            Some((_, None, since)) => IdempotencyState::InProgress { since },
        };
        tx.commit()?;
        Ok(state)
    }

    /// 处理完成，记下响应。
    pub fn idempotency_finish(
        &self,
        device_id: &str,
        key: &str,
        response_json: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE idempotency SET response_json = ?3 WHERE device_id = ?1 AND key = ?2",
            params![device_id, key, response_json],
        )?;
        Ok(())
    }

    /// 处理失败且可以安全重试时撤掉占位。
    pub fn idempotency_abort(&self, device_id: &str, key: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM idempotency WHERE device_id = ?1 AND key = ?2 AND response_json IS NULL",
            params![device_id, key],
        )?;
        Ok(())
    }

    /// 撤掉一条残留的处理中占位（处理途中进程退出留下的）。只撤占位时间正好是 `since` 的那条，
    /// 避免误撤别的请求刚登记的新占位；返回是否撤掉了。
    pub fn idempotency_reclaim_stale(
        &self,
        device_id: &str,
        key: &str,
        since: i64,
    ) -> Result<bool> {
        let removed = self.conn.execute(
            "DELETE FROM idempotency
              WHERE device_id = ?1 AND key = ?2 AND response_json IS NULL AND created_at = ?3",
            params![device_id, key, since],
        )?;
        Ok(removed > 0)
    }

    /// 清掉 `before` 之前创建的幂等记录，返回清掉的条数。
    pub fn purge_idempotency(&self, before: i64) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM idempotency WHERE created_at < ?1", [before])?)
    }
}

fn map_device(row: &Row<'_>) -> rusqlite::Result<DeviceInfo> {
    let scopes: String = row.get("scopes")?;
    let accounts: Option<String> = row.get("allowed_accounts_json")?;
    Ok(DeviceInfo {
        id: row.get("id")?,
        name: row.get("name")?,
        platform: row.get("platform")?,
        scopes: parse_scopes(&scopes),
        allowed_accounts: parse_accounts(accounts.as_deref()),
        created_at: row.get("created_at")?,
        last_seen_at: row.get("last_seen_at")?,
        revoked_at: row.get("revoked_at")?,
    })
}

/// 读库里的权限列表；不认识的权限（更新版本写入的）忽略。
fn parse_scopes(text: &str) -> Vec<Scope> {
    let mut scopes: Vec<Scope> = text
        .split(',')
        .filter_map(|name| {
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            name.parse()
                .map_err(|_| log::warn!("server.db 里有不认识的权限：{name}"))
                .ok()
        })
        .collect();
    scopes.sort();
    scopes.dedup();
    scopes
}

/// 读库里的账户白名单；内容损坏时按「一个账户都不给」处理，宁可拒绝也不放开。
fn parse_accounts(json: Option<&str>) -> Option<Vec<AccountId>> {
    let json = json?;
    Some(serde_json::from_str(json).unwrap_or_else(|err| {
        log::warn!("server.db 里的账户白名单损坏（{err}），按无权访问处理");
        Vec::new()
    }))
}

fn accounts_to_json(accounts: Option<&[AccountId]>) -> Result<Option<String>> {
    accounts
        .map(serde_json::to_string)
        .transpose()
        .context("序列化账户白名单失败")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(scopes: &[Scope], accounts: Option<Vec<AccountId>>) -> PairingGrant {
        PairingGrant {
            device_name: "我的手机".into(),
            scopes: scopes.to_vec(),
            allowed_accounts: accounts,
        }
    }

    fn new_device<'a>(id: &'a str, token_hash: &'a [u8; 32]) -> NewDevice<'a> {
        NewDevice {
            id,
            requested_name: "Pixel",
            platform: "android",
            token_hash,
        }
    }

    fn table_names(db: &ServerDb) -> Vec<String> {
        let mut stmt = db
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn fresh_database_is_migrated_with_random_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let db = ServerDb::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            table_names(&db),
            ["devices", "idempotency", "meta", "pairing_codes"]
        );
        let epoch = db.server_epoch().unwrap();
        assert_eq!(epoch.len(), 32);
        assert!(epoch.bytes().all(|b| b.is_ascii_hexdigit()));
        drop(db);

        // 再次打开：不重复迁移，epoch 不变。
        let db = ServerDb::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(db.server_epoch().unwrap(), epoch);

        // 另一个库的 epoch 不同。
        let other = ServerDb::open_in_memory().unwrap();
        assert_ne!(other.server_epoch().unwrap(), epoch);
    }

    #[test]
    fn newer_database_version_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(conn);
        let err = ServerDb::open(&path).err().expect("应拒绝更高版本的库");
        assert!(format!("{err:#}").contains("高于当前程序支持的版本"));
    }

    #[test]
    fn meta_set_get_and_delete() {
        let db = ServerDb::open_in_memory().unwrap();
        assert_eq!(db.meta(meta_key::PUBLIC_URL).unwrap(), None);
        db.set_meta(meta_key::PUBLIC_URL, Some("https://a"))
            .unwrap();
        db.set_meta(meta_key::PUBLIC_URL, Some("https://b"))
            .unwrap();
        assert_eq!(
            db.meta(meta_key::PUBLIC_URL).unwrap().as_deref(),
            Some("https://b")
        );
        db.set_meta(meta_key::PUBLIC_URL, None).unwrap();
        assert_eq!(db.meta(meta_key::PUBLIC_URL).unwrap(), None);
    }

    #[test]
    fn pairing_code_is_single_use_and_expires() {
        let mut db = ServerDb::open_in_memory().unwrap();
        let code = [1u8; 32];
        let token = [9u8; 32];
        db.insert_pairing_code(
            &code,
            &grant(&[Scope::Read, Scope::Send], Some(vec![2])),
            100,
            700,
        )
        .unwrap();

        // 哈希不对：不消耗配对码。
        assert_eq!(
            db.redeem_pairing_code(&[2u8; 32], &new_device("dev1", &token), 200)
                .unwrap(),
            None
        );

        let device = db
            .redeem_pairing_code(&code, &new_device("dev1", &token), 200)
            .unwrap()
            .unwrap();
        assert_eq!(device.id, "dev1");
        assert_eq!(device.name, "我的手机");
        assert_eq!(device.platform, "android");
        assert_eq!(device.scopes, vec![Scope::Read, Scope::Send]);
        assert_eq!(device.allowed_accounts, Some(vec![2]));
        assert_eq!(device.created_at, 200);

        // 用过一次就失效。
        assert_eq!(
            db.redeem_pairing_code(&code, &new_device("dev2", &[8u8; 32]), 201)
                .unwrap(),
            None
        );

        // 过期即失效，并被清掉。
        db.insert_pairing_code(&[3u8; 32], &grant(&[Scope::Read], None), 100, 700)
            .unwrap();
        assert_eq!(
            db.redeem_pairing_code(&[3u8; 32], &new_device("dev3", &[7u8; 32]), 700)
                .unwrap(),
            None
        );
        assert_eq!(db.purge_expired_pairing_codes(10_000).unwrap(), 0);
    }

    #[test]
    fn pairing_code_without_name_uses_requested_name() {
        let mut db = ServerDb::open_in_memory().unwrap();
        let mut unnamed = grant(&[Scope::Read], None);
        unnamed.device_name = "  ".into();
        db.insert_pairing_code(&[1u8; 32], &unnamed, 0, 100)
            .unwrap();
        let device = db
            .redeem_pairing_code(&[1u8; 32], &new_device("dev1", &[9u8; 32]), 1)
            .unwrap()
            .unwrap();
        assert_eq!(device.name, "Pixel");
        assert_eq!(device.allowed_accounts, None);
    }

    #[test]
    fn device_authentication_touch_and_revoke() {
        let mut db = ServerDb::open_in_memory().unwrap();
        let token = [9u8; 32];
        db.insert_pairing_code(&[1u8; 32], &grant(&[Scope::Read], None), 0, 1000)
            .unwrap();
        db.redeem_pairing_code(&[1u8; 32], &new_device("dev1", &token), 10)
            .unwrap()
            .unwrap();

        let seen = db.authenticate_device(&token, 20).unwrap().unwrap();
        assert_eq!(seen.last_seen_at, Some(20));
        // 一分钟内重复访问不再写库。
        let again = db.authenticate_device(&token, 50).unwrap().unwrap();
        assert_eq!(again.last_seen_at, Some(20));
        let later = db.authenticate_device(&token, 100).unwrap().unwrap();
        assert_eq!(later.last_seen_at, Some(100));

        assert_eq!(db.authenticate_device(&[0u8; 32], 100).unwrap(), None);

        let revoked = db.revoke_device("dev1", 200).unwrap().unwrap();
        assert_eq!(revoked.revoked_at, Some(200));
        assert_eq!(db.authenticate_device(&token, 201).unwrap(), None);
        // 重复吊销保持第一次的时间。
        assert_eq!(
            db.revoke_device("dev1", 300).unwrap().unwrap().revoked_at,
            Some(200)
        );
        assert_eq!(db.revoke_device("missing", 300).unwrap(), None);
        assert_eq!(db.list_devices().unwrap().len(), 1);
    }

    #[test]
    fn corrupted_account_whitelist_fails_closed() {
        assert_eq!(parse_accounts(None), None);
        assert_eq!(parse_accounts(Some("[1,2]")), Some(vec![1, 2]));
        assert_eq!(parse_accounts(Some("not json")), Some(Vec::new()));
        assert_eq!(
            parse_scopes("send,read,unknown,read"),
            vec![Scope::Read, Scope::Send]
        );
    }

    #[test]
    fn idempotency_records_track_progress() {
        let mut db = ServerDb::open_in_memory().unwrap();
        assert_eq!(
            db.idempotency_begin("dev1", "k1", b"req", 100).unwrap(),
            IdempotencyState::New
        );
        assert_eq!(
            db.idempotency_begin("dev1", "k1", b"req", 101).unwrap(),
            IdempotencyState::InProgress { since: 100 }
        );
        assert_eq!(
            db.idempotency_begin("dev1", "k1", b"other", 101).unwrap(),
            IdempotencyState::Mismatch
        );
        // 不同设备的同名键互不影响。
        assert_eq!(
            db.idempotency_begin("dev2", "k1", b"req", 101).unwrap(),
            IdempotencyState::New
        );

        db.idempotency_finish("dev1", "k1", r#"{"ok":true}"#)
            .unwrap();
        assert_eq!(
            db.idempotency_begin("dev1", "k1", b"req", 102).unwrap(),
            IdempotencyState::Done(r#"{"ok":true}"#.into())
        );
        // 已完成的记录不会被撤掉。
        db.idempotency_abort("dev1", "k1").unwrap();
        assert!(matches!(
            db.idempotency_begin("dev1", "k1", b"req", 103).unwrap(),
            IdempotencyState::Done(_)
        ));

        db.idempotency_abort("dev2", "k1").unwrap();
        assert_eq!(
            db.idempotency_begin("dev2", "k1", b"req", 104).unwrap(),
            IdempotencyState::New
        );

        assert_eq!(db.purge_idempotency(104).unwrap(), 1);
        assert_eq!(db.purge_idempotency(105).unwrap(), 1);
    }

    #[test]
    fn stale_in_progress_records_can_be_reclaimed() {
        let mut db = ServerDb::open_in_memory().unwrap();
        assert_eq!(
            db.idempotency_begin("dev1", "op:1", b"req", 100).unwrap(),
            IdempotencyState::New
        );
        // 占位时间对不上（别的请求刚登记的新占位）时不撤。
        assert!(!db.idempotency_reclaim_stale("dev1", "op:1", 99).unwrap());
        assert!(db.idempotency_reclaim_stale("dev1", "op:1", 100).unwrap());
        assert_eq!(
            db.idempotency_begin("dev1", "op:1", b"req", 500).unwrap(),
            IdempotencyState::New
        );
        // 已完成的记录不会被撤。
        db.idempotency_finish("dev1", "op:1", "{}").unwrap();
        assert!(!db.idempotency_reclaim_stale("dev1", "op:1", 500).unwrap());
    }

    #[test]
    fn server_epoch_can_be_rotated() {
        let db = ServerDb::open_in_memory().unwrap();
        let before = db.server_epoch().unwrap();
        let rotated = db.rotate_server_epoch().unwrap();
        assert_ne!(before, rotated);
        assert_eq!(db.server_epoch().unwrap(), rotated);
        assert_eq!(rotated.len(), 32);
    }
}
