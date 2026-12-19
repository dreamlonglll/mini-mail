//! 加密凭据仓库（`vault.bin`）：使用 AES-256-GCM 加密账户密码与 OAuth2 token。
//!
//! 文件格式（v1）：
//! - `magic`: 4 字节 `"MMVL"`
//! - `version`: 1 字节 `1`
//! - `mode`: 1 字节（`1` = Windows DPAPI 保护主密钥，`2` = 非 Windows 独立密钥文件）
//! - `wrapped_key_len`: 4 字节大端无符号整数
//! - `wrapped_key`: 经保护的 32 字节 AES-256 主密钥
//! - `nonce`: 12 字节随机 AES-GCM nonce
//! - `ciphertext`: AES-256-GCM 密文 + 16 字节认证标签（AAD 绑定整个文件头，防止篡改）
//!
//! `vault.bin` 每次写盘都用全新的 12 字节随机 nonce，经临时文件 + 原子重命名落盘。主密钥：
//! - Windows（DPAPI 模式）：每次写盘生成全新的 32 字节主密钥，经 DPAPI 保护后放在 `vault.bin` 文件头里，
//!   随 `vault.bin` 一起原子替换；
//! - 其他平台（独立密钥文件模式）：主密钥在同目录的 `vault.key`（`0600`）里，**只在不存在时生成一次**
//!   （临时文件 + fsync + 重命名，中途崩溃不会留下半个密钥文件），之后每次写盘都复用。
//!   不能每次写盘都重写 `vault.key`：那样先截断重写 `vault.key`、再替换 `vault.bin`，中途进程被杀或
//!   磁盘写满就会让密钥和密文对不上，全部凭据丢失。随机 96 bit nonce 配同一把密钥，写盘次数远低于
//!   安全上限（约 2^32 次）。已有 `vault.bin` 时绝不改动 `vault.key`，旧版本写的文件照常读取。

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::model::{AccountId, MailServerId, OAuthProvider};

const MAGIC: &[u8; 4] = b"MMVL";
const VERSION: u8 = 1;
#[cfg(windows)]
const MODE_DPAPI: u8 = 1;
#[cfg(not(windows))]
const MODE_FILE_KEY: u8 = 2;
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

/// 进程内串行化所有 vault 读写操作，再配合磁盘排他文件锁防止多写入方交错覆盖。
fn process_vault_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// 账户的敏感凭据（密码 / 授权码，或 M5 的 OAuth2 token）。
///
/// `Debug` 手写并打码：凭据会随账户导入包、日志与错误信息流转，绝不能把明文输出到调试文本里。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Credential {
    /// 密码、授权码或应用专用密码。
    Password { secret: String },
    /// OAuth2 令牌（M5 Gmail / Outlook 用，兼容附加 Microsoft Graph 日历令牌）。
    OAuth2 {
        provider: OAuthProvider,
        #[serde(default)]
        client_id: String,
        /// 可选的 OAuth2 Client Secret（随令牌加密持久化，避免开机自启缺少环境变量导致刷新失败）。
        #[serde(default)]
        client_secret: Option<String>,
        access_token: String,
        refresh_token: String,
        expires_at: Option<i64>,
        /// Microsoft Graph 独立受众 Access Token（Outlook 同步云端日历用，与 IMAP token 分开缓存）。
        #[serde(default)]
        graph_access_token: Option<String>,
        /// `graph_access_token` 的到期 Unix 秒（UTC）。
        #[serde(default)]
        graph_expires_at: Option<i64>,
    },
}

impl Drop for Credential {
    fn drop(&mut self) {
        match self {
            Credential::Password { secret } => secret.zeroize(),
            Credential::OAuth2 {
                client_secret,
                access_token,
                refresh_token,
                graph_access_token,
                ..
            } => {
                if let Some(s) = client_secret {
                    s.zeroize();
                }
                access_token.zeroize();
                refresh_token.zeroize();
                if let Some(s) = graph_access_token {
                    s.zeroize();
                }
            }
        }
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const REDACTED: &str = "<已打码>";
        let redact_opt = |v: &Option<String>| v.as_ref().map(|_| REDACTED);
        match self {
            Credential::Password { .. } => f
                .debug_struct("Password")
                .field("secret", &REDACTED)
                .finish(),
            Credential::OAuth2 {
                provider,
                client_id,
                client_secret,
                expires_at,
                graph_access_token,
                graph_expires_at,
                ..
            } => f
                .debug_struct("OAuth2")
                .field("provider", provider)
                .field("client_id", client_id)
                .field("client_secret", &redact_opt(client_secret))
                .field("access_token", &REDACTED)
                .field("refresh_token", &REDACTED)
                .field("expires_at", expires_at)
                .field("graph_access_token", &redact_opt(graph_access_token))
                .field("graph_expires_at", graph_expires_at)
                .finish(),
        }
    }
}

