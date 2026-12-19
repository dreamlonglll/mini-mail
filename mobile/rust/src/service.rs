//! 门面实现：打开本地库与凭据、启动同步引擎、转发同步事件，以及账户 / 文件夹 / 邮件 / 发信的各项操作。
//!
//! 调用顺序一律照搬桌面端（`crates/mini-mail/src/app/*`），不自创流程：
//! - 写操作：`Store::queue_*` 在同一事务里改本地库并写 `pending_ops`，返回「是否入队」，入队了再 `flush_pending_ops`
//!   （`actions.rs` 的批量操作、`mailbox.rs::select_message`）；
//! - 发信：`send_mail_blocking_with_auth` → `record_sent_message` → `queue_append_sent` → `flush_pending_ops`
//!   （`compose.rs::send_with_credential`、`compose_glue.rs::finish_sent_mail`）；
//! - 账户：`add_account` → `Vault::set`（失败回滚账户）→ `reload_accounts`；删除是 `delete_account` → `Vault::remove`
//!   → `reload_accounts`（`mailbox.rs`）。
//!
//! 本模块不依赖 flutter_rust_bridge：事件经 [`EventSink`] 回调送出，测试里可以换成普通通道。

use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use mail_core::model::{
    Account, AccountId, AccountSource, Address, AuthMethod, FolderId, FolderRole, MessageId,
};
use mail_core::preset::{detect_preset_by_email, normalize_secret_for_provider};
use mail_core::probe::{ProbeConfig, probe_account_blocking};
use mail_core::smtp::{
    OutgoingMessage, SmtpAuth, parse_recipient_input, send_mail_blocking_with_auth,
};
use mail_core::store::Store;
use mail_core::sync::{SyncConfig, SyncEngine};
use mail_core::vault::{Credential, Vault};

use crate::api::models::{
    AccountInfo, AccountStatus, AddAccountOutcome, BodyInfo, FolderInfo, MailEvent, MailEventKind,
    MessageDetail, MessagePage, OpenedMessage, ProviderInfo, SendRequest, SentInfo,
};
use crate::convert;

/// 连接测试超时（与桌面端添加账户向导一致）。
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// SMTP 发信超时（与桌面端 `compose.rs` 的 `SEND_TIMEOUT` 一致）。
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// 还没有人订阅事件流时最多暂存多少条事件（启动瞬间的账户状态等），订阅时一次补发。
const EVENT_BACKLOG_LIMIT: usize = 256;

/// 事件出口：返回 `false` 表示订阅方已经关闭（例如 Flutter 热重启后旧的 Dart Stream），之后不再往里送。
pub(crate) type EventSink = Arc<dyn Fn(MailEvent) -> bool + Send + Sync>;

/// mail-core 的错误（anyhow）连同原因链转成面向用户的中文提示。
fn text(err: impl Display) -> String {
    format!("{err:#}")
}

fn vault_path(data_dir: &Path) -> PathBuf {
    data_dir.join("vault.bin")
}

/// 事件分发：转发给当前订阅方，同时记下每个账户最近的状态（`list_accounts` 用）。
#[derive(Default)]
struct EventHub {
    inner: Mutex<HubInner>,
}

#[derive(Default)]
struct HubInner {
    sink: Option<EventSink>,
    backlog: VecDeque<MailEvent>,
    states: HashMap<AccountId, AccountStatus>,
}

