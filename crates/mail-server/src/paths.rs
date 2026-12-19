//! 数据目录布局：`{data_dir}/{mail.db, vault.bin, vault.key, server.db, tls/, raw-cache/}`。
//!
//! `mail.db` 与 `vault.bin` 的文件名与 mail-core 的同步引擎一致（`SyncEngine` 按数据目录自己拼路径）。

use std::path::{Path, PathBuf};

/// 默认数据目录：可用环境变量 `MAIL_SERVER_DATA_DIR` 或 `--data-dir` 覆盖。
#[cfg(unix)]
pub const DEFAULT_DATA_DIR: &str = "/var/lib/mail-server";
/// 默认数据目录：可用环境变量 `MAIL_SERVER_DATA_DIR` 或 `--data-dir` 覆盖。
#[cfg(not(unix))]
pub const DEFAULT_DATA_DIR: &str = "mail-server-data";

/// 服务器数据目录里各文件的位置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerPaths {
    data_dir: PathBuf,
}

impl ServerPaths {
    pub fn new(data_dir: impl Into<PathBuf>) -> ServerPaths {
        ServerPaths {
            data_dir: data_dir.into(),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 邮件数据（mail-core 的 `Store`）。
    pub fn mail_db(&self) -> PathBuf {
        self.data_dir.join("mail.db")
    }

    /// 邮箱凭据（mail-core 的 `Vault`）；Linux 下主密钥在同目录的 `vault.key`。
    pub fn vault(&self) -> PathBuf {
        self.data_dir.join("vault.bin")
    }

    /// 服务器自己的数据：设备、配对码、幂等记录。
    pub fn server_db(&self) -> PathBuf {
        self.data_dir.join("server.db")
    }

    /// 原始邮件（RFC822）磁盘缓存目录，按账户分子目录。
    pub fn raw_cache_dir(&self) -> PathBuf {
        self.data_dir.join("raw-cache")
    }

    /// 自签名证书目录。
    pub fn tls_dir(&self) -> PathBuf {
        self.data_dir.join("tls")
    }

    pub fn self_signed_cert(&self) -> PathBuf {
        self.tls_dir().join("cert.pem")
    }

    pub fn self_signed_key(&self) -> PathBuf {
        self.tls_dir().join("key.pem")
    }

    /// 创建数据目录；Unix 下收紧为只有属主可访问（目录里有凭据和全部邮件）。
    pub fn ensure_data_dir(&self) -> anyhow::Result<()> {
        create_private_dir(&self.data_dir)
    }
}

/// 创建目录（含上级）；Unix 下权限设为 `0700`。
pub fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    use anyhow::Context;

    std::fs::create_dir_all(dir).with_context(|| format!("创建目录失败：{}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("设置目录权限失败：{}", dir.display()))?;
    }
    Ok(())
}