/// `vault.bin` 解密后的 JSON 内容。新增条目一律带 `#[serde(default)]`，旧文件缺字段也能读取；
/// 旧版本程序读到新文件时会忽略不认识的字段。
#[derive(Default, Clone, Serialize, Deserialize)]
struct VaultPayload {
    credentials: HashMap<AccountId, Credential>,
    /// 独立 CalDAV 日历本的密码/授权码（按 `CalendarId` 索引，未复用邮箱账户凭据时使用）。
    #[serde(default)]
    caldav_secrets: HashMap<i64, String>,
    /// 邮件中转服务器（mail-server）配对后拿到的设备令牌（按 `MailServerId` 索引）。
    #[serde(default)]
    server_tokens: HashMap<MailServerId, String>,
}

/// 加密凭据文件句柄。
pub struct Vault {
    path: PathBuf,
    payload: VaultPayload,
}

impl Vault {
    /// 打开凭据文件；文件不存在时以空仓库启动（首次写入时再创建文件）。
    pub fn open(path: impl AsRef<Path>) -> Result<Vault> {
        let path = path.as_ref().to_path_buf();
        let payload = with_vault_lock(&path, || read_disk_payload(&path))?;
        Ok(Vault { path, payload })
    }

    /// 内存模式凭据仓库（仅用于演示或测试，不写盘）。
    pub fn in_memory() -> Vault {
        Vault {
            path: PathBuf::new(),
            payload: VaultPayload::default(),
        }
    }

    /// 从磁盘重新加载最新凭据（用于读取后台同步线程刷新的令牌）。
    pub fn reload(&mut self) -> Result<()> {
        if self.is_in_memory() {
            return Ok(());
        }
        let path = self.path.clone();
        self.payload = with_vault_lock(&path, || read_disk_payload(&path))?;
        Ok(())
    }

    pub fn get(&self, account_id: AccountId) -> Option<&Credential> {
        self.payload.credentials.get(&account_id)
    }

    pub fn has(&self, account_id: AccountId) -> bool {
        self.payload.credentials.contains_key(&account_id)
    }

    /// 在排他锁保护下执行「读取磁盘最新内容 → 合并更新 → 加密落盘」，避免旧副本覆盖其他线程刚刷新的令牌。
    pub fn set(&mut self, account_id: AccountId, credential: Credential) -> Result<()> {
        self.update(|p| {
            p.credentials.insert(account_id, credential);
            true
        })
    }

    /// 在排他锁保护下删除某账户的凭据并更新磁盘文件。
    pub fn remove(&mut self, account_id: AccountId) -> Result<()> {
        self.update(|p| p.credentials.remove(&account_id).is_some())
    }

    /// 读取独立 CalDAV 日历密码/授权码。
    pub fn get_caldav_secret(&self, calendar_id: i64) -> Option<&str> {
        self.payload
            .caldav_secrets
            .get(&calendar_id)
            .map(String::as_str)
    }

    /// 加密保存独立 CalDAV 日历密码/授权码。
    pub fn set_caldav_secret(&mut self, calendar_id: i64, secret: String) -> Result<()> {
        self.update(|p| {
            p.caldav_secrets.insert(calendar_id, secret);
            true
        })
    }

    /// 删除指定 CalDAV 日历保存的独立密码。
    pub fn remove_caldav_secret(&mut self, calendar_id: i64) -> Result<()> {
        self.update(|p| p.caldav_secrets.remove(&calendar_id).is_some())
    }

    /// 读取某台邮件中转服务器的设备令牌。
    pub fn server_token(&self, server_id: MailServerId) -> Option<&str> {
        self.payload
            .server_tokens
            .get(&server_id)
            .map(String::as_str)
    }

    /// 加密保存某台邮件中转服务器的设备令牌（配对或重新配对后调用，覆盖旧令牌）。
    pub fn set_server_token(&mut self, server_id: MailServerId, token: String) -> Result<()> {
        self.update(|p| {
            if let Some(mut old) = p.server_tokens.insert(server_id, token) {
                old.zeroize();
            }
            true
        })
    }

