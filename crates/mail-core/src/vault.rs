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
//! 每次写盘生成全新的 32 字节主密钥与 12 字节 nonce，并通过临时文件 + 原子重命名落盘。

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::model::{AccountId, OAuthProvider};

const MAGIC: &[u8; 4] = b"MMVL";
const VERSION: u8 = 1;
#[cfg(windows)]
const MODE_DPAPI: u8 = 1;
#[cfg(not(windows))]
const MODE_FILE_KEY: u8 = 2;
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

/// 账户的敏感凭据（密码 / 授权码，或 M5 的 OAuth2 token）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Credential {
    /// 密码、授权码或应用专用密码。
    Password { secret: String },
    /// OAuth2 令牌（M5 Gmail / Outlook 用）。
    OAuth2 {
        provider: OAuthProvider,
        #[serde(default)]
        client_id: String,
        access_token: String,
        refresh_token: String,
        expires_at: Option<i64>,
    },
}

impl Drop for Credential {
    fn drop(&mut self) {
        match self {
            Credential::Password { secret } => secret.zeroize(),
            Credential::OAuth2 {
                access_token,
                refresh_token,
                ..
            } => {
                access_token.zeroize();
                refresh_token.zeroize();
            }
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct VaultPayload {
    credentials: HashMap<AccountId, Credential>,
}

/// 加密凭据文件句柄。
pub struct Vault {
    path: PathBuf,
    credentials: HashMap<AccountId, Credential>,
}

impl Vault {
    /// 打开凭据文件；文件不存在时以空仓库启动（首次写入时再创建文件）。
    pub fn open(path: impl AsRef<Path>) -> Result<Vault> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            return Ok(Vault {
                path,
                credentials: HashMap::new(),
            });
        }
        let raw =
            fs::read(&path).with_context(|| format!("读取凭据文件失败：{}", path.display()))?;
        let payload = decrypt_vault(&raw, &path)?;
        Ok(Vault {
            path,
            credentials: payload.credentials,
        })
    }

    /// 内存模式凭据仓库（仅用于演示或测试，不写盘）。
    pub fn in_memory() -> Vault {
        Vault {
            path: PathBuf::new(),
            credentials: HashMap::new(),
        }
    }

    pub fn get(&self, account_id: AccountId) -> Option<&Credential> {
        self.credentials.get(&account_id)
    }

    pub fn has(&self, account_id: AccountId) -> bool {
        self.credentials.contains_key(&account_id)
    }

    /// 写入或更新某账户的凭据并加密落盘。
    pub fn set(&mut self, account_id: AccountId, credential: Credential) -> Result<()> {
        self.credentials.insert(account_id, credential);
        self.save()
    }

    /// 删除某账户的凭据并更新磁盘文件。
    pub fn remove(&mut self, account_id: AccountId) -> Result<()> {
        if self.credentials.remove(&account_id).is_some() {
            self.save()?;
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建凭据目录失败：{}", parent.display()))?;
        }
        let payload = VaultPayload {
            credentials: self.credentials.clone(),
        };
        let encoded = encrypt_vault(&payload, &self.path)?;
        atomic_write(&self.path, &encoded)
            .with_context(|| format!("写入凭据文件失败：{}", self.path.display()))
    }
}

fn encrypt_vault(payload: &VaultPayload, vault_path: &Path) -> Result<Vec<u8>> {
    let rng = SystemRandom::new();
    let mut key_bytes = Zeroizing::new([0u8; KEY_LEN]);
    rng.fill(&mut *key_bytes)
        .map_err(|_| anyhow!("生成随机主密钥失败"))?;

    let mut nonce_bytes = [0u8; NONCE_LEN];
    rng.fill(&mut nonce_bytes)
        .map_err(|_| anyhow!("生成随机 nonce 失败"))?;

    let (mode, wrapped_key) = protect_key(&key_bytes, vault_path)?;
    let wrapped_len = u32::try_from(wrapped_key.len()).context("受保护密钥长度溢出")?;

    let mut header = Vec::with_capacity(4 + 1 + 1 + 4 + wrapped_key.len());
    header.extend_from_slice(MAGIC);
    header.push(VERSION);
    header.push(mode);
    header.extend_from_slice(&wrapped_len.to_be_bytes());
    header.extend_from_slice(&wrapped_key);

    let plaintext = Zeroizing::new(serde_json::to_vec(payload).context("序列化凭据失败")?);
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

fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("bin.tmp");
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(windows)]
fn protect_key(key: &[u8; KEY_LEN], _vault_path: &Path) -> Result<(u8, Vec<u8>)> {
    let protected = dpapi::protect(key)?;
    Ok((MODE_DPAPI, protected))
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
fn protect_key(key: &[u8; KEY_LEN], vault_path: &Path) -> Result<(u8, Vec<u8>)> {
    use std::os::unix::fs::PermissionsExt;
    let key_path = vault_path.with_extension("key");
    let mut file = fs::File::create(&key_path)?;
    file.write_all(key)?;
    file.sync_all()?;
    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600))?;
    Ok((MODE_FILE_KEY, Vec::new()))
}

#[cfg(not(windows))]
fn unprotect_key(mode: u8, _wrapped: &[u8], vault_path: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    if mode != MODE_FILE_KEY {
        return Err(anyhow!("无法解开当前平台的凭据文件（mode={mode}）"));
    }
    let key_path = vault_path.with_extension("key");
    let raw = Zeroizing::new(fs::read(&key_path).context("读取主密钥文件失败")?);
    if raw.len() != KEY_LEN {
        return Err(anyhow!("主密钥文件长度异常"));
    }
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    out.copy_from_slice(&raw);
    Ok(out)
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
                    access_token: "ya29.access".into(),
                    refresh_token: "1//refresh".into(),
                    expires_at: Some(1_800_000_000),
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
}
