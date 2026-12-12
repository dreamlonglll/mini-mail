//! 应用状态与界面。
//!
//! 进程用 `cpui::run_in_background` 启动：主窗口只是“打开的界面”，关掉后进程留在托盘里
//! 继续收信与提醒。窗口相关的缓存（正文的 Blitz 文档与像素块）在窗口关闭时释放。
//!
//! 数据源统一走 `mail_core::store::Store`（SQLite）+ `mail_core::vault::Vault`（AES-256-GCM + DPAPI）：
//! - 普通模式读写 `dirs::data_dir()/mini-mail`（可用 `MINI_MAIL_DATA_DIR` 覆盖）；
//! - `--demo` 参数或欢迎页“体验演示邮箱”使用内存 SQLite 与内存凭据，不碰磁盘上的真实数据。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::accesskit::Role;
use cpui::{
    App, AppControl, Appearance, Color, FileDialog, FileDialogOutcome, Frame, IconName, Keymap,
    Options, Rect, Sizing, Ui, Waker, Window,
};
use cpui_desktop::{SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use mail_core::model::{
    Account, AccountId, AppSettings, Folder, FolderId, FolderRole, MessageId, MessageSummary,
    MotionPreference, ThemeMode,
};
use mail_core::remote_fetch::RemoteImageLoader;
use mail_core::smtp::{OutgoingAttachment, build_mime_message};
use mail_core::store::{Store, default_data_dir};
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::vault::Vault;

use crate::body::{BODY_TAG, BodyView, render_fallback_body};
use crate::compose::{ComposeAction, ComposeState, SendOutcome};
use crate::settings::{SettingsAction, SettingsDialog};
use crate::wizard::{AccountWizard, WizardSubmission};
use crate::{demo, format, icon, motion, platform};

/// 单实例、托盘、通知共用的应用标识。
pub const APP_ID: &str = "io.github.dreamlonglll.minimail";

const DELETE_ACCOUNT_DIALOG: &str = "delete-account";
const SAVE_ATTACHMENT_DIALOG: &str = "save-attachment";
const SAVE_ALL_ATTACHMENTS_DIALOG: &str = "save-all-attachments";

cpui::actions! {
    /// 主窗口的命令。
    enum Command {
        Compose = "compose",
        Fetch = "fetch",
        Delete = "delete",
        Find = "find",
        Settings = "settings",
        PageDown = "page-down",
        PageUp = "page-up",
        NextMessage = "next-message",
        PrevMessage = "prev-message",
        ReplyAll = "reply-all",
        TogglePlainText = "toggle-plain-text",
    }
}

pub fn keymap() -> Keymap {
    Keymap::new()
        .bind("mod-n", Command::Compose)
        .bind("f5", Command::Fetch)
        .bind("mod-r", Command::Fetch)
        .bind("delete", Command::Delete)
        .bind("mod-f", Command::Find)
        .bind("mod-,", Command::Settings)
        .bind("pagedown", Command::PageDown)
        .bind("pageup", Command::PageUp)
        .bind("alt-down", Command::NextMessage)
        .bind("alt-up", Command::PrevMessage)
        .bind("mod-shift-r", Command::ReplyAll)
        .bind("mod-l", Command::TogglePlainText)
}

fn compose_window() -> Window {
    Window::named("compose")
}

fn main_options() -> Options {
    Options::new("mini-mail")
        .size(1240, 780)
        .min_size(860, 520)
        .icon(icon::app_icon(64, false))
        .keymap(keymap())
        .centered()
}

/// 阅读区工具栏上的操作。
enum ReaderAction {
    EditDraft,
    Reply,
    ReplyAll,
    Forward,
    TogglePlainText,
    CopyBody,
    MoveTo(FolderId),
    ToggleFlag,
    Delete,
    MarkUnread,
}

pub struct MailApp {
    instance: Option<SingleInstance>,
    /// 以 `--background` 启动（开机自启）：只出托盘图标，不开窗口。
    start_hidden: bool,
    started: bool,
    waker: Option<Waker>,
    tray: Option<Tray>,
    /// 托盘上一次显示的（未读数，是否开机自启，是否暂停提醒），变了才重设图标与菜单。
    tray_state: Option<(u32, bool, bool)>,
    notifications: Option<Notifications>,
    mute_until: Option<Instant>,
    close_hint_shown: bool,
    quit_requested: bool,
    reduced_motion: bool,
    settings: AppSettings,
    applied_theme: Option<ThemeMode>,
    settings_dialog: SettingsDialog,
    trusted_senders_cache: Vec<String>,

    data_dir: PathBuf,
    demo_mode: bool,
    store: Store,
    vault: Vault,
    sync_engine: Option<SyncEngine>,
    account_states: HashMap<AccountId, AccountSyncState>,
    loading_bodies: HashSet<MessageId>,
    body_errors: HashMap<MessageId, String>,

    /// 内存快照：界面按帧直接读，变更时从 `store` 同步刷新，避免 60fps 动效期间碰磁盘。
    accounts: Vec<Account>,
    folders: Vec<Folder>,
    /// 当前文件夹（或全局 FTS5 搜索）的邮件摘要，新的在前。
    list: Vec<MessageSummary>,
    inbox_unread: u32,

    folder: Option<FolderId>,
    selected: Option<MessageId>,
    reset_reader_scroll: bool,
    query: String,
    search_all_folders: bool,
    sidebar_width: f32,
    list_width: f32,

    body: Option<BodyView>,
    /// 后台远程图片下载器（用户放行远程图片或信任发件人后按需初始化）。
    remote_loader: Option<Arc<RemoteImageLoader>>,
    /// 当前会话中单次允许加载远程图片的邮件集合。
    allowed_remote_messages: HashSet<MessageId>,
    /// 阅读区是否优先以 CPUI 原生纯文本/富文本后备视图显示。
    prefer_plain_text: bool,
    /// 等待系统保存对话框确认的单个附件 `(message_id, attachment_index, filename)`。
    pending_save_attachment: Option<(MessageId, usize, String)>,
    /// 等待系统目录选择对话框确认的“保存全部附件”邮件 id。
    pending_save_all: Option<MessageId>,
    /// 上一帧阅读区滚动视口与正文区域在窗口里的位置，用来算该渲染哪几块。
    reader_viewport: Option<Rect>,
    body_rect: Option<Rect>,

    wizard: AccountWizard,
    /// 等待二次确认删除的账户 `(id, email)`。
    pending_delete_account: Option<(AccountId, String)>,

    compose: ComposeState,
    close_compose_requested: bool,
    /// 发信成功或草稿变更后需要显示在主窗口的提示 `(文案, 是否成功态)`。
    pending_main_toast: Option<(String, bool)>,
    incoming: u32,
}

impl MailApp {
    pub fn new(instance: Option<SingleInstance>, start_hidden: bool, demo_mode: bool) -> MailApp {
        let data_dir = default_data_dir();
        let (store, vault, actual_demo) = if demo_mode {
            let store = demo::store().expect("初始化内存演示库失败");
            (store, Vault::in_memory(), true)
        } else {
            open_real_backend(&data_dir)
        };

        let settings = store.load_settings().unwrap_or_default();
        let reduced_motion = effective_reduced_motion(settings.motion);
        let prefer_plain_text = settings.default_plain_text;

        let mut app = MailApp {
            instance,
            start_hidden,
            started: false,
            waker: None,
            tray: None,
            tray_state: None,
            notifications: None,
            mute_until: None,
            close_hint_shown: false,
            quit_requested: false,
            reduced_motion,
            settings,
            applied_theme: None,
            settings_dialog: SettingsDialog::default(),
            trusted_senders_cache: Vec::new(),
            data_dir,
            demo_mode: actual_demo,
            store,
            vault,
            sync_engine: None,
            account_states: HashMap::new(),
            loading_bodies: HashSet::new(),
            body_errors: HashMap::new(),
            accounts: Vec::new(),
            folders: Vec::new(),
            list: Vec::new(),
            inbox_unread: 0,
            folder: None,
            selected: None,
            reset_reader_scroll: false,
            query: String::new(),
            search_all_folders: false,
            sidebar_width: 228.0,
            list_width: 380.0,
            body: None,
            remote_loader: None,
            allowed_remote_messages: HashSet::new(),
            prefer_plain_text,
            pending_save_attachment: None,
            pending_save_all: None,
            reader_viewport: None,
            body_rect: None,
            wizard: AccountWizard::default(),
            pending_delete_account: None,
            compose: ComposeState::default(),
            close_compose_requested: false,
            pending_main_toast: None,
            incoming: 0,
        };
        app.refresh_snapshot();
        app.pick_default_folder();
        app.reload_list();
        app
    }

    fn refresh_snapshot(&mut self) {
        self.accounts = self.store.list_accounts().unwrap_or_else(|e| {
            log::error!("读取账户列表失败：{e}");
            Vec::new()
        });
        self.folders = self.store.list_folders().unwrap_or_else(|e| {
            log::error!("读取文件夹列表失败：{e}");
            Vec::new()
        });
        self.inbox_unread = self.store.inbox_unread().unwrap_or(0);
        self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
    }

    fn reload_settings_from_store(&mut self) {
        self.settings = self.store.load_settings().unwrap_or_default();
        self.reduced_motion = effective_reduced_motion(self.settings.motion);
        self.prefer_plain_text = self.settings.default_plain_text;
        self.applied_theme = None;
    }

    fn apply_appearance(&mut self, ui: &mut Ui<'_>) {
        if self.applied_theme != Some(self.settings.theme) {
            ui.set_appearance(theme_to_appearance(self.settings.theme));
            self.applied_theme = Some(self.settings.theme);
        }
    }

    fn pick_default_folder(&mut self) {
        if let Some(current) = self.folder
            && self.folders.iter().any(|f| f.id == current)
        {
            return;
        }
        self.folder = self
            .folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .or_else(|| self.folders.first())
            .map(|f| f.id);
    }

    fn reload_list(&mut self) {
        if self.search_all_folders && !self.query.trim().is_empty() {
            self.list = self
                .store
                .search_messages(None, &self.query)
                .unwrap_or_else(|e| {
                    log::error!("全库搜索失败：{e}");
                    Vec::new()
                });
            return;
        }
        let Some(folder) = self.folder else {
            self.list.clear();
            return;
        };
        self.list = self
            .store
            .list_messages(folder, &self.query)
            .unwrap_or_else(|e| {
                log::error!("读取邮件列表失败：{e}");
                Vec::new()
            });
    }

    fn step_selection(&mut self, delta: isize) {
        if self.list.is_empty() {
            return;
        }
        let next_idx = match self
            .selected
            .and_then(|id| self.list.iter().position(|m| m.id == id))
        {
            Some(i) => (i as isize + delta).clamp(0, (self.list.len() - 1) as isize) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    self.list.len() - 1
                }
            }
        };
        let target_id = self.list[next_idx].id;
        if self.selected != Some(target_id) {
            self.select_message(target_id);
        }
    }

    fn folders_of(&self, account_id: AccountId) -> Vec<&Folder> {
        let mut folders: Vec<&Folder> = self
            .folders
            .iter()
            .filter(|f| f.account_id == account_id)
            .collect();
        folders.sort_by(|a, b| (a.role.order(), &a.path).cmp(&(b.role.order(), &b.path)));
        folders
    }

    fn folder_by_id(&self, id: FolderId) -> Option<&Folder> {
        self.folders.iter().find(|f| f.id == id)
    }

    fn message_by_id(&self, id: MessageId) -> Option<MessageSummary> {
        self.list
            .iter()
            .find(|m| m.id == id)
            .cloned()
            .or_else(|| self.store.message(id).ok().flatten())
    }

    fn ensure_sync_engine(&mut self) {
        if self.demo_mode || self.sync_engine.is_some() {
            return;
        }
        let Some(waker) = self.waker.clone() else {
            return;
        };
        let mut cfg = SyncConfig::new(&self.data_dir);
        cfg.poll_interval =
            Duration::from_secs(u64::from(self.settings.poll_interval_mins.max(1)) * 60);
        match SyncEngine::start_with_config(cfg, Arc::new(move || waker.wake())) {
            Ok(engine) => self.sync_engine = Some(engine),
            Err(error) => log::error!("启动 IMAP 后台同步引擎失败：{error}"),
        }
    }

    fn drain_sync_events(&mut self) {
        let events = match &self.sync_engine {
            Some(engine) => engine.drain_events(),
            None => return,
        };
        if events.is_empty() {
            return;
        }
        let mut need_snapshot = false;
        let mut need_list = false;
        let mut new_mail_ids = Vec::new();

        for event in events {
            match event {
                SyncEvent::AccountState { account_id, state } => {
                    self.account_states.insert(account_id, state);
                }
                SyncEvent::FoldersUpdated { .. } => {
                    need_snapshot = true;
                    need_list = true;
                }
                SyncEvent::MessagesUpdated { folder_id, .. } => {
                    need_snapshot = true;
                    if self.folder == Some(folder_id) {
                        need_list = true;
                    }
                }
                SyncEvent::BodyReady { message_id } => {
                    self.loading_bodies.remove(&message_id);
                    self.body_errors.remove(&message_id);
                    if self.selected == Some(message_id) {
                        self.body = None;
                        self.body_rect = None;
                    }
                }
                SyncEvent::BodyFailed { message_id, error } => {
                    self.loading_bodies.remove(&message_id);
                    self.body_errors.insert(message_id, error);
                }
                SyncEvent::NewMail { message_ids, .. } => {
                    need_snapshot = true;
                    need_list = true;
                    new_mail_ids.extend(message_ids);
                }
            }
        }

        if need_snapshot {
            self.refresh_snapshot();
            self.pick_default_folder();
        }
        if need_list {
            self.reload_list();
        }
        if !new_mail_ids.is_empty() {
            self.notify_batch(&new_mail_ids);
        }
    }

    fn select_folder(&mut self, folder: FolderId) {
        self.folder = Some(folder);
        self.search_all_folders = false;
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        self.reset_reader_scroll = true;
        self.reload_list();
        if !self.demo_mode
            && let Some(f) = self.folder_by_id(folder)
            && f.selectable
            && let Some(engine) = &self.sync_engine
        {
            engine.sync_folder(f.account_id, f.id);
        }
    }

    fn select_message(&mut self, id: MessageId) {
        let info = self.message_by_id(id);
        let was_unseen = info.as_ref().is_some_and(|m| !m.flags.seen);
        if self.selected != Some(id) {
            self.selected = Some(id);
            self.body = None;
            self.body_rect = None;
            self.reset_reader_scroll = true;
        }
        if let Err(e) = self.store.set_seen(id, true) {
            log::warn!("标记已读失败：{e}");
        }
        if !self.demo_mode
            && let Some(msg) = info
            && let Some(engine) = &self.sync_engine
        {
            if was_unseen {
                engine.set_seen(msg.account_id, msg.folder_id, msg.uid, true);
            }
            if !self.store.has_body(msg.id).unwrap_or(false)
                && !self.loading_bodies.contains(&msg.id)
            {
                self.body_errors.remove(&msg.id);
                self.loading_bodies.insert(msg.id);
                engine.fetch_body(msg.account_id, msg.folder_id, msg.id, msg.uid);
            }
        }
        self.refresh_snapshot();
        self.reload_list();
    }

    fn enter_demo_mode(&mut self) {
        match demo::store() {
            Ok(store) => {
                self.sync_engine = None;
                self.account_states.clear();
                self.loading_bodies.clear();
                self.body_errors.clear();
                self.allowed_remote_messages.clear();
                self.store = store;
                self.vault = Vault::in_memory();
                self.demo_mode = true;
                self.folder = None;
                self.selected = None;
                self.body = None;
                self.body_rect = None;
                self.query.clear();
                self.refresh_snapshot();
                self.pick_default_folder();
                self.reload_list();
            }
            Err(error) => log::error!("启动演示邮箱失败：{error}"),
        }
    }

    fn leave_demo_mode(&mut self) {
        let (store, vault, still_demo) = open_real_backend(&self.data_dir);
        self.store = store;
        self.vault = vault;
        self.demo_mode = still_demo;
        self.account_states.clear();
        self.loading_bodies.clear();
        self.body_errors.clear();
        self.allowed_remote_messages.clear();
        self.folder = None;
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        self.query.clear();
        self.search_all_folders = false;
        self.reload_settings_from_store();
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
        self.ensure_sync_engine();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
    }

    fn save_wizard_account(&mut self, submission: WizardSubmission) -> anyhow::Result<Account> {
        if self.demo_mode {
            let (store, vault, still_demo) = open_real_backend(&self.data_dir);
            if still_demo {
                anyhow::bail!("无法打开本地数据库，无法保存真实账户");
            }
            self.store = store;
            self.vault = vault;
            self.demo_mode = false;
            self.reload_settings_from_store();
        }
        let saved = self.store.add_account(&submission.account)?;
        if let Err(err) = self.vault.set(saved.id, submission.credential) {
            let _ = self.store.delete_account(saved.id);
            return Err(err);
        }
        self.query.clear();
        self.refresh_snapshot();
        self.folder = self
            .folders_of(saved.id)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .map(|f| f.id);
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        self.reload_list();
        self.ensure_sync_engine();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
        Ok(saved)
    }

    fn remove_account(&mut self, id: AccountId) -> anyhow::Result<()> {
        self.store.delete_account(id)?;
        self.vault.remove(id)?;
        self.account_states.remove(&id);
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
        Ok(())
    }

    /// 打开（或带到前台）主窗口。
    fn open_main(app: &mut AppControl<'_>) {
        app.open_window(Window::MAIN, main_options());
    }

    fn any_syncing(&self) -> bool {
        !self.demo_mode
            && self
                .account_states
                .values()
                .any(|s| matches!(s, AccountSyncState::Syncing(_)))
    }

    fn notifications_muted(&self) -> bool {
        self.mute_until.is_some_and(|until| Instant::now() < until)
    }

    /// 立即收取：演示模式下模拟一封新邮件并提醒；真实模式下触发全部账户 IMAP 增量同步。
    fn fetch_now(&mut self) -> Option<String> {
        if self.demo_mode {
            self.incoming += 1;
            match demo::simulate_incoming(&mut self.store, self.incoming) {
                Ok(Some(id)) => {
                    self.refresh_snapshot();
                    self.reload_list();
                    self.notify_batch(&[id]);
                    return Some("已收取（演示：模拟了一封新邮件）".into());
                }
                Ok(None) => return None,
                Err(error) => {
                    log::warn!("模拟收取失败：{error}");
                    return Some(format!("模拟收取失败：{error}"));
                }
            }
        }
        if self.accounts.is_empty() {
            return Some("请先添加邮箱账户".into());
        }
        self.ensure_sync_engine();
        if let Some(engine) = &self.sync_engine {
            engine.sync_now(None);
            return Some("正在同步全部账户…".into());
        }
        None
    }

    fn notify_batch(&self, ids: &[MessageId]) {
        if !self.settings.notifications_enabled || self.notifications_muted() || ids.is_empty() {
            return;
        }
        let Some(notifications) = &self.notifications else {
            return;
        };
        if ids.len() > 1 {
            let note = Notification::new("mini-mail").body(format!("收到 {} 封新邮件", ids.len()));
            if let Err(error) = notifications.send("batch-new-mail", note) {
                log::warn!("发送批量新邮件提醒失败：{error}");
            }
            return;
        }
        let id = ids[0];
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        let from = message.from.as_ref().map_or("（无发件人）", |a| a.short());
        let body = if message.preview.is_empty() {
            message.subject.clone()
        } else {
            format!("{}\n{}", message.subject, message.preview)
        };
        if let Err(error) =
            notifications.send(format!("msg-{id}"), Notification::new(from).body(body))
        {
            log::warn!("发送新邮件提醒失败：{error}");
        }
    }

    fn refresh_tray(&mut self) {
        let Some(tray) = &self.tray else {
            return;
        };
        let muted = self.notifications_muted();
        let state = (self.inbox_unread, platform::autostart_enabled(), muted);
        if self.tray_state == Some(state) {
            return;
        }
        self.tray_state = Some(state);
        let (unread, autostart, muted) = state;
        tray.set_icon(&icon::app_icon(32, unread > 0));
        tray.set_tooltip(&if unread > 0 {
            format!("mini-mail · {unread} 封未读")
        } else {
            "mini-mail".to_owned()
        });
        let mute_item = if muted {
            TrayItem::new("unmute", "恢复新邮件提醒")
        } else {
            TrayItem::new("mute-1h", "暂停提醒（1 小时）")
        };
        tray.set_menu(
            &TrayMenu::new()
                .item(TrayItem::new("open", "打开 mini-mail"))
                .item(TrayItem::new("fetch", "立即收取"))
                .item(mute_item)
                .separator()
                .item(TrayItem::new("autostart", "开机自启").checked(autostart))
                .separator()
                .item(TrayItem::new("quit", "退出")),
        );
    }
}