    /// 删除某台邮件中转服务器的设备令牌（移除服务器时调用）。
    pub fn remove_server_token(&mut self, server_id: MailServerId) -> Result<()> {
        self.update(|p| match p.server_tokens.remove(&server_id) {
            Some(mut old) => {
                old.zeroize();
                true
            }
            None => false,
        })
    }

    fn is_in_memory(&self) -> bool {
        self.path.as_os_str().is_empty()
    }

    /// 修改凭据内容：内存模式直接改；磁盘模式在排他锁内读取最新内容、修改后加密落盘，
    /// 再用落盘后的内容刷新本句柄。`mutate` 返回 `false` 表示没有改动，不写盘。
    fn update(&mut self, mutate: impl FnOnce(&mut VaultPayload) -> bool) -> Result<()> {
        if self.is_in_memory() {
            mutate(&mut self.payload);
            return Ok(());
        }
        let path = self.path.clone();
        self.payload = with_vault_lock(&path, || {
            let mut latest = read_disk_payload(&path)?;
            if mutate(&mut latest) {
                write_disk_payload(&path, &latest)?;
            }
            Ok(latest)
        })?;
        Ok(())
    }
}

fn with_vault_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let _guard = process_vault_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if path.as_os_str().is_empty() {
        return f();
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建凭据目录失败：{}", parent.display()))?;
    }
    let lock_path = lock_file_path(path);
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("打开凭据锁文件失败：{}", lock_path.display()))?;
    lock_file
        .lock()
        .with_context(|| format!("获取凭据排他锁失败：{}", lock_path.display()))?;
    let res = f();
    let _ = lock_file.unlock();
    res
}

fn lock_file_path(vault_path: &Path) -> PathBuf {
    let mut os = vault_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn read_disk_payload(path: &Path) -> Result<VaultPayload> {
    if !path.exists() {
        return Ok(VaultPayload::default());
    }
    let raw = fs::read(path).with_context(|| format!("读取凭据文件失败：{}", path.display()))?;
    decrypt_vault(&raw, path)
}

fn write_disk_payload(path: &Path, payload: &VaultPayload) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建凭据目录失败：{}", parent.display()))?;
    }
    let encoded = encrypt_vault(payload, path)?;
    atomic_write(path, &encoded).with_context(|| format!("写入凭据文件失败：{}", path.display()))
}

fn encrypt_vault(payload: &VaultPayload, vault_path: &Path) -> Result<Vec<u8>> {
    let plaintext = Zeroizing::new(serde_json::to_vec(payload).context("序列化凭据失败")?);
    encrypt_plaintext(&plaintext, vault_path)
}

/// 把已序列化的凭据 JSON 加密成完整的 `vault.bin` 文件内容。
fn encrypt_plaintext(plaintext: &[u8], vault_path: &Path) -> Result<Vec<u8>> {
    let (mode, key_bytes, wrapped_key) = master_key_for_write(vault_path)?;

    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| anyhow!("生成随机 nonce 失败"))?;

    let wrapped_len = u32::try_from(wrapped_key.len()).context("受保护密钥长度溢出")?;

    let mut header = Vec::with_capacity(4 + 1 + 1 + 4 + wrapped_key.len());
    header.extend_from_slice(MAGIC);
    header.push(VERSION);
    header.push(mode);
    header.extend_from_slice(&wrapped_len.to_be_bytes());
    header.extend_from_slice(&wrapped_key);

    let mut in_out = plaintext.to_vec();

    let unbound = UnboundKey::new(&AES_256_GCM, &*key_bytes)
        .map_err(|_| anyhow!("初始化 AES-256-GCM 失败"))?;
    let key = LessSafeKey::new(unbound);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(&header),
        &mut in_out,
    )
    .map_err(|_| anyhow!("加密凭据数据失败"))?;

    let mut out = Vec::with_capacity(header.len() + NONCE_LEN + in_out.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(out)
}

