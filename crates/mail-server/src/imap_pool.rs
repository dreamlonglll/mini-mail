//! 按需下载原始邮件用的 IMAP 连接：每个账户最多一条，用完留着复用，空闲一段时间后关闭。
//!
//! 同步引擎的连接常驻在收件箱 IDLE 上，不方便插队，所以下载原文另开一条连接。
//! 同一账户的下载请求排队共用这条连接（不会每个请求新建连接）；连接断了（服务器超时踢掉、
//! 网络抖动）时重连一次再试。凭据经 [`load_fresh_credential`] 读取，OAuth2 令牌快过期时
//! 先刷新并写回 vault。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use mail_core::account_auth::{imap_auth, load_fresh_credential};
use mail_core::imap::{self, ImapClient};
use mail_core::model::{Account, AccountId};

/// 下载原文失败的原因。
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// 文件夹的 UIDVALIDITY 已经变了，客户端手里的定位作废。
    #[error("文件夹的 UIDVALIDITY 已变化（现在是 {current:?}）")]
    UidValidityChanged { current: Option<u32> },
    /// 服务器上已经没有这封邮件（被删除或移走）。
    #[error("服务器上已找不到这封邮件（可能已被删除或移走）")]
    NotFound,
    /// 账户凭据不可用（需要重新授权或重新导入凭据）。
    #[error("{0}")]
    Credential(String),
    /// 连接、认证、命令失败等。
    #[error("{0}")]
    Upstream(String),
}

struct Slot {
    client: Option<ImapClient>,
    last_used: Instant,
}

/// 每账户一条的 IMAP 连接池。
pub struct ImapPool {
    vault_path: PathBuf,
    io_timeout: Duration,
    idle_timeout: Duration,
    slots: Mutex<HashMap<AccountId, Arc<tokio::sync::Mutex<Slot>>>>,
}

impl ImapPool {
    pub fn new(
        vault_path: impl Into<PathBuf>,
        io_timeout: Duration,
        idle_timeout: Duration,
    ) -> Self {
        ImapPool {
            vault_path: vault_path.into(),
            io_timeout,
            idle_timeout,
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// 下载一封邮件的原文：选中文件夹、核对 UIDVALIDITY，再 `UID FETCH … BODY.PEEK[]`（不改已读状态）。
    pub async fn fetch_raw(
        &self,
        account: &Account,
        folder: &str,
        uidvalidity: u32,
        uid: u32,
    ) -> Result<Vec<u8>, FetchError> {
        let slot = self.slot(account.id);
        let mut slot = slot.lock().await;
        slot.last_used = Instant::now();
        let mut last_error = None;
        for attempt in 0..2 {
            let mut client = match slot.client.take() {
                Some(client) => client,
                None => self.connect(account).await?,
            };
            let outcome = fetch_once(&mut client, folder, uidvalidity, uid).await;
            slot.last_used = Instant::now();
            match outcome {
                Ok(raw) => {
                    slot.client = Some(client);
                    return Ok(raw);
                }
                Err(Attempt::Final(err)) => {
                    // 命令层面的失败，连接本身还能用。
                    slot.client = Some(client);
                    return Err(err);
                }
                Err(Attempt::Retry(err)) => {
                    // 连接可能已被服务器断开：丢掉旧连接，重连后再试一次。
                    log::debug!(
                        "账户 {} 下载原文失败（第 {} 次）：{err:#}",
                        account.email,
                        attempt + 1
                    );
                    drop(client);
                    last_error = Some(err);
                }
            }
        }
        Err(FetchError::Upstream(format!(
            "从邮箱服务器下载邮件失败：{:#}",
            last_error.unwrap_or_else(|| anyhow::anyhow!("未知错误"))
        )))
    }

    /// 关闭空闲超时的连接（后台维护任务定期调用）。正在使用的连接不受影响。
    pub async fn close_idle(&self) {
        let slots: Vec<Arc<tokio::sync::Mutex<Slot>>> = self.lock().values().cloned().collect();
        for slot in slots {
            let Ok(mut slot) = slot.try_lock() else {
                continue;
            };
            if slot.last_used.elapsed() >= self.idle_timeout
                && let Some(client) = slot.client.take()
            {
                let _ = tokio::time::timeout(Duration::from_secs(5), client.logout()).await;
            }
        }
    }

    /// 丢掉某个账户的连接（账户配置或凭据变了、账户被移除时）。下次使用时重连。
    pub fn forget(&self, account: AccountId) {
        self.lock().remove(&account);
    }

    /// 当前保持着连接的账户数（测试用）。
    pub async fn open_connections(&self) -> usize {
        let slots: Vec<Arc<tokio::sync::Mutex<Slot>>> = self.lock().values().cloned().collect();
        let mut count = 0;
        for slot in slots {
            if slot.lock().await.client.is_some() {
                count += 1;
            }
        }
        count
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<AccountId, Arc<tokio::sync::Mutex<Slot>>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn slot(&self, account: AccountId) -> Arc<tokio::sync::Mutex<Slot>> {
        Arc::clone(self.lock().entry(account).or_insert_with(|| {
            Arc::new(tokio::sync::Mutex::new(Slot {
                client: None,
                last_used: Instant::now(),
            }))
        }))
    }

    async fn connect(&self, account: &Account) -> Result<ImapClient, FetchError> {
        let credential = load_fresh_credential(&self.vault_path, account)
            .await
            .map_err(|err| {
                if err.is_auth_failed() {
                    FetchError::Credential(err.message().to_owned())
                } else {
                    FetchError::Upstream(err.message().to_owned())
                }
            })?;
        ImapClient::connect_with_auth(
            &account.imap,
            &account.login,
            imap_auth(&credential),
            self.io_timeout,
        )
        .await
        .map_err(|err| {
            if imap::is_auth_failed(&err) {
                FetchError::Credential(format!("邮箱服务器拒绝登录：{err:#}"))
            } else {
                FetchError::Upstream(format!("连接邮箱服务器失败：{err:#}"))
            }
        })
    }
}

enum Attempt {
    /// 明确的结果（UIDVALIDITY 变了、邮件不存在、服务器拒绝命令），重试没有意义。
    Final(FetchError),
    /// 可能是连接问题，重连后可以再试。
    Retry(anyhow::Error),
}

async fn fetch_once(
    client: &mut ImapClient,
    folder: &str,
    uidvalidity: u32,
    uid: u32,
) -> Result<Vec<u8>, Attempt> {
    let selected = client.select_folder(folder).await.map_err(|err| {
        if imap::is_command_rejected(&err) {
            Attempt::Final(FetchError::Upstream(format!("选择文件夹失败：{err:#}")))
        } else {
            Attempt::Retry(err)
        }
    })?;
    if selected.uidvalidity != Some(uidvalidity) {
        return Err(Attempt::Final(FetchError::UidValidityChanged {
            current: selected.uidvalidity,
        }));
    }
    match client.fetch_body(uid).await {
        Ok(Some((raw, _flags))) => Ok(raw),
        Ok(None) => Err(Attempt::Final(FetchError::NotFound)),
        Err(err) if imap::is_command_rejected(&err) => Err(Attempt::Final(FetchError::Upstream(
            format!("邮箱服务器拒绝下载：{err:#}"),
        ))),
        Err(err) => Err(Attempt::Retry(err)),
    }
}