fn open_real_backend(data_dir: &std::path::Path) -> (Store, Vault, bool) {
    let db_path = data_dir.join("mail.db");
    let vault_path = data_dir.join("vault.bin");
    match (Store::open(&db_path), Vault::open(&vault_path)) {
        (Ok(store), Ok(vault)) => {
            log::info!("已打开本地数据目录：{}", data_dir.display());
            (store, vault, false)
        }
        (Err(err), _) | (_, Err(err)) => {
            log::error!("打开本地存储失败，回退至内存演示模式：{err}");
            let store = demo::store().expect("初始化内存演示库失败");
            (store, Vault::in_memory(), true)
        }
    }
}

impl App for MailApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if !self.started {
            self.started = true;
            self.waker = Some(app.waker());
            // Toast 按用户会话投递：在隐藏桌面跑 E2E 时也会弹到用户的桌面上，用这个变量关掉。
            let notify = std::env::var_os("MINI_MAIL_NO_NOTIFY").is_none_or(|v| v.is_empty());
            self.notifications = match notify.then(|| Notifications::new("mini-mail", app.waker()))
            {
                Some(Ok(notifications)) => Some(notifications),
                Some(Err(error)) => {
                    log::warn!("系统通知不可用：{error}");
                    None
                }
                None => {
                    log::info!("MINI_MAIL_NO_NOTIFY 已设置，不发系统通知");
                    None
                }
            };
            self.tray = match Tray::new(APP_ID, &icon::app_icon(32, false)) {
                Ok(tray) => {
                    tray.wake_with(app.waker());
                    Some(tray)
                }
                Err(error) => {
                    log::warn!("托盘图标不可用：{error}");
                    None
                }
            };
            self.ensure_sync_engine();
            // 没有托盘就没有别的入口，后台启动也得开窗口。
            if !self.start_hidden || self.tray.is_none() {
                Self::open_main(app);
            }
        }

        self.drain_sync_events();
        if let Some(outcome) = self.compose.poll_send() {
            self.finish_sent_mail(outcome, false);
        }

        if let Some(instance) = &self.instance {
            instance.wake_with(app.waker());
            // 再次启动程序：把已有窗口带到前台。
            if instance.activations().count() > 0 {
                Self::open_main(app);
            }
        }

        let events: Vec<TrayEvent> = self.tray.iter().flat_map(Tray::events).collect();
        for event in events {
            match event {
                TrayEvent::Clicked => Self::open_main(app),
                TrayEvent::Menu(id) => match id.as_str() {
                    "open" => Self::open_main(app),
                    "fetch" => {
                        let _ = self.fetch_now();
                    }
                    "mute-1h" => {
                        self.mute_until = Some(Instant::now() + Duration::from_secs(3600));
                    }
                    "unmute" => {
                        self.mute_until = None;
                    }
                    "autostart" => {
                        let enable = !platform::autostart_enabled();
                        if let Err(error) = platform::set_autostart(enable) {
                            log::warn!("{error}");
                        }
                    }
                    "quit" => self.quit_requested = true,
                    _ => {}
                },
                _ => {}
            }
        }

        let clicked = self
            .notifications
            .as_ref()
            .map(Notifications::clicked)
            .unwrap_or_default();
        for key in clicked {
            if let Some(id) = key.strip_prefix("msg-").and_then(|id| id.parse().ok())
                && let Some(folder) = self.message_by_id(id).map(|m| m.folder_id)
            {
                if self.folder != Some(folder) {
                    self.select_folder(folder);
                }
                self.select_message(id);
            }
            Self::open_main(app);
        }

        self.refresh_tray();
        if self.quit_requested {
            self.sync_engine = None;
            app.quit();
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == Window::MAIN {
            // 窗口关了就不再需要正文的排版与像素。
            self.body = None;
            self.body_rect = None;
            self.reader_viewport = None;
            if !self.settings.close_to_tray || self.tray.is_none() {
                self.quit_requested = true;
            } else if !self.close_hint_shown {
                self.close_hint_shown = true;
                if let Some(notifications) = &self.notifications {
                    let hint = Notification::new("mini-mail 仍在后台运行")
                        .body("新邮件到达时会提醒你。点托盘图标重新打开，右键菜单可以退出。")
                        .show_in_front(true);
                    let _ = notifications.send("background-hint", hint);
                }
            }
        }
        true
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.window() == compose_window() {
            self.compose(ui);
            return;
        }
        self.main_window(ui);
    }

    fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
        if tag == BODY_TAG
            && let Some(body) = &mut self.body
        {
            body.paint(frame, rect, self.reader_viewport);
        }
    }
}

