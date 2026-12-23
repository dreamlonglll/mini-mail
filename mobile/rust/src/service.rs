//! 门面实现：打开本地库与凭据、启动同步引擎、转发同步事件，以及账户 / 文件夹 / 邮件 / 发信的各项操作。
//!
//! 调用顺序一律照搬桌面端（`crates/mini-mail/src/app/*`），不自创流程：
//! - 写操作：`Store::queue_*` 在同一事务里改本地库并写 `pending_ops`，返回「是否入队」，入队了再 `flush_pending_ops`
//!   （`actions.rs` 的批量操作、`mailbox.rs::select_message`）；
//! - 发信按账户来源选路（`compose.rs`、`app/relay_glue.rs`）：直连 `send_mail_blocking_with_auth` → `record_sent_message`
//!   → `queue_append_sent`；经服务器 `RelaySendTarget::resolve` → `send_outgoing_via_server_blocking` →
//!   `record_sent_message`（**不**排 `AppendSent`，服务器发信时已按服务商规则追加到「已发送」）；回复的原邮件
//!   `queue_set_answered`；最后 `flush_pending_ops`；
//! - 账户：`add_account` → `Vault::set`（失败回滚账户）→ `reload_accounts`；删除是 `delete_account` → `Vault::remove`
//!   → `reload_accounts`（`mailbox.rs`）。邮件服务器的配对、添加账户、移除见 `crate::servers`。
//!
//! 线程：门面的方法都是阻塞的，由 flutter_rust_bridge 的线程池（普通 OS 线程，不在任何 tokio 运行时里）执行，
//! 所以可以直接调用 mail-core 的 `*_blocking` 函数（它们自建单线程运行时，在 tokio 运行时里调用会 panic）。
//!
//! 多实例：同一个数据目录同时只能有一个同步引擎（两个引擎会各自重放同一批 `pending_ops`、各连一遍 IMAP）。
//! mail-core 本身不拦：`Store` 是 SQLite WAL + `busy_timeout`，多个连接（甚至多个进程）可以同时打开；
//! `Vault` 只在每次读写时持有进程内互斥锁加 `vault.bin.lock` 文件锁。所以这里打开时在数据目录里另取一把
//! `engine.lock` 排他文件锁，进程内再由 `crate::state` 的单例保证只打开一次。
//!
//! 本模块不依赖 flutter_rust_bridge：事件经 [`EventSink`] 回调送出，测试里可以换成普通通道。

use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use mail_core::model::{
    Account, AccountId, AccountSource, AuthMethod, FolderId, FolderRole, MailServerId, MessageBody,
    MessageId, ServerConfig,
};
use mail_core::preset::{ProviderId, detect_preset_by_email, normalize_secret_for_provider};
use mail_core::probe::{ProbeConfig, probe_account_blocking};
use mail_core::relay::setup::relay_client_for;
use mail_core::remote_fetch::RemoteImageLoader;
use mail_core::security::{
    inspect_link, is_dangerous_attachment_ext, sanitize_attachment_filename,
};
use mail_core::store::Store;
use mail_core::sync::{SyncConfig, SyncEngine, SyncEvent};
use mail_core::vault::{Credential, Vault};

use crate::api::models::{
    AccountInfo, AccountStatus, AddAccountOutcome, BodyInfo, BodyLink, ExportedAttachment,
    FolderInfo, HtmlBody, LinkCheck, MailEvent, MailEventKind, ManualAccountRequest, MessageDetail,
    MessagePage, OpenedMessage, ProviderInfo, ServerSettings,
};
use crate::body_html::{self, InlineImage, RemoteImages};
use crate::convert;

/// 连接测试超时（与桌面端添加账户向导一致）。
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 还没有人订阅事件流时最多暂存多少条事件（启动瞬间的账户状态等），订阅时一次补发。
const EVENT_BACKLOG_LIMIT: usize = 256;
/// 数据目录的引擎锁被占用时最多等多久（后台任务刚关闭引擎、界面紧接着打开时，上一个引擎可能还没完全释放）。
const ENGINE_LOCK_WAIT: Duration = Duration::from_secs(3);
/// 一封邮件最多经服务器代理加载多少张远程图片。
const MAX_PROXY_IMAGES: usize = 40;
/// 经服务器代理加载的远程图片合计上限（原始字节；内嵌成 data: URI 后整份 HTML 要经平台通道传给 WebView）。
const MAX_PROXY_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// 等经服务器代理加载远程图片的总时限（超时的当作失败，照样拦截）。
const PROXY_DEADLINE: Duration = Duration::from_secs(25);
/// 经服务器代理加载过的图片在内存里缓存的合计上限（来回切换「显示远程图片」时不重复下载）。
const PROXY_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// 事件出口：返回 `false` 表示订阅方已经关闭（例如 Flutter 热重启后旧的 Dart Stream），之后不再往里送。
pub(crate) type EventSink = Arc<dyn Fn(MailEvent) -> bool + Send + Sync>;

/// 事件旁听者（后台收信等一轮同步时用）：不影响 Dart 的事件流。
pub(crate) type EventObserver = Arc<dyn Fn(&MailEvent) + Send + Sync>;

/// mail-core 的错误（anyhow）连同原因链转成面向用户的中文提示。
pub(crate) fn text(err: impl Display) -> String {
    format!("{err:#}")
}

pub(crate) fn vault_path(data_dir: &Path) -> PathBuf {
    data_dir.join("vault.bin")
}

/// 事件分发：转发给当前订阅方，同时记下每个账户最近的状态（`list_accounts` 用）。
#[derive(Default)]
pub(crate) struct EventHub {
    inner: Mutex<HubInner>,
}

#[derive(Default)]
struct HubInner {
    sink: Option<EventSink>,
    backlog: VecDeque<MailEvent>,
    states: HashMap<AccountId, AccountStatus>,
    observers: Vec<(u64, EventObserver)>,
    next_observer: u64,
}