fn decrypt_vault(raw: &[u8], vault_path: &Path) -> Result<VaultPayload> {
    if raw.len() < 10 {
        return Err(anyhow!("凭据文件损坏：长度不足"));
    }
    if &raw[0..4] != MAGIC {
        return Err(anyhow!("凭据文件格式无法识别"));
    }
    let version = raw[4];
    if version != VERSION {
        return Err(anyhow!("不支持的凭据文件版本：{version}"));
    }
    let mode = raw[5];
    let wrapped_len = u32::from_be_bytes([raw[6], raw[7], raw[8], raw[9]]) as usize;
    let header_end = 10usize
        .checked_add(wrapped_len)
        .ok_or_else(|| anyhow!("凭据文件头长度非法"))?;
    let body_start = header_end
        .checked_add(NONCE_LEN)
        .ok_or_else(|| anyhow!("凭据文件体偏移非法"))?;
    if raw.len() <= body_start {
        return Err(anyhow!("凭据文件截断"));
    }

    let header = &raw[..header_end];
    let wrapped_key = &raw[10..header_end];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&raw[header_end..body_start]);

    let key_bytes = unprotect_key(mode, wrapped_key, vault_path)?;
    let unbound = UnboundKey::new(&AES_256_GCM, &*key_bytes)
        .map_err(|_| anyhow!("初始化 AES-256-GCM 解密器失败"))?;
    let key = LessSafeKey::new(unbound);

    let mut buf = Zeroizing::new(raw[body_start..].to_vec());
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(header),
            &mut buf,
        )
        .map_err(|_| anyhow!("凭据文件校验失败（文件可能已损坏或被篡改）"))?;
    serde_json::from_slice(plain).context("解析凭据内容失败")
}

// 测试用：让当前线程的下一次 `atomic_write` 在重命名之前失败（模拟写到一半进程被杀、磁盘写满）。
#[cfg(test)]
thread_local! {
    static FAIL_BEFORE_RENAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 同目录下的随机临时文件名：`<原文件名>.<16 位十六进制>.tmp`。
fn temp_sibling(path: &Path) -> PathBuf {
    let mut rand_bytes = [0u8; 8];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut rand_bytes);
    let mut suffix = String::with_capacity(16);
    for b in rand_bytes {
        suffix.push_str(&format!("{b:02x}"));
    }
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".{suffix}.tmp"));
    PathBuf::from(tmp_os)
}

/// 新建一个只有属主可读写的文件（Unix 下创建时就是 `0600`，不经过一段默认权限的窗口期）。
fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// 先写同目录的临时文件并 fsync，再原子重命名到 `path`；Unix 下再 fsync 目录，重命名本身也落盘。
/// 中途任何一步失败，`path` 保持原样。
fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = temp_sibling(path);
    let written = (|| -> std::io::Result<()> {
        let mut file = create_private_file(&tmp)?;
        file.write_all(data)?;
        file.sync_all()
    })();
    if let Err(err) = written {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    #[cfg(test)]
    if FAIL_BEFORE_RENAME.with(|fail| fail.replace(false)) {
        let _ = fs::remove_file(&tmp);
        return Err(anyhow!("测试：模拟写到一半失败"));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    sync_parent_dir(path);
    Ok(())
}

/// fsync 文件所在目录，让刚做的重命名也落盘（失败只影响掉电时的持久性）。
#[cfg(unix)]
fn sync_parent_dir(path: &Path) {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if let Ok(dir) = fs::File::open(dir) {
        let _ = dir.sync_all();
    }
}

/// Windows 不支持也不需要 fsync 目录。
#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) {}

/// 写盘用的主密钥：返回 (mode, 主密钥, 写进文件头的受保护密钥)。
///
/// Windows：每次写盘生成全新的主密钥，经 DPAPI 保护后放进 `vault.bin` 文件头，随 `vault.bin` 原子替换。
#[cfg(windows)]
fn master_key_for_write(_vault_path: &Path) -> Result<(u8, Zeroizing<[u8; KEY_LEN]>, Vec<u8>)> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    SystemRandom::new()
        .fill(&mut *key)
        .map_err(|_| anyhow!("生成随机主密钥失败"))?;
    let protected = dpapi::protect(&key)?;
    Ok((MODE_DPAPI, key, protected))
}

/// 写盘用的主密钥：返回 (mode, 主密钥, 写进文件头的受保护密钥)。
///
/// 非 Windows：复用 `vault.key` 里的主密钥，不存在时生成一次（见 [`file_key::load_or_create`]）；
/// 文件头里不放密钥。
#[cfg(not(windows))]
fn master_key_for_write(vault_path: &Path) -> Result<(u8, Zeroizing<[u8; KEY_LEN]>, Vec<u8>)> {
    let key = file_key::load_or_create(vault_path)?;
    Ok((MODE_FILE_KEY, key, Vec::new()))
}