// ---------------------------------------------------------------------------
// 主窗口
// ---------------------------------------------------------------------------

impl MailApp {
    fn main_window(&mut self, ui: &mut Ui<'_>) {
        self.apply_appearance(ui);
        let unread = self.inbox_unread;
        let title = match (self.demo_mode, unread > 0) {
            (true, true) => format!("mini-mail（演示 · {unread} 封未读）"),
            (true, false) => "mini-mail（演示）".to_owned(),
            (false, true) => format!("mini-mail（{unread} 封未读）"),
            (false, false) => "mini-mail".to_owned(),
        };
        ui.set_title(title);

        let has_accounts = !self.accounts.is_empty();
        let has_selection = self.selected.is_some();
        ui.set_action_enabled(Command::Compose, has_accounts);
        ui.set_action_enabled(Command::Fetch, has_accounts);
        ui.set_action_enabled(Command::Delete, has_selection);
        ui.set_action_enabled(Command::NextMessage, !self.list.is_empty());
        ui.set_action_enabled(Command::PrevMessage, !self.list.is_empty());
        ui.set_action_enabled(Command::ReplyAll, has_selection);
        ui.set_action_enabled(Command::TogglePlainText, has_selection);

        // 快捷键动作即时响应，不做任何入场延迟。
        if ui.action(Command::Compose) && has_accounts {
            self.open_compose(ui, self.new_draft());
        }
        if ui.action(Command::Fetch)
            && let Some(msg) = self.fetch_now()
        {
            ui.toast(msg);
        }
        if ui.action(Command::Settings) {
            self.settings_dialog.open(ui, &self.accounts);
        }
        if ui.action(Command::Delete)
            && let Some(id) = self.selected
        {
            self.delete(id);
        }
        if ui.action(Command::NextMessage) {
            self.step_selection(1);
        }
        if ui.action(Command::PrevMessage) {
            self.step_selection(-1);
        }
        if ui.action(Command::TogglePlainText) && has_selection {
            self.prefer_plain_text = !self.prefer_plain_text;
            ui.toast(if self.prefer_plain_text {
                "已切换为纯文本安全视图"
            } else {
                "已切换为 HTML 富文本视图"
            });
        }
        if ui.action(Command::ReplyAll)
            && let Some(id) = self.selected
            && let Some(message) = self.message_by_id(id)
        {
            let full = self.current_plain_text(&message);
            let (self_email, sig) = self.account_email_and_signature(message.account_id);
            let draft = reply_draft(&message, &full, &self_email, &sig, true);
            self.open_compose(ui, draft);
        }

        ui.column().fill().children(|ui| {
            self.toolbar(ui);
            if self.demo_mode {
                self.demo_banner(ui);
            }
            ui.separator();

            if self.accounts.is_empty() {
                self.welcome_empty_state(ui);
            } else {
                let mut sidebar = self.sidebar_width;
                let mut list = self.list_width;
                ui.resizable(&mut sidebar)
                    .min(180)
                    .max(360)
                    .min_rest(600)
                    .first(|ui| self.sidebar(ui))
                    .second(|ui| {
                        ui.resizable(&mut list)
                            .min(280)
                            .max(640)
                            .min_rest(320)
                            .first(|ui| self.message_list(ui))
                            .second(|ui| self.reader(ui));
                    });
                self.sidebar_width = sidebar;
                self.list_width = list;
            }
        });

        // 模态弹窗：添加账户向导 + 设置弹窗 + 移除账户确认。
        if let Some(submission) = self.wizard.show(ui, self.reduced_motion) {
            match self.save_wizard_account(submission) {
                Ok(saved) => {
                    ui.toast(format!("已添加账户 {}", saved.email)).success();
                }
                Err(error) => {
                    ui.toast(format!("保存账户失败：{error}")).danger();
                }
            }
        }
        let settings_action = self.settings_dialog.show(
            ui,
            &self.settings,
            platform::autostart_enabled(),
            &self.trusted_senders_cache,
            &self.accounts,
            self.demo_mode,
            self.reduced_motion,
        );
        self.handle_settings_action(ui, settings_action);
        self.delete_account_dialog(ui);
        self.poll_attachment_dialogs(ui);
        if let Some((text, ok)) = self.pending_main_toast.take() {
            if ok {
                ui.toast(text).success();
            } else {
                ui.toast(text);
            }
        }
    }

    fn ensure_remote_loader(&mut self) -> Option<Arc<RemoteImageLoader>> {
        if self.remote_loader.is_none() {
            match RemoteImageLoader::new() {
                Ok(loader) => self.remote_loader = Some(loader),
                Err(err) => log::error!("初始化远程图片下载器失败：{err}"),
            }
        }
        self.remote_loader.clone()
    }

    fn poll_attachment_dialogs(&mut self, ui: &mut Ui<'_>) {
        match ui.file_dialog_outcome(SAVE_ATTACHMENT_DIALOG) {
            Some(FileDialogOutcome::Chosen([path])) => {
                if let Some((msg_id, idx, fallback_name)) = self.pending_save_attachment.take() {
                    match self.store.attachment_data(msg_id, idx) {
                        Ok(Some(data)) => match std::fs::write(path, &data.data) {
                            Ok(()) => {
                                ui.toast(format!("已保存附件：{}", data.filename)).success();
                            }
                            Err(err) => {
                                ui.toast(format!("保存附件失败：{err}")).danger();
                            }
                        },
                        Ok(None) => {
                            ui.toast(format!("本地未找到附件「{fallback_name}」的数据"))
                                .danger();
                        }
                        Err(err) => {
                            ui.toast(format!("读取附件失败：{err}")).danger();
                        }
                    }
                }
            }
            Some(FileDialogOutcome::Cancelled) => {
                self.pending_save_attachment = None;
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.pending_save_attachment = None;
                ui.toast("当前环境无法打开系统文件保存对话框").warning();
            }
            _ => {}
        }

        match ui.file_dialog_outcome(SAVE_ALL_ATTACHMENTS_DIALOG) {
            Some(FileDialogOutcome::Chosen([dir])) => {
                if let Some(msg_id) = self.pending_save_all.take() {
                    let attachments = self
                        .store
                        .body(msg_id)
                        .ok()
                        .flatten()
                        .map(|b| b.attachments)
                        .unwrap_or_default();
                    let mut saved = 0usize;
                    let mut failed = 0usize;
                    for a in attachments
                        .into_iter()
                        .filter(|a| !a.inline || a.content_id.is_none())
                    {
                        match self.store.attachment_data(msg_id, a.index) {
                            Ok(Some(data)) => {
                                let target = unique_path_in_dir(dir, &data.filename);
                                if std::fs::write(&target, &data.data).is_ok() {
                                    saved += 1;
                                } else {
                                    failed += 1;
                                }
                            }
                            _ => failed += 1,
                        }
                    }
                    if failed == 0 && saved > 0 {
                        ui.toast(format!("已保存 {saved} 个附件到 {}", dir.display()))
                            .success();
                    } else if saved > 0 {
                        ui.toast(format!("已保存 {saved} 个附件，{failed} 个失败"))
                            .warning();
                    } else {
                        ui.toast("保存附件失败").danger();
                    }
                }
            }
            Some(FileDialogOutcome::Cancelled) => {
                self.pending_save_all = None;
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.pending_save_all = None;
                ui.toast("当前环境无法打开系统目录选择对话框").warning();
            }
            _ => {}
        }
    }