impl EventHub {
    fn lock(&self) -> MutexGuard<'_, HubInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn dispatch(&self, event: MailEvent) {
        let mut inner = self.lock();
        if event.kind == MailEventKind::AccountState
            && let (Some(id), Some(status)) = (event.account_id, event.status.clone())
        {
            inner.states.insert(id, status);
        }
        for (_, observer) in &inner.observers {
            observer(&event);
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

    pub(crate) fn status_of(&self, account_id: AccountId) -> AccountStatus {
        self.lock()
            .states
            .get(&account_id)
            .cloned()
            .unwrap_or_else(convert::idle_status)
    }

    /// 引擎报告过的最近状态；还没报告过时为 `None`。
    pub(crate) fn reported_status(&self, account_id: AccountId) -> Option<AccountStatus> {
        self.lock().states.get(&account_id).cloned()
    }

    pub(crate) fn forget(&self, account_id: AccountId) {
        self.lock().states.remove(&account_id);
    }

    /// 加一个旁听者（在分发线程上、持锁调用，只能做很轻的事）；返回注销用的 id。
    pub(crate) fn add_observer(&self, observer: EventObserver) -> u64 {
        let mut inner = self.lock();
        inner.next_observer += 1;
        let id = inner.next_observer;
        inner.observers.push((id, observer));
        id
    }

    pub(crate) fn remove_observer(&self, id: u64) {
        self.lock().observers.retain(|(i, _)| *i != id);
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
    /// 经服务器代理加载远程图片的下载器（第一次用到时创建）
    image_loader: OnceLock<Arc<RemoteImageLoader>>,
    proxy_cache: Mutex<ProxyCache>,
    /// 数据目录的 `engine.lock` 排他锁，随服务释放（字段最后析构：引擎先停，再放锁）
    _engine_lock: File,
}

/// 经服务器代理下载到的图片：（原地址，图片数据）。
type FetchedImages = Vec<(String, Arc<Vec<u8>>)>;

/// 经服务器代理加载过的图片（服务器 id + 原地址 → 图片数据），按加入顺序淘汰。
#[derive(Default)]
struct ProxyCache {
    entries: HashMap<(MailServerId, String), Arc<Vec<u8>>>,
    order: VecDeque<(MailServerId, String)>,
    bytes: usize,
}

impl ProxyCache {
    fn get(&self, server_id: MailServerId, url: &str) -> Option<Arc<Vec<u8>>> {
        self.entries.get(&(server_id, url.to_owned())).cloned()
    }

    fn put(&mut self, server_id: MailServerId, url: String, data: Arc<Vec<u8>>) {
        if data.len() > PROXY_CACHE_BYTES {
            return;
        }
        let key = (server_id, url);
        if let Some(old) = self.entries.insert(key.clone(), Arc::clone(&data)) {
            self.bytes -= old.len();
            self.order.retain(|k| *k != key);
        }
        self.bytes += data.len();
        self.order.push_back(key);
        while self.bytes > PROXY_CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= old.len();
            }
        }
    }
}