#[cfg(windows)]
fn unprotect_key(mode: u8, wrapped: &[u8], _vault_path: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    if mode != MODE_DPAPI {
        return Err(anyhow!(
            "当前 Windows 系统无法解开非 DPAPI 模式的凭据文件（mode={mode}）"
        ));
    }
    dpapi::unprotect(wrapped)
}

#[cfg(not(windows))]
fn unprotect_key(mode: u8, _wrapped: &[u8], vault_path: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    if mode != MODE_FILE_KEY {
        return Err(anyhow!("无法解开当前平台的凭据文件（mode={mode}）"));
    }
    let raw = Zeroizing::new(fs::read(file_key::path(vault_path)).context("读取主密钥文件失败")?);
    file_key::parse(&raw).ok_or_else(|| anyhow!("主密钥文件长度异常"))
}

/// 非 Windows 下的主密钥文件 `vault.key`（与 `vault.bin` 同目录）。
#[cfg(not(windows))]
mod file_key {
    use std::fs;
    use std::io::{ErrorKind, Write};
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result, anyhow, bail};
    use ring::rand::{SecureRandom, SystemRandom};
    use zeroize::Zeroizing;

    use super::{KEY_LEN, create_private_file, sync_parent_dir, temp_sibling};

    pub(super) fn path(vault_path: &Path) -> PathBuf {
        vault_path.with_extension("key")
    }

    /// 文件内容恰好是 32 字节时取出主密钥。
    pub(super) fn parse(raw: &[u8]) -> Option<Zeroizing<[u8; KEY_LEN]>> {
        let bytes: &[u8; KEY_LEN] = raw.try_into().ok()?;
        Some(Zeroizing::new(*bytes))
    }

    /// 读出主密钥；`vault.key` 不存在时生成一个并原子落盘，之后每次写盘都复用它。
    ///
    /// 只有在还没有 `vault.bin`（没有任何密文依赖它）时才会新建或替换密钥文件；
    /// 已有 `vault.bin` 却缺少或读不出密钥时报错，不动任何文件，免得把还能找回的凭据彻底弄丢。
    pub(super) fn load_or_create(vault_path: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>> {
        let key_path = path(vault_path);
        match fs::read(&key_path) {
            Ok(raw) => {
                let raw = Zeroizing::new(raw);
                if let Some(key) = parse(&raw) {
                    return Ok(key);
                }
                if vault_path.exists() {
                    bail!(
                        "主密钥文件 {} 长度异常，凭据文件无法解开；为免丢失凭据，不会自动替换它",
                        key_path.display()
                    );
                }
                log::warn!(
                    "主密钥文件 {} 长度异常，且还没有凭据文件，重新生成",
                    key_path.display()
                );
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if vault_path.exists() {
                    bail!(
                        "缺少主密钥文件 {}，凭据文件 {} 无法解开",
                        key_path.display(),
                        vault_path.display()
                    );
                }
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("读取主密钥文件失败：{}", key_path.display()));
            }
        }
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        SystemRandom::new()
            .fill(&mut *key)
            .map_err(|_| anyhow!("生成随机主密钥失败"))?;
        write_atomically(&key_path, &key)
            .with_context(|| format!("写入主密钥文件失败：{}", key_path.display()))?;
        Ok(key)
    }

    /// 临时文件（`0600`）写好并 fsync 后原子重命名，再 fsync 目录：之后写的 `vault.bin` 一定配得上
    /// 已经落盘的密钥，中途崩溃也不会留下半个密钥文件。
    fn write_atomically(key_path: &Path, key: &[u8; KEY_LEN]) -> std::io::Result<()> {
        let tmp = temp_sibling(key_path);
        let written = (|| {
            let mut file = create_private_file(&tmp)?;
            file.write_all(key)?;
            file.sync_all()
        })();
        if let Err(err) = written.and_then(|()| fs::rename(&tmp, key_path)) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        sync_parent_dir(key_path);
        Ok(())
    }
}

#[cfg(windows)]
mod dpapi {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    use anyhow::{Result, anyhow};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use zeroize::{Zeroize, Zeroizing};

    use super::KEY_LEN;