    fn toolbar(&mut self, ui: &mut Ui<'_>) {
        let has_accounts = !self.accounts.is_empty();
        let syncing = self.any_syncing();
        ui.row()
            .w_fill()
            .px(12)
            .py(8)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.button("写邮件")
                    .icon(IconName::Edit)
                    .primary()
                    .action(Command::Compose)
                    .disabled(!has_accounts);
                ui.button(if syncing { "同步中…" } else { "收取" })
                    .icon(IconName::Refresh)
                    .outline()
                    .loading(syncing)
                    .action(Command::Fetch)
                    .disabled(!has_accounts);
                if ui
                    .button("添加账户")
                    .icon(IconName::Plus)
                    .outline()
                    .tooltip("添加邮箱账户（支持 QQ / 163 / 126 / Gmail / Outlook / 自定义）")
                    .clicked()
                {
                    self.wizard.open(ui);
                }
                ui.spacer();

                let search = ui
                    .text_input(&mut self.query)
                    .placeholder("全文搜索主题、发件人、正文")
                    .w(260)
                    .disabled(!has_accounts)
                    .response();
                if search.changed() {
                    self.selected = None;
                    self.body = None;
                    self.reload_list();
                }
                if ui.action(Command::Find) && has_accounts {
                    ui.focus(&search);
                }

                // 固定宽度槽位放清除按钮：输入关键字时 160ms 原地淡入，绝不引起搜索框横向抖动。
                let has_query = !self.query.is_empty();
                let clear_alpha = ui.animate_with(
                    "search-clear-alpha",
                    if has_query { 1.0 } else { 0.0 },
                    motion::fast(),
                );
                ui.row().w(24).center().children(|ui| {
                    if clear_alpha > 0.02 {
                        let btn = ui.row().opacity(clear_alpha).children(|ui| {
                            ui.button("清除搜索")
                                .icon(IconName::Close)
                                .small()
                                .ghost()
                                .icon_only()
                                .tooltip("清除搜索")
                                .disabled(!has_query)
                                .clicked()
                        });
                        if btn {
                            self.query.clear();
                            self.search_all_folders = false;
                            self.selected = None;
                            self.body = None;
                            self.reload_list();
                        }
                    }
                });

                let scope_btn = if self.search_all_folders {
                    ui.button("全库")
                        .small()
                        .primary()
                        .tooltip("当前搜索范围：全部文件夹（点击切回当前文件夹）")
                        .disabled(!has_accounts)
                        .clicked()
                } else {
                    ui.button("全库")
                        .small()
                        .outline()
                        .tooltip("点击切换到全部文件夹全文搜索（FTS5）")
                        .disabled(!has_accounts)
                        .clicked()
                };
                if scope_btn {
                    self.search_all_folders = !self.search_all_folders;
                    self.selected = None;
                    self.body = None;
                    self.reload_list();
                }

                ui.button("设置")
                    .icon(IconName::Settings)
                    .outline()
                    .action(Command::Settings)
                    .tooltip("应用设置与快捷键 (Ctrl+,)");
            });
    }

    fn handle_settings_action(&mut self, ui: &mut Ui<'_>, action: SettingsAction) {
        match action {
            SettingsAction::None => {}
            SettingsAction::UpdateSettings(next) => {
                let poll_changed = next.poll_interval_mins != self.settings.poll_interval_mins;
                let plain_changed = next.default_plain_text != self.settings.default_plain_text;
                let theme_changed = next.theme != self.settings.theme;
                self.settings = next.clone();
                self.reduced_motion = effective_reduced_motion(self.settings.motion);
                if plain_changed {
                    self.prefer_plain_text = self.settings.default_plain_text;
                }
                if theme_changed {
                    ui.set_appearance(theme_to_appearance(self.settings.theme));
                    self.applied_theme = Some(self.settings.theme);
                }
                if let Err(err) = self.store.save_settings(&self.settings) {
                    ui.toast(format!("保存设置失败：{err}")).danger();
                    return;
                }
                if poll_changed && !self.demo_mode && self.sync_engine.is_some() {
                    self.sync_engine = None;
                    self.ensure_sync_engine();
                }
            }
            SettingsAction::SetAutostart(enable) => match platform::set_autostart(enable) {
                Ok(()) => {
                    self.tray_state = None;
                    ui.toast(if enable {
                        "已开启开机自启（后台托盘运行）"
                    } else {
                        "已关闭开机自启"
                    })
                    .success();
                }
                Err(err) => {
                    ui.toast(format!("修改开机自启失败：{err}")).danger();
                }
            },
            SettingsAction::UntrustSender(email) => {
                if let Err(err) = self.store.set_sender_trusted(&email, false) {
                    ui.toast(format!("取消信任失败：{err}")).danger();
                } else {
                    self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
                    self.body = None;
                    self.body_rect = None;
                    ui.toast(format!("已取消信任 {email}"));
                }
            }
            SettingsAction::SaveAccountProfile {
                account_id,
                display_name,
                signature,
            } => {
                if let Err(err) =
                    self.store
                        .update_account_profile(account_id, &display_name, &signature)
                {
                    ui.toast(format!("保存账户信息失败：{err}")).danger();
                } else {
                    self.refresh_snapshot();
                    ui.toast("已保存发件人名称与邮件签名").success();
                }
            }
        }
    }

    /// 演示模式横幅：轻柔淡入，提供一键添加真实账户或退出演示。
    fn demo_banner(&mut self, ui: &mut Ui<'_>) {
        let p = motion::enter_on_change(
            ui,
            "demo-banner",
            self.demo_mode,
            0.0,
            motion::standard(),
            self.reduced_motion,
        );
        let dy = motion::settle_offset(-4.0, p, self.reduced_motion);
        let t = ui.theme();
        let bg = t.background.mix(t.accent, 0.08);
        ui.row()
            .w_fill()
            .px(14)
            .py(6)
            .gap(10)
            .items_center()
            .bg(bg)
            .opacity(p)
            .offset(0.0, dy)
            .children(|ui| {
                ui.icon(IconName::Info).text_color(t.accent);
                ui.text("当前为演示模式，所有操作仅在内存中运行，不会影响你的真实账户数据。")
                    .text_sm();
                ui.spacer();
                if ui
                    .button("添加真实账户")
                    .icon(IconName::Plus)
                    .small()
                    .primary()
                    .clicked()
                {
                    self.wizard.open(ui);
                }
                if ui.button("退出演示").small().ghost().clicked() {
                    self.leave_demo_mode();
                }
            });
    }

    /// 首次启动（尚无账户）欢迎页：低频 / 首次体验场景，采用克制的非均匀编排入场。
    ///
    /// 时间线（总计 280ms，减弱动效折叠为 160ms 同步淡入）：
    /// - Lead（图标徽章 + 标题）：0ms 起，220ms `EASE_OUT`，10px 上浮 + 淡入
    /// - Support（副标题说明）：50ms 起，200ms `EASE_OUT`，6px 上浮 + 淡入
    /// - CTAs（操作按钮组）：90ms 起，190ms `EASE_OUT`，4px 上浮 + 淡入（始终立即可点击）
    fn welcome_empty_state(&mut self, ui: &mut Ui<'_>) {
        let elapsed = motion::timeline_ms(ui, "welcome-hero", 1u8, motion::WELCOME_TOTAL_MS);
        let reduced = self.reduced_motion;

        let lead = motion::phase(elapsed, 0.0, 220.0, motion::EASE_OUT, reduced);
        let support = motion::phase(elapsed, 50.0, 200.0, motion::EASE_OUT, reduced);
        let ctas = motion::phase(elapsed, 90.0, 190.0, motion::EASE_OUT, reduced);

        let t = ui.theme();
        ui.column().fill().center().p(32).children(|ui| {
            ui.column()
                .max_w(460)
                .gap(14)
                .items_center()
                .children(|ui| {
                    // Lead：图标徽章 + 标题作为同一视觉起点。
                    ui.column()
                        .gap(12)
                        .items_center()
                        .opacity(lead)
                        .offset(0.0, motion::settle_offset(10.0, lead, reduced))
                        .children(|ui| {
                            ui.row()
                                .size(56, 56)
                                .center()
                                .rounded(14)
                                .bg(t.background.mix(t.accent, 0.12))
                                .border(1, t.accent.alpha(0.22))
                                .children(|ui| {
                                    ui.icon(IconName::Mail).size(26).text_color(t.accent);
                                });
                            ui.heading("欢迎使用 mini-mail");
                        });

                    // Support：核心价值说明。
                    ui.column()
                        .items_center()
                        .opacity(support)
                        .offset(0.0, motion::settle_offset(6.0, support, reduced))
                        .children(|ui| {
                            ui.text("原生桌面邮箱客户端，凭据经本地 AES-256-GCM 与 DPAPI 加密保护。添加你的第一个邮箱账户，或先通过演示邮箱熟悉界面。")
                                .muted();
                        });

                    // CTAs：绝不因入场动画阻塞点击。
                    ui.row()
                        .gap(10)
                        .pt(4)
                        .opacity(ctas)
                        .offset(0.0, motion::settle_offset(4.0, ctas, reduced))
                        .children(|ui| {
                            if ui
                                .button("添加邮箱账户")
                                .icon(IconName::Plus)
                                .primary()
                                .large()
                                .clicked()
                            {
                                self.wizard.open(ui);
                            }
                            if ui
                                .button("体验演示邮箱")
                                .icon(IconName::Inbox)
                                .outline()
                                .large()
                                .clicked()
                            {
                                self.enter_demo_mode();
                            }
                        });
                });
        });
    }

    fn sidebar(&mut self, ui: &mut Ui<'_>) {
        let mut folder = self.folder.unwrap_or(0);
        let mut ask_delete: Option<(AccountId, String)> = None;
        let mut retry_account: Option<AccountId> = None;
        let mut open_wizard = false;

        ui.column().fill().children(|ui| {
            // 不给侧栏铺底色：选中项的高亮就是 theme.muted，铺了同色底就看不出选中了哪个文件夹。
            ui.scroll().fill().p(8).gap(2).children(|ui| {
                for account in &self.accounts {
                    let sync_state = self.account_states.get(&account.id).cloned();
                    ui.key(account.id, |ui| {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .pr(2)
                            .gap(4)
                            .children(|ui| {
                                ui.column().w_fill().children(|ui| {
                                    ui.sidebar_label(&account.email);
                                });
                                if !self.demo_mode
                                    && let Some(state) = &sync_state
                                {
                                    account_status_dot(ui, account.id, state);
                                }
                                if ui
                                    .button(format!("移除 {}", account.email))
                                    .icon(IconName::Trash)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .tooltip("移除此账户")
                                    .clicked()
                                {
                                    ask_delete = Some((account.id, account.email.clone()));
                                }
                            });
                        if !self.demo_mode
                            && let Some(AccountSyncState::Error(msg)) = &sync_state
                        {
                            let t = ui.theme();
                            ui.row()
                                .w_fill()
                                .px(8)
                                .py(4)
                                .gap(6)
                                .items_center()
                                .bg(t.danger.alpha(0.10))
                                .rounded_sm()
                                .children(|ui| {
                                    ui.text(msg).text_sm().text_color(t.danger).truncate();
                                    ui.spacer();
                                    if ui.button("重试").small().link().clicked() {
                                        retry_account = Some(account.id);
                                    }
                                });
                        }
                        for f in self.folders_of(account.id) {
                            ui.key(f.id, |ui| {
                                ui.row()
                                    .w_fill()
                                    .pl(f.depth() as f32 * 14.0)
                                    .children(|ui| {
                                        ui.sidebar_item(&mut folder, f.id, f.display_name())
                                            .icon(folder_icon(f))
                                            .when(f.unread > 0, |item| item.badge(f.unread));
                                    });
                            });
                        }
                    });
                }
            });
            ui.separator();
            ui.row().w_fill().p(8).children(|ui| {
                if ui
                    .button("添加账户")
                    .icon(IconName::Plus)
                    .ghost()
                    .w_fill()
                    .clicked()
                {
                    open_wizard = true;
                }
            });
        });

        if Some(folder) != self.folder && folder != 0 {
            self.select_folder(folder);
        }
        if let Some(id) = retry_account
            && let Some(engine) = &self.sync_engine
        {
            engine.sync_now(Some(id));
        }
        if let Some(target) = ask_delete {
            self.pending_delete_account = Some(target);
            ui.open_dialog(DELETE_ACCOUNT_DIALOG);
        }
        if open_wizard {
            self.wizard.open(ui);
        }
    }

    fn delete_account_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some((id, email)) = self.pending_delete_account.clone() else {
            return;
        };
        let confirmed = ui
            .alert_dialog(DELETE_ACCOUNT_DIALOG, format!("移除账户 {email}？"))
            .description("这将清除该账户在本地缓存的文件夹、邮件以及加密保存的凭据，不会删除邮件服务器上的邮件。")
            .cancel("取消")
            .confirm("移除账户")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_delete_account = None;
            match self.remove_account(id) {
                Ok(()) => {
                    ui.toast(format!("已移除账户 {email}"));
                }
                Err(error) => {
                    ui.toast(format!("移除账户失败：{error}")).danger();
                }
            }
        } else if ui.dialog_dismissed(DELETE_ACCOUNT_DIALOG) {
            self.pending_delete_account = None;
        }
    }

    fn message_list(&mut self, ui: &mut Ui<'_>) {
        let title = if self.search_all_folders && !self.query.trim().is_empty() {
            "全库搜索".to_owned()
        } else {
            self.folder
                .and_then(|id| self.folder_by_id(id))
                .map_or_else(String::new, |f| f.display_name().to_owned())
        };
        let mut clicked = None;
        let reduced = self.reduced_motion;

        ui.column().fill().children(|ui| {
            ui.row().w_fill().px(14).py(10).gap(8).children(|ui| {
                ui.heading(&title);
                ui.spacer();
                ui.text(format_args!("{} 封", self.list.len()))
                    .text_sm()
                    .muted();
            });
            ui.separator();
            if self.list.is_empty() {
                let p = motion::enter_on_change(
                    ui,
                    "list-empty",
                    (self.folder, self.query.trim().is_empty()),
                    0.0,
                    motion::fast(),
                    reduced,
                );
                let dy = motion::settle_offset(4.0, p, reduced);
                ui.column()
                    .fill()
                    .center()
                    .gap(8)
                    .opacity(p)
                    .offset(0.0, dy)
                    .children(|ui| {
                        let current_syncing = self
                            .folder
                            .and_then(|fid| self.folder_by_id(fid))
                            .and_then(|f| self.account_states.get(&f.account_id))
                            .and_then(|s| match s {
                                AccountSyncState::Syncing(stage) => Some(stage.clone()),
                                _ => None,
                            });
                        if let Some(stage) = current_syncing
                            && self.query.trim().is_empty()
                        {
                            ui.spinner();
                            ui.text(stage).text_sm().muted();
                        } else {
                            let text = if self.query.trim().is_empty() {
                                "这个文件夹是空的"
                            } else {
                                "没有匹配的邮件"
                            };
                            ui.empty(text);
                        }
                    });
                return;
            }
            let list = &self.list;
            let selected = self.selected;
            // 高频邮件列表绝不做逐行 stagger 入场；行内状态切换（选中/悬停/未读/星标）走 150ms 平滑过渡。
            ui.list(list.len())
                .row_height(80)
                .fill()
                .row_key(|i| list[i].id)
                .show(|ui, i| {
                    let m = &list[i];
                    let row = MessageRow {
                        message: m,
                        selected: selected == Some(m.id),
                        reduced_motion: reduced,
                    };
                    let row = ui
                        .add(row)
                        .aria_role(Role::ListBoxOption)
                        .aria_label(row_label(m));
                    if row.clicked() {
                        clicked = Some(m.id);
                    }
                });
        });
        if let Some(id) = clicked {
            self.select_message(id);
        }
    }

    fn reader(&mut self, ui: &mut Ui<'_>) {
        let reduced = self.reduced_motion;
        let Some(message) = self.selected.and_then(|id| self.message_by_id(id)) else {
            let p = motion::enter_on_change(
                ui,
                "reader-empty",
                self.folder,
                0.0,
                motion::fast(),
                reduced,
            );
            let dy = motion::settle_offset(4.0, p, reduced);
            ui.column()
                .fill()
                .center()
                .opacity(p)
                .offset(0.0, dy)
                .children(|ui| {
                    ui.empty("选择一封邮件阅读");
                });
            return;
        };

        let mut action = None;
        let mut link = None;
        let move_targets: Vec<(FolderId, String, IconName)> = self
            .folders_of(message.account_id)
            .into_iter()
            .filter(|f| f.selectable && f.id != message.folder_id)
            .map(|f| (f.id, f.display_name().to_owned(), folder_icon(f)))
            .collect();

        let is_draft = message.flags.draft
            || self
                .folder_by_id(message.folder_id)
                .is_some_and(|f| f.role == FolderRole::Drafts);

        ui.column().fill().children(|ui| {
            ui.row().w_fill().px(16).py(8).gap(4).children(|ui| {
                let button = |ui: &mut Ui<'_>, text: &str, icon: IconName| {
                    ui.button(text).icon(icon).small().ghost().clicked()
                };
                if is_draft {
                    if ui
                        .button("继续编辑草稿")
                        .icon(IconName::Edit)
                        .small()
                        .primary()
                        .clicked()
                    {
                        action = Some(ReaderAction::EditDraft);
                    }
                } else {
                    if button(ui, "回复", IconName::ArrowLeft) {
                        action = Some(ReaderAction::Reply);
                    }
                    if button(ui, "全部回复", IconName::Users) {
                        action = Some(ReaderAction::ReplyAll);
                    }
                    if button(ui, "转发", IconName::ArrowRight) {
                        action = Some(ReaderAction::Forward);
                    }
                }
                ui.spacer();
                let view_label = if self.prefer_plain_text {
                    "网页视图"
                } else {
                    "纯文本视图"
                };
                if ui
                    .button(view_label)
                    .icon(IconName::FileText)
                    .small()
                    .ghost()
                    .icon_only()
                    .tooltip(if self.prefer_plain_text {
                        "切换回 HTML 富文本视图"
                    } else {
                        "切换为纯文本后备视图"
                    })
                    .clicked()
                {
                    action = Some(ReaderAction::TogglePlainText);
                }
                if ui
                    .button("复制全文")
                    .icon(IconName::Copy)
                    .small()
                    .ghost()
                    .icon_only()
                    .tooltip("复制正文纯文本")
                    .clicked()
                {
                    action = Some(ReaderAction::CopyBody);
                }
                if !move_targets.is_empty() {
                    let trigger = ui
                        .button("移动")
                        .icon(IconName::Folder)
                        .small()
                        .ghost()
                        .response();
                    ui.dropdown_menu(&trigger).children(|ui| {
                        for (fid, name, icon) in &move_targets {
                            if ui.menu_item(name).icon(*icon).clicked() {
                                action = Some(ReaderAction::MoveTo(*fid));
                            }
                        }
                    });
                }
                if button(ui, "标为未读", IconName::Mail) {
                    action = Some(ReaderAction::MarkUnread);
                }
                let star = if message.flags.flagged {
                    "取消星标"
                } else {
                    "星标"
                };
                if button(ui, star, IconName::Star) {
                    action = Some(ReaderAction::ToggleFlag);
                }
                if button(ui, "删除", IconName::Trash) {
                    action = Some(ReaderAction::Delete);
                }
            });
            ui.separator();

            // 切换邮件时，整个阅读内容作为一个容器做 200ms 轻柔落位（起始透明度 0.15 避免快速连切闪白）。
            let enter = motion::enter_on_change(
                ui,
                "reader-message",
                message.id,
                0.15,
                motion::standard(),
                reduced,
            );
            let dy = motion::settle_offset(6.0, enter, reduced);

            // 滚动区自己不进命中列表，Response::rect() 恒为空；外面包一层可响应的容器，
            // 用它上一帧的矩形当作视口（正文按需渲染的可见范围、翻页的页高都靠它）。
            let (scroll, viewport) = ui.column().fill().children_with_response(|ui| {
                let (_, scroll) = ui.scroll().fill().children_with_response(|ui| {
                    ui.column()
                        .w_fill()
                        .opacity(enter)
                        .offset(0.0, dy)
                        .children(|ui| {
                            self.reader_header(ui, &message);
                            link = self.reader_body(ui, &message);
                        });
                });
                scroll
            });
            self.reader_viewport = Some(viewport.rect());

            if self.reset_reader_scroll {
                self.reset_reader_scroll = false;
                ui.set_scroll_offset(&scroll, 0.0);
            }

            // PageDown / PageUp 翻阅正文（键盘操作零延迟，和浏览器一样每页留出八分之一的上一屏）。
            let page = viewport.rect().h * 0.875;
            let offset = ui.scroll_offset(&scroll);
            if ui.action(Command::PageDown) {
                ui.set_scroll_offset(&scroll, offset + page);
            }
            if ui.action(Command::PageUp) {
                ui.set_scroll_offset(&scroll, (offset - page).max(0.0));
            }
        });

        if let Some(href) = link {
            self.follow_link(ui, &href);
        }
        match action {
            Some(ReaderAction::EditDraft) => match self.store.load_draft(message.id) {
                Ok(Some(saved)) => {
                    self.open_compose(ui, ComposeState::from_saved_draft(saved));
                }
                Ok(None) => {
                    ui.toast("未找到该草稿内容").warning();
                }
                Err(err) => {
                    ui.toast(format!("读取草稿失败：{err}")).danger();
                }
            },
            Some(ReaderAction::Reply) => {
                let full_text = self.current_plain_text(&message);
                let (self_email, sig) = self.account_email_and_signature(message.account_id);
                self.open_compose(
                    ui,
                    reply_draft(&message, &full_text, &self_email, &sig, false),
                );
            }
            Some(ReaderAction::ReplyAll) => {
                let full_text = self.current_plain_text(&message);
                let (self_email, sig) = self.account_email_and_signature(message.account_id);
                self.open_compose(
                    ui,
                    reply_draft(&message, &full_text, &self_email, &sig, true),
                );
            }
            Some(ReaderAction::Forward) => {
                let full_text = self.current_plain_text(&message);
                let (_, sig) = self.account_email_and_signature(message.account_id);
                let attachments = self.forwardable_attachments(message.id);
                self.open_compose(ui, forward_draft(&message, &full_text, &sig, attachments));
            }
            Some(ReaderAction::TogglePlainText) => {
                self.prefer_plain_text = !self.prefer_plain_text;
                self.body_rect = None;
            }
            Some(ReaderAction::CopyBody) => {
                let text = self
                    .body
                    .as_ref()
                    .map(BodyView::plain_text)
                    .unwrap_or_else(|| message.preview.clone());
                if text.trim().is_empty() {
                    ui.toast("当前邮件没有可复制的正文内容");
                } else {
                    ui.copy_text(&text);
                    ui.toast("已复制正文到剪贴板").success();
                }
            }
            Some(ReaderAction::MoveTo(dest_id)) => {
                let dest_name = self
                    .folder_by_id(dest_id)
                    .map(|f| f.display_name().to_owned())
                    .unwrap_or_else(|| "目标文件夹".into());
                self.move_message(message.id, dest_id);
                ui.toast(format!("已移动到 {dest_name}"));
            }
            Some(ReaderAction::ToggleFlag) => {
                match self.store.toggle_flagged(message.id) {
                    Ok(flagged) => {
                        if !self.demo_mode
                            && let Some(engine) = &self.sync_engine
                        {
                            engine.set_flagged(
                                message.account_id,
                                message.folder_id,
                                message.uid,
                                flagged,
                            );
                        }
                    }
                    Err(e) => log::warn!("切换星标失败：{e}"),
                }
                self.reload_list();
            }
            Some(ReaderAction::MarkUnread) => {
                if let Err(e) = self.store.set_seen(message.id, false) {
                    log::warn!("标为未读失败：{e}");
                }
                if !self.demo_mode
                    && let Some(engine) = &self.sync_engine
                {
                    engine.set_seen(message.account_id, message.folder_id, message.uid, false);
                }
                self.selected = None;
                self.body = None;
                self.refresh_snapshot();
                self.reload_list();
            }
            Some(ReaderAction::Delete) => self.delete(message.id),
            None => {}
        }
    }

    fn reader_header(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        let attachments: Vec<_> = self
            .store
            .body(message.id)
            .ok()
            .flatten()
            .map(|b| b.attachments)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| !a.inline || a.content_id.is_none())
            .collect();
        let mut save_one: Option<(usize, String)> = None;
        let mut save_all = false;
        ui.column()
            .w_fill()
            .px(20)
            .pt(16)
            .pb(12)
            .gap(10)
            .children(|ui| {
                ui.heading(if message.subject.is_empty() {
                    "（无主题）"
                } else {
                    &message.subject
                });
                ui.row().w_fill().gap(10).items_start().children(|ui| {
                    let from = message.from.clone().unwrap_or_default();
                    ui.avatar(from.short());
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.text(from.short()).font_bold();
                            ui.text(format_args!("<{}>", from.email))
                                .muted()
                                .text_sm()
                                .truncate();
                            ui.spacer();
                            ui.text(format::full_date(message.date)).muted().text_sm();
                        });
                        let to: Vec<String> = message.to.iter().map(ToString::to_string).collect();
                        ui.text(format_args!("收件人：{}", to.join("，")))
                            .muted()
                            .text_sm()
                            .truncate();
                        if !message.cc.is_empty() {
                            let cc: Vec<String> =
                                message.cc.iter().map(ToString::to_string).collect();
                            ui.text(format_args!("抄送：{}", cc.join("，")))
                                .muted()
                                .text_sm()
                                .truncate();
                        }
                    });
                });
                if !attachments.is_empty() {
                    ui.flow().w_fill().gap(8).children(|ui| {
                        for a in &attachments {
                            ui.key(a.index, |ui| {
                                let label = format!("{}（{}）", a.filename, format::size(a.size));
                                if ui
                                    .button(label)
                                    .icon(IconName::Paperclip)
                                    .small()
                                    .outline()
                                    .tooltip("点击另存为附件")
                                    .clicked()
                                {
                                    save_one = Some((a.index, a.filename.clone()));
                                }
                            });
                        }
                        if attachments.len() > 1
                            && ui
                                .button("全部保存")
                                .icon(IconName::Download)
                                .small()
                                .ghost()
                                .clicked()
                        {
                            save_all = true;
                        }
                    });
                }
            });
        if let Some((idx, filename)) = save_one {
            let safe = sanitize_filename(&filename);
            self.pending_save_attachment = Some((message.id, idx, safe.clone()));
            let dialog = FileDialog::save_file().title("保存附件").file_name(safe);
            ui.show_file_dialog(SAVE_ATTACHMENT_DIALOG, dialog);
        } else if save_all {
            self.pending_save_all = Some(message.id);
            let dialog = FileDialog::open_folder().title("选择附件保存目录");
            ui.show_file_dialog(SAVE_ALL_ATTACHMENTS_DIALOG, dialog);
        }
    }

    /// 正文。返回本帧被点击的链接。
    fn reader_body(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) -> Option<String> {
        let has_cached_body = self.demo_mode || self.store.has_body(message.id).unwrap_or(false);
        if !has_cached_body {
            let mut retry = false;
            ui.column()
                .w_fill()
                .px(20)
                .py(28)
                .gap(10)
                .items_center()
                .children(|ui| {
                    if self.loading_bodies.contains(&message.id) {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.spinner();
                            ui.text("正在从服务器下载正文…").muted();
                        });
                    } else if let Some(err) = self.body_errors.get(&message.id) {
                        ui.alert(format!("正文下载失败：{err}")).danger();
                        if ui
                            .button("重试下载")
                            .icon(IconName::Refresh)
                            .outline()
                            .clicked()
                        {
                            retry = true;
                        }
                    } else {
                        ui.text("该邮件正文尚未缓存到本地").muted();
                        if ui
                            .button("下载正文")
                            .icon(IconName::Refresh)
                            .outline()
                            .clicked()
                        {
                            retry = true;
                        }
                    }
                });
            if retry && let Some(engine) = &self.sync_engine {
                self.body_errors.remove(&message.id);
                self.loading_bodies.insert(message.id);
                engine.fetch_body(
                    message.account_id,
                    message.folder_id,
                    message.id,
                    message.uid,
                );
            }
            return None;
        }

        let width = ui.available_width().max(200.0);
        let scale = ui.scale_factor();
        let sender_email = message
            .from
            .as_ref()
            .map(|a| a.email.trim().to_owned())
            .unwrap_or_default();
        let sender_trusted = !sender_email.is_empty()
            && self.store.is_sender_trusted(&sender_email).unwrap_or(false);
        let allow_remote = sender_trusted || self.allowed_remote_messages.contains(&message.id);

        if self
            .body
            .as_ref()
            .is_none_or(|b| b.message != message.id || b.allow_remote() != allow_remote)
        {
            let body = self
                .store
                .body(message.id)
                .ok()
                .flatten()
                .unwrap_or_default();
            let inline = self.store.inline_resources(message.id).unwrap_or_default();
            let remote_loader = if allow_remote {
                self.ensure_remote_loader()
            } else {
                None
            };
            let waker = self.waker.clone().or_else(|| Some(ui.waker()));
            self.body = Some(BodyView::new(
                message.id,
                &body,
                &inline,
                remote_loader,
                waker,
                width,
                scale,
            ));
            self.body_rect = None;
        }
        let body = self.body.as_mut().expect("刚建好");
        body.poll_remote();
        body.layout(width, scale);

        let use_fallback = self.prefer_plain_text || body.is_blitz_failed();
        if !use_fallback {
            // 上一帧的位置算出可见范围；第一帧还没有位置，先渲染一屏。
            let (top, bottom) = match (self.reader_viewport, self.body_rect) {
                (Some(viewport), Some(area)) => {
                    (viewport.y - area.y, viewport.y + viewport.h - area.y)
                }
                _ => (0.0, ui.window_size().1),
            };
            body.ensure_visible(top, bottom);
        }

        // 正文加载完成或 HTML/纯文本模式切换时平滑淡入落位（200ms，可随时打断）。
        let reveal = motion::enter_on_change(
            ui,
            "reader-body-ready",
            (message.id, use_fallback, allow_remote),
            0.2,
            motion::standard(),
            self.reduced_motion,
        );
        let dy = motion::settle_offset(4.0, reveal, self.reduced_motion);

        let blocked = body.blocked_remote();
        let has_remote_images = body.has_remote_images();
        let blitz_failed = body.is_blitz_failed();
        let shrunk = !use_fallback && body.is_shrunk();
        let fit_pct = (body.fit_scale() * 100.0).round() as u32;
        let height = body.height();
        let revision = body.revision();

        let mut allow_once = false;
        let mut trust_sender = false;
        let mut untrust_sender = false;
        let mut fallback_link: Option<String> = None;

        let area = ui
            .column()
            .w_fill()
            .opacity(reveal)
            .offset(0.0, dy)
            .children(|ui| {
                let theme = ui.theme();
                if !use_fallback && !allow_remote && blocked > 0 {
                    ui.row().w_fill().px(20).pb(8).children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(8)
                            .gap(8)
                            .items_center()
                            .bg(theme.warning.alpha(0.10))
                            .border(1, theme.warning.alpha(0.32))
                            .rounded_md()
                            .children(|ui| {
                                ui.icon(IconName::Shield).text_color(theme.warning);
                                ui.text(format_args!("已拦截 {blocked} 张远程图片，保护你的隐私"))
                                    .text_sm();
                                ui.spacer();
                                if ui
                                    .button("显示远程图片")
                                    .icon(IconName::Image)
                                    .small()
                                    .outline()
                                    .clicked()
                                {
                                    allow_once = true;
                                }
                                if !sender_email.is_empty()
                                    && ui
                                        .button("始终信任此发件人")
                                        .icon(IconName::ShieldCheck)
                                        .small()
                                        .ghost()
                                        .clicked()
                                {
                                    trust_sender = true;
                                }
                            });
                    });
                } else if !use_fallback && sender_trusted && has_remote_images {
                    ui.row().w_fill().px(20).pb(6).children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(10)
                            .py(5)
                            .gap(6)
                            .items_center()
                            .bg(theme.muted)
                            .rounded_sm()
                            .children(|ui| {
                                ui.icon(IconName::ShieldCheck).text_color(theme.success);
                                ui.text(format_args!(
                                    "已按信任列表自动显示来自 {sender_email} 的远程图片"
                                ))
                                .text_sm()
                                .muted()
                                .truncate();
                                ui.spacer();
                                if ui.button("取消信任").small().link().clicked() {
                                    untrust_sender = true;
                                }
                            });
                    });
                }

                if shrunk {
                    ui.row()
                        .w_fill()
                        .px(20)
                        .pb(6)
                        .gap(6)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::ZoomOut)
                                .text_color(theme.muted_foreground);
                            ui.text(format_args!("已按 {fit_pct}% 自动缩放以适应当前阅读区宽度"))
                                .text_sm()
                                .muted();
                        });
                }

                if use_fallback {
                    if blitz_failed {
                        ui.row().w_fill().px(20).pb(6).children(|ui| {
                            ui.alert("HTML 引擎未能渲染此邮件，已自动切换为安全纯文本视图")
                                .warning();
                        });
                    }
                    let doc = self.body.as_ref().expect("刚建好").fallback_doc();
                    fallback_link = render_fallback_body(ui, doc);
                    None
                } else {
                    // 宽度用 FILL 跟随容器，而不是把量到的宽度写死：写死的宽度会反过来撑住滚动内容，
                    // 量出来的永远是首帧的窗口宽度（阅读区比它窄时右侧内容被裁掉，也再缩不回去）。
                    Some(
                        ui.custom_area(BODY_TAG, Sizing::FILL, height)
                            .revision(revision)
                            .response(),
                    )
                }
            });

        if allow_once {
            self.allowed_remote_messages.insert(message.id);
            self.body = None;
            self.body_rect = None;
            ui.toast("正在加载远程图片…");
        } else if trust_sender && !sender_email.is_empty() {
            if let Err(err) = self.store.set_sender_trusted(&sender_email, true) {
                ui.toast(format!("保存信任发件人失败：{err}")).danger();
            } else {
                self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
                self.body = None;
                self.body_rect = None;
                ui.toast(format!("已信任 {sender_email}，今后将自动显示其远程图片"))
                    .success();
            }
        } else if untrust_sender && !sender_email.is_empty() {
            if let Err(err) = self.store.set_sender_trusted(&sender_email, false) {
                ui.toast(format!("取消信任失败：{err}")).danger();
            } else {
                self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
                self.allowed_remote_messages.remove(&message.id);
                self.body = None;
                self.body_rect = None;
                ui.toast(format!("已取消信任 {sender_email}"));
            }
        }

        if let Some(href) = fallback_link {
            return Some(href);
        }

        if let Some(area) = area {
            self.body_rect = Some(area.rect());
            if area.clicked()
                && let Some((x, y)) = ui.input().pointer
            {
                let rect = area.rect();
                if let Some(body) = &self.body {
                    return body.link_at(x - rect.x, y - rect.y);
                }
            }
        } else {
            self.body_rect = None;
        }
        None
    }

    fn follow_link(&mut self, ui: &mut Ui<'_>, href: &str) {
        if let Some(address) = href.strip_prefix("mailto:") {
            let to = address.split('?').next().unwrap_or_default().to_owned();
            let mut draft = self.new_draft();
            draft.to = to;
            self.open_compose(ui, draft);
            return;
        }
        if let Err(error) = platform::open_url(href) {
            ui.toast(error);
        }
    }

    fn move_message(&mut self, id: MessageId, dest_folder: FolderId) {
        let info = self.message_by_id(id);
        let next = self.next_after_removal(id);
        if let Err(e) = self.store.move_message(id, dest_folder) {
            log::warn!("移动邮件失败：{e}");
        }
        if !self.demo_mode
            && let Some(msg) = info
            && let Some(engine) = &self.sync_engine
        {
            engine.move_message(msg.account_id, msg.folder_id, dest_folder, msg.uid);
        }
        self.finish_removal(next);
    }

    fn delete(&mut self, id: MessageId) {
        let info = self.message_by_id(id);
        let next = self.next_after_removal(id);
        if let Err(e) = self.store.delete_message(id) {
            log::warn!("删除邮件失败：{e}");
        }
        if !self.demo_mode
            && let Some(msg) = info
            && let Some(engine) = &self.sync_engine
        {
            engine.delete_message(msg.account_id, msg.folder_id, msg.uid);
        }
        self.finish_removal(next);
    }

    fn next_after_removal(&self, id: MessageId) -> Option<MessageId> {
        (self.list.iter().position(|m| m.id == id))
            .and_then(|i| {
                self.list
                    .get(i + 1)
                    .or_else(|| i.checked_sub(1).and_then(|j| self.list.get(j)))
            })
            .map(|m| m.id)
    }

    fn finish_removal(&mut self, next: Option<MessageId>) {
        self.refresh_snapshot();
        self.reload_list();
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        if let Some(next) = next.filter(|n| self.list.iter().any(|m| m.id == *n)) {
            self.select_message(next);
        }
    }

    fn current_plain_text(&self, message: &MessageSummary) -> String {
        let text = self
            .body
            .as_ref()
            .filter(|b| b.message == message.id)
            .map(BodyView::plain_text)
            .unwrap_or_default();
        if !text.trim().is_empty() {
            return text;
        }
        message.preview.clone()
    }

    fn account_email_and_signature(&self, account_id: AccountId) -> (String, String) {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| (a.email.clone(), a.signature.clone()))
            .unwrap_or_default()
    }

    fn forwardable_attachments(&self, message_id: MessageId) -> Vec<OutgoingAttachment> {
        let metas = self
            .store
            .body(message_id)
            .ok()
            .flatten()
            .map(|b| b.attachments)
            .unwrap_or_default();
        let mut out = Vec::new();
        for meta in metas
            .into_iter()
            .filter(|a| !a.inline || a.content_id.is_none())
        {
            if let Ok(Some(data)) = self.store.attachment_data(message_id, meta.index) {
                out.push(OutgoingAttachment {
                    filename: data.filename,
                    mime_type: data.mime_type,
                    data: data.data,
                });
            }
        }
        out
    }

    fn new_draft(&self) -> ComposeState {
        let current_account = self
            .folder
            .and_then(|fid| self.folder_by_id(fid))
            .map(|f| f.account_id)
            .or_else(|| self.accounts.first().map(|a| a.id));
        let body = current_account
            .and_then(|id| self.accounts.iter().find(|a| a.id == id))
            .map(|a| a.signature.trim())
            .filter(|s| !s.is_empty())
            .map(|sig| format!("\n\n{sig}"))
            .unwrap_or_default();
        let mut state = ComposeState::default();
        state.account_id = current_account;
        state.body = body;
        state
    }

    fn open_compose(&mut self, ui: &mut Ui<'_>, mut draft: ComposeState) {
        if draft.account_id.is_none() {
            draft.account_id = self.new_draft().account_id;
        }
        self.compose = draft;
        self.close_compose_requested = false;
        let options = Options::new("写邮件")
            .size(720, 600)
            .min_size(500, 380)
            .icon(icon::app_icon(64, false))
            .centered();
        ui.open_window(compose_window(), options);
    }

    fn finish_sent_mail(&mut self, outcome: SendOutcome, demo: bool) {
        if let Err(err) = self.store.record_sent_message(
            outcome.account_id,
            &outcome.outgoing,
            &outcome.message_id_hdr,
        ) {
            log::warn!("写入本地已发送失败：{err}");
        }
        if let Some(draft_id) = outcome.draft_id {
            let _ = self.store.delete_draft(draft_id);
            if self.selected == Some(draft_id) {
                self.selected = None;
                self.body = None;
                self.body_rect = None;
            }
        }
        if let Some(orig_id) = outcome.reply_to_message {
            let _ = self.store.set_answered(orig_id, true);
            if !demo
                && let Some(orig) = self.message_by_id(orig_id)
                && let Some(engine) = &self.sync_engine
            {
                engine.set_answered(orig.account_id, orig.folder_id, orig.uid, true);
            }
        }
        if !demo && let Some(engine) = &self.sync_engine {
            engine.append_sent(outcome.account_id, outcome.raw_rfc5322);
        }
        self.refresh_snapshot();
        self.reload_list();
        self.close_compose_requested = true;
        self.pending_main_toast = Some((
            if demo {
                "演示模式：邮件已保存到「已发送」".into()
            } else {
                "邮件已发送并保存到「已发送」".into()
            },
            true,
        ));
    }
}

