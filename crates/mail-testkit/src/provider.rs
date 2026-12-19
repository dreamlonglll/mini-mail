//! 启动与控制假服务商：监听端口、接受连接、对外提供断言与注入接口。

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::{FakeProviderConfig, UserSpec};
use crate::state::{
    INBOX, MailboxSnapshot, ProviderState, Shared, SmtpRecord, StateError, flag_set, normalize_crlf,
};
use crate::{imap, seed, smtp};

/// 假邮件服务商：内存 IMAP + SMTP。
pub struct FakeProvider;

impl FakeProvider {
    /// 按配置建好用户（与示例邮件）、绑定端口并开始接受连接。
    pub async fn start(config: FakeProviderConfig) -> Result<FakeProviderHandle> {
        let base = config
            .uidvalidity_base
            .unwrap_or_else(|| u32::try_from(chrono::Utc::now().timestamp()).unwrap_or(1));
        let mut state = ProviderState::new(base);
        for user in &config.users {
            state
                .add_user(&user.email, &user.password)
                .map_err(|e| anyhow!(e))?;
        }
        if config.seed || config.seed_count > 0 {
            let now = seed::seed_now();
            for user in &config.users {
                let others: Vec<&UserSpec> = config
                    .users
                    .iter()
                    .filter(|u| !u.email.eq_ignore_ascii_case(&user.email))
                    .collect();
                seed::seed_user(
                    &mut state,
                    user,
                    &others,
                    config.seed,
                    config.seed_count,
                    now,
                )
                .map_err(|e| anyhow!("生成示例邮件失败：{e}"))?;
            }
        }
        let shared = Arc::new(Shared::new(state, config.hostname.clone()));

        let imap_listener = TcpListener::bind(config.imap_addr)
            .await
            .with_context(|| format!("IMAP 无法监听 {}", config.imap_addr))?;
        let imap_addr = imap_listener.local_addr()?;
        let smtp_listener = TcpListener::bind(config.smtp_addr)
            .await
            .with_context(|| format!("SMTP 无法监听 {}", config.smtp_addr))?;
        let smtp_addr = smtp_listener.local_addr()?;

        let (shutdown, shutdown_rx) = watch::channel(false);
        let tasks = vec![
            tokio::spawn(accept_loop(
                imap_listener,
                Arc::clone(&shared),
                shutdown_rx.clone(),
                "IMAP",
                imap::serve,
            )),
            tokio::spawn(accept_loop(
                smtp_listener,
                Arc::clone(&shared),
                shutdown_rx,
                "SMTP",
                smtp::serve,
            )),
        ];
        log::info!("IMAP 监听 {imap_addr}，SMTP 监听 {smtp_addr}");

        Ok(FakeProviderHandle {
            imap_addr,
            smtp_addr,
            shared,
            shutdown,
            tasks,
        })
    }
}

async fn accept_loop<F, Fut>(
    listener: TcpListener,
    shared: Arc<Shared>,
    shutdown: watch::Receiver<bool>,
    protocol: &'static str,
    serve: F,
) where
    F: Fn(TcpStream, SocketAddr, Arc<Shared>) -> Fut,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    // 单独一份接收端用来等停止信号；`shutdown` 只用来给每个连接克隆。
    let mut stop_listening = shutdown.clone();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    let _ = stream.set_nodelay(true);
                    log::debug!("{protocol} 新连接 {peer}");
                    let session = serve(stream, peer, Arc::clone(&shared));
                    let mut stop = shutdown.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            result = session => {
                                if let Err(err) = result {
                                    log::debug!("{protocol} 连接 {peer} 结束：{err:#}");
                                }
                            }
                            () = stopped(&mut stop) => {}
                        }
                    });
                }
                Err(err) => {
                    log::warn!("{protocol} 接受连接失败：{err}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            },
            () = stopped(&mut stop_listening) => break,
        }
    }
}

/// 等到停止信号（发送端没了也算停止）。
async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|stopped| *stopped).await;
}

/// 启动后打印给脚本读取的信息。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct StartupInfo {
    pub imap: String,
    pub smtp: String,
    pub users: Vec<String>,
}