/// 在数据目录里取 `engine.lock` 排他锁（见模块说明）；被占用时等一会儿再试。
fn lock_data_dir(data_dir: &Path) -> Result<File, String> {
    let path = data_dir.join("engine.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("打开引擎锁文件失败（{}）：{e}", path.display()))?;
    let deadline = Instant::now() + ENGINE_LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(
                    "邮件数据正被另一个同步引擎使用（可能是后台收信任务），请稍后再试".into(),
                );
            }
            Err(TryLockError::Error(e)) => {
                return Err(format!("获取引擎锁失败（{}）：{e}", path.display()));
            }
        }
    }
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
        let engine_lock = lock_data_dir(&data_dir)?;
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
            image_loader: OnceLock::new(),
            proxy_cache: Mutex::new(ProxyCache::default()),
            _engine_lock: engine_lock,
        });
        spawn_event_forwarder(Arc::downgrade(&service), wake_rx)?;
        log::info!("邮件内核已打开：{}", service.data_dir.display());
        Ok(service)
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(crate) fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn engine(&self) -> MutexGuard<'_, SyncEngine> {
        self.engine.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn hub(&self) -> &EventHub {
        &self.hub
    }

    /// 每次重新打开凭据文件，拿到同步引擎可能刚刷新过的内容（与桌面端一致）。
    pub(crate) fn open_vault(&self) -> Result<Vault, String> {
        Vault::open(vault_path(&self.data_dir)).map_err(|e| format!("打开凭据文件失败：{e:#}"))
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
    /// 没有预设的邮箱改用 [`MailService::add_manual_account`] 手动填写服务器。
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
            return Err(format!(
                "没有「{domain}」的预设配置，请选择「手动设置服务器」填写 IMAP / SMTP 服务器"
            ));
        };
        let secret = normalize_secret_for_provider(preset.id, secret);
        if secret.is_empty() {
            return Err(format!("请输入{}", preset.secret_label));
        }
        let account = new_direct_account(
            email,
            None,
            display_name,
            preset.imap_config(),
            preset.smtp_config(),
        );
        self.probe_and_save(account, secret, skip_probe)
    }

    /// 添加手动填写服务器的直连账户（桌面端向导「服务器高级设置」/ 自定义邮箱）：校验 → 连接测试 → 保存。
    pub(crate) fn add_manual_account(
        &self,
        req: &ManualAccountRequest,
        skip_probe: bool,
    ) -> Result<AddAccountOutcome, String> {
        let email = req.email.trim();
        validate_email(email)?;
        // 与桌面端自定义邮箱一致：普通密码可能含空格，原样保存，只拒绝空的
        let secret = normalize_secret_for_provider(ProviderId::Custom, &req.secret);
        if secret.is_empty() {
            return Err("请输入密码 / 授权码".into());
        }
        let imap = server_config("IMAP", &req.imap)?;
        let smtp = server_config("SMTP", &req.smtp)?;
        let account = new_direct_account(
            email,
            req.login.as_deref(),
            req.display_name.as_deref(),
            imap,
            smtp,
        );
        self.probe_and_save(account, secret, skip_probe)
    }

    /// 查重 → 连接测试（`skip_probe` 时跳过；没通过就不保存，返回测试详情）→ 保存账户与凭据。
    fn probe_and_save(
        &self,
        account: Account,
        secret: String,
        skip_probe: bool,
    ) -> Result<AddAccountOutcome, String> {
        let duplicate = self
            .store()
            .list_accounts()
            .map_err(text)?
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(&account.email));
        if duplicate {
            return Err(format!("邮箱账户 {} 已存在", account.email));
        }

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

    /// 改发件人名称与邮件签名（桌面端设置「账户与签名」，两项都不校验：名称为空时发信只显示邮箱），返回更新后的账户。
    pub(crate) fn update_account_profile(
        &self,
        account_id: AccountId,
        display_name: &str,
        signature: &str,
    ) -> Result<AccountInfo, String> {
        let account = {
            let mut store = self.store();
            store
                .update_account_profile(account_id, display_name, signature)
                .map_err(|e| format!("保存发件人名称与签名失败：{e:#}"))?;
            store
                .account(account_id)
                .map_err(text)?
                .ok_or_else(|| "账户已不存在".to_owned())?
        };
        Ok(convert::account_info(
            &account,
            self.hub.status_of(account.id),
        ))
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
        let delete_is_permanent =
            trash_destination(&store, msg.account_id, msg.folder_id)?.is_none();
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
            // 先放开数据库锁（match 的临时值会活到整个 match 结束），再通知界面
            let marked = self.store().queue_set_seen(id, true);
            match marked {
                Ok(queued) => {
                    // 列表里这封邮件的未读标记和文件夹的未读数都要跟着变
                    self.notify_local_change(msg.account_id, &[msg.folder_id]);
                    queued
                }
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
    // HTML 正文、远程图片信任、附件
    // ------------------------------------------------------------------

    /// 交给 WebView 的 HTML 正文；没有下载正文或正文没有 HTML 时为 `None`（界面显示纯文本）。
    ///
    /// 远程图片放行规则与桌面端阅读区一致：本封邮件用户选了「显示远程图片」（`allow_remote`），
    /// 或发件人在信任列表里且本封邮件通过 DMARC / DKIM 对齐认证（防 From 伪造）。
    ///
    /// 放行后按账户来源选路（桌面端 `body.rs`）：直连账户由 WebView 直接加载（CSP 放行 `http:` / `https:`）；
    /// 经服务器的账户只经服务器的图片代理加载——`load_proxied` 时在这里下载并内嵌成 data: URI，CSP 仍不放行远程地址，
    /// 取不到的照样拦截，不改走直连；不带 `load_proxied` 时先返回拦截着图片的正文（`proxy_pending`），
    /// 界面先显示，再带 `load_proxied` 取一次。
    pub(crate) fn html_body(
        &self,
        id: MessageId,
        allow_remote: bool,
        load_proxied: bool,
    ) -> Result<Option<HtmlBody>, String> {
        let (msg, body, sender_trusted, inline, relay_server) = {
            let store = self.store();
            let Some(msg) = store.message(id).map_err(text)? else {
                return Ok(None);
            };
            let Some(body) = store.body(id).map_err(text)? else {
                return Ok(None);
            };
            if body.html.as_deref().is_none_or(|h| h.trim().is_empty()) {
                return Ok(None);
            }
            let sender = msg.from.as_ref().map(|a| a.email.trim()).unwrap_or("");
            let sender_trusted =
                !sender.is_empty() && store.is_sender_trusted(sender).map_err(text)?;
            let inline = if body.html.as_deref().is_some_and(body_html::mentions_cid) {
                inline_images(&store, id, &body)?
            } else {
                Vec::new()
            };
            let relay_server = store
                .account(msg.account_id)
                .map_err(text)?
                .and_then(|a| a.source.server_id());
            (msg, body, sender_trusted, inline, relay_server)
        };
        let html = body.html.as_deref().unwrap_or_default();
        let remote_allowed = allow_remote || (sender_trusted && msg.sender_auth_aligned);
        let mut proxy_pending = false;
        let mut remote_loaded = 0usize;
        let mut remote_failed = 0usize;
        let prepared = match relay_server {
            None => body_html::prepare(html, &inline, remote_allowed),
            Some(server_id) if remote_allowed && load_proxied => {
                let urls = body_html::remote_image_urls(html);
                let fetched = self.proxy_images(server_id, &urls);
                remote_loaded = fetched.len();
                remote_failed = urls.len().saturating_sub(fetched.len());
                body_html::prepare_with(html, &inline, RemoteImages::Proxied(&fetched))
            }
            Some(_) => {
                let prepared = body_html::prepare(html, &inline, false);
                proxy_pending = remote_allowed && prepared.remote_images > 0;
                prepared
            }
        };
        let sender_email = msg
            .from
            .as_ref()
            .map(|a| a.email.trim().to_owned())
            .filter(|e| !e.is_empty());
        Ok(Some(HtmlBody {
            html: prepared.html,
            link_prefix: body_html::LINK_PREFIX.to_owned(),
            links: prepared
                .links
                .into_iter()
                .map(|l| BodyLink {
                    href: l.href,
                    text: Some(l.text).filter(|t| !t.is_empty()),
                })
                .collect(),
            remote_images: u32::try_from(prepared.remote_images).unwrap_or(u32::MAX),
            remote_allowed,
            sender_email,
            sender_trusted,
            sender_trusted_unverified: sender_trusted && !msg.sender_auth_aligned,
            inline_omitted: u32::try_from(prepared.inline_omitted).unwrap_or(u32::MAX),
            remote_via_server: relay_server.is_some(),
            proxy_pending,
            remote_loaded: u32::try_from(remote_loaded).unwrap_or(u32::MAX),
            remote_failed: u32::try_from(remote_failed).unwrap_or(u32::MAX),
        }))
    }

    /// 经服务器的图片代理（`GET /v1/proxy/image`）下载远程图片，返回 原地址 → data: URI。
    ///
    /// 用 mail-core 的 `RemoteImageLoader::fetch_via_relay`（与桌面端共用并发上限）；数量、单张与合计大小有上限，
    /// 认不出是图片的、超时的都算失败。拿不到服务器的客户端（没有令牌等）时全部算失败，不改走直连。
    fn proxy_images(&self, server_id: MailServerId, urls: &[String]) -> HashMap<String, String> {
        let mut out = HashMap::new();
        if urls.is_empty() {
            return out;
        }
        let urls = &urls[..urls.len().min(MAX_PROXY_IMAGES)];
        let mut images: FetchedImages = Vec::new();
        let mut missing = Vec::new();
        {
            let cache = self.proxy_cache.lock().unwrap_or_else(|e| e.into_inner());
            for url in urls {
                match cache.get(server_id, url) {
                    Some(data) => images.push((url.clone(), data)),
                    None => missing.push(url.clone()),
                }
            }
        }
        if !missing.is_empty() {
            match self.fetch_via_server(server_id, &missing) {
                Ok(fetched) => {
                    let mut cache = self.proxy_cache.lock().unwrap_or_else(|e| e.into_inner());
                    for (url, data) in fetched {
                        cache.put(server_id, url.clone(), Arc::clone(&data));
                        images.push((url, data));
                    }
                }
                Err(err) => log::warn!("经邮件服务器加载远程图片失败：{err}"),
            }
        }
        // 按正文里出现的顺序内嵌，超过合计上限的不再内嵌
        images.sort_by_key(|(url, _)| urls.iter().position(|u| u == url));
        let mut total = 0usize;
        for (url, data) in images {
            if data.len() > body_html::MAX_INLINE_ITEM_BYTES
                || total + data.len() > MAX_PROXY_TOTAL_BYTES
            {
                continue;
            }
            if let Some(uri) = body_html::image_data_uri(&data) {
                total += data.len();
                out.insert(url, uri);
            }
        }
        out
    }

    /// 并发下载，等到全部返回或 [`PROXY_DEADLINE`]。
    fn fetch_via_server(
        &self,
        server_id: MailServerId,
        urls: &[String],
    ) -> Result<FetchedImages, String> {
        let client = {
            let store = self.store();
            let vault = self.open_vault()?;
            relay_client_for(&store, &vault, server_id).map_err(text)?.1
        };
        let loader = match self.image_loader.get() {
            Some(loader) => Arc::clone(loader),
            None => {
                let loader = RemoteImageLoader::new().map_err(text)?;
                Arc::clone(self.image_loader.get_or_init(|| loader))
            }
        };
        let (tx, rx) = mpsc::channel::<(String, Result<Vec<u8>, String>)>();
        for url in urls {
            // 省略协议的 `//host/...` 按 https 取
            let target = match url.strip_prefix("//") {
                Some(rest) => format!("https://{rest}"),
                None => url.clone(),
            };
            let tx = tx.clone();
            let key = url.clone();
            loader.fetch_via_relay(
                client.clone(),
                target,
                Box::new(move |result| {
                    let _ = tx.send((key, result));
                }),
            );
        }
        drop(tx);
        let deadline = Instant::now() + PROXY_DEADLINE;
        let mut fetched = Vec::new();
        for _ in 0..urls.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok((url, Ok(data))) => fetched.push((url, Arc::new(data))),
                Ok((url, Err(err))) => log::info!("远程图片没有加载（{url}）：{err}"),
                Err(_) => {
                    log::info!("经邮件服务器加载远程图片超时，其余的不再等待");
                    break;
                }
            }
        }
        Ok(fetched)
    }

    /// 把发件人加入或移出远程图片信任列表（与桌面端共用 `trusted_senders`，不区分大小写）。
    pub(crate) fn set_sender_trusted(&self, email: &str, trusted: bool) -> Result<(), String> {
        let email = email.trim();
        if email.is_empty() {
            return Err("没有发件人地址".into());
        }
        self.store()
            .set_sender_trusted(email, trusted)
            .map_err(|e| format!("保存信任发件人失败：{e:#}"))
    }

    /// 打开链接前的检查（只放行 `http`、`https`、`mailto`；链接文字与真实域名不一致等钓鱼特征给出警告）。
    pub(crate) fn inspect_link(href: &str, text: Option<&str>) -> Result<LinkCheck, String> {
        let link = inspect_link(href, text.filter(|t| !t.trim().is_empty()))?;
        Ok(convert::link_check(&link))
    }

    /// 把附件写到 `dir`（Dart 传 App 缓存目录下的子目录）里：`dir/msg-<邮件>-<序号>/<消毒后的文件名>`，
    /// 与桌面端打开附件时的临时路径同一结构。同名文件直接覆盖（同一个附件内容相同）。
    pub(crate) fn export_attachment(
        &self,
        message_id: MessageId,
        index: u32,
        dir: &str,
    ) -> Result<ExportedAttachment, String> {
        let dir = Path::new(dir.trim());
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            return Err("附件缓存目录无效".into());
        }
        let data = self
            .store()
            .attachment_data(message_id, index as usize)
            .map_err(|e| format!("读取附件失败：{e:#}"))?
            .ok_or_else(|| "本地没有这个附件的数据，请重新下载正文后再试".to_owned())?;
        let safe_name = sanitize_attachment_filename(&data.filename);
        let target_dir = dir.join(format!("msg-{message_id}-{index}"));
        let target = target_dir.join(&safe_name);
        // 消毒后的文件名只有一段；再确认一次落点就在目标目录里
        if target.parent() != Some(target_dir.as_path()) {
            return Err(format!("附件文件名无效：{safe_name}"));
        }
        std::fs::create_dir_all(&target_dir).map_err(|e| format!("创建附件缓存目录失败：{e}"))?;
        std::fs::write(&target, &data.data).map_err(|e| format!("写出附件失败：{e}"))?;
        Ok(ExportedAttachment {
            path: target.display().to_string(),
            dangerous: is_dangerous_attachment_ext(&safe_name),
            safe_name,
            mime_type: data.mime_type,
            size: i64::try_from(data.data.len()).unwrap_or(i64::MAX),
        })
    }

    // ------------------------------------------------------------------
    // 写操作：先改本地库并入队 pending_ops，入队了再通知引擎回写
    // ------------------------------------------------------------------

    /// 本地已经改了邮件（已读、星标、移动、删除）：马上让界面重读这些文件夹的列表和账户的文件夹计数。
    ///
    /// 不能只等同步事件：回写成功后本地早已是新状态，引擎再同步源文件夹时发现没有变化，
    /// 不会发 `MessagesUpdated`，列表就会一直显示已经移走的邮件。
    pub(crate) fn notify_local_change(&self, account_id: AccountId, folders: &[FolderId]) {
        let updated = folders
            .iter()
            .map(|&folder_id| SyncEvent::MessagesUpdated {
                account_id,
                folder_id,
            })
            .chain([SyncEvent::FoldersUpdated { account_id }]);
        for event in updated.filter_map(convert::mail_event) {
            self.hub.dispatch(event);
        }
    }

    pub(crate) fn set_seen(&self, id: MessageId, seen: bool) -> Result<(), String> {
        let Some(msg) = self.store().message(id).map_err(text)? else {
            return Ok(());
        };
        let queued = self.store().queue_set_seen(id, seen).map_err(text)?;
        if queued {
            self.engine().flush_pending_ops(msg.account_id);
        }
        if msg.flags.seen != seen {
            self.notify_local_change(msg.account_id, &[msg.folder_id]);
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
        self.notify_local_change(msg.account_id, &[msg.folder_id]);
        Ok(())
    }

    /// 删除邮件：不在「已删除」里时移进去，已在其中（或没有「已删除」）则彻底删除。返回是否彻底删除。
    ///
    /// `allow_permanent`：用户确认过彻底删除。没确认过而这次会是彻底删除时不删，返回错误。
    pub(crate) fn delete_message(
        &self,
        id: MessageId,
        allow_permanent: bool,
    ) -> Result<bool, String> {
        let (msg, queued, permanent) = {
            // 判断和执行用同一把锁，界面同时发来的几次删除一个个做完，后一次看得到前一次的结果
            let mut store = self.store();
            let Some(msg) = store.message(id).map_err(text)? else {
                return Ok(false);
            };
            match trash_destination(&store, msg.account_id, msg.folder_id)? {
                // 同步引擎用自己的数据库连接，这把锁拦不住它：判断完它仍可能把邮件挪进「已删除」。
                // `queue_delete_message` 会重新查位置，那时就成了彻底删除；移动则无论如何都不会删掉邮件
                Some(trash) => {
                    let queued = store.queue_move_message(id, trash).map_err(text)?;
                    (msg, queued, false)
                }
                None if allow_permanent => {
                    let queued = store.queue_delete_message(id).map_err(text)?;
                    (msg, queued, true)
                }
                None => {
                    return Err(
                        "这次会彻底删除邮件、无法恢复，还没有执行，请再点一次「删除」并确认".into(),
                    );
                }
            }
        };
        if queued {
            self.engine().flush_pending_ops(msg.account_id);
        }
        // 「已删除」里的列表此时不在屏幕上，它的计数随 FoldersUpdated 刷新。
        self.notify_local_change(msg.account_id, &[msg.folder_id]);
        Ok(permanent)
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
        self.notify_local_change(msg.account_id, &[msg.folder_id, dest.id]);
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

/// `folder_id` 里的邮件删除时会移进哪个文件夹；`None` 表示会彻底删除：已在「已删除」里，或账户没有「已删除」。
/// 与桌面端 `delete_with_feedback`、mail-core `queue_delete_message` 的判断相同。
fn trash_destination(
    store: &Store,
    account_id: AccountId,
    folder_id: FolderId,
) -> Result<Option<FolderId>, String> {
    let folders = store.folders_of(account_id).map_err(text)?;
    Ok(folders
        .into_iter()
        .find(|f| f.role == FolderRole::Trash)
        .map(|f| f.id)
        .filter(|&trash| trash != folder_id))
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

/// 新建一个直连账户（还没保存）：登录名为空时用邮箱，显示名为空时取邮箱 `@` 前的部分（桌面端 `build_account`）。
fn new_direct_account(
    email: &str,
    login: Option<&str>,
    display_name: Option<&str>,
    imap: ServerConfig,
    smtp: ServerConfig,
) -> Account {
    let display_name = display_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| email.split('@').next().unwrap_or("新账户").to_owned());
    let login = login
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(email)
        .to_owned();
    Account {
        id: 0,
        display_name,
        email: email.to_owned(),
        login,
        imap,
        smtp,
        // 手机端第一期只支持密码 / 授权码（Gmail、Outlook 用应用专用密码），OAuth2 浏览器授权留给后续任务
        auth: AuthMethod::Password,
        signature: String::new(),
        note: String::new(),
        group_id: None,
        sort_order: 0,
        source: AccountSource::Direct,
    }
}

/// 校验手动填写的服务器（提示与桌面端向导 `validate` 一致，另外拒绝带协议前缀、空白或路径的主机名）。
fn server_config(label: &str, settings: &ServerSettings) -> Result<ServerConfig, String> {
    let host = settings.host.trim();
    if host.is_empty() {
        return Err(format!("请填写 {label} 服务器主机名"));
    }
    if host.contains("://") {
        return Err(format!(
            "{label} 服务器只填主机名（例如 {}.example.com），不要带 imaps:// 等前缀",
            label.to_ascii_lowercase()
        ));
    }
    if host
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '@' | '?' | '#'))
    {
        return Err(format!("{label} 服务器主机名格式不正确：{host}"));
    }
    let port = u16::try_from(settings.port)
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| format!("{label} 端口需为 1–65535 之间的整数"))?;
    Ok(ServerConfig {
        host: host.to_owned(),
        port,
        security: convert::core_security(settings.security),
    })
}