    pub fn protect(plain: &[u8; KEY_LEN]) -> Result<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: plain.len() as u32,
            pbData: plain.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        let desc: Vec<u16> = OsStr::new("mini-mail vault master key")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let ok = unsafe {
            CryptProtectData(
                &input,
                desc.as_ptr(),
                null(),
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 || output.pbData.is_null() {
            return Err(anyhow!(
                "Windows DPAPI 加密主密钥失败（错误码 {}）",
                std::io::Error::last_os_error()
            ));
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
        unsafe {
            LocalFree(output.pbData.cast());
        }
        Ok(bytes)
    }

    pub fn unprotect(protected: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: protected.len() as u32,
            pbData: protected.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 || output.pbData.is_null() {
            return Err(anyhow!(
                "Windows DPAPI 解密主密钥失败（错误码 {}）",
                std::io::Error::last_os_error()
            ));
        }
        let slice =
            unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
        let result = if slice.len() == KEY_LEN {
            let mut key = Zeroizing::new([0u8; KEY_LEN]);
            key.copy_from_slice(slice);
            Ok(key)
        } else {
            Err(anyhow!("解密后的主密钥长度异常：{}", slice.len()))
        };
        slice.zeroize();
        unsafe {
            LocalFree(output.pbData.cast());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_debug_never_prints_secrets() {
        let pw = Credential::Password {
            secret: "pw-SECRET-1".into(),
        };
        let oauth = Credential::OAuth2 {
            provider: OAuthProvider::Google,
            client_id: "client-id-visible".into(),
            client_secret: Some("cs-SECRET-2".into()),
            access_token: "at-SECRET-3".into(),
            refresh_token: "rt-SECRET-4".into(),
            expires_at: Some(42),
            graph_access_token: Some("gt-SECRET-5".into()),
            graph_expires_at: None,
        };
        let text = format!("{pw:?} {oauth:?} {:#?}", oauth);
        assert!(!text.contains("SECRET"), "Debug 输出泄露了凭据：{text}");
        assert!(text.contains("client-id-visible"));
        assert!(text.contains("<已打码>"));
    }

    #[test]
    fn vault_roundtrip_password_and_oauth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");

        let mut vault = Vault::open(&path).unwrap();
        assert!(!vault.has(1));

        vault
            .set(
                1,
                Credential::Password {
                    secret: "abcd-efgh-ijkl-mnop".into(),
                },
            )
            .unwrap();
        vault
            .set(
                2,
                Credential::OAuth2 {
                    provider: OAuthProvider::Google,
                    client_id: String::new(),
                    client_secret: Some("client-sec".into()),
                    access_token: "ya29.access".into(),
                    refresh_token: "1//refresh".into(),
                    expires_at: Some(1_800_000_000),
                    graph_access_token: None,
                    graph_expires_at: None,
                },
            )
            .unwrap();

        // 重新从磁盘打开验证密文可解回且明文不直接出现在文件里。
        let raw = fs::read(&path).unwrap();
        assert!(!raw.windows(19).any(|w| w == b"abcd-efgh-ijkl-mnop"));

        let reopened = Vault::open(&path).unwrap();
        assert_eq!(
            reopened.get(1),
            Some(&Credential::Password {
                secret: "abcd-efgh-ijkl-mnop".into(),
            })
        );
        assert!(matches!(
            reopened.get(2),
            Some(Credential::OAuth2 {
                provider: OAuthProvider::Google,
                ..
            })
        ));
    }

    #[test]
    fn vault_detects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let mut vault = Vault::open(&path).unwrap();
        vault
            .set(
                1,
                Credential::Password {
                    secret: "s3cr3t".into(),
                },
            )
            .unwrap();

        let mut raw = fs::read(&path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        fs::write(&path, raw).unwrap();

        assert!(Vault::open(&path).is_err());
    }

    #[test]
    fn vault_remove_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let mut vault = Vault::open(&path).unwrap();
        vault
            .set(
                1,
                Credential::Password {
                    secret: "pw".into(),
                },
            )
            .unwrap();
        vault.remove(1).unwrap();
        let reopened = Vault::open(&path).unwrap();
        assert!(!reopened.has(1));
    }

    #[test]
    fn vault_server_tokens_roundtrip_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let mut vault = Vault::open(&path).unwrap();
        assert_eq!(vault.server_token(1), None);
        vault
            .set(
                1,
                Credential::Password {
                    secret: "imap-pw".into(),
                },
            )
            .unwrap();
        vault.set_caldav_secret(1, "caldav-pw".into()).unwrap();
        vault.set_server_token(1, "mst_token_one".into()).unwrap();
        vault.set_server_token(2, "mst_token_two".into()).unwrap();
        // 重新配对覆盖旧令牌。
        vault
            .set_server_token(2, "mst_token_two_v2".into())
            .unwrap();

        let raw = fs::read(&path).unwrap();
        assert!(!raw.windows(13).any(|w| w == b"mst_token_one"));

        // 服务器令牌与账户凭据、CalDAV 密码按各自的 id 独立存放，互不覆盖。
        let mut reopened = Vault::open(&path).unwrap();
        assert_eq!(reopened.server_token(1), Some("mst_token_one"));
        assert_eq!(reopened.server_token(2), Some("mst_token_two_v2"));
        assert_eq!(reopened.get_caldav_secret(1), Some("caldav-pw"));
        assert!(reopened.has(1));

        reopened.remove_server_token(1).unwrap();
        reopened.remove_server_token(99).unwrap();
        let again = Vault::open(&path).unwrap();
        assert_eq!(again.server_token(1), None);
        assert_eq!(again.server_token(2), Some("mst_token_two_v2"));
        assert!(again.has(1));

        // 内存模式同样可用。
        let mut mem = Vault::in_memory();
        mem.set_server_token(5, "mem-token".into()).unwrap();
        assert_eq!(mem.server_token(5), Some("mem-token"));
        mem.remove_server_token(5).unwrap();
        assert_eq!(mem.server_token(5), None);
    }

    #[test]
    fn vault_reads_legacy_payload_without_server_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        // 旧版本写出的 vault.bin：只有账户凭据，没有 caldav_secrets 和 server_tokens。
        let legacy = br#"{"credentials":{"1":{"Password":{"secret":"old-pw"}}}}"#;
        let encoded = encrypt_plaintext(legacy, &path).unwrap();
        fs::write(&path, encoded).unwrap();

        let mut vault = Vault::open(&path).unwrap();
        assert_eq!(
            vault.get(1),
            Some(&Credential::Password {
                secret: "old-pw".into(),
            })
        );
        assert_eq!(vault.server_token(1), None);
        assert_eq!(vault.get_caldav_secret(1), None);

        // 在旧文件上新增令牌后，原有凭据保留。
        vault.set_server_token(3, "new-token".into()).unwrap();
        let reopened = Vault::open(&path).unwrap();
        assert!(reopened.has(1));
        assert_eq!(reopened.server_token(3), Some("new-token"));
    }