// ---------------------------------------------------------------------------
// 写信窗口（高频入口：打开即直接聚焦收件人输入框，不做入场延迟）
// ---------------------------------------------------------------------------

impl MailApp {
    fn compose(&mut self, ui: &mut Ui<'_>) {
        ui.set_appearance(theme_to_appearance(self.settings.theme));
        if let Some(outcome) = self.compose.poll_send() {
            self.finish_sent_mail(outcome, false);
        }
        if self.close_compose_requested {
            self.close_compose_requested = false;
            ui.close_window();
            return;
        }

        let action = self
            .compose
            .show(ui, &self.accounts, self.demo_mode, self.reduced_motion);

        match action {
            ComposeAction::None => {}
            ComposeAction::SaveDraft => {
                let fallback = self.accounts.first().map_or(0, |a| a.id);
                if fallback == 0 {
                    self.compose.set_error("请先添加邮箱账户再保存草稿");
                    return;
                }
                let saved = self.compose.to_saved_draft(fallback);
                match self.store.save_draft(&saved) {
                    Ok(id) => {
                        self.compose.draft_id = Some(id);
                        self.compose.clear_error();
                        self.refresh_snapshot();
                        self.reload_list();
                        ui.toast("草稿已保存到「草稿箱」").success();
                    }
                    Err(err) => {
                        self.compose.set_error(format!("保存草稿失败：{err}"));
                    }
                }
            }
            ComposeAction::DiscardDraft => {
                if let Some(id) = self.compose.draft_id.take() {
                    let _ = self.store.delete_draft(id);
                    if self.selected == Some(id) {
                        self.selected = None;
                        self.body = None;
                        self.body_rect = None;
                    }
                    self.refresh_snapshot();
                    self.reload_list();
                    self.pending_main_toast = Some(("草稿已丢弃".into(), false));
                }
                ui.close_window();
            }
            ComposeAction::Send {
                account_id,
                outgoing,
            } => {
                let outgoing = *outgoing;
                if self.demo_mode {
                    match build_mime_message(&outgoing) {
                        Ok(receipt) => {
                            let outcome = SendOutcome {
                                account_id,
                                outgoing,
                                message_id_hdr: receipt.message_id,
                                raw_rfc5322: receipt.raw_rfc5322,
                                draft_id: self.compose.draft_id,
                                reply_to_message: self.compose.reply_to_message,
                            };
                            self.finish_sent_mail(outcome, true);
                            self.close_compose_requested = false;
                            ui.close_window();
                        }
                        Err(err) => self.compose.set_error(format!("构造邮件失败：{err}")),
                    }
                    return;
                }

                let Some(account) = self.accounts.iter().find(|a| a.id == account_id).cloned()
                else {
                    self.compose.set_error("未找到所选发件账户");
                    return;
                };
                // 若后台同步线程刚刷新过 OAuth2 令牌，先从磁盘 vault.bin 读最新凭据，避免用旧令牌发信。
                let cred = if !self.demo_mode {
                    if let Ok(fresh) = Vault::open(self.data_dir.join("vault.bin")) {
                        self.vault = fresh;
                    }
                    self.vault.get(account.id).cloned()
                } else {
                    self.vault.get(account.id).cloned()
                };
                let Some(credential) = cred else {
                    self.compose
                        .set_error("未找到该账户的发信凭据，请重新添加账户");
                    return;
                };
                let data_dir = (!self.demo_mode).then(|| self.data_dir.clone());
                let waker = self.waker.clone().unwrap_or_else(|| ui.waker());
                self.compose
                    .start_smtp_send(account, credential, data_dir, outgoing, waker);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 小部件与辅助函数
// ---------------------------------------------------------------------------

/// 邮件列表的一行。
///
/// 做成 [`Widget`](cpui::Widget) 是为了给整行无障碍角色与名称：读屏能读出整封邮件的摘要，
/// 辅助技术（以及隐藏桌面里的 UI Automation 测试）也能直接“点”它。
/// 动效：选中/悬停/按压平滑混色、左侧 3px 选中竖条展开、未读圆点与星标柔和过渡（均 ≤ 160ms，可随时中断）。
struct MessageRow<'m> {
    message: &'m MessageSummary,
    selected: bool,
    reduced_motion: bool,
}

impl cpui::Widget for MessageRow<'_> {
    fn show(self, ui: &mut Ui<'_>) -> cpui::Response {
        let t = ui.theme();
        let id = self.message.id;

        let sel = ui.animate_with(
            ("row-sel", id),
            if self.selected { 1.0 } else { 0.0 },
            motion::fast(),
        );
        let was_hovered = ui.local(("row-hov-flag", id), || false);
        let was_pressed = ui.local(("row-prs-flag", id), || false);
        let hov = ui.animate_with(
            ("row-hov", id),
            if was_hovered { 1.0 } else { 0.0 },
            motion::fast(),
        );
        let prs = ui.animate_with(
            ("row-prs", id),
            if was_pressed { 1.0 } else { 0.0 },
            motion::press(),
        );

        let bg = t
            .background
            .mix(t.muted, hov)
            .mix(t.secondary, sel)
            .mix(t.foreground, prs * 0.035);

        let (_, response) = ui
            .row()
            .w_fill()
            .h_fill()
            .pl(4)
            .pr(12)
            .py(8)
            .gap(6)
            .items_start()
            .bg(bg)
            .children_with_response(|ui| {
                // 左侧 3px 圆角选中指示条：在独立 canvas 中绘制，不触发布局抖动。
                let accent = t.accent;
                let reduced = self.reduced_motion;
                ui.canvas(3, 64).paint(|p| {
                    if sel > 0.01 {
                        let bar_h = if reduced { 44.0 } else { 14.0 + 30.0 * sel };
                        let y = (64.0 - bar_h) * 0.5;
                        p.rounded(Rect::new(0.0, y, 3.0, bar_h), 1.5, accent.alpha(sel));
                    }
                });
                message_row(ui, self.message, reduced);
            });

        ui.local_mut(
            ("row-hov-flag", id),
            || false,
            |v| {
                *v = response.hovered();
            },
        );
        ui.local_mut(
            ("row-prs-flag", id),
            || false,
            |v| {
                *v = response.pressed();
            },
        );
        response
    }
}

/// 邮件行给辅助技术的名称：“未读，发件人，主题，时间”。
fn row_label(m: &MessageSummary) -> String {
    let from = m.from.as_ref().map_or("（无发件人）", |a| a.short());
    let subject = if m.subject.is_empty() {
        "（无主题）"
    } else {
        &m.subject
    };
    let unread = if m.flags.seen { "" } else { "未读，" };
    format!("{unread}{from}，{subject}，{}", format::list_date(m.date))
}

/// 邮件行的内容：未读圆点 | 发件人、时间 / 主题 / 预览。
fn message_row(ui: &mut Ui<'_>, m: &MessageSummary, reduced_motion: bool) {
    let unread = !m.flags.seen;
    let theme = ui.theme();
    let accent = theme.accent;
    let unread_t = ui.animate_with(
        ("row-unread", m.id),
        if unread { 1.0 } else { 0.0 },
        motion::fast(),
    );
    let star_t = ui.animate_with(
        ("row-star", m.id),
        if m.flags.flagged { 1.0 } else { 0.0 },
        motion::fast(),
    );

    ui.column().w(8).pt(7).children(|ui| {
        if unread_t > 0.01 {
            ui.canvas(8, 8).paint(|p| {
                let r = if reduced_motion { 4.0 } else { 4.0 * unread_t };
                let d = r * 2.0;
                let o = 4.0 - r;
                p.rounded(Rect::new(o, o, d, d), r, accent.alpha(unread_t));
            });
        }
    });
    ui.column().w_fill().gap(3).children(|ui| {
        ui.row().w_fill().gap(6).children(|ui| {
            let from = m.from.as_ref().map_or("（无发件人）", |a| a.short());
            ui.text(from).truncate().when(unread, |t| t.font_bold());
            ui.spacer();
            if m.has_attachments {
                ui.icon(IconName::Paperclip)
                    .text_color(theme.muted_foreground);
            }
            if star_t > 0.01 {
                ui.icon(IconName::Star)
                    .text_color(Color::hex(0xf59e0b).alpha(star_t));
            }
            ui.text(format::list_date(m.date)).text_sm().muted();
        });
        let subject = if m.subject.is_empty() {
            "（无主题）"
        } else {
            &m.subject
        };
        ui.text(subject).truncate().when(unread, |t| t.font_bold());
        ui.text(&m.preview).text_sm().muted().truncate();
    });
}

/// 侧栏账户标题右侧的同步状态指示点（绿 = IDLE 在线，蓝 = 同步中，红 = 同步异常）。
///
/// 仅在状态切换时做 160ms 平滑色值过渡，稳态 0% CPU（不做持续呼吸闪烁）。
fn account_status_dot(ui: &mut Ui<'_>, account_id: AccountId, state: &AccountSyncState) {
    let (target_ok, target_sync, target_err, tip) = match state {
        AccountSyncState::Idle => (0.0, 0.0, 0.0, String::new()),
        AccountSyncState::Listening => (1.0, 0.0, 0.0, "实时推送已连接（IMAP IDLE）".to_owned()),
        AccountSyncState::Syncing(msg) => (0.0, 1.0, 0.0, msg.clone()),
        AccountSyncState::Error(msg) => (0.0, 0.0, 1.0, format!("同步异常：{msg}")),
    };
    let ok = ui.animate_with(("sync-dot-ok", account_id), target_ok, motion::fast());
    let sync = ui.animate_with(("sync-dot-sync", account_id), target_sync, motion::fast());
    let err = ui.animate_with(("sync-dot-err", account_id), target_err, motion::fast());
    let alpha = (ok + sync + err).clamp(0.0, 1.0);
    if alpha < 0.01 {
        return;
    }

    let t = ui.theme();
    // 按当前权重在 success / accent / danger 间平滑混色。
    let color = Color {
        r: (t.success.r * ok + t.accent.r * sync + t.danger.r * err) / alpha,
        g: (t.success.g * ok + t.accent.g * sync + t.danger.g * err) / alpha,
        b: (t.success.b * ok + t.accent.b * sync + t.danger.b * err) / alpha,
        a: alpha,
    };

    let dot = ui.canvas(10, 10).aria_label(&tip).paint(|p| {
        p.rounded(Rect::new(1.5, 1.5, 7.0, 7.0), 3.5, color);
    });
    if !tip.is_empty() {
        ui.tooltip_with(&dot, tip);
    }
}

fn folder_icon(folder: &Folder) -> IconName {
    match folder.role {
        FolderRole::Inbox => IconName::Inbox,
        FolderRole::Sent => IconName::Send,
        FolderRole::Drafts => IconName::Edit,
        FolderRole::Trash => IconName::Trash,
        FolderRole::Junk => IconName::Ban,
        FolderRole::Archive => IconName::Archive,
        FolderRole::Flagged => IconName::Star,
        FolderRole::Other => IconName::Folder,
    }
}

/// 主题前加 `Re:` / `Fwd:`，已经带了同类前缀（含中文客户端的“回复：”“转发：”）就不重复加。
fn prefixed(subject: &str, prefix: &str, known: &[&str]) -> String {
    let lower = subject.trim_start().to_lowercase();
    if known.iter().any(|p| lower.starts_with(p)) {
        subject.to_owned()
    } else {
        format!("{prefix} {subject}")
    }
}

fn reply_subject(subject: &str) -> String {
    prefixed(
        subject,
        "Re:",
        &["re:", "回复：", "回复:", "答复：", "答复:"],
    )
}

fn forward_subject(subject: &str) -> String {
    prefixed(subject, "Fwd:", &["fw:", "fwd:", "转发：", "转发:"])
}

fn reply_draft(
    message: &MessageSummary,
    full_text: &str,
    self_email: &str,
    signature: &str,
    all: bool,
) -> ComposeState {
    let to_list: Vec<String> = message.from.iter().map(|a| a.email.clone()).collect();
    let self_lower = self_email.trim().to_ascii_lowercase();
    let mut seen: HashSet<String> = to_list
        .iter()
        .map(|e| e.trim().to_ascii_lowercase())
        .collect();
    if !self_lower.is_empty() {
        seen.insert(self_lower);
    }

    let mut cc_list = Vec::new();
    if all {
        for addr in message.to.iter().chain(&message.cc) {
            let lower = addr.email.trim().to_ascii_lowercase();
            if !lower.is_empty() && seen.insert(lower) {
                cc_list.push(addr.email.clone());
            }
        }
    }

    let from = message
        .from
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let quoted: String = full_text.lines().map(|l| format!("> {l}\n")).collect();
    let sig_part = if signature.trim().is_empty() {
        String::new()
    } else {
        format!("\n\n{}", signature.trim())
    };
    let references = message.message_id.as_ref().map(|id| format!("<{id}>"));

    let mut state = ComposeState::default();
    state.account_id = Some(message.account_id);
    state.to = to_list.join(", ");
    state.cc = cc_list.join(", ");
    state.show_cc_bcc = !cc_list.is_empty();
    state.subject = reply_subject(&message.subject);
    state.body = format!(
        "{sig_part}\n\n在 {}，{} 写道：\n{quoted}",
        format::full_date(message.date),
        from,
    );
    state.in_reply_to = message.message_id.clone();
    state.references = references;
    state.reply_to_message = Some(message.id);
    state
}

fn forward_draft(
    message: &MessageSummary,
    text: &str,
    signature: &str,
    attachments: Vec<OutgoingAttachment>,
) -> ComposeState {
    let from = message
        .from
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let quoted: String = text.lines().map(|l| format!("> {l}\n")).collect();
    let sig_part = if signature.trim().is_empty() {
        String::new()
    } else {
        format!("\n\n{}", signature.trim())
    };
    let mut state = ComposeState::default();
    state.account_id = Some(message.account_id);
    state.subject = forward_subject(&message.subject);
    state.body = format!(
        "{sig_part}\n\n---------- 转发的邮件 ----------\n发件人：{from}\n日期：{}\n主题：{}\n\n{quoted}",
        format::full_date(message.date),
        message.subject
    );
    state.attachments = attachments;
    state
}

fn effective_reduced_motion(pref: MotionPreference) -> bool {
    match pref {
        MotionPreference::System => platform::prefers_reduced_motion(),
        MotionPreference::Standard => false,
        MotionPreference::Reduced => true,
    }
}

fn theme_to_appearance(mode: ThemeMode) -> Appearance {
    match mode {
        ThemeMode::System => Appearance::System,
        ThemeMode::Light => Appearance::Light,
        ThemeMode::Dark => Appearance::Dark,
    }
}

/// 清理附件文件名里的路径穿越与 Windows 非法字符，确保写入安全。
fn sanitize_filename(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim()
        .trim_start_matches('.');
    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().to_owned();
    if cleaned.is_empty() {
        "attachment".to_owned()
    } else {
        cleaned
    }
}

/// 在目标目录下为附件分配不覆盖已有文件的路径（重名时依次加 ` (1)`、` (2)`）。
fn unique_path_in_dir(dir: &Path, filename: &str) -> PathBuf {
    let safe = sanitize_filename(filename);
    let candidate = dir.join(&safe);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(&safe)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&safe);
    let ext = Path::new(&safe).extension().and_then(|s| s.to_str());
    for i in 1..10_000 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({i}).{e}"),
            _ => format!("{stem} ({i})"),
        };
        let path = dir.join(name);
        if !path.exists() {
            return path;
        }
    }
    dir.join(safe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keymap_has_valid_unique_bindings() {
        use cpui::Action;

        let map = keymap();
        for &cmd in Command::all() {
            assert!(
                map.keys(cmd).next().is_some(),
                "command `{}` should have at least one valid shortcut",
                cmd.name()
            );
        }
    }

    #[test]
    fn sanitize_filename_strips_traversal_and_invalid_chars() {
        assert_eq!(sanitize_filename("../../evil:file?.pdf"), "evil_file_.pdf");
        assert_eq!(sanitize_filename(".."), "attachment");
        assert_eq!(sanitize_filename("电子发票-2026.pdf"), "电子发票-2026.pdf");
    }

    #[test]
    fn unique_path_avoids_overwriting_existing_files() {
        let dir = std::env::temp_dir().join(format!("mini-mail-save-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = unique_path_in_dir(&dir, "report.pdf");
        assert_eq!(first, dir.join("report.pdf"));
        std::fs::write(&first, b"1").unwrap();
        let second = unique_path_in_dir(&dir, "report.pdf");
        assert_eq!(second, dir.join("report (1).pdf"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
