//! 应用状态与界面。
//!
//! 进程用 `cpui::run_in_background` 启动：主窗口只是“打开的界面”，关掉后进程留在托盘里
//! 继续收信与提醒。窗口相关的缓存（正文的 Blitz 文档与像素块）在窗口关闭时释放。
//!
//! 数据源统一走 `mail_core::store::Store`（SQLite）+ `mail_core::vault::Vault`（AES-256-GCM + DPAPI）：
//! - 普通模式读写 `dirs::data_dir()/mini-mail`（可用 `MINI_MAIL_DATA_DIR` 覆盖）；
//! - `--demo` 参数或欢迎页“体验演示邮箱”使用内存 SQLite 与内存凭据，不碰磁盘上的真实数据。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::accesskit::Role;
use cpui::{
    App, AppControl, Appearance, Color, CursorIcon, FileDialog, FileDialogOutcome, FontWeight,
    Frame, IconName, Keymap, Options, Rect, Sizing, Ui, Waker, Window,
};
use cpui_desktop::{SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use mail_core::model::{
    Account, AccountId, AppSettings, Folder, FolderId, FolderRole, MessageId, MessageSummary,
    MotionPreference, ThemeMode,
};
use mail_core::remote_fetch::RemoteImageLoader;
use mail_core::search::{match_ranges, query_terms};
use mail_core::security::{
    InspectedLink, build_references_chain, inspect_link, is_dangerous_attachment_ext,
    sanitize_attachment_filename,
};
use mail_core::smtp::{OutgoingAttachment, build_mime_message};
use mail_core::store::{Store, default_data_dir};
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::vault::{Credential, Vault};
use mail_html::{Appearance as BodyAppearance, BodyScheme, LinkHit};

use crate::body::{BODY_TAG, BodyView, render_fallback_body};
use crate::compose::{ComposeAction, ComposeState, SendOutcome};
use crate::reauth::ReauthDialog;
use crate::settings::{SettingsAction, SettingsDialog};
use crate::wizard::{AccountWizard, WizardSubmission};
use crate::{demo, format, icon, motion, platform};

/// 单实例、托盘、通知共用的应用标识。
pub const APP_ID: &str = "io.github.dreamlonglll.minimail";

/// 三栏顶部标题栏的统一高度：侧栏、邮件列表、阅读区的首行底边对齐成一条线。
const PANE_HEADER_H: f32 = 52.0;
/// 邮件列表行高（含行与行之间 2px 的留白）。
const MESSAGE_ROW_H: f32 = 84.0;
/// 阅读区宽度低于它时，工具栏的回复 / 转发也收成纯图标，避免按钮挤出可视范围。
const READER_COMPACT_W: f32 = 560.0;
/// 三栏的最小宽度：窗口变窄时按“列表 → 侧栏”的顺序让出空间，阅读区至少保留 READER_MIN_W。
const SIDEBAR_MIN_W: f32 = 196.0;
const LIST_MIN_W: f32 = 300.0;
const READER_MIN_W: f32 = 360.0;
/// 阅读区正文（Blitz 区域）左右留白；Blitz 自带 16px 页边距，合起来与标题区的 24px 左缘对齐。
const BODY_GUTTER: f32 = 8.0;
/// 白底正文“信纸”的圆角半径。
const BODY_RADIUS: f32 = 8.0;

const DELETE_ACCOUNT_DIALOG: &str = "delete-account";
const SAVE_ATTACHMENT_DIALOG: &str = "save-attachment";
const SAVE_ALL_ATTACHMENTS_DIALOG: &str = "save-all-attachments";
const DANGEROUS_ATTACHMENT_DIALOG: &str = "confirm-dangerous-attachment";
const CONFIRM_LINK_DIALOG: &str = "confirm-suspicious-link";

#[derive(Clone, Debug)]
struct StorageErrorInfo {
    data_dir: PathBuf,
    db_path: PathBuf,
    error: String,
}

#[derive(Clone, Debug)]
enum PendingDangerousSave {
    Single {
        message_id: MessageId,
        index: usize,
        safe_name: String,
    },
    All {
        message_id: MessageId,
        dangerous_names: Vec<String>,
    },
}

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
    /// 深色主题下在“深色呈现”与“邮件原样”之间切换。
    ToggleOriginalColors,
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
    storage_error: Option<StorageErrorInfo>,
    vault_error: Option<String>,
    store: Store,
    vault: Vault,
    sync_engine: Option<SyncEngine>,
    account_states: HashMap<AccountId, AccountSyncState>,
    loading_bodies: HashSet<MessageId>,
    body_errors: HashMap<MessageId, String>,
    loading_older: HashSet<FolderId>,
    folder_has_more: HashMap<FolderId, bool>,
    searching_remote: bool,
    remote_search_hits: Option<(FolderId, String, Vec<MessageId>)>,

    /// 内存快照：界面按帧直接读，变更时从 `store` 同步刷新，避免 60fps 动效期间碰磁盘。
    accounts: Vec<Account>,
    folders: Vec<Folder>,
    /// 当前文件夹（或全局 FTS5 搜索）的邮件摘要，新的在前。
    list: Vec<MessageSummary>,
    /// 搜索结果里关键词只出现在正文中的邮件 → 正文命中处的片段（列表预览行显示它）。
    search_snippets: HashMap<MessageId, String>,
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
    /// 深色主题下用户选择按邮件原样（白纸）显示的邮件。
    original_colors_messages: HashSet<MessageId>,
    /// 等待系统保存对话框确认的单个附件 `(message_id, attachment_index, filename)`。
    pending_save_attachment: Option<(MessageId, usize, String)>,
    /// 等待系统目录选择对话框确认的“保存全部附件”邮件 id。
    pending_save_all: Option<MessageId>,
    /// 危险扩展名附件保存前的二次确认。
    pending_dangerous_attachment: Option<PendingDangerousSave>,
    /// 可疑钓鱼链接打开前的二次确认。
    pending_confirm_link: Option<InspectedLink>,
    /// 鼠标当前悬停在正文链接上的规范化信息（用于在阅读区底部预览真实域名与地址）。
    hovered_link: Option<InspectedLink>,
    /// 上一帧阅读区滚动视口与正文区域在窗口里的位置，用来算该渲染哪几块。
    reader_viewport: Option<Rect>,
    body_rect: Option<Rect>,
    /// 阅读区底色：绘制正文时用它修圆白底“信纸”的四角（深色主题下才看得出来）。
    reader_background: Color,

    wizard: AccountWizard,
    reauth_dialog: ReauthDialog,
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
        let backend = if demo_mode {
            let store = demo::store().expect("初始化内存演示库失败");
            BackendInit {
                store,
                vault: Vault::in_memory(),
                demo_mode: true,
                storage_error: None,
                vault_error: None,
            }
        } else {
            open_real_backend(&data_dir)
        };

        let settings = backend.store.load_settings().unwrap_or_default();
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
            demo_mode: backend.demo_mode,
            storage_error: backend.storage_error,
            vault_error: backend.vault_error,
            store: backend.store,
            vault: backend.vault,
            sync_engine: None,
            account_states: HashMap::new(),
            loading_bodies: HashSet::new(),
            body_errors: HashMap::new(),
            loading_older: HashSet::new(),
            folder_has_more: HashMap::new(),
            searching_remote: false,
            remote_search_hits: None,
            accounts: Vec::new(),
            folders: Vec::new(),
            list: Vec::new(),
            search_snippets: HashMap::new(),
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
            original_colors_messages: HashSet::new(),
            pending_save_attachment: None,
            pending_save_all: None,
            pending_dangerous_attachment: None,
            pending_confirm_link: None,
            hovered_link: None,
            reader_viewport: None,
            body_rect: None,
            reader_background: Color::hex(0xffffff),
            wizard: AccountWizard::default(),
            reauth_dialog: ReauthDialog::default(),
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
        self.search_snippets.clear();
        let scope = if self.search_all_folders {
            Some(None)
        } else {
            self.folder.map(Some)
        };
        if let Some(scope) = scope
            && !self.query.trim().is_empty()
        {
            let hits = self
                .store
                .search_hits(scope, &self.query)
                .unwrap_or_else(|e| {
                    log::error!("搜索邮件失败：{e}");
                    Vec::new()
                });
            self.list = hits
                .into_iter()
                .map(|hit| {
                    if let Some(snippet) = hit.snippet {
                        self.search_snippets.insert(hit.message.id, snippet);
                    }
                    hit.message
                })
                .collect();
            let trimmed = self.query.trim();
            if let Some(folder) = scope
                && let Some((hit_folder, hit_query, hit_ids)) = &self.remote_search_hits
                && *hit_folder == folder
                && hit_query == trimmed
            {
                let mut seen_ids: HashSet<MessageId> = self.list.iter().map(|m| m.id).collect();
                let mut added = false;
                for &id in hit_ids {
                    if seen_ids.insert(id)
                        && let Ok(Some(msg)) = self.store.message(id)
                        && msg.folder_id == folder
                    {
                        self.list.push(msg);
                        added = true;
                    }
                }
                if added {
                    self.list
                        .sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.id.cmp(&a.id)));
                }
            }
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
        if self.demo_mode || self.storage_error.is_some() || self.sync_engine.is_some() {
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
            Err(error) => log::error!("启动 IMAP 后台同步引擎失败：{error:#}"),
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
                SyncEvent::OperationFailed { message, .. } => {
                    need_snapshot = true;
                    need_list = true;
                    self.pending_main_toast =
                        Some((format!("服务器拒绝操作，已恢复：{message}"), false));
                }
                SyncEvent::OlderLoaded {
                    folder_id,
                    added,
                    has_more,
                    ..
                } => {
                    self.loading_older.remove(&folder_id);
                    self.folder_has_more.insert(folder_id, has_more);
                    need_snapshot = true;
                    if self.folder == Some(folder_id) {
                        need_list = true;
                    }
                    if added > 0 {
                        self.pending_main_toast =
                            Some((format!("已加载 {added} 封更早邮件"), true));
                    } else if !has_more {
                        self.pending_main_toast = Some(("没有更多更早的邮件了".into(), false));
                    }
                }
                SyncEvent::RemoteSearchDone {
                    folder_id,
                    query,
                    matched,
                    matched_ids,
                    error,
                    ..
                } => {
                    self.searching_remote = false;
                    if error.is_none() {
                        self.remote_search_hits =
                            Some((folder_id, query.trim().to_owned(), matched_ids));
                    }
                    need_snapshot = true;
                    if self.folder == Some(folder_id) {
                        need_list = true;
                    }
                    if let Some(err) = error {
                        self.pending_main_toast = Some((format!("服务端搜索失败：{err}"), false));
                    } else {
                        self.pending_main_toast =
                            Some((format!("服务端搜索完成，找到 {matched} 封"), true));
                    }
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
        self.remote_search_hits = None;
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
            self.hovered_link = None;
            self.reset_reader_scroll = true;
        }
        let seen_queued = if self.demo_mode {
            if let Err(e) = self.store.set_seen(id, true) {
                log::warn!("标记已读失败：{e:#}");
            }
            false
        } else if was_unseen {
            match self.store.queue_set_seen(id, true) {
                Ok(queued) => queued,
                Err(e) => {
                    log::warn!("本地标记已读失败，已取消远端回写：{e:#}");
                    false
                }
            }
        } else {
            false
        };
        if !self.demo_mode
            && let Some(msg) = info
            && let Some(engine) = &self.sync_engine
        {
            if seen_queued {
                engine.flush_pending_ops(msg.account_id);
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
                self.storage_error = None;
                self.vault_error = None;
                self.store = store;
                self.vault = Vault::in_memory();
                self.demo_mode = true;
                self.folder = None;
                self.selected = None;
                self.body = None;
                self.body_rect = None;
                self.hovered_link = None;
                self.query.clear();
                self.refresh_snapshot();
                self.pick_default_folder();
                self.reload_list();
            }
            Err(error) => log::error!("启动演示邮箱失败：{error:#}"),
        }
    }

    fn leave_demo_mode(&mut self) {
        let backend = open_real_backend(&self.data_dir);
        self.store = backend.store;
        self.vault = backend.vault;
        self.demo_mode = backend.demo_mode;
        self.storage_error = backend.storage_error;
        self.vault_error = backend.vault_error;
        self.account_states.clear();
        self.loading_bodies.clear();
        self.body_errors.clear();
        self.allowed_remote_messages.clear();
        self.folder = None;
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        self.hovered_link = None;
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

    fn backup_and_rebuild_storage(&mut self) -> anyhow::Result<()> {
        self.sync_engine = None;
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
        for filename in ["mail.db", "mail.db-wal", "mail.db-shm"] {
            let src = self.data_dir.join(filename);
            if src.exists() {
                let dst = self.data_dir.join(format!("{filename}.bak-{ts}"));
                let _ = std::fs::rename(&src, &dst);
            }
        }
        let backend = open_real_backend(&self.data_dir);
        if let Some(err) = backend.storage_error {
            anyhow::bail!("{}", err.error);
        }
        self.store = backend.store;
        self.vault = backend.vault;
        self.demo_mode = backend.demo_mode;
        self.storage_error = None;
        self.vault_error = backend.vault_error;
        self.reload_settings_from_store();
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
        self.ensure_sync_engine();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
        Ok(())
    }

    fn backup_and_reset_vault(&mut self) -> anyhow::Result<()> {
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let vault_path = self.data_dir.join("vault.bin");
        if vault_path.exists() {
            let dst = self.data_dir.join(format!("vault.bin.bak-{ts}"));
            std::fs::rename(&vault_path, &dst)?;
        }
        self.vault = Vault::open(&vault_path)?;
        self.vault_error = None;
        Ok(())
    }

    fn save_wizard_account(&mut self, submission: WizardSubmission) -> anyhow::Result<Account> {
        if self.demo_mode {
            let backend = open_real_backend(&self.data_dir);
            if let Some(err) = backend.storage_error {
                anyhow::bail!("无法打开本地数据库：{}", err.error);
            }
            if let Some(err) = backend.vault_error {
                anyhow::bail!("无法打开本地凭据文件：{err}");
            }
            self.store = backend.store;
            self.vault = backend.vault;
            self.demo_mode = false;
            self.storage_error = None;
            self.vault_error = None;
            self.reload_settings_from_store();
        }
        if self.vault_error.is_some() {
            anyhow::bail!("加密凭据文件已损坏，请先在侧栏备份并重置凭据文件");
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

struct BackendInit {
    store: Store,
    vault: Vault,
    demo_mode: bool,
    storage_error: Option<StorageErrorInfo>,
    vault_error: Option<String>,
}

/// 打开真实本地数据库与加密凭据文件：
/// - 数据库打不开时绝不静默进入演示模式，而是记录错误供界面展示恢复页；
/// - 凭据文件（vault.bin）损坏时照常打开邮件库供离线阅读，并单独标记凭据异常。
fn open_real_backend(data_dir: &std::path::Path) -> BackendInit {
    let db_path = data_dir.join("mail.db");
    let vault_path = data_dir.join("vault.bin");
    let store = match Store::open(&db_path) {
        Ok(s) => s,
        Err(err) => {
            let detail = format!("{err:#}");
            log::error!("打开本地数据库失败（{}）：{detail}", db_path.display());
            let empty = Store::open_in_memory().expect("初始化占位内存库失败");
            return BackendInit {
                store: empty,
                vault: Vault::in_memory(),
                demo_mode: false,
                storage_error: Some(StorageErrorInfo {
                    data_dir: data_dir.to_path_buf(),
                    db_path,
                    error: detail,
                }),
                vault_error: None,
            };
        }
    };

    match Vault::open(&vault_path) {
        Ok(vault) => {
            log::info!("已打开本地数据目录：{}", data_dir.display());
            BackendInit {
                store,
                vault,
                demo_mode: false,
                storage_error: None,
                vault_error: None,
            }
        }
        Err(err) => {
            let detail = format!("{err:#}");
            log::error!(
                "打开加密凭据文件失败（{}），邮件库仍可离线阅读：{detail}",
                vault_path.display()
            );
            BackendInit {
                store,
                vault: Vault::in_memory(),
                demo_mode: false,
                storage_error: None,
                vault_error: Some(detail),
            }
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
            // 原样呈现的正文是白纸：修圆四角，深色主题下像一张浮在面板上的信纸，而不是生硬的白块。
            // 转成深色的正文纸色就是阅读区底色，修圆角看不出来，也无妨。
            frame.round_corners(rect, BODY_RADIUS, self.reader_background);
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

        // 不再有横跨整窗的工具栏：三栏各自带一条等高（PANE_HEADER_H）的标题栏，底边对齐成一条线；
        // 写邮件 / 添加账户 / 设置在侧栏，收取与搜索在邮件列表，邮件操作在阅读区。
        ui.column().fill().children(|ui| {
            if self.storage_error.is_some() {
                self.storage_error_screen(ui);
            } else if self.accounts.is_empty() {
                self.welcome_empty_state(ui);
            } else {
                // 窗口变窄时先收邮件列表、再收侧栏，保证阅读区至少 READER_MIN_W；
                // 只有用户真的拖动了分隔条才改写记住的宽度，窗口放大后自动恢复原来的比例。
                let (fit_sidebar, fit_list) =
                    fit_panes(ui.window_size().0, self.sidebar_width, self.list_width);
                let mut sidebar = fit_sidebar;
                let mut list = fit_list;
                ui.resizable(&mut sidebar)
                    .min(SIDEBAR_MIN_W)
                    .max(340)
                    .min_rest(LIST_MIN_W + READER_MIN_W)
                    .first(|ui| self.sidebar(ui))
                    .second(|ui| {
                        ui.resizable(&mut list)
                            .min(LIST_MIN_W)
                            .max(560)
                            .min_rest(READER_MIN_W)
                            .first(|ui| self.message_list(ui))
                            .second(|ui| self.reader(ui));
                    });
                if (sidebar - fit_sidebar).abs() > 0.5 {
                    self.sidebar_width = sidebar;
                }
                if (list - fit_list).abs() > 0.5 {
                    self.list_width = list;
                }
            }
        });

        // 模态弹窗：添加账户向导 + 更新凭据 + 设置弹窗 + 移除账户确认 + 危险附件确认 + 可疑链接确认。
        if let Some(submission) = self.wizard.show(ui, self.reduced_motion) {
            match self.save_wizard_account(submission) {
                Ok(saved) => {
                    ui.toast(format!("已添加账户 {}", saved.email)).success();
                }
                Err(error) => {
                    ui.toast(format!("保存账户失败：{error:#}")).danger();
                }
            }
        }
        if let Some((acc_id, cred)) = self.reauth_dialog.show(ui) {
            match self.vault.set(acc_id, cred) {
                Ok(()) => {
                    self.vault_error = None;
                    self.account_states.remove(&acc_id);
                    self.ensure_sync_engine();
                    if let Some(engine) = &self.sync_engine {
                        engine.reload_accounts();
                        engine.sync_now(Some(acc_id));
                    }
                    ui.toast("凭据已更新，正在重新连接…").success();
                }
                Err(err) => {
                    ui.toast(format!("保存新凭据失败：{err:#}")).danger();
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
        self.confirm_dangerous_attachment_dialog(ui);
        self.confirm_link_dialog(ui);
        self.poll_attachment_dialogs(ui);
        if let Some((text, ok)) = self.pending_main_toast.take() {
            if ok {
                ui.toast(text).success();
            } else {
                ui.toast(text);
            }
        }
    }

    fn storage_error_screen(&mut self, ui: &mut Ui<'_>) {
        let Some(info) = self.storage_error.clone() else {
            return;
        };
        let mut open_dir = false;
        let mut rebuild = false;
        let mut try_demo = false;

        ui.column().fill().center().px(32).children(|ui| {
            let t = ui.theme();
            ui.column()
                .w(560)
                .p(24)
                .gap(14)
                .bg(t.surface)
                .border(1, t.danger.alpha(0.4))
                .rounded_lg()
                .children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.icon(IconName::Shield).text_color(t.danger);
                        ui.text("无法打开本地邮件数据库")
                            .text_size(18)
                            .font_semibold();
                    });
                    ui.text("为保护原有数据，程序没有自动切换到演示模式。请检查文件权限、磁盘空间或数据库完整性：")
                        .text_sm()
                        .muted();
                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(6)
                        .bg(t.muted)
                        .rounded_md()
                        .children(|ui| {
                            ui.text(format!("数据目录：{}", info.data_dir.display()))
                                .text_sm()
                                .mono()
                                .selectable();
                            ui.text(format!("数据库路径：{}", info.db_path.display()))
                                .text_sm()
                                .mono()
                                .selectable();
                            ui.text(format!("错误详情：{}", info.error))
                                .text_sm()
                                .text_color(t.danger)
                                .selectable();
                        });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if ui
                            .button("打开数据目录")
                            .icon(IconName::Folder)
                            .outline()
                            .clicked()
                        {
                            open_dir = true;
                        }
                        if ui
                            .button("备份旧文件并重建数据库")
                            .icon(IconName::Refresh)
                            .primary()
                            .clicked()
                        {
                            rebuild = true;
                        }
                        ui.spacer();
                        if ui.button("临时体验演示模式").ghost().clicked() {
                            try_demo = true;
                        }
                    });
                });
        });

        if open_dir && let Err(err) = platform::open_directory(&info.data_dir) {
            ui.toast(format!("打开数据目录失败：{err}")).danger();
        }
        if rebuild {
            match self.backup_and_rebuild_storage() {
                Ok(()) => ui.toast("已备份旧数据库并新建本地库").success(),
                Err(err) => ui.toast(format!("重建数据库失败：{err:#}")).danger(),
            };
        }
        if try_demo {
            self.enter_demo_mode();
        }
    }

    fn confirm_dangerous_attachment_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(pending) = self.pending_dangerous_attachment.clone() else {
            return;
        };
        let (title, desc) = match &pending {
            PendingDangerousSave::Single { safe_name, .. } => (
                format!("确认保存高风险附件「{safe_name}」？"),
                "此附件扩展名属于可执行程序、脚本或含宏文档，来自邮件的此类文件可能包含恶意代码。保存后将附加系统互联网来源标记（MOTW），请仅在完全确认发件人可信时保存。".to_owned(),
            ),
            PendingDangerousSave::All { dangerous_names, .. } => (
                "附件中包含高风险文件，确定全部保存？".to_owned(),
                format!(
                    "检测到以下可执行程序或脚本类附件：{}。请仅在确认发件人可信时保存。",
                    dangerous_names.join("、")
                ),
            ),
        };
        let confirmed = ui
            .alert_dialog(DANGEROUS_ATTACHMENT_DIALOG, title)
            .description(desc)
            .cancel("取消")
            .confirm("仍然保存")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_dangerous_attachment = None;
            match pending {
                PendingDangerousSave::Single {
                    message_id,
                    index,
                    safe_name,
                } => {
                    self.pending_save_attachment = Some((message_id, index, safe_name.clone()));
                    let dialog = FileDialog::save_file()
                        .title("保存附件")
                        .file_name(safe_name);
                    ui.show_file_dialog(SAVE_ATTACHMENT_DIALOG, dialog);
                }
                PendingDangerousSave::All { message_id, .. } => {
                    self.pending_save_all = Some(message_id);
                    let dialog = FileDialog::open_folder().title("选择附件保存目录");
                    ui.show_file_dialog(SAVE_ALL_ATTACHMENTS_DIALOG, dialog);
                }
            }
        } else if ui.dialog_dismissed(DANGEROUS_ATTACHMENT_DIALOG) {
            self.pending_dangerous_attachment = None;
        }
    }

    fn confirm_link_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(link) = self.pending_confirm_link.clone() else {
            return;
        };
        let warning = link
            .warning_reason()
            .unwrap_or_else(|| "请确认是否打开该外部链接。".into());
        let desc = format!("{warning}\n\n实际将打开的地址：\n{}", link.normalized_url);
        let confirmed = ui
            .alert_dialog(CONFIRM_LINK_DIALOG, "确认打开外部链接？")
            .description(desc)
            .cancel("取消")
            .confirm("仍然打开")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_confirm_link = None;
            if let Err(err) = platform::open_url(&link.normalized_url) {
                ui.toast(err).danger();
            }
        } else if ui.dialog_dismissed(CONFIRM_LINK_DIALOG) {
            self.pending_confirm_link = None;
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
                        Ok(Some(data)) => match platform::write_file_with_motw(path, &data.data) {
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
                            ui.toast(format!("读取附件失败：{err:#}")).danger();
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
                                if platform::write_file_with_motw(&target, &data.data).is_ok() {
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

    /// 邮件列表顶部的搜索条：搜索框（内嵌清除按钮）+ “全库”范围切换图标。
    fn search_bar(&mut self, ui: &mut Ui<'_>) {
        let has_accounts = !self.accounts.is_empty();
        ui.row()
            .w_fill()
            .px(12)
            .pt(10)
            .pb(6)
            .gap(6)
            .items_center()
            .children(|ui| {
                // 清除按钮叠在搜索框右端：输入关键字时 160ms 原地淡入，绝不引起搜索框横向抖动。
                ui.stack().w_fill().items_center().children(|ui| {
                    let search = ui
                        .text_input(&mut self.query)
                        .placeholder("搜索主题、发件人、正文")
                        .icon(IconName::Search)
                        .w_fill()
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

                    let has_query = !self.query.is_empty();
                    let clear_alpha = ui.animate_with(
                        "search-clear-alpha",
                        if has_query { 1.0 } else { 0.0 },
                        motion::fast(),
                    );
                    if clear_alpha > 0.02 {
                        let btn = ui
                            .row()
                            .justify_self_end()
                            .pr(4)
                            .opacity(clear_alpha)
                            .children(|ui| {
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

                let scope = ui.button("全库").icon(IconName::Layers).icon_only();
                let scope = if self.search_all_folders {
                    scope
                        .primary()
                        .tooltip("搜索范围：全部文件夹（点击切回当前文件夹）")
                } else {
                    scope
                        .outline()
                        .tooltip("搜索范围：当前文件夹（点击切换为全部文件夹全文搜索）")
                };
                if scope.disabled(!has_accounts).clicked() {
                    self.search_all_folders = !self.search_all_folders;
                    self.selected = None;
                    self.body = None;
                    self.reload_list();
                }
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

    /// 演示模式提示卡（侧栏底部）：不再占用整行横幅，轻柔淡入上浮，提供一键添加真实账户或退出演示。
    fn demo_card(&mut self, ui: &mut Ui<'_>) {
        let p = motion::enter_on_change(
            ui,
            "demo-banner",
            self.demo_mode,
            0.0,
            motion::standard(),
            self.reduced_motion,
        );
        let dy = motion::settle_offset(6.0, p, self.reduced_motion);
        let t = ui.theme();
        let bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.14 } else { 0.07 });
        let mut add_real = false;
        let mut leave = false;
        ui.row().w_fill().px(10).pb(6).children(|ui| {
            ui.column()
                .w_fill()
                .p(10)
                .gap(6)
                .rounded(8)
                .bg(bg)
                .border(1, t.accent.alpha(0.22))
                .opacity(p)
                .offset(0.0, dy)
                .children(|ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Info).text_color(t.accent);
                        ui.text("演示模式").text_sm().font_semibold();
                    });
                    ui.text("所有操作仅在内存中运行，不会影响你的真实账户数据。")
                        .text_sm()
                        .muted();
                    // 侧栏被压到最窄时两个按钮自动折成两行，不把卡片撑出侧栏。
                    ui.flow()
                        .w_fill()
                        .gap(6)
                        .pt(2)
                        .items_center()
                        .children(|ui| {
                            add_real = ui
                                .button("添加真实账户")
                                .icon(IconName::Plus)
                                .small()
                                .primary()
                                .clicked();
                            leave = ui.button("退出演示").small().ghost().clicked();
                        });
                });
        });
        if add_real {
            self.wizard.open(ui);
        }
        if leave {
            self.leave_demo_mode();
        }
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
        // 没有账户时没有侧栏，设置入口放在右上角。
        ui.row()
            .w_fill()
            .h(PANE_HEADER_H)
            .px(12)
            .items_center()
            .children(|ui| {
                ui.spacer();
                ui.button("设置")
                    .icon(IconName::Settings)
                    .ghost()
                    .icon_only()
                    .action(Command::Settings)
                    .tooltip("设置 (Ctrl+,)");
            });
        ui.column().fill().center().px(32).pb(PANE_HEADER_H).children(|ui| {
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

    /// 侧栏：顶部写邮件、中部账户与文件夹、底部（演示提示卡）+ 添加账户与设置。
    ///
    /// 侧栏铺一层很淡的底色和右侧两栏区分开；选中文件夹的高亮（`sidebar_item` 用的是 `theme.muted`）
    /// 在局部主题里换成强调色淡底，否则铺了底色就看不出选中了哪个文件夹。
    fn sidebar(&mut self, ui: &mut Ui<'_>) {
        let mut folder = self.folder.unwrap_or(0);
        let mut ask_delete: Option<(AccountId, String)> = None;
        let mut sync_account: Option<AccountId> = None;
        let mut reauth_account: Option<Account> = None;
        let mut reset_vault = false;
        let mut open_wizard = false;
        let has_accounts = !self.accounts.is_empty();

        let t = ui.theme();
        let pane_bg = sidebar_background(&t);
        let mut local = t;
        local.muted = pane_bg.mix(t.accent, if t.is_dark() { 0.24 } else { 0.12 });

        ui.column().fill().bg(pane_bg).children(|ui| {
            ui.row()
                .w_fill()
                .h(PANE_HEADER_H)
                .px(12)
                .items_center()
                .children(|ui| {
                    ui.button("写邮件")
                        .icon(IconName::Edit)
                        .primary()
                        .w_fill()
                        .action(Command::Compose)
                        .disabled(!has_accounts)
                        .tooltip("写一封新邮件 (Ctrl+N)");
                });

            ui.with_theme(local, |ui| {
                ui.scroll().fill().px(8).pb(8).gap(1).children(|ui| {
                    if let Some(vault_err) = &self.vault_error {
                        let t = ui.theme();
                        ui.column()
                            .w_fill()
                            .p(8)
                            .mb(6)
                            .gap(4)
                            .bg(t.warning.alpha(0.12))
                            .border(1, t.warning.alpha(0.35))
                            .rounded_md()
                            .children(|ui| {
                                ui.text("凭据文件无法解密，离线邮件仍可阅读")
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(t.warning);
                                ui.text(vault_err).text_sm().muted().truncate();
                                if ui.button("备份并重置凭据文件").small().outline().clicked()
                                {
                                    reset_vault = true;
                                }
                            });
                    }
                    for account in &self.accounts {
                        let sync_state = self.account_states.get(&account.id).cloned();
                        ui.key(account.id, |ui| {
                            let action = account_header(
                                ui,
                                account,
                                (!self.demo_mode).then_some(sync_state.as_ref()).flatten(),
                            );
                            match action {
                                Some(AccountMenu::Sync) => sync_account = Some(account.id),
                                Some(AccountMenu::Reauth) => reauth_account = Some(account.clone()),
                                Some(AccountMenu::Remove) => {
                                    ask_delete = Some((account.id, account.email.clone()));
                                }
                                None => {}
                            }
                            if !self.demo_mode {
                                match &sync_state {
                                    Some(AccountSyncState::AuthFailed(msg)) => {
                                        let t = ui.theme();
                                        ui.row()
                                            .w_fill()
                                            .px(8)
                                            .py(4)
                                            .mb(2)
                                            .gap(6)
                                            .items_center()
                                            .bg(t.warning.alpha(0.14))
                                            .rounded_sm()
                                            .children(|ui| {
                                                ui.text(msg)
                                                    .text_sm()
                                                    .text_color(t.warning)
                                                    .truncate();
                                                ui.spacer();
                                                if ui.button("重新授权").small().link().clicked()
                                                {
                                                    reauth_account = Some(account.clone());
                                                }
                                            });
                                    }
                                    Some(AccountSyncState::Error(msg)) => {
                                        let t = ui.theme();
                                        ui.row()
                                            .w_fill()
                                            .px(8)
                                            .py(4)
                                            .mb(2)
                                            .gap(6)
                                            .items_center()
                                            .bg(t.danger.alpha(0.10))
                                            .rounded_sm()
                                            .children(|ui| {
                                                ui.text(msg)
                                                    .text_sm()
                                                    .text_color(t.danger)
                                                    .truncate();
                                                ui.spacer();
                                                if ui.button("重试").small().link().clicked() {
                                                    sync_account = Some(account.id);
                                                }
                                            });
                                    }
                                    _ => {}
                                }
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
            });

            if self.demo_mode {
                self.demo_card(ui);
            }
            ui.separator();
            ui.row()
                .w_fill()
                .px(8)
                .py(6)
                .gap(4)
                .items_center()
                .children(|ui| {
                    if ui
                        .button("添加账户")
                        .icon(IconName::Plus)
                        .ghost()
                        .tooltip("添加邮箱账户（支持 QQ / 163 / 126 / Gmail / Outlook / 自定义）")
                        .clicked()
                    {
                        open_wizard = true;
                    }
                    ui.spacer();
                    ui.button("设置")
                        .icon(IconName::Settings)
                        .ghost()
                        .icon_only()
                        .action(Command::Settings)
                        .tooltip("设置 (Ctrl+,)");
                });
        });

        if Some(folder) != self.folder && folder != 0 {
            self.select_folder(folder);
        }
        if let Some(id) = sync_account {
            if self.demo_mode {
                if let Some(msg) = self.fetch_now() {
                    ui.toast(msg);
                }
            } else {
                self.ensure_sync_engine();
                if let Some(engine) = &self.sync_engine {
                    engine.sync_now(Some(id));
                }
            }
        }
        if reset_vault {
            match self.backup_and_reset_vault() {
                Ok(()) => ui
                    .toast("已备份旧凭据并重置，请为账户重新输入密码或授权")
                    .success(),
                Err(err) => ui.toast(format!("重置凭据文件失败：{err:#}")).danger(),
            };
        }
        if let Some(acc) = reauth_account {
            let (cid, csec) = match self.vault.get(acc.id) {
                Some(Credential::OAuth2 {
                    client_id,
                    client_secret,
                    ..
                }) => (Some(client_id.clone()), client_secret.clone()),
                _ => (None, None),
            };
            self.reauth_dialog.open(ui, acc, cid, csec);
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
        let mut trigger_load_older: Option<(AccountId, FolderId)> = None;
        let mut trigger_remote_search: Option<(AccountId, FolderId, String)> = None;
        let current_folder_meta = self.folder.and_then(|id| self.folder_by_id(id)).cloned();
        let can_load_older = !self.demo_mode
            && self.query.trim().is_empty()
            && !self.list.is_empty()
            && current_folder_meta
                .as_ref()
                .is_some_and(|f| f.selectable && *self.folder_has_more.get(&f.id).unwrap_or(&true));
        let can_remote_search = !self.demo_mode
            && !self.query.trim().is_empty()
            && !self.search_all_folders
            && current_folder_meta.as_ref().is_some_and(|f| f.selectable);
        let reduced = self.reduced_motion;
        let has_accounts = !self.accounts.is_empty();
        let syncing = self.any_syncing();
        let unread = self.list.iter().filter(|m| !m.flags.seen).count();
        // 搜索时关键词用于列表高亮，副标题也说明这是搜索结果。
        let terms = query_terms(&self.query);
        let subtitle = match (terms.is_empty(), self.list.len(), unread) {
            (true, 0, _) => "没有邮件".to_owned(),
            (true, n, 0) => format!("{n} 封"),
            (true, n, u) => format!("{n} 封 · {u} 封未读"),
            (false, 0, _) => "没有找到匹配的邮件".to_owned(),
            (false, n, 0) => format!("找到 {n} 封"),
            (false, n, u) => format!("找到 {n} 封 · {u} 封未读"),
        };

        ui.column().fill().children(|ui| {
            ui.row()
                .w_fill()
                .h(PANE_HEADER_H)
                .pl(16)
                .pr(10)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.column().w_fill().gap(1).children(|ui| {
                        ui.text(&title).text_size(16).font_semibold().truncate();
                        ui.text(&subtitle).text_sm().muted().truncate();
                    });
                    ui.button(if syncing { "同步中…" } else { "收取" })
                        .icon(IconName::Refresh)
                        .ghost()
                        .icon_only()
                        .loading(syncing)
                        .action(Command::Fetch)
                        .disabled(!has_accounts)
                        .tooltip(if syncing {
                            "正在同步…"
                        } else {
                            "收取新邮件 (F5)"
                        });
                });
            ui.separator();
            self.search_bar(ui);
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
                        } else if self.query.trim().is_empty() {
                            ui.empty("这个文件夹是空的").icon(IconName::Inbox);
                        } else {
                            let hint = if self.search_all_folders {
                                "换个关键词试试"
                            } else {
                                "换个关键词，或点搜索框右侧的图标在全部文件夹中搜索"
                            };
                            ui.empty("没有匹配的邮件")
                                .icon(IconName::Search)
                                .description(hint);
                            if can_remote_search
                                && let Some(f) = &current_folder_meta
                                && ui
                                    .button(if self.searching_remote {
                                        "正在服务端搜索…"
                                    } else {
                                        "在服务器搜索"
                                    })
                                    .icon(IconName::Search)
                                    .outline()
                                    .loading(self.searching_remote)
                                    .disabled(self.searching_remote)
                                    .clicked()
                            {
                                trigger_remote_search =
                                    Some((f.account_id, f.id, self.query.trim().to_owned()));
                            }
                        }
                    });
                if let Some((acc_id, fid, q)) = trigger_remote_search.take() {
                    self.searching_remote = true;
                    self.ensure_sync_engine();
                    if let Some(engine) = &self.sync_engine {
                        engine.search_remote(acc_id, fid, q);
                    }
                }
                return;
            }
            let list = &self.list;
            let snippets = &self.search_snippets;
            let selected = self.selected;
            // 高频邮件列表绝不做逐行 stagger 入场；行内状态切换（选中/悬停/未读/星标）走 150ms 平滑过渡。
            ui.list(list.len())
                .row_height(MESSAGE_ROW_H)
                .fill()
                .row_key(|i| list[i].id)
                .show(|ui, i| {
                    let m = &list[i];
                    let row = MessageRow {
                        message: m,
                        selected: selected == Some(m.id),
                        reduced_motion: reduced,
                        terms: &terms,
                        snippet: snippets.get(&m.id).map(String::as_str),
                    };
                    let row = ui
                        .add(row)
                        .aria_role(Role::ListBoxOption)
                        .aria_label(row_label(m));
                    if row.clicked() {
                        clicked = Some(m.id);
                    }
                });
            if can_remote_search && let Some(f) = &current_folder_meta {
                ui.separator();
                ui.row().w_fill().px(12).py(6).center().children(|ui| {
                    if ui
                        .button(if self.searching_remote {
                            "正在服务器搜索…"
                        } else {
                            "在服务器搜索更多匹配邮件"
                        })
                        .icon(IconName::Search)
                        .small()
                        .ghost()
                        .loading(self.searching_remote)
                        .disabled(self.searching_remote)
                        .clicked()
                    {
                        trigger_remote_search =
                            Some((f.account_id, f.id, self.query.trim().to_owned()));
                    }
                });
            } else if can_load_older && let Some(f) = &current_folder_meta {
                let loading = self.loading_older.contains(&f.id);
                ui.separator();
                ui.row().w_fill().px(12).py(6).center().children(|ui| {
                    if ui
                        .button(if loading {
                            "正在加载更早邮件…"
                        } else {
                            "加载更早邮件"
                        })
                        .icon(IconName::Download)
                        .small()
                        .ghost()
                        .loading(loading)
                        .disabled(loading)
                        .clicked()
                    {
                        trigger_load_older = Some((f.account_id, f.id));
                    }
                });
            }
        });
        if let Some(id) = clicked {
            self.select_message(id);
        }
        if let Some((acc_id, fid)) = trigger_load_older {
            self.loading_older.insert(fid);
            self.ensure_sync_engine();
            if let Some(engine) = &self.sync_engine {
                engine.load_older(acc_id, fid, 100);
            }
        }
        if let Some((acc_id, fid, q)) = trigger_remote_search {
            self.searching_remote = true;
            self.ensure_sync_engine();
            if let Some(engine) = &self.sync_engine {
                engine.search_remote(acc_id, fid, q);
            }
        }
    }

    fn reader(&mut self, ui: &mut Ui<'_>) {
        let reduced = self.reduced_motion;
        self.reader_background = ui.theme().background;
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
                    ui.empty("选择一封邮件阅读")
                        .icon(IconName::Mail)
                        .description("在左侧列表中点选邮件，或用 Alt+↑ / Alt+↓ 切换");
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

        // 阅读区窄时回复 / 转发也收成图标（用上一帧量到的视口宽度判断，首帧按宽版排）。
        let compact = self
            .reader_viewport
            .is_some_and(|r| r.w > 0.0 && r.w < READER_COMPACT_W);
        let flagged = message.flags.flagged;

        // 深色主题下正文被转成深色（或邮件自带深色样式）时，给一个切回原样的开关；判定不准时一键还原。
        let forced_original = self.original_colors_messages.contains(&message.id);
        let dark_rendered = self
            .body
            .as_ref()
            .filter(|b| b.message == message.id)
            .is_some_and(|b| matches!(b.scheme(), BodyScheme::Adapted | BodyScheme::Native));
        let show_color_toggle =
            ui.theme().is_dark() && !self.prefer_plain_text && (forced_original || dark_rendered);

        ui.column().fill().children(|ui| {
            ui.row()
                .w_fill()
                .h(PANE_HEADER_H)
                .px(12)
                .gap(2)
                .items_center()
                .children(|ui| {
                    // 主操作：宽时图标 + 文字，窄时只留图标（名称仍作为无障碍名称与提示）。
                    let primary = |ui: &mut Ui<'_>, text: &str, icon: IconName, tip: &str| {
                        let b = ui.button(text).icon(icon).ghost();
                        if compact {
                            b.icon_only().tooltip(tip).clicked()
                        } else {
                            b.tooltip(tip).clicked()
                        }
                    };
                    // 次要操作：一律图标按钮，悬停给出说明。
                    let tool = |ui: &mut Ui<'_>, text: &str, icon: IconName, tip: &str| {
                        ui.button(text)
                            .icon(icon)
                            .ghost()
                            .icon_only()
                            .tooltip(tip)
                            .clicked()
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
                        if primary(ui, "回复", IconName::Undo, "回复发件人") {
                            action = Some(ReaderAction::Reply);
                        }
                        if primary(ui, "全部回复", IconName::Users, "回复全部 (Ctrl+Shift+R)")
                        {
                            action = Some(ReaderAction::ReplyAll);
                        }
                        if primary(ui, "转发", IconName::Redo, "转发这封邮件") {
                            action = Some(ReaderAction::Forward);
                        }
                    }
                    ui.spacer();

                    let (view_label, view_tip) = if self.prefer_plain_text {
                        ("网页视图", "切换回 HTML 富文本视图 (Ctrl+L)")
                    } else {
                        ("纯文本视图", "切换为纯文本后备视图 (Ctrl+L)")
                    };
                    if tool(ui, view_label, IconName::FileText, view_tip) {
                        action = Some(ReaderAction::TogglePlainText);
                    }
                    if show_color_toggle {
                        let (label, icon, tip) = if forced_original {
                            ("深色显示", IconName::Moon, "把正文转换为深色阅读")
                        } else {
                            ("原样显示", IconName::Sun, "按邮件原本的浅色样式显示正文")
                        };
                        if tool(ui, label, icon, tip) {
                            action = Some(ReaderAction::ToggleOriginalColors);
                        }
                    }
                    if tool(ui, "复制全文", IconName::Copy, "复制正文纯文本") {
                        action = Some(ReaderAction::CopyBody);
                    }
                    toolbar_divider(ui);
                    if !move_targets.is_empty() {
                        let trigger = ui
                            .button("移动")
                            .icon(IconName::FolderOpen)
                            .ghost()
                            .icon_only()
                            .tooltip("移动到文件夹")
                            .response();
                        ui.dropdown_menu(&trigger).children(|ui| {
                            for (fid, name, icon) in &move_targets {
                                if ui.menu_item(name).icon(*icon).clicked() {
                                    action = Some(ReaderAction::MoveTo(*fid));
                                }
                            }
                        });
                    }
                    if tool(ui, "标为未读", IconName::Mail, "标为未读") {
                        action = Some(ReaderAction::MarkUnread);
                    }
                    // 已加星标时星标按钮用琥珀色（局部主题只换前景色），一眼看出当前状态。
                    let star_theme = {
                        let mut th = ui.theme();
                        if flagged {
                            th.foreground = star_color(&th);
                        }
                        th
                    };
                    let (star, star_tip) = if flagged {
                        ("取消星标", "取消星标")
                    } else {
                        ("星标", "加星标")
                    };
                    if ui.with_theme(star_theme, |ui| tool(ui, star, IconName::Star, star_tip)) {
                        action = Some(ReaderAction::ToggleFlag);
                    }
                    if tool(ui, "删除", IconName::Trash, "删除 (Delete)") {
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
            if let Some(hovered) = &self.hovered_link {
                let t = ui.theme();
                ui.separator();
                ui.row()
                    .w_fill()
                    .px(16)
                    .py(4)
                    .gap(6)
                    .items_center()
                    .bg(t.muted)
                    .children(|ui| {
                        ui.icon(IconName::ExternalLink).text_color(
                            if hovered.needs_confirmation() {
                                t.warning
                            } else {
                                t.muted_foreground
                            },
                        );
                        if let Some(host) = &hovered.host {
                            ui.text(host).text_sm().font_semibold();
                            ui.text("·").text_sm().muted();
                        }
                        ui.text(&hovered.normalized_url)
                            .text_sm()
                            .muted()
                            .truncate();
                    });
            }
        });

        if let Some(hit) = link {
            self.follow_link(ui, &hit);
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
            Some(ReaderAction::ToggleOriginalColors) => {
                // 正文按新的外观在下一帧重建（`reader_body` 比对外观）。
                if !self.original_colors_messages.remove(&message.id) {
                    self.original_colors_messages.insert(message.id);
                }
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
                if self.move_message(message.id, dest_id) {
                    ui.toast(format!("已移动到 {dest_name}"));
                } else {
                    ui.toast("移动邮件失败").danger();
                }
            }
            Some(ReaderAction::ToggleFlag) => {
                if self.demo_mode {
                    if let Err(e) = self.store.toggle_flagged(message.id) {
                        log::warn!("切换星标失败：{e:#}");
                        ui.toast(format!("切换星标失败：{e:#}")).danger();
                    }
                } else {
                    match self.store.queue_toggle_flagged(message.id) {
                        Ok(Some((_, queued))) => {
                            if queued && let Some(engine) = &self.sync_engine {
                                engine.flush_pending_ops(message.account_id);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("本地切换星标失败，未下发远端指令：{e:#}");
                            ui.toast(format!("切换星标失败：{e:#}")).danger();
                        }
                    }
                }
                self.reload_list();
            }
            Some(ReaderAction::MarkUnread) => {
                let ok = if self.demo_mode {
                    self.store.set_seen(message.id, false).is_ok()
                } else {
                    match self.store.queue_set_seen(message.id, false) {
                        Ok(queued) => {
                            if queued && let Some(engine) = &self.sync_engine {
                                engine.flush_pending_ops(message.account_id);
                            }
                            true
                        }
                        Err(e) => {
                            log::warn!("本地标为未读失败，未下发远端指令：{e:#}");
                            ui.toast(format!("标为未读失败：{e:#}")).danger();
                            false
                        }
                    }
                };
                if ok {
                    self.selected = None;
                    self.body = None;
                    self.hovered_link = None;
                    self.refresh_snapshot();
                    self.reload_list();
                }
            }
            Some(ReaderAction::Delete) if !self.delete(message.id) => {
                ui.toast("删除邮件失败").danger();
            }
            Some(ReaderAction::Delete) | None => {}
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
            .px(24)
            .pt(20)
            .pb(16)
            .gap(14)
            .children(|ui| {
                let subject = if message.subject.is_empty() {
                    "（无主题）"
                } else {
                    &message.subject
                };
                ui.text(subject).text_size(20).font_semibold().selectable();
                ui.row().w_fill().gap(12).items_center().children(|ui| {
                    let from = message.from.clone().unwrap_or_default();
                    sender_avatar(ui, from.short(), &from.email, 40.0);
                    ui.column().w_fill().gap(3).children(|ui| {
                        // 窄阅读区里先截断名字与地址，日期保持完整一行（layout_priority 更高）。
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(from.short())
                                .font_semibold()
                                .truncate()
                                .layout_priority(1.0);
                            ui.text(&from.email).muted().text_sm().truncate();
                            ui.spacer();
                            if message.flags.flagged {
                                let star = star_color(&ui.theme());
                                ui.icon(IconName::Star).text_color(star);
                            }
                            ui.text(format::full_date(message.date))
                                .muted()
                                .text_sm()
                                .tabular_nums(true)
                                .truncate()
                                .layout_priority(2.0);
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
                    ui.flow().w_fill().gap(8).items_center().children(|ui| {
                        for a in &attachments {
                            ui.key(a.index, |ui| {
                                let label = format!("{} · {}", a.filename, format::size(a.size));
                                if ui
                                    .button(label)
                                    .icon(attachment_icon(&a.filename))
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
                                .ghost()
                                .tooltip("把全部附件保存到一个文件夹")
                                .clicked()
                        {
                            save_all = true;
                        }
                    });
                }
            });
        ui.row()
            .w_fill()
            .px(24)
            .pb(14)
            .children(|ui| ui.separator());
        if let Some((idx, filename)) = save_one {
            let safe = sanitize_filename(&filename);
            if is_dangerous_attachment_ext(&safe) {
                self.pending_dangerous_attachment = Some(PendingDangerousSave::Single {
                    message_id: message.id,
                    index: idx,
                    safe_name: safe,
                });
                ui.open_dialog(DANGEROUS_ATTACHMENT_DIALOG);
            } else {
                self.pending_save_attachment = Some((message.id, idx, safe.clone()));
                let dialog = FileDialog::save_file().title("保存附件").file_name(safe);
                ui.show_file_dialog(SAVE_ATTACHMENT_DIALOG, dialog);
            }
        } else if save_all {
            let dangerous: Vec<String> = attachments
                .iter()
                .map(|a| sanitize_filename(&a.filename))
                .filter(|name| is_dangerous_attachment_ext(name))
                .collect();
            if !dangerous.is_empty() {
                self.pending_dangerous_attachment = Some(PendingDangerousSave::All {
                    message_id: message.id,
                    dangerous_names: dangerous,
                });
                ui.open_dialog(DANGEROUS_ATTACHMENT_DIALOG);
            } else {
                self.pending_save_all = Some(message.id);
                let dialog = FileDialog::open_folder().title("选择附件保存目录");
                ui.show_file_dialog(SAVE_ALL_ATTACHMENTS_DIALOG, dialog);
            }
        }
    }

    /// 正文。返回本帧被点击的链接（含显示文字与目标 href）。
    fn reader_body(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) -> Option<LinkHit> {
        let has_cached_body = self.demo_mode || self.store.has_body(message.id).unwrap_or(false);
        if !has_cached_body {
            let mut retry = false;
            ui.column()
                .w_fill()
                .px(24)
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

        // 正文左右各留 BODY_GUTTER，加上 Blitz 自带的 16px 页边距，与标题区的 24px 左缘对齐。
        let width = (ui.available_width() - BODY_GUTTER * 2.0).max(200.0);
        let scale = ui.scale_factor();
        let sender_email = message
            .from
            .as_ref()
            .map(|a| a.email.trim().to_owned())
            .unwrap_or_default();
        let sender_in_trust_list = !sender_email.is_empty()
            && self.store.is_sender_trusted(&sender_email).unwrap_or(false);
        // 仅当发件人在信任列表且本封邮件通过 DMARC 或与 From 域名对齐的 DKIM 认证时自动放行远程图片，防 From 伪造。
        let sender_trusted = sender_in_trust_list && message.sender_auth_aligned;
        let auth_unverified_trusted = sender_in_trust_list && !message.sender_auth_aligned;
        let allow_remote = sender_trusted || self.allowed_remote_messages.contains(&message.id);
        // 深色主题下正文以阅读区底色为纸色转深色；用户选了“原样显示”的仍按浅色排。
        let theme = ui.theme();
        let appearance = if theme.is_dark() && !self.original_colors_messages.contains(&message.id)
        {
            BodyAppearance::Dark {
                canvas: rgb8(theme.background),
            }
        } else {
            BodyAppearance::Light
        };

        if self.body.as_ref().is_none_or(|b| {
            b.message != message.id
                || b.allow_remote() != allow_remote
                || b.appearance() != appearance
        }) {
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
                appearance,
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
        let mut fallback_link: Option<LinkHit> = None;

        let area = ui
            .column()
            .w_fill()
            .opacity(reveal)
            .offset(0.0, dy)
            .children(|ui| {
                let theme = ui.theme();
                if !use_fallback && !allow_remote && blocked > 0 {
                    ui.row().w_fill().px(24).pb(8).children(|ui| {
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
                                if auth_unverified_trusted {
                                    ui.text(format_args!(
                                        "已拦截 {blocked} 张远程图片（此邮件未通过发件人 DMARC/DKIM 身份认证，暂不自动放行）"
                                    ))
                                    .text_sm();
                                } else {
                                    ui.text(format_args!("已拦截 {blocked} 张远程图片，保护你的隐私"))
                                        .text_sm();
                                }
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
                                    && !sender_in_trust_list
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
                    ui.row().w_fill().px(24).pb(6).children(|ui| {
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
                        .px(24)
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
                        ui.row().w_fill().px(24).pb(6).children(|ui| {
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
                    Some(ui.row().w_fill().px(BODY_GUTTER).children(|ui| {
                        ui.custom_area(BODY_TAG, Sizing::FILL, height)
                            .revision(revision)
                            .response()
                    }))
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

        if let Some(hit) = fallback_link {
            self.hovered_link = None;
            return Some(hit);
        }

        if let Some(area) = area {
            let rect = area.rect();
            self.body_rect = Some(rect);
            let hovered = if area.hovered()
                && let Some((x, y)) = ui.input().pointer
                && let Some(body) = &self.body
            {
                body.link_hit_at(x - rect.x, y - rect.y)
            } else {
                None
            };
            if let Some(hit) = &hovered {
                ui.set_cursor(CursorIcon::Pointer);
                self.hovered_link = inspect_link(&hit.href, Some(&hit.text)).ok();
            } else {
                self.hovered_link = None;
            }
            if area.clicked()
                && let Some((x, y)) = ui.input().pointer
                && let Some(body) = &self.body
            {
                return body.link_hit_at(x - rect.x, y - rect.y);
            }
        } else {
            self.body_rect = None;
            self.hovered_link = None;
        }
        None
    }

    fn follow_link(&mut self, ui: &mut Ui<'_>, hit: &LinkHit) {
        let inspected = match inspect_link(&hit.href, Some(&hit.text)) {
            Ok(info) => info,
            Err(err) => {
                ui.toast(err).danger();
                return;
            }
        };
        if inspected.is_mailto {
            let address = inspected
                .normalized_url
                .strip_prefix("mailto:")
                .unwrap_or_default();
            let to = address.split('?').next().unwrap_or_default().to_owned();
            let mut draft = self.new_draft();
            draft.to = to;
            self.open_compose(ui, draft);
            return;
        }
        if inspected.needs_confirmation() {
            self.pending_confirm_link = Some(inspected);
            ui.open_dialog(CONFIRM_LINK_DIALOG);
            return;
        }
        if let Err(error) = platform::open_url(&inspected.normalized_url) {
            ui.toast(error).danger();
        }
    }

    fn move_message(&mut self, id: MessageId, dest_folder: FolderId) -> bool {
        let info = self.message_by_id(id);
        let next = self.next_after_removal(id);
        let ok = if self.demo_mode {
            match self.store.move_message(id, dest_folder) {
                Ok(()) => true,
                Err(e) => {
                    log::warn!("移动邮件失败：{e:#}");
                    false
                }
            }
        } else {
            match self.store.queue_move_message(id, dest_folder) {
                Ok(queued) => {
                    if queued
                        && let Some(msg) = info
                        && let Some(engine) = &self.sync_engine
                    {
                        engine.flush_pending_ops(msg.account_id);
                    }
                    true
                }
                Err(e) => {
                    log::warn!("本地移动邮件失败，已取消远端回写：{e:#}");
                    false
                }
            }
        };
        if ok {
            self.finish_removal(next);
        }
        ok
    }

    fn delete(&mut self, id: MessageId) -> bool {
        let info = self.message_by_id(id);
        let next = self.next_after_removal(id);
        let ok = if self.demo_mode {
            match self.store.delete_message(id) {
                Ok(()) => true,
                Err(e) => {
                    log::warn!("删除邮件失败：{e:#}");
                    false
                }
            }
        } else {
            match self.store.queue_delete_message(id) {
                Ok(queued) => {
                    if queued
                        && let Some(msg) = info
                        && let Some(engine) = &self.sync_engine
                    {
                        engine.flush_pending_ops(msg.account_id);
                    }
                    true
                }
                Err(e) => {
                    log::warn!("本地删除邮件失败，已取消远端回写：{e:#}");
                    false
                }
            }
        };
        if ok {
            self.finish_removal(next);
        }
        ok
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
        let local_sent_id = match self.store.record_sent_message(
            outcome.account_id,
            &outcome.outgoing,
            &outcome.message_id_hdr,
        ) {
            Ok(id) => Some(id),
            Err(err) => {
                log::warn!("写入本地已发送失败：{err:#}");
                None
            }
        };
        if let Some(draft_id) = outcome.draft_id {
            let _ = self.store.delete_draft(draft_id);
            if self.selected == Some(draft_id) {
                self.selected = None;
                self.body = None;
                self.body_rect = None;
                self.hovered_link = None;
            }
        }
        if let Some(orig_id) = outcome.reply_to_message {
            if demo {
                let _ = self.store.set_answered(orig_id, true);
            } else if let Ok(true) = self.store.queue_set_answered(orig_id, true)
                && let Some(engine) = &self.sync_engine
            {
                engine.flush_pending_ops(outcome.account_id);
            }
        }
        if !demo {
            match self.store.queue_append_sent(
                outcome.account_id,
                local_sent_id,
                Some(&outcome.message_id_hdr),
                &outcome.raw_rfc5322,
            ) {
                Ok(_) => {
                    if let Some(engine) = &self.sync_engine {
                        engine.flush_pending_ops(outcome.account_id);
                    }
                }
                Err(err) => {
                    log::error!("持久化已发送 APPEND 任务失败：{err:#}");
                }
            }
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
    /// 搜索关键词（已拆分、转小写）；非空时高亮发件人、主题、预览里的命中处。
    terms: &'m [String],
    /// 关键词只出现在正文里时，正文命中处的片段，代替预览显示。
    snippet: Option<&'m str>,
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

        // 选中用强调色淡底（比灰底更容易一眼找到当前邮件），悬停用 muted，按下再压暗一点。
        let selected_bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.20 } else { 0.10 });
        let bg = t
            .background
            .mix(t.muted, hov)
            .mix(selected_bg, sel)
            .mix(t.foreground, prs * 0.035);

        // 外层整行（含行间留白）都可点击；内层是带圆角的卡片，四周留 6px / 2px 让选中态浮起来。
        let (_, response) = ui
            .row()
            .w_fill()
            .h_fill()
            .px(6)
            .py(2)
            .children_with_response(|ui| {
                ui.row()
                    .w_fill()
                    .h_fill()
                    .pl(4)
                    .pr(12)
                    .py(8)
                    .gap(6)
                    .items_start()
                    .rounded(8)
                    .bg(bg)
                    .children(|ui| {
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
                        message_row(ui, self.message, reduced, self.terms, self.snippet);
                    });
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

/// 邮件行的内容：未读圆点 | 发件人头像 | 发件人、时间 / 主题 / 预览。
///
/// 搜索时 `terms` 命中的文字加底色高亮；关键词只出现在正文里时，预览行换成正文命中处的片段。
fn message_row(
    ui: &mut Ui<'_>,
    m: &MessageSummary,
    reduced_motion: bool,
    terms: &[String],
    snippet: Option<&str>,
) {
    let unread = !m.flags.seen;
    let theme = ui.theme();
    let accent = theme.accent;
    let mark = search_mark_color(&theme);
    let weight = unread.then_some(FontWeight::SEMIBOLD);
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
    let from = m.from.as_ref().map_or("（无发件人）", |a| a.short());
    let from_email = m.from.as_ref().map_or("", |a| a.email.as_str());
    ui.column().pt(2).children(|ui| {
        sender_avatar(ui, from, from_email, 32.0);
    });
    ui.column().w_fill().gap(3).pl(4).children(|ui| {
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            match_line(ui, from, terms, mark, weight, false);
            ui.spacer();
            if m.has_attachments {
                ui.icon(IconName::Paperclip)
                    .text_color(theme.muted_foreground);
            }
            if star_t > 0.01 {
                ui.icon(IconName::Star)
                    .text_color(star_color(&theme).alpha(star_t));
            }
            // 未读邮件的时间用强调色，与左侧未读圆点呼应。
            let time_color = theme.muted_foreground.mix(accent, unread_t);
            ui.text(format::list_date(m.date))
                .text_sm()
                .tabular_nums(true)
                .text_color(time_color);
        });
        let subject = if m.subject.is_empty() {
            "（无主题）"
        } else {
            &m.subject
        };
        match_line(ui, subject, terms, mark, weight, false);
        match_line(ui, snippet.unwrap_or(&m.preview), terms, mark, None, true);
    });
}

/// 搜索命中处的底色：琥珀色半透明，浅色、深色主题下都和选中行的强调色区分得开。
fn search_mark_color(theme: &cpui::Theme) -> Color {
    theme
        .warning
        .alpha(if theme.is_dark() { 0.38 } else { 0.28 })
}

/// 单行截断显示的文字；`terms` 命中的部分加 `mark` 底色。
///
/// 没有命中时走普通 `ui.text`，外观与不搜索时完全一致。`secondary` 是小号次要文字（预览行）。
fn match_line(
    ui: &mut Ui<'_>,
    text: &str,
    terms: &[String],
    mark: Color,
    weight: Option<FontWeight>,
    secondary: bool,
) {
    let ranges: Vec<Range<usize>> = if terms.is_empty() {
        Vec::new()
    } else {
        match_ranges(text, terms)
    };
    if ranges.is_empty() {
        ui.text(text)
            .truncate()
            .when(secondary, |t| t.text_sm().muted())
            .when(weight.is_some(), |t| t.font_semibold());
        return;
    }
    ui.rich_text::<()>(|t| {
        let mut at = 0;
        for range in &ranges {
            if range.start > at {
                let run = t.text(&text[at..range.start]);
                if let Some(w) = weight {
                    run.font_weight(w);
                }
            }
            let run = t.text(&text[range.clone()]).bg(mark);
            if let Some(w) = weight {
                run.font_weight(w);
            }
            at = range.end;
        }
        if at < text.len() {
            let run = t.text(&text[at..]);
            if let Some(w) = weight {
                run.font_weight(w);
            }
        }
    })
    .truncate()
    .when(secondary, |t| t.text_sm().muted());
}

/// CPUI 颜色转 8 位 sRGB（忽略透明度）。
fn rgb8(color: Color) -> [u8; 3] {
    let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [c(color.r), c(color.g), c(color.b)]
}

/// 侧栏账户标题右侧的同步状态指示点（绿 = IDLE 在线，蓝 = 同步中，红 = 同步异常）。
///
/// 仅在状态切换时做 160ms 平滑色值过渡，稳态 0% CPU（不做持续呼吸闪烁）。
fn account_status_dot(ui: &mut Ui<'_>, account_id: AccountId, state: &AccountSyncState) {
    let (target_ok, target_sync, target_err, tip) = match state {
        AccountSyncState::Idle => (0.0, 0.0, 0.0, String::new()),
        AccountSyncState::Listening => (1.0, 0.0, 0.0, "实时推送已连接（IMAP IDLE）".to_owned()),
        AccountSyncState::Syncing(msg) => (0.0, 1.0, 0.0, msg.clone()),
        AccountSyncState::AuthFailed(msg) => (0.0, 0.0, 1.0, format!("需要重新授权：{msg}")),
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

/// 按窗口宽度算出侧栏与邮件列表这一帧实际用的宽度：放不下时先压邮件列表（到 LIST_MIN_W），
/// 再压侧栏（到 SIDEBAR_MIN_W），让阅读区尽量保有 READER_MIN_W。
fn fit_panes(window_w: f32, sidebar: f32, list: f32) -> (f32, f32) {
    let overflow = sidebar + list + READER_MIN_W - window_w;
    if overflow <= 0.0 {
        return (sidebar, list);
    }
    let from_list = overflow.min((list - LIST_MIN_W).max(0.0));
    let from_sidebar = (overflow - from_list).min((sidebar - SIDEBAR_MIN_W).max(0.0));
    (sidebar - from_sidebar, list - from_list)
}

/// 侧栏账户分组标题上“更多”菜单里的操作。
enum AccountMenu {
    Sync,
    Reauth,
    Remove,
}

/// 侧栏账户分组标题：彩色首字母头像 + 邮箱 + 同步状态点 + “更多”菜单（立即收取 / 移除账户）。
///
/// 移除账户收进菜单，不再在每个账户旁常驻一个垃圾桶图标，侧栏更安静，也不容易误点。
fn account_header(
    ui: &mut Ui<'_>,
    account: &Account,
    state: Option<&AccountSyncState>,
) -> Option<AccountMenu> {
    let mut action = None;
    let name = if account.display_name.trim().is_empty() {
        account.email.as_str()
    } else {
        account.display_name.as_str()
    };
    ui.row()
        .w_fill()
        .items_center()
        .pl(6)
        .pr(2)
        .pt(12)
        .pb(4)
        .gap(8)
        .children(|ui| {
            sender_avatar(ui, name, &account.email, 22.0);
            ui.column().w_fill().children(|ui| {
                ui.text(&account.email)
                    .text_sm()
                    .font_semibold()
                    .muted()
                    .truncate();
            });
            if let Some(state) = state {
                account_status_dot(ui, account.id, state);
            }
            let trigger = ui
                .button(format!("账户操作 {}", account.email))
                .icon(IconName::More)
                .small()
                .ghost()
                .icon_only()
                .tooltip("账户操作")
                .response();
            ui.dropdown_menu(&trigger).children(|ui| {
                if ui.menu_item("立即收取").icon(IconName::Refresh).clicked() {
                    action = Some(AccountMenu::Sync);
                }
                if ui
                    .menu_item("更新密码 / 重新授权…")
                    .icon(IconName::Shield)
                    .clicked()
                {
                    action = Some(AccountMenu::Reauth);
                }
                ui.menu_separator();
                if ui
                    .menu_item("移除账户…")
                    .icon(IconName::Trash)
                    .danger()
                    .clicked()
                {
                    action = Some(AccountMenu::Remove);
                }
            });
        });
    action
}

/// 侧栏底色：在背景上叠一层很淡的 muted，与右侧两栏区分开。
fn sidebar_background(t: &cpui::Theme) -> Color {
    t.background
        .mix(t.muted, if t.is_dark() { 0.45 } else { 0.6 })
}

/// 星标的琥珀色（深色主题稍亮一点）。
fn star_color(t: &cpui::Theme) -> Color {
    if t.is_dark() {
        Color::hex(0xfbbf24)
    } else {
        Color::hex(0xf59e0b)
    }
}

/// 工具栏里分隔两组图标按钮的竖线。
fn toolbar_divider(ui: &mut Ui<'_>) {
    let border = ui.theme().border;
    ui.row().w(1).h(18).mx(6).bg(border).children(|_| {});
}

/// 头像配色：同一个地址永远是同一种颜色，便于在列表里按颜色认人。
const AVATAR_HUES: [u32; 8] = [
    0x2563eb, 0x7c3aed, 0xdb2777, 0xea580c, 0x059669, 0x0891b2, 0x4f46e5, 0xca8a04,
];

fn avatar_hue(key: &str) -> Color {
    // FNV-1a：稳定、跨平台一致，不受 HashMap 随机种子影响。
    let hash = key
        .trim()
        .to_lowercase()
        .bytes()
        .fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
    Color::hex(AVATAR_HUES[hash as usize % AVATAR_HUES.len()])
}

/// 头像上的字：名字里第一个字母或汉字（英文转大写）；没有就用 `?`。
fn avatar_initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map_or_else(|| "?".to_owned(), |c| c.to_uppercase().collect())
}

/// 彩色首字母圆形头像（发件人 / 账户）。颜色由邮箱地址决定，文字取名字首字。
fn sender_avatar(ui: &mut Ui<'_>, name: &str, key: &str, size: f32) {
    let t = ui.theme();
    let hue = avatar_hue(if key.is_empty() { name } else { key });
    let (bg, fg) = if t.is_dark() {
        (
            t.background.mix(hue, 0.34),
            hue.mix(Color::hex(0xffffff), 0.55),
        )
    } else {
        (
            t.background.mix(hue, 0.15),
            hue.mix(Color::hex(0x000000), 0.1),
        )
    };
    ui.row()
        .size(size, size)
        .center()
        .rounded(size / 2.0)
        .bg(bg)
        .children(|ui| {
            ui.text(avatar_initial(name))
                .text_size((size * 0.44).round().max(11.0))
                .font_semibold()
                .text_color(fg);
        });
}

/// 按附件扩展名挑一个更贴切的图标。
fn attachment_icon(filename: &str) -> IconName {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "heic" => IconName::FileImage,
        "zip" | "rar" | "7z" | "gz" | "tar" | "xz" => IconName::FileArchive,
        "mp3" | "wav" | "flac" | "m4a" | "ogg" => IconName::FileAudio,
        "mp4" | "mov" | "avi" | "mkv" | "webm" => IconName::FileVideo,
        "pdf" | "doc" | "docx" | "txt" | "md" | "rtf" | "odt" => IconName::FileText,
        "xls" | "xlsx" | "csv" | "ods" => IconName::FileData,
        _ => IconName::File,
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
    // 遵循 RFC 5322：存在 Reply-To 时优先回复 Reply-To，否则回复 From。
    let to_list: Vec<String> = if !message.reply_to.is_empty() {
        message.reply_to.iter().map(|a| a.email.clone()).collect()
    } else {
        message.from.iter().map(|a| a.email.clone()).collect()
    };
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
    let references =
        build_references_chain(message.references.as_deref(), message.message_id.as_deref());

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

/// 清理附件文件名里的路径穿越、Bidi/RLO 控制字符、Windows 保留设备名、非法字符及尾部点空格，确保写入安全。
fn sanitize_filename(name: &str) -> String {
    sanitize_attachment_filename(name)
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
#[path = "snapshot_tests.rs"]
mod snapshot_tests;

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
    fn fit_panes_shrinks_list_then_sidebar() {
        // 宽窗口：保持用户设定的宽度。
        assert_eq!(fit_panes(1240.0, 228.0, 380.0), (228.0, 380.0));
        // 稍窄：只压邮件列表。
        assert_eq!(fit_panes(940.0, 228.0, 380.0), (228.0, 352.0));
        // 更窄：列表到底后再压侧栏。
        assert_eq!(fit_panes(870.0, 228.0, 380.0), (210.0, LIST_MIN_W));
        // 再窄也不低于两栏的最小宽度。
        assert_eq!(fit_panes(600.0, 228.0, 380.0), (SIDEBAR_MIN_W, LIST_MIN_W));
    }

    #[test]
    fn avatar_initial_and_hue_are_stable() {
        assert_eq!(avatar_initial("韩梅梅"), "韩");
        assert_eq!(avatar_initial("\"li lei\" "), "L");
        assert_eq!(avatar_initial("  "), "?");
        assert_eq!(avatar_hue("A@Example.com"), avatar_hue("a@example.com "));
    }

    #[test]
    fn sanitize_filename_strips_traversal_and_invalid_chars() {
        assert_eq!(sanitize_filename("../../evil:file?.pdf"), "evil_file_.pdf");
        assert_eq!(sanitize_filename(".."), "attachment");
        assert_eq!(sanitize_filename("电子发票-2026.pdf"), "电子发票-2026.pdf");
        assert_eq!(
            sanitize_filename("invoice\u{202E}fdp.exe"),
            "invoicefdp.exe"
        );
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("doc.pdf. ."), "doc.pdf");
    }

    #[test]
    fn reply_draft_honors_reply_to_and_preserves_references_chain() {
        use mail_core::model::{Address, Flags};
        let msg = MessageSummary {
            id: 42,
            account_id: 1,
            folder_id: 2,
            uid: 10,
            message_id: Some("leaf@example.com".into()),
            subject: "周报".into(),
            from: Some(Address::new("通知", "noreply@example.com")),
            reply_to: vec![Address::new("客服", "support@example.com")],
            to: vec![
                Address::new("我", "me@example.com"),
                Address::new("同事", "peer@example.com"),
            ],
            cc: vec![Address::new("抄送", "cc@example.com")],
            date: 1_700_000_000,
            preview: String::new(),
            flags: Flags::default(),
            has_attachments: false,
            size: 128,
            in_reply_to: Some("mid@example.com".into()),
            references: Some("<root@example.com> <mid@example.com>".into()),
            sender_auth_aligned: true,
        };
        let draft = reply_draft(&msg, "正文", "me@example.com", "", true);
        assert_eq!(draft.to, "support@example.com");
        assert_eq!(draft.cc, "peer@example.com, cc@example.com");
        assert_eq!(draft.in_reply_to.as_deref(), Some("leaf@example.com"));
        assert_eq!(
            draft.references.as_deref(),
            Some("<root@example.com> <mid@example.com> <leaf@example.com>")
        );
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