impl EventHub {
    fn lock(&self) -> MutexGuard<'_, HubInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn dispatch(&self, event: MailEvent) {
        let mut inner = self.lock();
        if event.kind == MailEventKind::AccountState
            && let (Some(id), Some(status)) = (event.account_id, event.status.clone())
        {
            inner.states.insert(id, status);
        }
        if let Some(sink) = inner.sink.clone() {
            if sink(event.clone()) {
                return;
            }
            // 订阅方已关闭：丢掉它，后续事件先暂存，等下一次订阅
            inner.sink = None;
        }
        if inner.backlog.len() >= EVENT_BACKLOG_LIMIT {
            inner.backlog.pop_front();
        }
        inner.backlog.push_back(event);
    }

    fn set_sink(&self, sink: EventSink) {
        let mut inner = self.lock();
        while let Some(event) = inner.backlog.pop_front() {
            if !sink(event) {
                return;
            }
        }
        inner.sink = Some(sink);
    }

    fn status_of(&self, account_id: AccountId) -> AccountStatus {
        self.lock()
            .states
            .get(&account_id)
            .cloned()
            .unwrap_or_else(convert::idle_status)
    }

    fn forget(&self, account_id: AccountId) {
        self.lock().states.remove(&account_id);
    }
}

/// 打开后的邮件内核：本地库、同步引擎与事件转发。
pub(crate) struct MailService {
    data_dir: PathBuf,
    /// 界面侧读写本地库用的长期连接（同步引擎有自己的连接，SQLite WAL + busy_timeout 负责并发）
    store: Mutex<Store>,
    /// `SyncEngine` 内含 std 通道的接收端，不是 `Sync`，放进互斥锁
    engine: Mutex<SyncEngine>,
    hub: Arc<EventHub>,
}

impl MailService {
    /// 打开数据目录（`mail.db`、`vault.bin` / `vault.key`）并启动同步引擎。
    pub(crate) fn open(data_dir: impl Into<PathBuf>) -> Result<Arc<MailService>, String> {
        Self::open_with_config(SyncConfig::new(data_dir))
    }

    pub(crate) fn open_with_config(config: SyncConfig) -> Result<Arc<MailService>, String> {
        let data_dir = config.data_dir.clone();
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("创建数据目录失败（{}）：{e}", data_dir.display()))?;
        let store = Store::open(data_dir.join("mail.db")).map_err(text)?;
        // 凭据文件损坏时尽早报错（桌面端启动时同样先检查）；同步引擎与发信各自按需重新打开
        Vault::open(vault_path(&data_dir)).map_err(|e| format!("打开凭据文件失败：{e:#}"))?;