    fn password(secret: &str) -> Credential {
        Credential::Password {
            secret: secret.into(),
        }
    }

    fn temp_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    /// 回归（中危 5）：写到一半失败（`vault.bin` 改名之前出错，相当于进程被杀或磁盘写满），
    /// 磁盘上的旧凭据仍然能读，也不留临时文件；之后照常写入。
    #[test]
    fn failed_write_keeps_previous_credentials_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let mut vault = Vault::open(&path).unwrap();
        vault.set(1, password("old-secret")).unwrap();
        vault.set_server_token(7, "token-7".into()).unwrap();

        for attempt in 0..3 {
            FAIL_BEFORE_RENAME.with(|fail| fail.set(true));
            let err = vault
                .set(2, password(&format!("new-{attempt}")))
                .unwrap_err();
            assert!(format!("{err:#}").contains("模拟写到一半失败"), "{err:#}");
            let reopened = Vault::open(&path).expect("写失败后旧凭据应仍可读");
            assert_eq!(reopened.get(1), Some(&password("old-secret")));
            assert_eq!(reopened.server_token(7), Some("token-7"));
            assert!(!reopened.has(2));
        }
        assert!(temp_files(dir.path()).is_empty());

        vault.set(2, password("new-ok")).unwrap();
        let reopened = Vault::open(&path).unwrap();
        assert_eq!(reopened.get(1), Some(&password("old-secret")));
        assert_eq!(reopened.get(2), Some(&password("new-ok")));
    }

    /// 回归（中危 5）：非 Windows 下 `vault.key` 只在第一次写盘时生成（`0600`），之后连续写入都复用它；
    /// 每次写盘的 nonce 仍然不同。
    #[cfg(not(windows))]
    #[test]
    fn file_key_is_generated_once_and_reused() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let key_path = dir.path().join("vault.key");
        let mut vault = Vault::open(&path).unwrap();
        assert!(!key_path.exists(), "只打开不写盘时不生成密钥");

        vault.set(1, password("first")).unwrap();
        let key = fs::read(&key_path).unwrap();
        assert_eq!(key.len(), KEY_LEN);
        assert_eq!(
            fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let mut nonces = std::collections::HashSet::new();
        for i in 0..5 {
            vault.set(i + 2, password(&format!("secret-{i}"))).unwrap();
            assert_eq!(
                fs::read(&key_path).unwrap(),
                key,
                "第 {i} 次写入改动了 vault.key"
            );
            let raw = fs::read(&path).unwrap();
            assert_eq!(raw[5], MODE_FILE_KEY);
            assert!(
                nonces.insert(raw[10..10 + NONCE_LEN].to_vec()),
                "nonce 重复"
            );
        }
        let reopened = Vault::open(&path).unwrap();
        assert_eq!(reopened.get(1), Some(&password("first")));
        assert_eq!(reopened.get(6), Some(&password("secret-4")));
        assert!(temp_files(dir.path()).is_empty());
    }

    /// 旧版本写的 `vault.key` + `vault.bin` 照常读取，之后写盘沿用这把密钥。
    #[cfg(not(windows))]
    #[test]
    fn legacy_file_key_vault_is_read_and_key_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let key_path = dir.path().join("vault.key");
        // 旧版本：先写好 32 字节的 vault.key，vault.bin 文件头里不放密钥。
        let legacy_key = [0x5au8; KEY_LEN];
        fs::write(&key_path, legacy_key).unwrap();
        let legacy = br#"{"credentials":{"1":{"Password":{"secret":"legacy-pw"}}}}"#;
        fs::write(&path, encrypt_plaintext(legacy, &path).unwrap()).unwrap();

        let mut vault = Vault::open(&path).unwrap();
        assert_eq!(vault.get(1), Some(&password("legacy-pw")));
        vault.set(2, password("added")).unwrap();
        assert_eq!(fs::read(&key_path).unwrap(), legacy_key);
        let reopened = Vault::open(&path).unwrap();
        assert_eq!(reopened.get(1), Some(&password("legacy-pw")));
        assert_eq!(reopened.get(2), Some(&password("added")));
    }

    /// 已有 `vault.bin` 时，缺少或损坏的 `vault.key` 绝不被自动替换（替换了就再也解不开）；
    /// 还没有 `vault.bin` 时，损坏的 `vault.key` 可以换成新的。
    #[cfg(not(windows))]
    #[test]
    fn key_file_is_never_replaced_while_vault_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let key_path = dir.path().join("vault.key");

        fs::write(&key_path, b"short").unwrap();
        let mut vault = Vault::open(&path).unwrap();
        vault.set(1, password("pw")).unwrap();
        assert_eq!(fs::read(&key_path).unwrap().len(), KEY_LEN);

        let vault_bytes = fs::read(&path).unwrap();
        fs::write(&key_path, b"short").unwrap();
        assert!(Vault::open(&path).is_err());
        assert!(vault.set(2, password("pw2")).is_err());
        assert_eq!(fs::read(&key_path).unwrap(), b"short");
        assert_eq!(fs::read(&path).unwrap(), vault_bytes);

        fs::remove_file(&key_path).unwrap();
        assert!(vault.set(2, password("pw2")).is_err());
        assert!(!key_path.exists(), "缺少密钥时不能另生成一把");
        assert_eq!(fs::read(&path).unwrap(), vault_bytes);
    }

    #[test]
    fn vault_concurrent_writers_merge_without_data_loss_or_temp_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.bin");
        let handles: Vec<_> = (1i64..=8)
            .map(|id| {
                let p = path.clone();
                std::thread::spawn(move || {
                    // 故意先各自打开旧副本，模拟界面线程 + 同步线程 + 发信线程并发写入。
                    let mut v = Vault::open(&p).unwrap();
                    v.set(
                        id,
                        Credential::Password {
                            secret: format!("secret-{id}"),
                        },
                    )
                    .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let reopened = Vault::open(&path).unwrap();
        for id in 1i64..=8 {
            assert_eq!(
                reopened.get(id),
                Some(&Credential::Password {
                    secret: format!("secret-{id}"),
                }),
                "并发写入不应丢失账户 {id} 的凭据"
            );
        }
        // 不应残留任何 .tmp 临时文件。
        let leftover_tmp: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmp.is_empty(),
            "不应残留临时文件：{leftover_tmp:?}"
        );
    }
}