/// 运行中的假服务商。丢弃时自动停止（已建立的连接随之断开）。
pub struct FakeProviderHandle {
    imap_addr: SocketAddr,
    smtp_addr: SocketAddr,
    shared: Arc<Shared>,
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl FakeProviderHandle {
    /// IMAP 实际监听地址（端口 0 时为分配到的端口）。
    pub fn imap_addr(&self) -> SocketAddr {
        self.imap_addr
    }

    /// SMTP 实际监听地址。
    pub fn smtp_addr(&self) -> SocketAddr {
        self.smtp_addr
    }

    /// 全部用户邮箱（按邮箱排序）。
    pub fn users(&self) -> Vec<String> {
        self.shared
            .read(|s| s.users.values().map(|u| u.email.clone()).collect())
    }

    pub fn startup_info(&self) -> StartupInfo {
        StartupInfo {
            imap: self.imap_addr.to_string(),
            smtp: self.smtp_addr.to_string(),
            users: self.users(),
        }
    }

    /// 像外部来信一样投递到用户的收件箱（未读），返回 UID；正在 IDLE 的连接会收到 EXISTS。
    pub fn deliver(&self, user: &str, raw: impl AsRef<[u8]>) -> Result<u32> {
        self.append(user, INBOX, raw, &[])
    }

    /// 往任意文件夹追加一封邮件（带标记），返回 UID。
    pub fn append(
        &self,
        user: &str,
        mailbox: &str,
        raw: impl AsRef<[u8]>,
        flags: &[&str],
    ) -> Result<u32> {
        let raw: Arc<[u8]> = Arc::from(normalize_crlf(raw.as_ref()));
        let flags = flag_set(flags);
        let date = chrono::Local::now().fixed_offset();
        let (_, uid) = self
            .shared
            .write(|s| s.append(user, mailbox, raw, flags, date))?;
        Ok(uid)
    }

    /// 在服务商一侧直接改一封邮件的标记（模拟别的客户端操作），正在 IDLE 的连接会收到 FETCH。
    pub fn set_flags(&self, user: &str, mailbox: &str, uid: u32, flags: &[&str]) -> Result<()> {
        let flags = flag_set(flags);
        self.shared.write(|s| -> Result<(), StateError> {
            let msg = s
                .mailbox_mut(user, mailbox)?
                .find_mut(uid)
                .ok_or(StateError::NoMessage(uid))?;
            msg.flags = flags;
            Ok(())
        })?;
        Ok(())
    }

    /// 在服务商一侧直接删掉一封邮件（模拟别的客户端删除并 EXPUNGE），正在 IDLE 的连接会收到 EXPUNGE。
    pub fn expunge(&self, user: &str, mailbox: &str, uid: u32) -> Result<()> {
        self.shared.write(|s| -> Result<(), StateError> {
            let mb = s.mailbox_mut(user, mailbox)?;
            let before = mb.messages.len();
            mb.messages.retain(|m| m.uid != uid);
            if mb.messages.len() == before {
                return Err(StateError::NoMessage(uid));
            }
            Ok(())
        })?;
        Ok(())
    }

    /// 新建文件夹。
    pub fn create_mailbox(&self, user: &str, mailbox: &str) -> Result<()> {
        self.shared
            .write(|s| s.create_mailbox(user, mailbox, None))?;
        Ok(())
    }

    /// 某个文件夹的当前状态（文件夹或用户不存在时为 `None`）。
    pub fn mailbox(&self, user: &str, mailbox: &str) -> Option<MailboxSnapshot> {
        self.shared.read(|s| s.snapshot(user, mailbox))
    }

    /// 用户的全部文件夹名（UTF-8，层级用 `/` 分隔）。
    pub fn mailbox_names(&self, user: &str) -> Vec<String> {
        self.shared.read(|s| {
            s.user(user)
                .map(|u| u.mailboxes.keys().cloned().collect())
                .unwrap_or_default()
        })
    }

    /// SMTP 收下的全部邮件记录（含只记录不投递的外部收件人）。
    pub fn smtp_log(&self) -> Vec<SmtpRecord> {
        self.shared.read(|s| s.smtp_log.clone())
    }

    /// 停止监听并断开所有连接，等待后台任务退出。
    pub async fn stop(mut self) {
        self.shutdown.send_replace(true);
        for task in std::mem::take(&mut self.tasks) {
            let _ = task.await;
        }
        log::info!("假邮件服务商已停止");
    }
}

impl Drop for FakeProviderHandle {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
        for task in &self.tasks {
            task.abort();
        }
    }
}