        let hub = Arc::new(EventHub::default());
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.send(());
        });
        let engine = SyncEngine::start_with_config(config, wake)
            .map_err(|e| format!("启动同步引擎失败：{e:#}"))?;
        let service = Arc::new(MailService {
            data_dir,
            store: Mutex::new(store),
            engine: Mutex::new(engine),
            hub,
        });
        spawn_event_forwarder(Arc::downgrade(&service), wake_rx)?;
        log::info!("邮件内核已打开：{}", service.data_dir.display());
        Ok(service)
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn engine(&self) -> MutexGuard<'_, SyncEngine> {
        self.engine.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 设置事件出口；之前暂存的事件先按顺序补发。重复调用时新的出口替换旧的。
    pub(crate) fn set_event_sink(&self, sink: EventSink) {
        self.hub.set_sink(sink);
    }

    fn drain_and_dispatch(&self) {
        let events = self.engine().drain_events();
        for event in events {
            if let Some(ev) = convert::mail_event(event) {
                self.hub.dispatch(ev);
            }
        }
    }

    // ------------------------------------------------------------------
    // 账户
    // ------------------------------------------------------------------

    pub(crate) fn list_accounts(&self) -> Result<Vec<AccountInfo>, String> {
        let accounts = self.store().list_accounts().map_err(text)?;
        Ok(accounts
            .iter()
            .map(|a| convert::account_info(a, self.hub.status_of(a.id)))
            .collect())
    }

    /// 按邮箱后缀匹配服务商预设。
    pub(crate) fn detect_provider(email: &str) -> Option<ProviderInfo> {
        detect_preset_by_email(email).map(convert::provider_info)
    }

    /// 添加直连账户：按邮箱后缀套用预设的服务器配置 → 连接测试（`skip_probe` 时跳过）→ 保存账户与凭据。
    ///
    /// 与桌面端向导一致：测试没通过时不保存，但允许用户确认后跳过测试直接保存。
    pub(crate) fn add_direct_account(
        &self,
        email: &str,
        secret: &str,
        display_name: Option<&str>,
        skip_probe: bool,
    ) -> Result<AddAccountOutcome, String> {
        let email = email.trim();
        validate_email(email)?;
        let Some(preset) = detect_preset_by_email(email) else {
            let domain = email.rsplit_once('@').map_or("", |(_, d)| d);
            // TODO(手动配置)：自定义邮箱手动填写 IMAP / SMTP 服务器留给后续任务。
            return Err(format!(
                "暂不支持自动配置「{domain}」的邮箱，目前可添加 QQ、163、126、Gmail、Outlook 邮箱"
            ));
        };
        let secret = normalize_secret_for_provider(preset.id, secret);
        if secret.is_empty() {
            return Err(format!("请输入{}", preset.secret_label));
        }
        let duplicate = self
            .store()
            .list_accounts()
            .map_err(text)?
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(email));
        if duplicate {
            return Err(format!("邮箱账户 {email} 已存在"));
        }

        let display_name = display_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| email.split('@').next().unwrap_or("新账户").to_owned());
        let account = Account {
            id: 0,
            display_name,
            email: email.to_owned(),
            login: email.to_owned(),
            imap: preset.imap_config(),
            smtp: preset.smtp_config(),
            // 手机端第一期只支持密码 / 授权码（Gmail、Outlook 用应用专用密码），OAuth2 浏览器授权留给后续任务
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        };

        let probe = if skip_probe {
            None
        } else {
            let report = probe_account_blocking(&ProbeConfig {
                imap: account.imap.clone(),
                smtp: account.smtp.clone(),
                login: account.login.clone(),
                secret: secret.clone(),
                use_xoauth2: false,
                timeout: PROBE_TIMEOUT,
            });
            if !report.all_ok() {
                return Ok(AddAccountOutcome {
                    account: None,
                    probe: Some(convert::probe_outcome(&report)),
                });
            }
            Some(convert::probe_outcome(&report))
        };

        let saved = self.save_account(&account, Credential::Password { secret })?;
        Ok(AddAccountOutcome {
            account: Some(convert::account_info(&saved, self.hub.status_of(saved.id))),
            probe,
        })
    }

    /// 保存账户与凭据并通知同步引擎（桌面端 `save_wizard_account`）：凭据写入失败时删掉刚建的账户。
    pub(crate) fn save_account(
        &self,
        account: &Account,
        credential: Credential,
    ) -> Result<Account, String> {
        let saved = self.store().add_account(account).map_err(text)?;
        let vault_result = Vault::open(vault_path(&self.data_dir))
            .and_then(|mut vault| vault.set(saved.id, credential));
        if let Err(err) = vault_result {
            let _ = self.store().delete_account(saved.id);
            return Err(format!("保存凭据失败：{err:#}"));
        }
        self.engine().reload_accounts();
        Ok(saved)
    }

    /// 删除账户及其本地缓存、凭据，并通知同步引擎停掉它的后台任务（桌面端 `remove_account`）。
    pub(crate) fn remove_account(&self, account_id: AccountId) -> Result<(), String> {
        self.store().delete_account(account_id).map_err(text)?;
        Vault::open(vault_path(&self.data_dir))
            .and_then(|mut vault| vault.remove(account_id))
            .map_err(|e| format!("删除凭据失败：{e:#}"))?;
        self.hub.forget(account_id);
        self.engine().reload_accounts();
        Ok(())
    }

    // ------------------------------------------------------------------
    // 文件夹与邮件（读）
    // ------------------------------------------------------------------

    /// 账户下的文件夹，按侧栏顺序（收件箱在前）。
    pub(crate) fn list_folders(&self, account_id: AccountId) -> Result<Vec<FolderInfo>, String> {
        let folders = self.store().folders_of(account_id).map_err(text)?;
        Ok(folders.iter().map(convert::folder_info).collect())
    }

    /// 本地库里的一页邮件（新的在前）。
    ///
    /// mail-core 只有「最近 N 封」的查询，这里取 `offset + limit + 1` 封再跳过前面的，多取的一封用来判断后面还有没有。
    pub(crate) fn list_messages(
        &self,
        folder_id: FolderId,
        offset: u32,
        limit: u32,
    ) -> Result<MessagePage, String> {
        let offset = offset as usize;
        let limit = limit.max(1) as usize;
        let rows = self
            .store()
            .list_messages_limited(folder_id, Some(offset + limit + 1))
            .map_err(text)?;
        let has_more_local = rows.len() > offset + limit;
        let items = rows
            .iter()
            .skip(offset)
            .take(limit)
            .map(convert::message_item)
            .collect();
        Ok(MessagePage {
            items,
            has_more_local,
        })
    }

    pub(crate) fn message_detail(&self, id: MessageId) -> Result<Option<MessageDetail>, String> {
        let store = self.store();
        let Some(msg) = store.message(id).map_err(text)? else {
            return Ok(None);
        };
        let bcc = store.message_bcc(id).map_err(text)?;
        let has_body = store.has_body(id).map_err(text)?;
        let trash = store
            .folders_of(msg.account_id)
            .map_err(text)?
            .into_iter()
            .find(|f| f.role == FolderRole::Trash)
            .map(|f| f.id);
        // 与桌面端 `delete_with_feedback` 相同：已在「已删除」里，或账户没有「已删除」时，删除即彻底删除
        let delete_is_permanent = trash.is_none_or(|tid| tid == msg.folder_id);
        Ok(Some(MessageDetail {
            item: convert::message_item(&msg),
            to: convert::addresses(&msg.to),
            cc: convert::addresses(&msg.cc),
            bcc: convert::addresses(&bcc),
            reply_to: convert::addresses(&msg.reply_to),
            message_id_header: msg.message_id.clone(),
            size: msg.size,
            has_body,
            delete_is_permanent,
            sender_auth_failed: msg.sender_auth_failed,
        }))
    }

    /// 读取已缓存的正文；还没下载时为 `None`。
    pub(crate) fn body(&self, id: MessageId) -> Result<Option<BodyInfo>, String> {
        let body = self.store().body(id).map_err(text)?;
        Ok(body.as_ref().map(convert::body_info))
    }

    /// 打开一封邮件（桌面端 `select_message`）：未读的先标为已读（入队回写），本地没有正文就请求下载。
    pub(crate) fn open_message(&self, id: MessageId) -> Result<OpenedMessage, String> {
        let msg = self
            .store()
            .message(id)
            .map_err(text)?
            .ok_or_else(|| "这封邮件已不存在".to_owned())?;
        let seen_queued = if msg.flags.seen {
            false
        } else {
            match self.store().queue_set_seen(id, true) {
                Ok(queued) => queued,
                Err(err) => {
                    // 桌面端同样只记日志：标已读失败不影响阅读
                    log::warn!("本地标记已读失败，已取消远端回写：{err:#}");
                    false
                }
            }
        };
        let detail = self
            .message_detail(id)?
            .ok_or_else(|| "这封邮件已不存在".to_owned())?;
        let body = self.body(id)?;
        let engine = self.engine();
        if seen_queued {
            engine.flush_pending_ops(msg.account_id);
        }
        let body_requested = body.is_none();
        if body_requested {
            engine.fetch_body(msg.account_id, msg.folder_id, msg.id, msg.uid);
        }
        Ok(OpenedMessage {
            detail,
            body,
            body_requested,
        })
    }

    /// 请求下载正文（阅读页的「下载正文」「重试下载」），结果经 `BodyReady` / `BodyFailed` 事件通知。
    pub(crate) fn fetch_body(&self, id: MessageId) -> Result<(), String> {
        let msg = self
            .store()
            .message(id)
            .map_err(text)?
            .ok_or_else(|| "这封邮件已不存在".to_owned())?;
        self.engine()
            .fetch_body(msg.account_id, msg.folder_id, msg.id, msg.uid);
        Ok(())
    }

    // ------------------------------------------------------------------
    // 写操作：先改本地库并入队 pending_ops，入队了再通知引擎回写
    // ------------------------------------------------------------------

    pub(crate) fn set_seen(&self, id: MessageId, seen: bool) -> Result<(), String> {
        let Some(msg) = self.store().message(id).map_err(text)? else {
            return Ok(());
        };
        let queued = self.store().queue_set_seen(id, seen).map_err(text)?;
        if queued {
            self.engine().flush_pending_ops(msg.account_id);
        }
        Ok(())
    }

    /// 设置星标。mail-core 只有「切换」，与桌面端批量加 / 取消星标一样：状态已一致就不动。
    pub(crate) fn set_flagged(&self, id: MessageId, flagged: bool) -> Result<(), String> {
        let Some(msg) = self.store().message(id).map_err(text)? else {
            return Ok(());
        };
        if msg.flags.flagged == flagged {
            return Ok(());
        }
        let queued = self
            .store()
            .queue_toggle_flagged(id)
            .map_err(text)?
            .is_some_and(|(_, queued)| queued);
        if queued {
            self.engine().flush_pending_ops(msg.account_id);
        }
        Ok(())
    }

    /// 删除邮件：不在「已删除」里时移进去，已在其中（或没有「已删除」）则彻底删除。返回是否彻底删除。
    pub(crate) fn delete_message(&self, id: MessageId) -> Result<bool, String> {
        let Some(detail) = self.message_detail(id)? else {
            return Ok(false);
        };
        let queued = self.store().queue_delete_message(id).map_err(text)?;
        if queued {
            self.engine().flush_pending_ops(detail.item.account_id);
        }
        Ok(detail.delete_is_permanent)
    }

    /// 移动到同账户的另一个文件夹（桌面端 `batch_move_to` 的校验与顺序）。
    pub(crate) fn move_message(&self, id: MessageId, dest_folder: FolderId) -> Result<(), String> {
        let (msg, dest) = {
            let store = self.store();
            let msg = store
                .message(id)
                .map_err(text)?
                .ok_or_else(|| "这封邮件已不存在".to_owned())?;
            let dest = store
                .folder(dest_folder)
                .map_err(text)?
                .ok_or_else(|| "目标文件夹不存在".to_owned())?;
            (msg, dest)
        };
        if !dest.selectable {
            return Err("目标文件夹不可存放邮件".into());
        }
        if dest.account_id != msg.account_id {
            return Err("只能移动到同一账户的文件夹".into());
        }
        if dest.id == msg.folder_id {
            return Ok(());
        }
        let queued = self.store().queue_move_message(id, dest.id).map_err(text)?;
        if queued {
            self.engine().flush_pending_ops(msg.account_id);
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 同步
    // ------------------------------------------------------------------

    /// 立即同步指定账户（`None` 为全部账户），会打断 IDLE 或退避等待。
    pub(crate) fn sync_now(&self, account_id: Option<AccountId>) {
        self.engine().sync_now(account_id);
    }

    /// 同步单个文件夹的最新信头与标记（桌面端切换文件夹时调用）。
    pub(crate) fn sync_folder(&self, folder_id: FolderId) -> Result<(), String> {
        let folder = self
            .store()
            .folder(folder_id)
            .map_err(text)?
            .ok_or_else(|| "文件夹不存在".to_owned())?;
        if folder.selectable {
            self.engine().sync_folder(folder.account_id, folder.id);
        }
        Ok(())
    }

    /// 从服务器回填更早的邮件（最多 `limit` 封），完成后发 `OlderLoaded` 事件。
    pub(crate) fn load_older(&self, folder_id: FolderId, limit: u32) -> Result<(), String> {
        let folder = self
            .store()
            .folder(folder_id)
            .map_err(text)?
            .ok_or_else(|| "文件夹不存在".to_owned())?;
        self.engine()
            .load_older(folder.account_id, folder.id, limit.max(1) as usize);
        Ok(())
    }

    // ------------------------------------------------------------------
    // 发信
    // ------------------------------------------------------------------

    /// 发送纯文本邮件并保存到「已发送」。阻塞到 SMTP 完成（由 flutter_rust_bridge 的线程池执行）。
    pub(crate) fn send_message(&self, req: &SendRequest) -> Result<SentInfo, String> {
        let account = self
            .store()
            .account(req.account_id)
            .map_err(text)?
            .ok_or_else(|| "请先选择有效的发件账户".to_owned())?;
        let outgoing = build_plain_outgoing(&account, req)?;

        // 与桌面端一样每次发信前重新读取凭据文件，拿到同步引擎可能刚刷新过的内容
        let vault = Vault::open(vault_path(&self.data_dir))
            .map_err(|e| format!("打开凭据文件失败：{e:#}"))?;
        let receipt = match vault.get(account.id) {
            Some(Credential::Password { secret }) => send_mail_blocking_with_auth(
                &account.smtp,
                &account.login,
                SmtpAuth::Password(secret),
                &outgoing,
                SEND_TIMEOUT,
            )
            .map_err(text)?,
            // 手机端只能添加密码 / 授权码账户；OAuth2（含令牌刷新）留给后续任务
            Some(Credential::OAuth2 { .. }) => {
                return Err("该账户使用浏览器授权登录，手机端暂不支持用它发信".into());
            }
            None => return Err("未找到该账户的发信凭据，请重新添加账户".into()),
        };
        drop(vault);

        // 桌面端 `finish_sent_mail`：先写本地「已发送」让用户立即可见，再把 IMAP APPEND 持久化进 pending_ops
        let local_message_id =
            match self
                .store()
                .record_sent_message(account.id, &outgoing, &receipt.message_id)
            {
                Ok(id) => Some(id),
                Err(err) => {
                    log::warn!("写入本地已发送失败：{err:#}");
                    None
                }
            };
        match self.store().queue_append_sent(
            account.id,
            local_message_id,
            Some(&receipt.message_id),
            &receipt.raw_rfc5322,
        ) {
            Ok(_) => self.engine().flush_pending_ops(account.id),
            Err(err) => log::error!("持久化已发送 APPEND 任务失败：{err:#}"),
        }
        Ok(SentInfo {
            message_id_header: receipt.message_id,
            local_message_id,
        })
    }
}

/// 后台线程：同步引擎每产出事件就唤醒一次，取出全部事件转换后分发。服务释放或引擎停止后退出。
fn spawn_event_forwarder(service: Weak<MailService>, wake_rx: Receiver<()>) -> Result<(), String> {
    std::thread::Builder::new()
        .name("mini-mail-events".into())
        .spawn(move || {
            while wake_rx.recv().is_ok() {
                // 合并积压的唤醒，一次取完
                while wake_rx.try_recv().is_ok() {}
                let Some(service) = service.upgrade() else {
                    break;
                };
                service.drain_and_dispatch();
            }
        })
        .map(|_| ())
        .map_err(|e| format!("启动事件转发线程失败：{e}"))
}

/// 校验邮箱地址（与桌面端添加账户向导的提示一致）。
fn validate_email(email: &str) -> Result<(), String> {
    let Some((local, domain)) = email.split_once('@') else {
        return Err("请输入正确的邮箱地址（包含 @）".into());
    };
    if local.is_empty() || domain.is_empty() || !domain.contains('.') {
        return Err("请输入完整的邮箱地址，例如 name@qq.com".into());
    }
    Ok(())
}

/// 纯文本写信 → 待发邮件（桌面端 `ComposeState::build_outgoing` 的纯文本、无引用分支）。
fn build_plain_outgoing(account: &Account, req: &SendRequest) -> Result<OutgoingMessage, String> {
    let to = parse_recipient_input(&req.to).map_err(|e| format!("收件人格式有误：{e}"))?;
    let cc = parse_recipient_input(&req.cc).map_err(|e| format!("抄送格式有误：{e}"))?;
    let bcc = parse_recipient_input(&req.bcc).map_err(|e| format!("密送格式有误：{e}"))?;
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err("请至少填写一位收件人".into());
    }
    Ok(OutgoingMessage {
        from: Address::new(&account.display_name, &account.email),
        to,
        cc,
        bcc,
        subject: req.subject.trim().to_owned(),
        body_text: req.body.clone(),
        body_html: None,
        in_reply_to: None,
        references: None,
        attachments: Vec::new(),
        calendar_part: None,
    })
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc::Sender;
    use std::time::Instant;

    use mail_core::model::{Flags, MessageSummary, Security, ServerConfig};

    use super::*;
    use crate::api::models::SyncStateKind;

    /// 一个当前没有进程监听的本机端口：引擎连过去立刻被拒绝，不会碰到任何真实邮箱。
    fn closed_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    fn local_account(email: &str) -> Account {
        let port = closed_port();
        let server = ServerConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::None,
        };
        Account {
            id: 0,
            display_name: "测试".into(),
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

    fn channel_sink() -> (EventSink, Receiver<MailEvent>) {
        let (tx, rx) = mpsc::channel::<MailEvent>();
        let tx: Mutex<Sender<MailEvent>> = Mutex::new(tx);
        let sink: EventSink = Arc::new(move |ev| tx.lock().unwrap().send(ev).is_ok());
        (sink, rx)
    }

    fn wait_for(rx: &Receiver<MailEvent>, pred: impl Fn(&MailEvent) -> bool) -> MailEvent {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(ev) if pred(&ev) => return ev,
                Ok(_) => {}
                Err(err) => panic!("等待事件超时：{err}"),
            }
        }
    }

    /// 在本地库里放一个账户（不启动网络）和收件箱里的几封邮件，返回（账户、收件箱、已删除、邮件 id 新→旧）。
    fn seed_messages(
        service: &MailService,
        count: usize,
    ) -> (Account, FolderId, FolderId, Vec<i64>) {
        let account = service
            .save_account(
                &local_account("seed@example.com"),
                Credential::Password { secret: "x".into() },
            )
            .unwrap();
        let mut store = service.store();
        let folders = store.folders_of(account.id).unwrap();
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
        let mut ids = Vec::new();
        for i in 0..count {
            let summary = MessageSummary {
                id: 0,
                account_id: account.id,
                folder_id: inbox,
                uid: 100 + i as u32,
                message_id: Some(format!("m{i}@example.com")),
                subject: format!("第 {i} 封"),
                from: Some(Address::new("发件人", "from@example.com")),
                reply_to: Vec::new(),
                to: vec![Address::new("", "seed@example.com")],
                cc: Vec::new(),
                date: 1_700_000_000 + i as i64,
                preview: String::new(),
                flags: Flags::default(),
                has_attachments: false,
                size: 1024,
                in_reply_to: None,
                references: None,
                sender_auth_aligned: false,
                sender_auth_failed: false,
            };
            ids.push(store.upsert_message(&summary, Some(7)).unwrap());
        }
        ids.reverse();
        drop(store);
        (account, inbox, trash, ids)
    }

    #[test]
    fn opens_empty_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path().join("data")).unwrap();
        assert!(service.list_accounts().unwrap().is_empty());
        assert!(dir.path().join("data").join("mail.db").exists());
    }

    #[test]
    fn event_stream_reports_account_state() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let (sink, rx) = channel_sink();
        service.set_event_sink(sink);

        let saved = service
            .save_account(
                &local_account("events@example.com"),
                Credential::Password { secret: "x".into() },
            )
            .unwrap();
        // 引擎为新账户起后台任务后先报「正在连接…」，连接被拒后报错误并按退避重试
        let ev = wait_for(&rx, |ev| {
            ev.kind == MailEventKind::AccountState && ev.account_id == Some(saved.id)
        });
        assert!(ev.status.is_some());
        let ev = wait_for(&rx, |ev| {
            ev.kind == MailEventKind::AccountState
                && ev
                    .status
                    .as_ref()
                    .is_some_and(|s| s.kind == SyncStateKind::Error)
        });
        assert_eq!(ev.account_id, Some(saved.id));
        // list_accounts 带上最近的状态
        let accounts = service.list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, "events@example.com");

        service.remove_account(saved.id).unwrap();
        assert!(service.list_accounts().unwrap().is_empty());
    }

    #[test]
    fn events_before_subscription_are_replayed() {
        let hub = EventHub::default();
        hub.dispatch(MailEvent {
            kind: MailEventKind::FoldersUpdated,
            account_id: Some(1),
            folder_id: None,
            message_id: None,
            message_ids: Vec::new(),
            status: None,
            error: None,
            added: 0,
            has_more: false,
        });
        let (sink, rx) = channel_sink();
        hub.set_sink(sink);
        let ev = rx.try_recv().expect("订阅时补发暂存的事件");
        assert_eq!(ev.kind, MailEventKind::FoldersUpdated);
    }

    #[test]
    fn pages_messages_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let (_, inbox, _, ids) = seed_messages(&service, 5);

        let first = service.list_messages(inbox, 0, 2).unwrap();
        assert_eq!(
            first.items.iter().map(|m| m.id).collect::<Vec<_>>(),
            ids[..2]
        );
        assert!(first.has_more_local);
        let last = service.list_messages(inbox, 4, 2).unwrap();
        assert_eq!(last.items.len(), 1);
        assert!(!last.has_more_local);
    }

    #[test]
    fn writes_go_through_pending_ops() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let (account, inbox, trash, ids) = seed_messages(&service, 3);
        let pending = |service: &MailService| service.store().list_pending_ops(account.id).unwrap();

        // 打开未读邮件：本地标为已读并入队回写；没有正文时请求下载
        let opened = service.open_message(ids[0]).unwrap();
        assert!(opened.detail.item.seen);
        assert!(opened.body.is_none());
        assert!(opened.body_requested);
        assert!(!opened.detail.delete_is_permanent);
        assert_eq!(pending(&service).len(), 1);

        service.set_flagged(ids[1], true).unwrap();
        // 已是目标状态时不再入队
        service.set_flagged(ids[1], true).unwrap();
        let detail = service.message_detail(ids[1]).unwrap().unwrap();
        assert!(detail.item.flagged);
        assert_eq!(pending(&service).len(), 2);

        // 删除：从收件箱移进「已删除」
        assert!(!service.delete_message(ids[2]).unwrap());
        let moved = service.message_detail(ids[2]).unwrap().unwrap();
        assert_eq!(moved.item.folder_id, trash);
        assert!(moved.delete_is_permanent);

        // 移动：校验目标并入队
        assert!(service.move_message(ids[1], 999_999).is_err());
        service.move_message(ids[1], trash).unwrap();
        assert_eq!(
            service
                .message_detail(ids[1])
                .unwrap()
                .unwrap()
                .item
                .folder_id,
            trash
        );
        assert_eq!(service.list_messages(inbox, 0, 10).unwrap().items.len(), 1);
    }

    #[test]
    fn send_rejects_missing_recipients() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let (account, ..) = seed_messages(&service, 0);
        let err = service
            .send_message(&SendRequest {
                account_id: account.id,
                to: String::new(),
                cc: String::new(),
                bcc: String::new(),
                subject: "主题".into(),
                body: "正文".into(),
            })
            .unwrap_err();
        assert_eq!(err, "请至少填写一位收件人");
    }

    #[test]
    fn add_direct_account_validates_before_network() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        assert!(service.add_direct_account("abc", "x", None, false).is_err());
        let err = service
            .add_direct_account("me@unknown-example.org", "x", None, false)
            .unwrap_err();
        assert!(err.contains("unknown-example.org"));
        let err = service
            .add_direct_account("me@qq.com", "   ", None, false)
            .unwrap_err();
        assert_eq!(err, "请输入授权码");
        assert_eq!(
            MailService::detect_provider("someone@163.com").map(|p| p.imap_host),
            Some("imap.163.com".to_owned())
        );
    }
}