/// 正文里 `cid:` 引用的内嵌资源，带上附件列表里的 MIME 类型。
fn inline_images(
    store: &Store,
    id: MessageId,
    body: &MessageBody,
) -> Result<Vec<InlineImage>, String> {
    let resources = store.inline_resources(id).map_err(text)?;
    Ok(resources
        .into_iter()
        .map(|(content_id, data)| {
            let mime_type = body
                .attachments
                .iter()
                .find(|a| {
                    a.content_id
                        .as_deref()
                        .is_some_and(|c| c.eq_ignore_ascii_case(&content_id))
                })
                .map(|a| a.mime_type.clone())
                .unwrap_or_default();
            InlineImage {
                content_id,
                mime_type,
                data,
            }
        })
        .collect())
}

/// 门面测试；`compose.rs` 的测试也用这里的辅助函数。
#[cfg(test)]
pub(crate) mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc::Sender;
    use std::time::Instant;

    use mail_core::model::{Address, AttachmentData, Flags, MessageSummary, Security};

    use super::*;
    use crate::api::models::{ServerSecurity, SyncStateKind};

    /// 一个当前没有进程监听的本机端口：引擎连过去立刻被拒绝，不会碰到任何真实邮箱。
    fn closed_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    /// 收发信都指向没有进程监听的本机端口的直连账户（还没保存）。
    pub(crate) fn local_account(email: &str) -> Account {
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

    pub(crate) fn channel_sink() -> (EventSink, Receiver<MailEvent>) {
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
    pub(crate) fn seed_messages(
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
        assert!(!service.delete_message(ids[2], false).unwrap());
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

    /// 连点两次「删除」：第一次移进「已删除」，第二次没有经过用户确认，不能变成彻底删除。
    #[test]
    fn repeated_delete_never_becomes_permanent_without_consent() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let (account, _, trash, ids) = seed_messages(&service, 1);
        let pending = || -> Vec<(i64, i64)> {
            let ops = service.store().list_pending_ops(account.id).unwrap();
            ops.iter().map(|op| (op.id, op.version)).collect()
        };

        assert!(!service.delete_message(ids[0], false).unwrap());
        let queued = pending();
        assert_eq!(queued.len(), 1);

        let (sink, rx) = channel_sink();
        service.set_event_sink(sink);
        // 清掉订阅时补发的旧事件（第一次删除的）
        while rx.try_recv().is_ok() {}
        let err = service.delete_message(ids[0], false).unwrap_err();
        assert!(err.contains("彻底删除"), "{err}");
        let kept = service.message_detail(ids[0]).unwrap().unwrap();
        assert_eq!(kept.item.folder_id, trash, "邮件仍在「已删除」里");
        assert!(kept.delete_is_permanent, "刷新详情后界面会先弹确认");
        assert_eq!(pending(), queued, "拒绝时不排回写任务");
        assert!(
            rx.try_iter()
                .all(|ev| ev.kind == MailEventKind::AccountState),
            "拒绝时本地没有变化，不通知界面重读"
        );

        // 判断之后、执行之前邮件被同步引擎挪进「已删除」时，走到的就是这一步：移动到原地，邮件还在
        assert!(!service.store().queue_move_message(ids[0], trash).unwrap());
        assert!(service.message_detail(ids[0]).unwrap().is_some());

        assert!(service.delete_message(ids[0], true).unwrap());
        assert!(service.message_detail(ids[0]).unwrap().is_none());
        // 邮件已经不在了：没有可删的，也不报错
        assert!(!service.delete_message(ids[0], false).unwrap());
    }

    /// 允许彻底删除只是用户确认过，不是要求彻底删除：确认期间邮件被移出「已删除」的话，照常移回「已删除」。
    #[test]
    fn consent_does_not_force_permanent_delete() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let (_, _, trash, ids) = seed_messages(&service, 1);

        assert!(!service.delete_message(ids[0], true).unwrap());
        let moved = service.message_detail(ids[0]).unwrap().unwrap();
        assert_eq!(moved.item.folder_id, trash);
    }

    /// 账户没有「已删除」文件夹：第一次删除就是彻底删除，同样要确认过才执行。
    #[test]
    fn delete_without_trash_folder_requires_consent() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let (_, inbox, trash, ids) = seed_messages(&service, 1);
        {
            let mut store = service.store();
            let mut folder = store.folder(trash).unwrap().unwrap();
            folder.role = FolderRole::Other;
            store.upsert_folder(&folder, None, None).unwrap();
        }

        let detail = service.message_detail(ids[0]).unwrap().unwrap();
        assert!(detail.delete_is_permanent);
        let err = service.delete_message(ids[0], false).unwrap_err();
        assert!(err.contains("彻底删除"), "{err}");
        let kept = service.message_detail(ids[0]).unwrap().unwrap();
        assert_eq!(kept.item.folder_id, inbox);

        assert!(service.delete_message(ids[0], true).unwrap());
        assert!(service.message_detail(ids[0]).unwrap().is_none());
    }

    /// 本地写操作马上通知界面重读受影响的文件夹：移动、删除后回写成功时引擎不会再为源文件夹发事件，
    /// 不补发的话列表会一直显示已经移走的邮件（MuMu e2e 发现的问题）。
    #[test]
    fn local_writes_notify_affected_folders() {
        use MailEventKind::{FoldersUpdated, MessagesUpdated};

        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let (account, inbox, trash, ids) = seed_messages(&service, 4);
        let (sink, rx) = channel_sink();
        service.set_event_sink(sink);
        // 只看列表与计数相关的事件；引擎连不上测试端口，只会报账户状态
        let local_events = || -> Vec<(MailEventKind, Option<i64>)> {
            rx.try_iter()
                .filter(|ev| matches!(ev.kind, MessagesUpdated | FoldersUpdated))
                .map(|ev| {
                    assert_eq!(ev.account_id, Some(account.id));
                    (ev.kind, ev.folder_id)
                })
                .collect()
        };
        let inbox_changed = vec![(MessagesUpdated, Some(inbox)), (FoldersUpdated, None)];
        local_events();

        service.open_message(ids[0]).unwrap();
        assert_eq!(local_events(), inbox_changed, "打开未读邮件会标为已读");
        service.open_message(ids[0]).unwrap();
        assert!(local_events().is_empty(), "已读邮件再打开，本地没有变化");

        service.set_seen(ids[0], false).unwrap();
        assert_eq!(local_events(), inbox_changed);
        service.set_seen(ids[0], false).unwrap();
        assert!(local_events().is_empty(), "已是未读时不通知");

        service.set_flagged(ids[1], true).unwrap();
        assert_eq!(local_events(), inbox_changed);
        service.set_flagged(ids[1], true).unwrap();
        assert!(local_events().is_empty(), "已加星时不通知");

        service.move_message(ids[2], trash).unwrap();
        assert_eq!(
            local_events(),
            vec![
                (MessagesUpdated, Some(inbox)),
                (MessagesUpdated, Some(trash)),
                (FoldersUpdated, None)
            ]
        );

        assert!(!service.delete_message(ids[3], false).unwrap());
        assert_eq!(local_events(), inbox_changed);
        // 列表重读时，移走和删掉的邮件都不在收件箱里了
        let left: Vec<i64> = service
            .list_messages(inbox, 0, 10)
            .unwrap()
            .items
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(left, ids[..2]);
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
        assert!(err.contains("手动设置服务器"));
        let err = service
            .add_direct_account("me@qq.com", "   ", None, false)
            .unwrap_err();
        assert_eq!(err, "请输入授权码");
        assert_eq!(
            MailService::detect_provider("someone@163.com").map(|p| p.imap_host),
            Some("imap.163.com".to_owned())
        );
    }

    fn manual_request(
        email: &str,
        imap: ServerSettings,
        smtp: ServerSettings,
    ) -> ManualAccountRequest {
        ManualAccountRequest {
            email: email.into(),
            login: None,
            secret: " my pass ".into(),
            display_name: None,
            imap,
            smtp,
        }
    }

    fn settings(host: &str, port: u32, security: ServerSecurity) -> ServerSettings {
        ServerSettings {
            host: host.into(),
            port,
            security,
        }
    }

    #[test]
    fn manual_account_validates_parameters() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let ok_imap = settings("imap.example.org", 993, ServerSecurity::Tls);
        let ok_smtp = settings("smtp.example.org", 465, ServerSecurity::Tls);
        let err_of =
            |req: ManualAccountRequest| service.add_manual_account(&req, false).unwrap_err();

        assert_eq!(
            err_of(manual_request("abc", ok_imap.clone(), ok_smtp.clone())),
            "请输入正确的邮箱地址（包含 @）"
        );
        let mut empty_secret = manual_request("me@example.org", ok_imap.clone(), ok_smtp.clone());
        empty_secret.secret = String::new();
        assert_eq!(err_of(empty_secret), "请输入密码 / 授权码");
        assert_eq!(
            err_of(manual_request(
                "me@example.org",
                settings("  ", 993, ServerSecurity::Tls),
                ok_smtp.clone()
            )),
            "请填写 IMAP 服务器主机名"
        );
        assert!(
            err_of(manual_request(
                "me@example.org",
                settings("imaps://imap.example.org", 993, ServerSecurity::Tls),
                ok_smtp.clone()
            ))
            .contains("不要带 imaps://")
        );
        assert_eq!(
            err_of(manual_request(
                "me@example.org",
                ok_imap.clone(),
                settings("smtp example.org", 465, ServerSecurity::Tls)
            )),
            "SMTP 服务器主机名格式不正确：smtp example.org"
        );
        assert_eq!(
            err_of(manual_request(
                "me@example.org",
                settings("imap.example.org", 0, ServerSecurity::Tls),
                ok_smtp.clone()
            )),
            "IMAP 端口需为 1–65535 之间的整数"
        );
        assert_eq!(
            err_of(manual_request(
                "me@example.org",
                ok_imap.clone(),
                settings("smtp.example.org", 70_000, ServerSecurity::StartTls)
            )),
            "SMTP 端口需为 1–65535 之间的整数"
        );
        // 校验没通过时什么也没保存
        assert!(service.list_accounts().unwrap().is_empty());
    }

    #[test]
    fn manual_account_probes_then_saves_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let imap = settings(
            " 127.0.0.1 ",
            u32::from(closed_port()),
            ServerSecurity::None,
        );
        let smtp = settings(
            "127.0.0.1",
            u32::from(closed_port()),
            ServerSecurity::StartTls,
        );

        // 连接测试没通过：不保存，返回详情
        let outcome = service
            .add_manual_account(
                &manual_request("me@example.org", imap.clone(), smtp.clone()),
                false,
            )
            .unwrap();
        assert!(outcome.account.is_none());
        let probe = outcome.probe.unwrap();
        assert!(!probe.imap_ok && !probe.smtp_ok);
        assert!(service.list_accounts().unwrap().is_empty());

        // 「仍然保存」：跳过测试直接保存，主机名去掉首尾空白，登录名默认邮箱，密码原样保存
        let mut req = manual_request("me@example.org", imap, smtp);
        req.display_name = Some("  ".into());
        let outcome = service.add_manual_account(&req, true).unwrap();
        let info = outcome.account.unwrap();
        assert!(outcome.probe.is_none());
        assert_eq!(info.imap_host, "127.0.0.1");
        assert_eq!(info.display_name, "me");
        let saved = service.store().account(info.id).unwrap().unwrap();
        assert_eq!(saved.login, "me@example.org");
        assert_eq!(saved.imap.security, Security::None);
        assert_eq!(saved.smtp.security, Security::StartTls);
        assert_eq!(saved.smtp.port, req.smtp.port as u16);
        let vault = Vault::open(vault_path(dir.path())).unwrap();
        assert!(matches!(
            vault.get(info.id),
            Some(Credential::Password { secret }) if secret == " my pass "
        ));

        // 同一个邮箱不能重复添加
        assert!(
            service
                .add_manual_account(&req, true)
                .unwrap_err()
                .contains("已存在")
        );
    }

    #[test]
    fn provider_info_carries_ports_and_security() {
        let qq = MailService::detect_provider("a@qq.com").unwrap();
        assert_eq!((qq.imap_port, qq.imap_security), (993, ServerSecurity::Tls));
        assert_eq!(qq.smtp_port, 465);
    }

    /// 在收件箱放一封带 HTML 正文、`cid:` 内嵌图片与两个附件的邮件；返回邮件 id。
    fn seed_html_message(service: &MailService, aligned: bool) -> MessageId {
        let (account, inbox, ..) = seed_messages(service, 0);
        let mut store = service.store();
        let summary = MessageSummary {
            id: 0,
            account_id: account.id,
            folder_id: inbox,
            uid: 500,
            message_id: Some("html@example.com".into()),
            subject: "周报".into(),
            from: Some(Address::new("新闻", "News@Example.com")),
            reply_to: Vec::new(),
            to: vec![Address::new("", "seed@example.com")],
            cc: Vec::new(),
            date: 1_700_000_000,
            preview: String::new(),
            flags: Flags::default(),
            has_attachments: true,
            size: 2048,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: aligned,
            sender_auth_failed: false,
        };
        let id = store.upsert_message(&summary, Some(7)).unwrap();
        let body = MessageBody {
            text: None,
            html: Some(
                r#"<p>你好</p><img src="cid:logo@x"><img src="https://t.example/p.gif">
                   <a href="https://evil.example/">www.bank.com</a>"#
                    .into(),
            ),
            attachments: vec![
                mail_core::model::Attachment {
                    index: 0,
                    filename: "logo.png".into(),
                    mime_type: "image/png".into(),
                    size: 8,
                    content_id: Some("logo@x".into()),
                    inline: true,
                },
                mail_core::model::Attachment {
                    index: 1,
                    filename: "../../报告\u{202E}fdp.docm".into(),
                    mime_type: "application/octet-stream".into(),
                    size: 5,
                    content_id: None,
                    inline: false,
                },
            ],
        };
        store.save_body(id, &body).unwrap();
        store
            .save_attachments(
                id,
                &[
                    AttachmentData {
                        index: 0,
                        filename: "logo.png".into(),
                        mime_type: "image/png".into(),
                        content_id: Some("logo@x".into()),
                        inline: true,
                        data: b"\x89PNG\r\n\x1a\n".to_vec(),
                    },
                    AttachmentData {
                        index: 1,
                        filename: "../../报告\u{202E}fdp.docm".into(),
                        mime_type: "application/octet-stream".into(),
                        content_id: None,
                        inline: false,
                        data: b"MACRO".to_vec(),
                    },
                ],
            )
            .unwrap();
        id
    }

    #[test]
    fn html_body_blocks_remote_and_inlines_cid() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let id = seed_html_message(&service, true);

        let body = service.html_body(id, false, false).unwrap().unwrap();
        assert!(!body.remote_allowed);
        assert_eq!(body.remote_images, 1);
        assert!(body.html.contains("img-src data: cid:;"));
        assert!(body.html.contains("data:image/png;base64,"));
        assert!(!body.html.contains("cid:logo@x"));
        assert_eq!(body.links.len(), 1);
        assert_eq!(body.links[0].href, "https://evil.example/");
        assert_eq!(body.links[0].text.as_deref(), Some("www.bank.com"));
        assert!(body.html.contains(&format!("{}0", body.link_prefix)));
        assert_eq!(body.sender_email.as_deref(), Some("News@Example.com"));
        assert!(!body.sender_trusted);

        // 本封放行
        let body = service.html_body(id, true, false).unwrap().unwrap();
        assert!(body.remote_allowed);
        assert!(body.html.contains("img-src data: cid: http: https:;"));

        // 信任发件人（不区分大小写）且本封通过认证：不传 allow_remote 也放行；取消信任后恢复拦截
        service
            .set_sender_trusted("news@example.com", true)
            .unwrap();
        let body = service.html_body(id, false, false).unwrap().unwrap();
        assert!(body.sender_trusted && body.remote_allowed);
        assert!(!body.sender_trusted_unverified);
        service
            .set_sender_trusted("NEWS@example.com", false)
            .unwrap();
        assert!(
            !service
                .html_body(id, false, false)
                .unwrap()
                .unwrap()
                .remote_allowed
        );

        // 不存在的邮件、还没下载正文、只有纯文本正文：都没有 HTML 正文
        assert!(service.html_body(999_999, false, false).unwrap().is_none());
        let mut summary = service.store().message(id).unwrap().unwrap();
        summary.id = 0;
        summary.uid = 501;
        summary.message_id = Some("plain@example.com".into());
        let plain = service.store().upsert_message(&summary, Some(7)).unwrap();
        assert!(service.html_body(plain, false, false).unwrap().is_none());
        service
            .store()
            .save_body(
                plain,
                &MessageBody {
                    text: Some("纯文本".into()),
                    html: None,
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        assert!(service.html_body(plain, false, false).unwrap().is_none());
    }

    #[test]
    fn trusted_sender_without_auth_is_not_auto_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path()).unwrap();
        let id = seed_html_message(&service, false);
        service
            .set_sender_trusted("news@example.com", true)
            .unwrap();
        let body = service.html_body(id, false, false).unwrap().unwrap();
        assert!(body.sender_trusted);
        assert!(body.sender_trusted_unverified);
        assert!(
            !body.remote_allowed,
            "没通过 DMARC / DKIM 认证的邮件不自动放行（防 From 伪造）"
        );
        assert!(service.set_sender_trusted("  ", true).is_err());
    }

    #[test]
    fn exports_attachment_with_sanitized_name() {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path().join("data")).unwrap();
        let id = seed_html_message(&service, true);
        let cache = dir.path().join("cache").join("attachments");
        let cache_str = cache.display().to_string();

        let exported = service.export_attachment(id, 1, &cache_str).unwrap();
        assert_eq!(exported.safe_name, "报告fdp.docm");
        assert!(exported.dangerous);
        assert_eq!(exported.size, 5);
        let expected = cache.join(format!("msg-{id}-1")).join("报告fdp.docm");
        assert_eq!(exported.path, expected.display().to_string());
        assert_eq!(std::fs::read(&expected).unwrap(), b"MACRO");
        // 再写一次覆盖同一个文件
        service.export_attachment(id, 1, &cache_str).unwrap();

        // 正文里列出的附件带消毒后的文件名与标记
        let body = service.body(id).unwrap().unwrap();
        assert_eq!(body.attachments[1].safe_name, "报告fdp.docm");
        assert!(body.attachments[0].inline);

        assert_eq!(
            service
                .export_attachment(id, 1, "relative/dir")
                .unwrap_err(),
            "附件缓存目录无效"
        );
        assert!(
            service
                .export_attachment(id, 9, &cache_str)
                .unwrap_err()
                .contains("本地没有这个附件")
        );
    }

    #[test]
    fn inspects_links_like_desktop() {
        let check =
            MailService::inspect_link("https://evil.example/x", Some("paypal.com")).unwrap();
        assert!(check.warning.unwrap().contains("paypal.com"));
        let check =
            MailService::inspect_link("https://www.paypal.com/x", Some("paypal.com")).unwrap();
        assert!(check.warning.is_none());
        // 空白文字当作没有文字
        assert!(
            MailService::inspect_link("https://a.example/", Some("  "))
                .unwrap()
                .warning
                .is_none()
        );
        assert!(
            MailService::inspect_link("javascript:alert(1)", None)
                .unwrap_err()
                .contains("javascript")
        );
    }
}
