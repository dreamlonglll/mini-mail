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
    App, AppControl, Appearance, Bitmap, Color, CursorIcon, FileDialog, FileDialogOutcome, Frame,
    IconName, Key, Keymap, Options, Rect, Shortcut, Sizing, Ui, Waker, Window,
};
use cpui_desktop::{SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use mail_core::model::{
    Account, AccountId, Address, AppSettings, Attachment, Folder, FolderId, FolderRole, MessageId,
    MessageSummary, MotionPreference, ThemeMode,
};
use mail_core::remote_fetch::RemoteImageLoader;
use mail_core::smtp::{OutgoingAttachment, build_mime_message};
use mail_core::store::{Store, default_data_dir};
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::vault::Vault;

use crate::body::{BODY_TAG, BodyView, render_fallback_body};
use crate::compose::{ComposeAction, ComposeCommand, ComposeFocus, ComposeState, SendOutcome};
use crate::settings::{SettingsAction, SettingsDialog};
use crate::wizard::{AccountWizard, WizardSubmission};
use crate::{demo, format, icon, motion, platform};

/// 单实例、托盘、通知共用的应用标识。
pub const APP_ID: &str = "io.github.dreamlonglll.minimail";

/// 三栏顶部标题栏的统一高度：侧栏、邮件列表、阅读区的首行底边对齐成一条线。
const PANE_HEADER_H: f32 = 52.0;
/// 邮件列表行高（舒适模式，含行与行之间 2px 的留白）。
const MESSAGE_ROW_H: f32 = 84.0;
/// 邮件列表紧凑行高（隐藏预览行）。
const MESSAGE_ROW_COMPACT_H: f32 = 58.0;
/// 列表时间分组标题行高。
const LIST_GROUP_HEADER_H: f32 = 26.0;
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
const PERMANENT_DELETE_DIALOG: &str = "permanent-delete-message";
const SAVE_ATTACHMENT_DIALOG: &str = "save-attachment";
const SAVE_ALL_ATTACHMENTS_DIALOG: &str = "save-all-attachments";
/// 软删除与移动的撤销窗口时长。
const UNDO_WINDOW: Duration = Duration::from_secs(5);
/// 搜索输入防抖延迟：打字停顿后触发 FTS5 查询，避免每个按键都全库检索。
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);
/// 正文阅读缩放范围与快捷键单步增减幅度。
const MIN_BODY_ZOOM: f32 = 0.5;
const MAX_BODY_ZOOM: f32 = 2.5;
const BODY_ZOOM_STEP: f32 = 0.1;
/// 附件图片缩略图解码原始字节上限（10 MiB，避免超大图片占用过多内存）。
const MAX_THUMB_RAW_BYTES: usize = 10 * 1024 * 1024;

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
        Undo = "undo",
        ZoomIn = "zoom-in",
        ZoomOut = "zoom-out",
        ZoomReset = "zoom-reset",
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
        .bind("mod-z", Command::Undo)
        .bind("mod-=", Command::ZoomIn)
        .bind("mod--", Command::ZoomOut)
        .bind("mod-0", Command::ZoomReset)
        .bind("mod-enter", ComposeCommand::Send)
        .bind("mod-s", ComposeCommand::SaveDraft)
        .bind("escape", ComposeCommand::Close)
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
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Archive,
    MoveTo(FolderId),
    ToggleFlag,
    Delete,
    ToggleSeen,
}

/// 邮件列表行上的悬停快捷操作或右键菜单动作。
#[derive(Clone, Copy)]
enum RowAction {
    EditDraft,
    DiscardDraft,
    Reply,
    ReplyAll,
    Forward,
    ToggleSeen,
    ToggleFlag,
    Archive,
    MoveTo(FolderId),
    Delete,
}

/// 邮件列表的快速筛选条件。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum ListFilter {
    #[default]
    All,
    Unread,
    Flagged,
    HasAttachments,
}

impl ListFilter {
    fn matches(self, m: &MessageSummary) -> bool {
        match self {
            ListFilter::All => true,
            ListFilter::Unread => !m.flags.seen,
            ListFilter::Flagged => m.flags.flagged,
            ListFilter::HasAttachments => m.has_attachments,
        }
    }

    fn label(self) -> &'static str {
        match self {
            ListFilter::All => "全部",
            ListFilter::Unread => "未读",
            ListFilter::Flagged => "星标",
            ListFilter::HasAttachments => "有附件",
        }
    }
}

/// 虚拟列表中的扁平展示项：时间分组标题或邮件行（指向 `MailApp::list` 下标）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListRowItem {
    Group(&'static str),
    Message(usize),
}

/// 侧栏文件夹树中的一条可见节点。
struct FolderTreeRow<'a> {
    folder: &'a Folder,
    depth: usize,
    has_children: bool,
}

/// 当前打开邮件的头部附件与图片缩略图缓存（避免每帧查 SQLite 与重复解码图片）。
struct OpenedMessageCache {
    message_id: MessageId,
    has_body: bool,
    attachments: Vec<Attachment>,
    thumbs: HashMap<usize, Bitmap>,
}

/// 可在 5 秒内撤销的移动或软删除操作（到期或退出前才提交给远端 IMAP）。
struct PendingUndo {
    message_id: MessageId,
    account_id: AccountId,
    orig_folder_id: FolderId,
    dest_folder_id: FolderId,
    orig_uid: u32,
    is_trash: bool,
    expires_at: Instant,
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
    autostart_cached: bool,
    applied_theme: Option<ThemeMode>,
    settings_dialog: SettingsDialog,
    trusted_senders_cache: Vec<String>,
    known_contacts_cache: Vec<Address>,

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
    pending_scroll_to_selected: bool,
    reset_reader_scroll: bool,
    query: String,
    search_dirty_at: Option<Instant>,
    search_all_folders: bool,
    list_filter: ListFilter,
    collapsed_accounts: HashSet<AccountId>,
    collapsed_folders: HashSet<FolderId>,
    demo_card_collapsed: bool,
    sidebar_width: f32,
    list_width: f32,

    body: Option<BodyView>,
    opened_cache: Option<OpenedMessageCache>,
    header_details_expanded: bool,
    body_zoom: f32,
    /// 本帧鼠标悬停在正文链接上时的真实网址（阅读区左下角防钓鱼提示用）。
    hovered_link: Option<String>,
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
    /// 阅读区底色：绘制正文时用它修圆白底“信纸”的四角（深色主题下才看得出来）。
    reader_background: Color,

    wizard: AccountWizard,
    /// 等待二次确认删除的账户 `(id, email)`。
    pending_delete_account: Option<(AccountId, String)>,
    /// 等待二次确认永久删除的邮件 `(id, subject)`。
    pending_permanent_delete: Option<(MessageId, String)>,
    /// 5 秒撤销窗口内挂起的移动/软删除操作。
    pending_undo: Option<PendingUndo>,

    compose: ComposeState,
    compose_open: bool,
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
        let autostart_cached = platform::autostart_enabled();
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
            autostart_cached,
            applied_theme: None,
            settings_dialog: SettingsDialog::default(),
            trusted_senders_cache: Vec::new(),
            known_contacts_cache: Vec::new(),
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
            pending_scroll_to_selected: false,
            reset_reader_scroll: false,
            query: String::new(),
            search_dirty_at: None,
            search_all_folders: false,
            list_filter: ListFilter::All,
            collapsed_accounts: HashSet::new(),
            collapsed_folders: HashSet::new(),
            demo_card_collapsed: false,
            sidebar_width: 228.0,
            list_width: 380.0,
            body: None,
            opened_cache: None,
            header_details_expanded: false,
            body_zoom: 1.0,
            hovered_link: None,
            remote_loader: None,
            allowed_remote_messages: HashSet::new(),
            prefer_plain_text,
            pending_save_attachment: None,
            pending_save_all: None,
            reader_viewport: None,
            body_rect: None,
            reader_background: Color::hex(0xffffff),
            wizard: AccountWizard::default(),
            pending_delete_account: None,
            pending_permanent_delete: None,
            pending_undo: None,
            compose: ComposeState::default(),
            compose_open: false,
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
        self.known_contacts_cache = self.store.known_contacts(200).unwrap_or_default();
    }

    fn clear_opened_body(&mut self) {
        self.body = None;
        self.body_rect = None;
        self.opened_cache = None;
        self.hovered_link = None;
        self.header_details_expanded = false;
    }

    fn ensure_opened_cache(&mut self, message_id: MessageId) {
        if self
            .opened_cache
            .as_ref()
            .is_some_and(|c| c.message_id == message_id)
        {
            return;
        }
        let body = self.store.body(message_id).ok().flatten();
        let has_body = self.demo_mode || body.is_some();
        let attachments: Vec<Attachment> = body
            .map(|b| b.attachments)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| !a.inline || a.content_id.is_none())
            .collect();
        let mut thumbs = HashMap::new();
        for att in &attachments {
            if is_previewable_image(&att.filename, &att.mime_type)
                && att.size <= MAX_THUMB_RAW_BYTES
                && let Ok(Some(data)) = self.store.attachment_data(message_id, att.index)
                && let Some(bmp) =
                    decode_attachment_thumbnail(&att.filename, &att.mime_type, &data.data)
            {
                thumbs.insert(att.index, bmp);
            }
        }
        self.opened_cache = Some(OpenedMessageCache {
            message_id,
            has_body,
            attachments,
            thumbs,
        });
    }

    fn step_body_zoom(&mut self, delta: f32) {
        let next = ((self.body_zoom + delta) * 20.0).round() / 20.0;
        self.body_zoom = next.clamp(MIN_BODY_ZOOM, MAX_BODY_ZOOM);
    }

    fn open_attachment_directly(
        &mut self,
        ui: &mut Ui<'_>,
        message_id: MessageId,
        index: usize,
        filename: &str,
    ) {
        let safe = sanitize_filename(filename);
        if !platform::is_safe_to_open_directly(Path::new(&safe)) {
            ui.toast(format!(
                "出于安全考虑，禁止直接运行「{safe}」，请点击右侧下载图标另存为后检查"
            ))
            .warning();
            return;
        }
        let data = match self.store.attachment_data(message_id, index) {
            Ok(Some(data)) => data,
            Ok(None) => {
                ui.toast(format!("本地未找到附件「{safe}」的数据")).danger();
                return;
            }
            Err(err) => {
                ui.toast(format!("读取附件失败：{err}")).danger();
                return;
            }
        };
        let dir = std::env::temp_dir()
            .join("mini-mail-attachments")
            .join(format!("msg-{message_id}-{index}"));
        if let Err(err) = std::fs::create_dir_all(&dir) {
            ui.toast(format!("创建临时目录失败：{err}")).danger();
            return;
        }
        let target = dir.join(&safe);
        if let Err(err) = std::fs::write(&target, &data.data) {
            ui.toast(format!("写出临时附件失败：{err}")).danger();
            return;
        }
        if let Err(err) = platform::open_file(&target) {
            ui.toast(err).danger();
        }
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

    fn visible_message_ids(&self) -> Vec<MessageId> {
        self.list
            .iter()
            .filter(|m| self.list_filter.matches(m))
            .map(|m| m.id)
            .collect()
    }

    fn step_selection(&mut self, delta: isize) {
        let visible = self.visible_message_ids();
        if visible.is_empty() {
            return;
        }
        let next_idx = match self
            .selected
            .and_then(|id| visible.iter().position(|&vid| vid == id))
        {
            Some(i) => (i as isize + delta).clamp(0, (visible.len() - 1) as isize) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    visible.len() - 1
                }
            }
        };
        let target_id = visible[next_idx];
        if self.selected != Some(target_id) {
            self.select_message(target_id);
        }
        self.pending_scroll_to_selected = true;
    }

    fn select_edge(&mut self, first: bool) {
        let visible = self.visible_message_ids();
        let target = if first {
            visible.first().copied()
        } else {
            visible.last().copied()
        };
        if let Some(id) = target {
            if self.selected != Some(id) {
                self.select_message(id);
            }
            self.pending_scroll_to_selected = true;
        }
    }

    /// 刷新搜索或筛选结果，仅在当前阅读邮件已不在结果中时才清空阅读区。
    fn reload_list_preserving_selection(&mut self) {
        self.reload_list();
        self.prune_selection_if_filtered_out();
    }

    fn prune_selection_if_filtered_out(&mut self) {
        if let Some(id) = self.selected
            && !self
                .list
                .iter()
                .any(|m| m.id == id && self.list_filter.matches(m))
        {
            self.selected = None;
            self.clear_opened_body();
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
                    if self
                        .opened_cache
                        .as_ref()
                        .is_some_and(|c| c.message_id == message_id)
                    {
                        self.opened_cache = None;
                    }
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
        self.search_dirty_at = None;
        self.search_all_folders = false;
        self.list_filter = ListFilter::All;
        self.selected = None;
        self.clear_opened_body();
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

    /// 内存中原地更新邮件已读状态与文件夹/收件箱未读计数，避免切信时整库重查。
    fn apply_seen_in_memory(&mut self, id: MessageId, folder_id: FolderId, next_seen: bool) {
        if let Some(m) = self.list.iter_mut().find(|m| m.id == id) {
            m.flags.seen = next_seen;
        }
        let mut is_inbox = false;
        if let Some(f) = self.folders.iter_mut().find(|f| f.id == folder_id) {
            is_inbox = f.role == FolderRole::Inbox;
            if next_seen {
                f.unread = f.unread.saturating_sub(1);
            } else {
                f.unread = f.unread.saturating_add(1);
            }
        }
        if is_inbox {
            if next_seen {
                self.inbox_unread = self.inbox_unread.saturating_sub(1);
            } else {
                self.inbox_unread = self.inbox_unread.saturating_add(1);
            }
        }
    }

    fn select_message(&mut self, id: MessageId) {
        let info = self.message_by_id(id);
        let was_unseen = info.as_ref().is_some_and(|m| !m.flags.seen);
        if self.selected != Some(id) {
            self.selected = Some(id);
            self.clear_opened_body();
            self.reset_reader_scroll = true;
        }
        if was_unseen {
            if let Err(e) = self.store.set_seen(id, true) {
                log::warn!("标记已读失败：{e}");
            } else if let Some(msg) = &info {
                self.apply_seen_in_memory(id, msg.folder_id, true);
            }
        }
        if !self.demo_mode
            && let Some(msg) = info
        {
            self.ensure_opened_cache(msg.id);
            let has_body = self
                .opened_cache
                .as_ref()
                .is_some_and(|c| c.message_id == msg.id && c.has_body);
            if let Some(engine) = &self.sync_engine {
                if was_unseen {
                    engine.set_seen(msg.account_id, msg.folder_id, msg.uid, true);
                }
                if !has_body && !self.loading_bodies.contains(&msg.id) {
                    self.body_errors.remove(&msg.id);
                    self.loading_bodies.insert(msg.id);
                    engine.fetch_body(msg.account_id, msg.folder_id, msg.id, msg.uid);
                }
            }
        }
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
                self.clear_opened_body();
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
        self.clear_opened_body();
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
        self.clear_opened_body();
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
        self.clear_opened_body();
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
        let state = (self.inbox_unread, self.autostart_cached, muted);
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

        self.compose_open = app.windows().contains(&compose_window());
        self.flush_expired_undo();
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
                        let enable = !self.autostart_cached;
                        match platform::set_autostart(enable) {
                            Ok(()) => {
                                self.autostart_cached = enable;
                                self.tray_state = None;
                            }
                            Err(error) => log::warn!("{error}"),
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
                self.pending_scroll_to_selected = true;
            }
            Self::open_main(app);
        }

        self.refresh_tray();
        if self.quit_requested {
            self.flush_pending_undo();
            self.sync_engine = None;
            app.quit();
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == compose_window() {
            if self.compose.is_sending() {
                self.compose.set_error("邮件正在发送中，请等待完成");
                return false;
            }
            if self.compose.should_confirm_close() {
                self.compose.request_close_confirm();
                return false;
            }
            self.compose_open = false;
            return true;
        }
        if window == Window::MAIN {
            // 窗口关了就不再需要正文的排版与像素。
            self.clear_opened_body();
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
            // HTML 正文总是白底排版；修圆四角，深色主题下像一张浮在面板上的信纸，而不是生硬的白块。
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
        self.flush_expired_undo();
        if let Some(undo) = &self.pending_undo {
            let remaining = undo.expires_at.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                ui.request_repaint_after(remaining);
            }
        }
        ui.set_action_enabled(Command::Compose, has_accounts);
        ui.set_action_enabled(Command::Fetch, has_accounts);
        ui.set_action_enabled(Command::Delete, has_selection);
        ui.set_action_enabled(Command::NextMessage, !self.list.is_empty());
        ui.set_action_enabled(Command::PrevMessage, !self.list.is_empty());
        ui.set_action_enabled(Command::ReplyAll, has_selection);
        ui.set_action_enabled(Command::TogglePlainText, has_selection);
        ui.set_action_enabled(Command::Undo, self.pending_undo.is_some());
        ui.set_action_enabled(
            Command::ZoomIn,
            has_selection && self.body_zoom < MAX_BODY_ZOOM - 0.001,
        );
        ui.set_action_enabled(
            Command::ZoomOut,
            has_selection && self.body_zoom > MIN_BODY_ZOOM + 0.001,
        );
        ui.set_action_enabled(
            Command::ZoomReset,
            has_selection && (self.body_zoom - 1.0).abs() > 0.001,
        );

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
            self.autostart_cached = platform::autostart_enabled();
            self.settings_dialog.open(ui, &self.accounts);
        }
        if ui.action(Command::Delete)
            && let Some(id) = self.selected
        {
            self.delete_with_feedback(ui, id);
        }
        if ui.action(Command::Undo) {
            self.perform_undo(ui);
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
        if ui.action(Command::ZoomIn) && has_selection {
            self.step_body_zoom(BODY_ZOOM_STEP);
        }
        if ui.action(Command::ZoomOut) && has_selection {
            self.step_body_zoom(-BODY_ZOOM_STEP);
        }
        if ui.action(Command::ZoomReset) && has_selection {
            self.body_zoom = 1.0;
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
            if self.accounts.is_empty() {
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
            self.autostart_cached,
            &self.trusted_senders_cache,
            &self.accounts,
            self.demo_mode,
            self.reduced_motion,
        );
        self.handle_settings_action(ui, settings_action);
        self.delete_account_dialog(ui);
        self.permanent_delete_dialog(ui);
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

    /// 搜索防抖到期后立即触发列表重查（保留当前阅读区选中态）；未到期则预约下一次重绘。
    fn flush_search_debounce(&mut self, ui: &mut Ui<'_>) {
        if let Some(since) = self.search_dirty_at {
            let elapsed = since.elapsed();
            if elapsed >= SEARCH_DEBOUNCE {
                self.search_dirty_at = None;
                self.reload_list_preserving_selection();
            } else {
                ui.request_repaint_after(SEARCH_DEBOUNCE - elapsed);
            }
        }
    }

    /// 邮件列表顶部的搜索条：搜索框（内嵌清除按钮、200ms 防抖）+ “全库”范围切换开关。
    fn search_bar(&mut self, ui: &mut Ui<'_>) {
        self.flush_search_debounce(ui);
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
                        .aria_label("搜索邮件")
                        .icon(IconName::Search)
                        .w_fill()
                        .disabled(!has_accounts)
                        .response();
                    if search.changed() {
                        if self.query.trim().is_empty() {
                            self.search_dirty_at = None;
                            self.reload_list_preserving_selection();
                        } else {
                            self.search_dirty_at = Some(Instant::now());
                            ui.request_repaint_after(SEARCH_DEBOUNCE);
                        }
                    }
                    // 在搜索框按 Enter 立即刷新防抖中的查询，按 Enter 或 ↓ 把焦点交出方便用方向键浏览结果。
                    if search.submitted()
                        || (search.focused() && ui.input().keys.contains(&Key::Down))
                    {
                        if self.search_dirty_at.take().is_some() {
                            self.reload_list_preserving_selection();
                        }
                        ui.clear_focus();
                        if self.selected.is_none() && !self.list.is_empty() {
                            self.select_edge(true);
                        }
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
                            self.search_dirty_at = None;
                            self.search_all_folders = false;
                            self.reload_list_preserving_selection();
                        }
                    }
                });

                let scope_tip = if self.search_all_folders {
                    "搜索范围：全部文件夹（点击切回当前文件夹）"
                } else {
                    "搜索范围：当前文件夹（点击切换为全部文件夹全文搜索）"
                };
                if ui
                    .toggle(&mut self.search_all_folders, "全库搜索")
                    .icon(IconName::Layers)
                    .outline()
                    .icon_only()
                    .disabled(!has_accounts)
                    .tooltip(scope_tip)
                    .changed()
                {
                    self.search_dirty_at = None;
                    self.reload_list_preserving_selection();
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
                    self.autostart_cached = enable;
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

    /// 演示模式提示卡（侧栏底部）：支持一键收起为紧凑单行条，避免在矮窗口占据过多侧栏空间。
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
        let mut toggle_collapse = false;
        ui.row().w_fill().px(10).pb(6).children(|ui| {
            if self.demo_card_collapsed {
                ui.row()
                    .w_fill()
                    .px(8)
                    .py(4)
                    .gap(4)
                    .items_center()
                    .rounded(8)
                    .bg(bg)
                    .border(1, t.accent.alpha(0.22))
                    .opacity(p)
                    .children(|ui| {
                        ui.icon(IconName::Info).text_color(t.accent);
                        ui.text("演示模式").text_sm().font_semibold().truncate();
                        ui.spacer();
                        if ui
                            .button("展开演示提示")
                            .icon(IconName::ChevronUp)
                            .small()
                            .ghost()
                            .icon_only()
                            .tooltip("展开演示模式提示")
                            .clicked()
                        {
                            toggle_collapse = true;
                        }
                        if ui.button("退出").small().ghost().clicked() {
                            leave = true;
                        }
                    });
            } else {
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
                            ui.spacer();
                            if ui
                                .button("收起演示提示")
                                .icon(IconName::ChevronDown)
                                .small()
                                .ghost()
                                .icon_only()
                                .tooltip("收起演示模式提示")
                                .clicked()
                            {
                                toggle_collapse = true;
                            }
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
            }
        });
        if toggle_collapse {
            self.demo_card_collapsed = !self.demo_card_collapsed;
        }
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
        let mut toggle_account: Option<AccountId> = None;
        let mut toggle_folder: Option<FolderId> = None;
        let mut open_wizard = false;
        let has_accounts = !self.accounts.is_empty();

        let t = ui.theme();
        let pane_bg = sidebar_background(&t);
        let mut local = t;
        local.muted = pane_bg.mix(t.accent, if t.is_dark() { 0.24 } else { 0.12 });
        let mut subdued_badge_theme = local;
        subdued_badge_theme.muted_foreground = t.muted_foreground.alpha(0.45);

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
                    for account in &self.accounts {
                        let sync_state = self.account_states.get(&account.id).cloned();
                        let acc_folders = self.folders_of(account.id);
                        // 账户级未读数排除垃圾邮件与已删除，避免噪音数字掩盖真实未读。
                        let account_unread: u32 = acc_folders
                            .iter()
                            .filter(|f| !matches!(f.role, FolderRole::Junk | FolderRole::Trash))
                            .map(|f| f.unread)
                            .sum();
                        let is_collapsed = self.collapsed_accounts.contains(&account.id);
                        let tree_rows = if is_collapsed {
                            Vec::new()
                        } else {
                            visible_folder_tree(&acc_folders, &self.collapsed_folders)
                        };
                        ui.key(account.id, |ui| {
                            let action = account_header(
                                ui,
                                account,
                                (!self.demo_mode).then_some(sync_state.as_ref()).flatten(),
                                account_unread,
                                is_collapsed,
                            );
                            match action {
                                Some(AccountMenu::ToggleCollapse) => {
                                    toggle_account = Some(account.id);
                                }
                                Some(AccountMenu::Sync) => sync_account = Some(account.id),
                                Some(AccountMenu::Remove) => {
                                    ask_delete = Some((account.id, account.email.clone()));
                                }
                                None => {}
                            }
                            if !self.demo_mode
                                && let Some(AccountSyncState::Error(msg)) = &sync_state
                            {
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
                                        ui.text(msg).text_sm().text_color(t.danger).truncate();
                                        ui.spacer();
                                        if ui.button("重试").small().link().clicked() {
                                            sync_account = Some(account.id);
                                        }
                                    });
                            }
                            for node in tree_rows {
                                let f = node.folder;
                                let folder_collapsed = self.collapsed_folders.contains(&f.id);
                                ui.key(f.id, |ui| {
                                    ui.row()
                                        .w_fill()
                                        .pl(node.depth as f32 * 14.0)
                                        .gap(2)
                                        .items_center()
                                        .children(|ui| {
                                            if node.depth > 0 {
                                                let guide = ui.theme().border;
                                                ui.row()
                                                    .w(1)
                                                    .h(18)
                                                    .mr(4)
                                                    .bg(guide)
                                                    .children(|_| {});
                                            }
                                            if node.has_children {
                                                let chev = if folder_collapsed {
                                                    IconName::ChevronRight
                                                } else {
                                                    IconName::ChevronDown
                                                };
                                                let tip = if folder_collapsed {
                                                    "展开子文件夹"
                                                } else {
                                                    "收起子文件夹"
                                                };
                                                let mut tiny = ui.theme();
                                                tiny.control_height_sm = 20.0;
                                                if ui.with_theme(tiny, |ui| {
                                                    ui.button(format!("{tip} {}", f.display_name()))
                                                        .icon(chev)
                                                        .small()
                                                        .ghost()
                                                        .icon_only()
                                                        .tooltip(tip)
                                                        .clicked()
                                                }) {
                                                    toggle_folder = Some(f.id);
                                                }
                                            }
                                            match f.role {
                                                FolderRole::Inbox if f.unread > 0 => {
                                                    // 收件箱未读使用高辨识度强调色徽标，与垃圾箱区分。
                                                    let accent = t.accent;
                                                    ui.stack().w_fill().items_center().children(
                                                        |ui| {
                                                            ui.sidebar_item(
                                                                &mut folder,
                                                                f.id,
                                                                f.display_name(),
                                                            )
                                                            .icon(folder_icon(f));
                                                            ui.row()
                                                                .justify_self_end()
                                                                .pr(8)
                                                                .children(|ui| {
                                                                    ui.row()
                                                                        .px(6)
                                                                        .py(1)
                                                                        .rounded_full()
                                                                        .bg(accent.alpha(
                                                                            if t.is_dark() {
                                                                                0.26
                                                                            } else {
                                                                                0.14
                                                                            },
                                                                        ))
                                                                        .children(|ui| {
                                                                            ui.text(f.unread)
                                                                                .text_size(11)
                                                                                .font_semibold()
                                                                                .tabular_nums(true)
                                                                                .text_color(accent);
                                                                        });
                                                                });
                                                        },
                                                    );
                                                }
                                                FolderRole::Junk | FolderRole::Trash
                                                    if f.unread > 0 =>
                                                {
                                                    // 垃圾邮件/已删除未读弱化对比度，不与收件箱争抢注意力。
                                                    ui.with_theme(subdued_badge_theme, |ui| {
                                                        ui.sidebar_item(
                                                            &mut folder,
                                                            f.id,
                                                            f.display_name(),
                                                        )
                                                        .icon(folder_icon(f))
                                                        .badge(f.unread);
                                                    });
                                                }
                                                _ => {
                                                    ui.sidebar_item(
                                                        &mut folder,
                                                        f.id,
                                                        f.display_name(),
                                                    )
                                                    .icon(folder_icon(f))
                                                    .when(f.unread > 0, |item| {
                                                        item.badge(f.unread)
                                                    });
                                                }
                                            }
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

        if let Some(id) = toggle_account
            && !self.collapsed_accounts.remove(&id)
        {
            self.collapsed_accounts.insert(id);
        }
        if let Some(id) = toggle_folder
            && !self.collapsed_folders.remove(&id)
        {
            self.collapsed_folders.insert(id);
        }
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

    fn permanent_delete_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some((id, subject)) = self.pending_permanent_delete.clone() else {
            return;
        };
        let shown_subject = if subject.trim().is_empty() {
            "（无主题）".to_owned()
        } else {
            subject
        };
        let confirmed = ui
            .alert_dialog(PERMANENT_DELETE_DIALOG, "永久删除这封邮件？")
            .description(format!(
                "「{shown_subject}」将从本地与服务器彻底删除，无法撤销。"
            ))
            .cancel("取消")
            .confirm("永久删除")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_permanent_delete = None;
            self.delete_permanently(ui, id);
        } else if ui.dialog_dismissed(PERMANENT_DELETE_DIALOG) {
            self.pending_permanent_delete = None;
        }
    }

    fn any_main_dialog_open(&self, ui: &Ui<'_>) -> bool {
        ui.is_dialog_open(crate::settings::DIALOG_KEY)
            || ui.is_dialog_open(crate::wizard::DIALOG_KEY)
            || ui.is_dialog_open(DELETE_ACCOUNT_DIALOG)
            || ui.is_dialog_open(PERMANENT_DELETE_DIALOG)
    }

    fn archive_folder_for(&self, account_id: AccountId) -> Option<FolderId> {
        self.folders
            .iter()
            .find(|f| f.account_id == account_id && f.role == FolderRole::Archive && f.selectable)
            .map(|f| f.id)
    }

    fn trash_folder_for(&self, account_id: AccountId) -> Option<FolderId> {
        self.folders
            .iter()
            .find(|f| f.account_id == account_id && f.role == FolderRole::Trash && f.selectable)
            .map(|f| f.id)
    }

    fn message_location_badge(&self, msg: &MessageSummary) -> Option<String> {
        let folder_name = self
            .folder_by_id(msg.folder_id)
            .map(|f| f.display_name().to_owned())?;
        if self.accounts.len() > 1
            && let Some(acc) = self.accounts.iter().find(|a| a.id == msg.account_id)
        {
            let acc_short = acc.email.split('@').next().unwrap_or(&acc.email);
            Some(format!("{acc_short} · {folder_name}"))
        } else {
            Some(folder_name)
        }
    }

    /// 邮件列表快速筛选条（全部 / 未读 / 星标 / 有附件）与列表密度切换。
    fn filter_bar(&mut self, ui: &mut Ui<'_>) {
        let mut next_filter = self.list_filter;
        let mut toggle_compact = false;
        let t = ui.theme();
        let mut chip_theme = t;
        chip_theme.control_height_sm = 24.0;
        ui.with_theme(chip_theme, |ui| {
            ui.row()
                .w_fill()
                .px(12)
                .pb(6)
                .gap(4)
                .items_center()
                .children(|ui| {
                    for filter in [
                        ListFilter::All,
                        ListFilter::Unread,
                        ListFilter::Flagged,
                        ListFilter::HasAttachments,
                    ] {
                        let active = self.list_filter == filter;
                        let clicked = if active {
                            let mut active_th = ui.theme();
                            active_th.secondary = t
                                .background
                                .mix(t.accent, if t.is_dark() { 0.28 } else { 0.14 });
                            active_th.secondary_foreground = t.accent;
                            ui.with_theme(active_th, |ui| {
                                ui.button(filter.label()).small().clicked()
                            })
                        } else {
                            ui.button(filter.label()).small().ghost().clicked()
                        };
                        if clicked {
                            next_filter = filter;
                        }
                    }
                    ui.spacer();
                    let compact_tip = if self.settings.compact_list {
                        "当前：紧凑列表（点击切换为舒适模式）"
                    } else {
                        "当前：舒适列表（点击切换为紧凑模式）"
                    };
                    let mut compact = self.settings.compact_list;
                    if ui
                        .toggle(&mut compact, "紧凑列表")
                        .icon(IconName::List)
                        .small()
                        .icon_only()
                        .tooltip(compact_tip)
                        .changed()
                    {
                        toggle_compact = true;
                    }
                });
        });
        if next_filter != self.list_filter {
            self.list_filter = next_filter;
            self.prune_selection_if_filtered_out();
        }
        if toggle_compact {
            self.settings.compact_list = !self.settings.compact_list;
            let _ = self.store.save_settings(&self.settings);
        }
    }

    fn message_list(&mut self, ui: &mut Ui<'_>) {
        // 先兑现已到期的搜索防抖，确保标题计数与列表条目在同一帧保持同步。
        self.flush_search_debounce(ui);
        let is_searching = !self.query.trim().is_empty();
        let folder_name = self
            .folder
            .and_then(|id| self.folder_by_id(id))
            .map_or_else(String::new, |f| f.display_name().to_owned());
        let title = if self.search_all_folders && is_searching {
            "全库搜索".to_owned()
        } else if is_searching {
            format!("搜索 · {folder_name}")
        } else {
            folder_name
        };
        let mut clicked = None;
        let reduced = self.reduced_motion;
        let has_accounts = !self.accounts.is_empty();
        let syncing = self.any_syncing();
        let mut entries = build_list_entries(&self.list, self.list_filter);
        let visible_count = entries
            .iter()
            .filter(|e| matches!(e, ListRowItem::Message(_)))
            .count();
        let unread = self.list.iter().filter(|m| !m.flags.seen).count();
        let subtitle = if is_searching {
            match visible_count {
                0 => "没有匹配的邮件".to_owned(),
                n => format!("匹配 {n} 封"),
            }
        } else if self.list_filter != ListFilter::All {
            format!(
                "已筛选（{}）· {visible_count} / {} 封",
                self.list_filter.label(),
                self.list.len()
            )
        } else {
            match (self.list.len(), unread) {
                (0, _) => "没有邮件".to_owned(),
                (n, 0) => format!("{n} 封"),
                (n, u) => format!("{n} 封 · {u} 封未读"),
            }
        };

        // 主窗口无弹窗且无输入控件占用方向键时，支持 ↑ / ↓ / Home / End / Enter 浏览列表。
        if !self.any_main_dialog_open(ui) && visible_count > 0 {
            if ui.key_pressed(Key::Down) {
                self.step_selection(1);
            } else if ui.key_pressed(Key::Up) {
                self.step_selection(-1);
            } else if ui.key_pressed(Key::Home) {
                self.select_edge(true);
            } else if ui.key_pressed(Key::End) {
                self.select_edge(false);
            } else if ui.key_pressed(Key::Enter) {
                if let Some(id) = self.selected {
                    if let Some(msg) = self.message_by_id(id)
                        && (msg.flags.draft
                            || self
                                .folder_by_id(msg.folder_id)
                                .is_some_and(|f| f.role == FolderRole::Drafts))
                        && let Ok(Some(saved)) = self.store.load_draft(id)
                    {
                        self.open_compose(ui, ComposeState::from_saved_draft(saved));
                    }
                } else {
                    self.select_edge(true);
                }
            }
        }

        let mut list_resp = None;
        let mut pending_row_action: Option<(MessageId, RowAction)> = None;
        let mut clear_filter = false;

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
            self.filter_bar(ui);
            // search_bar / filter_bar 在本帧可能刷新 self.list 或变更筛选条件，必须重新构建 entries，
            // 否则旧下标索引新 list 会越界 panic。
            entries = build_list_entries(&self.list, self.list_filter);
            let show_location = self.search_all_folders && !self.query.trim().is_empty();
            let compact_list = self.settings.compact_list;
            if entries.is_empty() {
                let p = motion::enter_on_change(
                    ui,
                    "list-empty",
                    (self.folder, self.query.trim().is_empty(), self.list_filter),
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
                            && self.list_filter == ListFilter::All
                        {
                            ui.spinner();
                            ui.text(stage).text_sm().muted();
                        } else if self.list_filter != ListFilter::All && !self.list.is_empty() {
                            ui.empty(format!("没有「{}」邮件", self.list_filter.label()))
                                .icon(IconName::Filter);
                            if ui.button("显示全部").small().outline().clicked() {
                                clear_filter = true;
                            }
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
                        }
                    });
                return;
            }
            let list = &self.list;
            let selected = self.selected;
            let row_h = if compact_list {
                MESSAGE_ROW_COMPACT_H
            } else {
                MESSAGE_ROW_H
            };
            let folder_roles: HashMap<FolderId, FolderRole> =
                self.folders.iter().map(|f| (f.id, f.role)).collect();
            let account_folders: HashMap<AccountId, Vec<(FolderId, String, IconName, FolderRole)>> =
                self.accounts
                    .iter()
                    .map(|acc| {
                        let items = self
                            .folders_of(acc.id)
                            .into_iter()
                            .filter(|f| f.selectable)
                            .map(|f| (f.id, f.display_name().to_owned(), folder_icon(f), f.role))
                            .collect();
                        (acc.id, items)
                    })
                    .collect();
            let locations: Vec<Option<String>> = if show_location {
                list.iter()
                    .map(|m| self.message_location_badge(m))
                    .collect()
            } else {
                Vec::new()
            };
            // 高频邮件列表绝不做逐行 stagger 入场；行内状态切换（选中/悬停/未读/星标）走 150ms 平滑过渡。
            let mut list_widget = ui.list(entries.len()).estimated_row_height(row_h).fill();
            if !reduced {
                list_widget = list_widget.scroll_smooth();
            }
            let resp = list_widget
                .row_key(|i| match entries[i] {
                    ListRowItem::Group(label) => (0u8, label, 0i64),
                    ListRowItem::Message(idx) => (1u8, "", list[idx].id),
                })
                .show(|ui, i| match entries[i] {
                    ListRowItem::Group(label) => {
                        ui.row()
                            .w_fill()
                            .h(LIST_GROUP_HEADER_H)
                            .px(14)
                            .pt(6)
                            .pb(2)
                            .items_center()
                            .children(|ui| {
                                ui.text(label).text_size(11).font_semibold().muted();
                            });
                    }
                    ListRowItem::Message(idx) => {
                        let m = &list[idx];
                        let role = folder_roles.get(&m.folder_id).copied();
                        let loc = locations.get(idx).and_then(Option::as_deref);
                        let mut quick_action = None;
                        let row = MessageRow {
                            message: m,
                            folder_role: role,
                            location_badge: loc,
                            selected: selected == Some(m.id),
                            compact: compact_list,
                            reduced_motion: reduced,
                            quick_action: &mut quick_action,
                        };
                        let row = ui
                            .add(row)
                            .aria_role(Role::ListBoxOption)
                            .aria_label(row_label(m, role))
                            .response();
                        let is_draft = m.flags.draft || role == Some(FolderRole::Drafts);
                        let is_trash = role == Some(FolderRole::Trash);
                        let targets = account_folders.get(&m.account_id);
                        let has_archive = targets.is_some_and(|fs| {
                            fs.iter().any(|(fid, _, _, r)| {
                                *r == FolderRole::Archive && *fid != m.folder_id
                            })
                        });
                        ui.context_menu(&row).children(|ui| {
                            if is_draft {
                                if ui.menu_item("继续编辑草稿").icon(IconName::Edit).clicked()
                                {
                                    pending_row_action = Some((m.id, RowAction::EditDraft));
                                }
                                if ui
                                    .menu_item("丢弃草稿")
                                    .icon(IconName::Trash)
                                    .danger()
                                    .clicked()
                                {
                                    pending_row_action = Some((m.id, RowAction::DiscardDraft));
                                }
                            } else {
                                if ui.menu_item("回复").icon(IconName::Rollback).clicked() {
                                    pending_row_action = Some((m.id, RowAction::Reply));
                                }
                                if ui.menu_item("全部回复").icon(IconName::Users).clicked() {
                                    pending_row_action = Some((m.id, RowAction::ReplyAll));
                                }
                                if ui.menu_item("转发").icon(IconName::ArrowUpRight).clicked() {
                                    pending_row_action = Some((m.id, RowAction::Forward));
                                }
                            }
                            ui.menu_separator();
                            let seen_label = if m.flags.seen {
                                "标为未读"
                            } else {
                                "标为已读"
                            };
                            if ui.menu_item(seen_label).icon(IconName::Mail).clicked() {
                                pending_row_action = Some((m.id, RowAction::ToggleSeen));
                            }
                            let star_label = if m.flags.flagged {
                                "取消星标"
                            } else {
                                "加星标"
                            };
                            if ui.menu_item(star_label).icon(IconName::Star).clicked() {
                                pending_row_action = Some((m.id, RowAction::ToggleFlag));
                            }
                            if has_archive && ui.menu_item("归档").icon(IconName::Archive).clicked()
                            {
                                pending_row_action = Some((m.id, RowAction::Archive));
                            }
                            if let Some(fs) = targets {
                                let move_list: Vec<_> = fs
                                    .iter()
                                    .filter(|(fid, _, _, _)| *fid != m.folder_id)
                                    .collect();
                                if !move_list.is_empty() {
                                    ui.submenu("移动到").icon(IconName::FolderOpen).children(
                                        |ui| {
                                            for (fid, name, icon, _) in move_list {
                                                if ui.menu_item(name).icon(*icon).clicked() {
                                                    pending_row_action =
                                                        Some((m.id, RowAction::MoveTo(*fid)));
                                                }
                                            }
                                        },
                                    );
                                }
                            }
                            ui.menu_separator();
                            let del_label = if is_trash {
                                "永久删除…"
                            } else {
                                "删除"
                            };
                            if ui
                                .menu_item(del_label)
                                .icon(IconName::Trash)
                                .danger()
                                .clicked()
                            {
                                pending_row_action = Some((m.id, RowAction::Delete));
                            }
                        });
                        if let Some(act) = quick_action {
                            pending_row_action = Some((m.id, act));
                        } else if row.clicked() {
                            clicked = Some(m.id);
                        }
                    }
                });
            list_resp = Some(resp);
        });
        if clear_filter {
            self.list_filter = ListFilter::All;
        }
        if let Some((id, act)) = pending_row_action {
            self.apply_row_action(ui, id, act);
        } else if let Some(id) = clicked {
            ui.clear_focus();
            self.select_message(id);
        }
        if self.pending_scroll_to_selected {
            self.pending_scroll_to_selected = false;
            if let (Some(resp), Some(sel_id)) = (list_resp, self.selected)
                && let Some(row_idx) = entries.iter().position(
                    |e| matches!(*e, ListRowItem::Message(idx) if self.list[idx].id == sel_id),
                )
            {
                ui.scroll_to_row(&resp, row_idx);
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

        let archive_target = self
            .archive_folder_for(message.account_id)
            .filter(|&fid| fid != message.folder_id);
        let is_in_trash = self
            .folder_by_id(message.folder_id)
            .is_some_and(|f| f.role == FolderRole::Trash);

        let is_draft = message.flags.draft
            || self
                .folder_by_id(message.folder_id)
                .is_some_and(|f| f.role == FolderRole::Drafts);

        // 阅读区窄时回复 / 转发也收成图标（用上一帧量到的视口宽度判断，首帧按宽版排）。
        let compact = self
            .reader_viewport
            .is_some_and(|r| r.w > 0.0 && r.w < READER_COMPACT_W);
        let flagged = message.flags.flagged;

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
                        if primary(ui, "回复", IconName::Rollback, "回复发件人") {
                            action = Some(ReaderAction::Reply);
                        }
                        if primary(ui, "全部回复", IconName::Users, "回复全部 (Ctrl+Shift+R)")
                        {
                            action = Some(ReaderAction::ReplyAll);
                        }
                        if primary(ui, "转发", IconName::ArrowUpRight, "转发这封邮件") {
                            action = Some(ReaderAction::Forward);
                        }
                    }
                    ui.spacer();

                    // 外层只保留高频整理动作：归档、移动、星标、删除；视图切换、已读切换、复制全文收进「⋯」。
                    if archive_target.is_some()
                        && tool(ui, "归档", IconName::Archive, "归档到「归档」")
                    {
                        action = Some(ReaderAction::Archive);
                    }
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
                    let (del_name, del_tip) = if is_in_trash {
                        ("永久删除", "永久删除 (Delete)")
                    } else {
                        ("删除", "移至「已删除」(Delete)")
                    };
                    if tool(ui, del_name, IconName::Trash, del_tip) {
                        action = Some(ReaderAction::Delete);
                    }
                    toolbar_divider(ui);
                    let more_trigger = ui
                        .button("更多操作")
                        .icon(IconName::More)
                        .ghost()
                        .icon_only()
                        .tooltip("更多操作")
                        .response();
                    ui.dropdown_menu(&more_trigger).children(|ui| {
                        let seen_label = if message.flags.seen {
                            "标为未读"
                        } else {
                            "标为已读"
                        };
                        if ui.menu_item(seen_label).icon(IconName::Mail).clicked() {
                            action = Some(ReaderAction::ToggleSeen);
                        }
                        ui.menu_separator();
                        let (view_label, view_icon) = if self.prefer_plain_text {
                            ("切换为 HTML 富文本视图", IconName::Globe)
                        } else {
                            ("切换为纯文本安全视图", IconName::FileText)
                        };
                        if ui
                            .menu_item(view_label)
                            .icon(view_icon)
                            .shortcut(Shortcut::command('l'))
                            .clicked()
                        {
                            action = Some(ReaderAction::TogglePlainText);
                        }
                        if ui
                            .menu_item("复制正文纯文本")
                            .icon(IconName::Copy)
                            .clicked()
                        {
                            action = Some(ReaderAction::CopyBody);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("放大正文")
                            .icon(IconName::ZoomIn)
                            .shortcut(Shortcut::command('='))
                            .disabled(self.body_zoom >= MAX_BODY_ZOOM - 0.001)
                            .clicked()
                        {
                            action = Some(ReaderAction::ZoomIn);
                        }
                        if ui
                            .menu_item("缩小正文")
                            .icon(IconName::ZoomOut)
                            .shortcut(Shortcut::command('-'))
                            .disabled(self.body_zoom <= MIN_BODY_ZOOM + 0.001)
                            .clicked()
                        {
                            action = Some(ReaderAction::ZoomOut);
                        }
                        if ui
                            .menu_item(format!(
                                "重置缩放（当前 {}%）",
                                (self.body_zoom * 100.0).round() as u32
                            ))
                            .shortcut(Shortcut::command('0'))
                            .disabled((self.body_zoom - 1.0).abs() <= 0.001)
                            .clicked()
                        {
                            action = Some(ReaderAction::ZoomReset);
                        }
                    });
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
            // 最外层使用 stack 叠放左下角链接悬停预览条（兼作防钓鱼域名提示）。
            let hovered_snapshot = self.hovered_link.clone();
            let mut next_hovered_link: Option<String> = None;
            let (scroll, viewport) = ui.stack().fill().children(|ui| {
                let res = ui.column().fill().children_with_response(|ui| {
                    let (_, scroll) = ui.scroll().fill().children_with_response(|ui| {
                        ui.column()
                            .w_fill()
                            .opacity(enter)
                            .offset(0.0, dy)
                            .children(|ui| {
                                self.reader_header(ui, &message);
                                let (clicked_link, hovered) = self.reader_body(ui, &message);
                                link = clicked_link;
                                next_hovered_link = hovered;
                            });
                    });
                    scroll
                });
                if let Some(url) = &hovered_snapshot {
                    let max_bar_w = res
                        .1
                        .rect()
                        .w
                        .max(260.0)
                        .mul_add(0.85, 0.0)
                        .clamp(220.0, 620.0);
                    render_link_status_bar(ui, url, max_bar_w);
                }
                res
            });
            self.hovered_link = next_hovered_link;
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
            Some(ReaderAction::ZoomIn) => self.step_body_zoom(BODY_ZOOM_STEP),
            Some(ReaderAction::ZoomOut) => self.step_body_zoom(-BODY_ZOOM_STEP),
            Some(ReaderAction::ZoomReset) => self.body_zoom = 1.0,
            Some(ReaderAction::Archive) => {
                if let Some(dest_id) = archive_target {
                    self.move_message_with_undo(ui, message.id, dest_id);
                }
            }
            Some(ReaderAction::MoveTo(dest_id)) => {
                self.move_message_with_undo(ui, message.id, dest_id);
            }
            Some(ReaderAction::ToggleFlag) => {
                self.toggle_flag_for(message.id);
            }
            Some(ReaderAction::ToggleSeen) => {
                self.toggle_seen_for(ui, message.id);
            }
            Some(ReaderAction::Delete) => self.delete_with_feedback(ui, message.id),
            None => {}
        }
    }

    fn reader_header(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        self.ensure_opened_cache(message.id);
        let (attachments, thumbs): (Vec<Attachment>, HashMap<usize, Bitmap>) = self
            .opened_cache
            .as_ref()
            .filter(|c| c.message_id == message.id)
            .map(|c| (c.attachments.clone(), c.thumbs.clone()))
            .unwrap_or_default();
        let self_email = self
            .accounts
            .iter()
            .find(|a| a.id == message.account_id)
            .map(|a| a.email.clone())
            .unwrap_or_default();
        let mut open_one: Option<(usize, String)> = None;
        let mut save_one: Option<(usize, String)> = None;
        let mut save_all = false;
        let mut toggle_details = false;
        let expanded = self.header_details_expanded;
        let t = ui.theme();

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
                let narrow_header = ui.available_width() < 520.0;
                let from = message.from.clone().unwrap_or_default();
                ui.row().w_fill().gap(12).items_center().children(|ui| {
                    sender_avatar(ui, from.short(), &from.email, 40.0);
                    ui.column().w_fill().gap(3).children(|ui| {
                        if narrow_header {
                            // 窄阅读区：首行发件人名 + 紧凑日期，完整邮箱独立第二行，避免地址被截断。
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text(from.short())
                                    .font_semibold()
                                    .truncate()
                                    .layout_priority(1.0);
                                ui.spacer();
                                if message.flags.flagged {
                                    let star = star_color(&ui.theme());
                                    ui.icon(IconName::Star).text_color(star);
                                }
                                ui.text(format::compact_date(message.date))
                                    .muted()
                                    .text_sm()
                                    .tabular_nums(true)
                                    .tooltip(format::full_date(message.date));
                            });
                            if !from.email.is_empty() && from.email != from.short() {
                                ui.text(&from.email).muted().text_sm().truncate();
                            }
                        } else {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text(from.short())
                                    .font_semibold()
                                    .truncate()
                                    .layout_priority(1.0);
                                if !from.email.is_empty() && from.email != from.short() {
                                    ui.text(&from.email)
                                        .muted()
                                        .text_sm()
                                        .truncate()
                                        .layout_priority(0.5);
                                }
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
                                    .layout_priority(1.0);
                            });
                        }

                        // 收件人摘要：当前账户简化为「我」，右侧提供可展开详情按钮查看完整地址并复制。
                        let to_short: Vec<String> = message
                            .to
                            .iter()
                            .map(|a| format_address_short(a, &self_email))
                            .collect();
                        let cc_short: Vec<String> = message
                            .cc
                            .iter()
                            .map(|a| format_address_short(a, &self_email))
                            .collect();
                        let summary_line = if cc_short.is_empty() {
                            format!("收件人：{}", to_short.join("，"))
                        } else {
                            format!(
                                "收件人：{} · 抄送：{}",
                                to_short.join("，"),
                                cc_short.join("，")
                            )
                        };
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text(summary_line).muted().text_sm().truncate();
                            let mut tiny = ui.theme();
                            tiny.control_height_sm = 20.0;
                            if ui.with_theme(tiny, |ui| {
                                ui.button(if expanded { "收起" } else { "详情" })
                                    .icon(if expanded {
                                        IconName::ChevronUp
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .small()
                                    .ghost()
                                    .tooltip(if expanded {
                                        "收起邮件头详情"
                                    } else {
                                        "展开完整发件人、收件人与抄送列表（可复制）"
                                    })
                                    .clicked()
                            }) {
                                toggle_details = true;
                            }
                        });
                    });
                });

                if expanded {
                    let detail_bg = t
                        .background
                        .mix(t.muted, if t.is_dark() { 0.55 } else { 0.65 });
                    ui.column()
                        .w_fill()
                        .px(12)
                        .py(10)
                        .gap(6)
                        .rounded(8)
                        .bg(detail_bg)
                        .border(1, t.border)
                        .children(|ui| {
                            header_detail_row(ui, "发件人", &from.to_string());
                            if !message.to.is_empty() {
                                let all_to: Vec<String> = message
                                    .to
                                    .iter()
                                    .map(|a| format_address_detail(a, &self_email))
                                    .collect();
                                header_detail_row(ui, "收件人", &all_to.join("\n"));
                            }
                            if !message.cc.is_empty() {
                                let all_cc: Vec<String> = message
                                    .cc
                                    .iter()
                                    .map(|a| format_address_detail(a, &self_email))
                                    .collect();
                                header_detail_row(ui, "抄送", &all_cc.join("\n"));
                            }
                            header_detail_row(ui, "时间", &format::full_date(message.date));
                        });
                }

                if !attachments.is_empty() {
                    let card_bg = t
                        .background
                        .mix(t.muted, if t.is_dark() { 0.50 } else { 0.55 });
                    let card_hover = t
                        .background
                        .mix(t.muted, if t.is_dark() { 0.78 } else { 0.88 });
                    ui.flow().w_fill().gap(8).items_center().children(|ui| {
                        for a in &attachments {
                            ui.key(a.index, |ui| {
                                let thumb = thumbs.get(&a.index);
                                ui.row()
                                    .pl(6)
                                    .pr(4)
                                    .py(6)
                                    .gap(6)
                                    .items_center()
                                    .bg(card_bg)
                                    .border(1, t.border)
                                    .rounded(10)
                                    .children(|ui| {
                                        let (_, open_resp) = ui
                                            .row()
                                            .gap(8)
                                            .pr(4)
                                            .items_center()
                                            .rounded(6)
                                            .hover(|s| s.bg(card_hover))
                                            .children_with_response(|ui| {
                                                if let Some(bmp) = thumb {
                                                    ui.row()
                                                        .size(40, 40)
                                                        .center()
                                                        .rounded(6)
                                                        .overflow_hidden()
                                                        .bg(t.background)
                                                        .border(1, t.border)
                                                        .children(|ui| {
                                                            ui.image(bmp).size(40, 40);
                                                        });
                                                } else {
                                                    ui.row()
                                                        .size(40, 40)
                                                        .center()
                                                        .rounded(6)
                                                        .bg(t.background)
                                                        .border(1, t.border)
                                                        .children(|ui| {
                                                            ui.icon(attachment_icon(&a.filename))
                                                                .size(20)
                                                                .text_color(t.muted_foreground);
                                                        });
                                                }
                                                ui.column().max_w(180).gap(2).children(|ui| {
                                                    ui.text(&a.filename)
                                                        .text_sm()
                                                        .font_medium()
                                                        .truncate();
                                                    ui.text(format::size(a.size))
                                                        .text_size(11)
                                                        .muted()
                                                        .tabular_nums(true);
                                                });
                                            });
                                        if open_resp.hovered() {
                                            ui.set_cursor(CursorIcon::Pointer);
                                        }
                                        ui.tooltip(
                                            &open_resp,
                                            format!("点击直接打开「{}」", a.filename),
                                        );
                                        if open_resp.clicked() {
                                            open_one = Some((a.index, a.filename.clone()));
                                        }
                                        if ui
                                            .button(format!("另存为 {}", a.filename))
                                            .icon(IconName::Download)
                                            .small()
                                            .ghost()
                                            .icon_only()
                                            .tooltip("另存为…")
                                            .clicked()
                                        {
                                            save_one = Some((a.index, a.filename.clone()));
                                        }
                                    });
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
        if toggle_details {
            self.header_details_expanded = !self.header_details_expanded;
        }
        if let Some((idx, filename)) = open_one {
            self.open_attachment_directly(ui, message.id, idx, &filename);
        } else if let Some((idx, filename)) = save_one {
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

    /// 正文。返回 `(本帧点击的链接, 本帧悬停的链接)`。
    fn reader_body(
        &mut self,
        ui: &mut Ui<'_>,
        message: &MessageSummary,
    ) -> (Option<String>, Option<String>) {
        self.ensure_opened_cache(message.id);
        let has_cached_body = self
            .opened_cache
            .as_ref()
            .filter(|c| c.message_id == message.id)
            .is_some_and(|c| c.has_body);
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
            return (None, None);
        }

        // 正文左右各留 BODY_GUTTER，加上 Blitz 自带的 16px 页边距，与标题区的 24px 左缘对齐。
        let width = (ui.available_width() - BODY_GUTTER * 2.0).max(200.0);
        let scale = ui.scale_factor();
        let sender_email = message
            .from
            .as_ref()
            .map(|a| a.email.trim().to_owned())
            .unwrap_or_default();
        let sender_trusted = !sender_email.is_empty()
            && self
                .trusted_senders_cache
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&sender_email));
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
        body.layout(width, scale, self.body_zoom);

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
        let current_zoom = self.body_zoom;
        let user_zoomed = (current_zoom - 1.0).abs() > 0.01;
        let zoom_pct = (current_zoom * 100.0).round() as u32;

        let mut allow_once = false;
        let mut trust_sender = false;
        let mut untrust_sender = false;
        let mut fallback_link: Option<String> = None;
        let mut zoom_delta: Option<f32> = None;
        let mut zoom_reset = false;
        let mut pinch_factor: Option<f32> = None;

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

                if user_zoomed {
                    ui.row().w_fill().px(24).pb(6).children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(10)
                            .py(4)
                            .gap(6)
                            .items_center()
                            .bg(theme.muted)
                            .rounded_sm()
                            .children(|ui| {
                                ui.icon(if current_zoom >= 1.0 {
                                    IconName::ZoomIn
                                } else {
                                    IconName::ZoomOut
                                })
                                .text_color(theme.accent);
                                ui.text(format_args!("正文缩放 {zoom_pct}%"))
                                    .text_sm()
                                    .tabular_nums(true);
                                ui.spacer();
                                let mut tiny = ui.theme();
                                tiny.control_height_sm = 22.0;
                                ui.with_theme(tiny, |ui| {
                                    if ui
                                        .button("缩小正文")
                                        .icon(IconName::ZoomOut)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .disabled(current_zoom <= MIN_BODY_ZOOM + 0.001)
                                        .tooltip("缩小 (Ctrl+-)")
                                        .clicked()
                                    {
                                        zoom_delta = Some(-BODY_ZOOM_STEP);
                                    }
                                    if ui
                                        .button("放大正文")
                                        .icon(IconName::ZoomIn)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .disabled(current_zoom >= MAX_BODY_ZOOM - 0.001)
                                        .tooltip("放大 (Ctrl+=)")
                                        .clicked()
                                    {
                                        zoom_delta = Some(BODY_ZOOM_STEP);
                                    }
                                    if ui
                                        .button("重置 100%")
                                        .small()
                                        .ghost()
                                        .tooltip("重置缩放 (Ctrl+0)")
                                        .clicked()
                                    {
                                        zoom_reset = true;
                                    }
                                });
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
                    let zoomed =
                        theme.with_font_size((theme.font_size * current_zoom).clamp(9.0, 36.0));
                    let (link, fallback_resp) = ui.column().w_fill().children_with_response(|ui| {
                        ui.with_theme(zoomed, |ui| render_fallback_body(ui, doc))
                    });
                    fallback_link = link;
                    if let Some(pinch) = ui.pinch_on(&fallback_resp) {
                        pinch_factor = Some(pinch.factor);
                    }
                    None
                } else {
                    // 宽度用 FILL 跟随容器，而不是把量到的宽度写死：写死的宽度会反过来撑住滚动内容，
                    // 量出来的永远是首帧的窗口宽度（阅读区比它窄时右侧内容被裁掉，也再缩不回去）。
                    Some(ui.row().w_fill().px(BODY_GUTTER).children(|ui| {
                        ui.custom_area(BODY_TAG, Sizing::FILL, height)
                            .revision(revision)
                            .aria_role(Role::Document)
                            .aria_label("邮件正文")
                            .response()
                    }))
                }
            });

        if zoom_reset {
            self.body_zoom = 1.0;
        } else if let Some(delta) = zoom_delta {
            self.step_body_zoom(delta);
        }
        if let Some(factor) = pinch_factor {
            self.body_zoom = (self.body_zoom * factor).clamp(MIN_BODY_ZOOM, MAX_BODY_ZOOM);
        }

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
            return (Some(href), None);
        }

        if let Some(area) = area {
            self.body_rect = Some(area.rect());
            if let Some(pinch) = ui.pinch_on(&area) {
                self.body_zoom =
                    (self.body_zoom * pinch.factor).clamp(MIN_BODY_ZOOM, MAX_BODY_ZOOM);
            }
            let mut hovered = None;
            if (area.hovered() || area.clicked())
                && let Some((x, y)) = ui.input().pointer
            {
                let rect = area.rect();
                if let Some(body) = &self.body {
                    hovered = body.link_at(x - rect.x, y - rect.y);
                }
            }
            if hovered.is_some() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            if area.clicked() {
                return (hovered.clone(), hovered);
            }
            return (None, hovered);
        } else {
            self.body_rect = None;
        }
        (None, None)
    }

    fn follow_link(&mut self, ui: &mut Ui<'_>, href: &str) {
        if let Some(address) = href.strip_prefix("mailto:") {
            let to = address.split('?').next().unwrap_or_default().to_owned();
            let mut draft = self.new_draft();
            draft.to.set_raw(&to);
            self.open_compose(ui, draft);
            return;
        }
        if let Err(error) = platform::open_url(href) {
            ui.toast(error);
        }
    }

    fn apply_row_action(&mut self, ui: &mut Ui<'_>, id: MessageId, action: RowAction) {
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        match action {
            RowAction::EditDraft => match self.store.load_draft(id) {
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
            RowAction::DiscardDraft => {
                let next = self.next_after_removal(id);
                if let Err(err) = self.store.delete_draft(id) {
                    ui.toast(format!("丢弃草稿失败：{err}")).danger();
                } else {
                    if self.selected == Some(id) {
                        self.finish_removal(next);
                    } else {
                        self.refresh_snapshot();
                        self.reload_list();
                    }
                    ui.toast("草稿已丢弃");
                }
            }
            RowAction::Reply => {
                let full_text = self.plain_text_for(&message);
                let (self_email, sig) = self.account_email_and_signature(message.account_id);
                self.open_compose(
                    ui,
                    reply_draft(&message, &full_text, &self_email, &sig, false),
                );
            }
            RowAction::ReplyAll => {
                let full_text = self.plain_text_for(&message);
                let (self_email, sig) = self.account_email_and_signature(message.account_id);
                self.open_compose(
                    ui,
                    reply_draft(&message, &full_text, &self_email, &sig, true),
                );
            }
            RowAction::Forward => {
                let full_text = self.plain_text_for(&message);
                let (_, sig) = self.account_email_and_signature(message.account_id);
                let attachments = self.forwardable_attachments(message.id);
                self.open_compose(ui, forward_draft(&message, &full_text, &sig, attachments));
            }
            RowAction::ToggleSeen => self.toggle_seen_for(ui, id),
            RowAction::ToggleFlag => self.toggle_flag_for(id),
            RowAction::Archive => {
                if let Some(dest_id) = self.archive_folder_for(message.account_id)
                    && dest_id != message.folder_id
                {
                    self.move_message_with_undo(ui, id, dest_id);
                }
            }
            RowAction::MoveTo(dest_id) => self.move_message_with_undo(ui, id, dest_id),
            RowAction::Delete => self.delete_with_feedback(ui, id),
        }
    }

    fn toggle_flag_for(&mut self, id: MessageId) {
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        match self.store.toggle_flagged(id) {
            Ok(flagged) => {
                if let Some(m) = self.list.iter_mut().find(|m| m.id == id) {
                    m.flags.flagged = flagged;
                }
                if !self.demo_mode
                    && let Some(engine) = &self.sync_engine
                {
                    engine.set_flagged(message.account_id, message.folder_id, message.uid, flagged);
                }
            }
            Err(e) => log::warn!("切换星标失败：{e}"),
        }
    }

    fn toggle_seen_for(&mut self, ui: &mut Ui<'_>, id: MessageId) {
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        let next_seen = !message.flags.seen;
        if let Err(e) = self.store.set_seen(id, next_seen) {
            log::warn!("切换已读状态失败：{e}");
            ui.toast(format!("修改已读状态失败：{e}")).danger();
            return;
        }
        self.apply_seen_in_memory(id, message.folder_id, next_seen);
        if !self.demo_mode
            && let Some(engine) = &self.sync_engine
        {
            engine.set_seen(
                message.account_id,
                message.folder_id,
                message.uid,
                next_seen,
            );
        }
        ui.toast(if next_seen {
            "已标为已读"
        } else {
            "已标为未读"
        });
    }

    fn flush_expired_undo(&mut self) {
        if self
            .pending_undo
            .as_ref()
            .is_some_and(|u| Instant::now() >= u.expires_at)
        {
            self.flush_pending_undo();
        }
    }

    fn flush_pending_undo(&mut self) {
        let Some(undo) = self.pending_undo.take() else {
            return;
        };
        if !self.demo_mode
            && let Some(engine) = &self.sync_engine
        {
            if undo.is_trash {
                engine.delete_message(undo.account_id, undo.orig_folder_id, undo.orig_uid);
            } else {
                engine.move_message(
                    undo.account_id,
                    undo.orig_folder_id,
                    undo.dest_folder_id,
                    undo.orig_uid,
                );
            }
        }
    }

    fn perform_undo(&mut self, ui: &mut Ui<'_>) {
        let Some(undo) = self.pending_undo.take() else {
            return;
        };
        match self
            .store
            .move_message(undo.message_id, undo.orig_folder_id)
        {
            Ok(()) => {
                self.refresh_snapshot();
                self.reload_list();
                if self.list.iter().any(|m| m.id == undo.message_id) {
                    self.select_message(undo.message_id);
                    self.pending_scroll_to_selected = true;
                }
                ui.toast("已撤销操作").success();
            }
            Err(err) => {
                ui.toast(format!("撤销失败：{err}")).danger();
            }
        }
    }

    fn move_message_with_undo(&mut self, ui: &mut Ui<'_>, id: MessageId, dest_folder: FolderId) {
        let Some(msg) = self.message_by_id(id) else {
            return;
        };
        let was_selected = self.selected == Some(id);
        let next = self.next_after_removal(id);
        let dest_name = self
            .folder_by_id(dest_folder)
            .map(|f| f.display_name().to_owned())
            .unwrap_or_else(|| "目标文件夹".into());
        if let Err(e) = self.store.move_message(id, dest_folder) {
            log::warn!("移动邮件失败：{e}");
            ui.toast(format!("移动邮件失败：{e}")).danger();
            return;
        }
        self.flush_pending_undo();
        self.pending_undo = Some(PendingUndo {
            message_id: id,
            account_id: msg.account_id,
            orig_folder_id: msg.folder_id,
            dest_folder_id: dest_folder,
            orig_uid: msg.uid,
            is_trash: false,
            expires_at: Instant::now() + UNDO_WINDOW,
        });
        if was_selected {
            self.finish_removal(next);
        } else {
            self.refresh_snapshot();
            self.reload_list();
        }
        ui.toast(format!("已移动到 {dest_name}"))
            .action("撤销", Command::Undo)
            .duration(UNDO_WINDOW);
    }

    fn delete_with_feedback(&mut self, ui: &mut Ui<'_>, id: MessageId) {
        let Some(msg) = self.message_by_id(id) else {
            return;
        };
        let trash_id = self.trash_folder_for(msg.account_id);
        let will_permanently_delete = match trash_id {
            Some(tid) => tid == msg.folder_id,
            None => true,
        };
        if will_permanently_delete {
            self.pending_permanent_delete = Some((id, msg.subject));
            ui.open_dialog(PERMANENT_DELETE_DIALOG);
            return;
        }
        let trash_id = trash_id.expect("已检查存在");
        let was_selected = self.selected == Some(id);
        let next = self.next_after_removal(id);
        if let Err(e) = self.store.move_message(id, trash_id) {
            log::warn!("移入已删除失败：{e}");
            ui.toast(format!("删除邮件失败：{e}")).danger();
            return;
        }
        self.flush_pending_undo();
        self.pending_undo = Some(PendingUndo {
            message_id: id,
            account_id: msg.account_id,
            orig_folder_id: msg.folder_id,
            dest_folder_id: trash_id,
            orig_uid: msg.uid,
            is_trash: true,
            expires_at: Instant::now() + UNDO_WINDOW,
        });
        if was_selected {
            self.finish_removal(next);
        } else {
            self.refresh_snapshot();
            self.reload_list();
        }
        ui.toast("已移至「已删除」")
            .action("撤销", Command::Undo)
            .duration(UNDO_WINDOW);
    }

    fn delete_permanently(&mut self, ui: &mut Ui<'_>, id: MessageId) {
        let info = self.message_by_id(id);
        let was_selected = self.selected == Some(id);
        let next = self.next_after_removal(id);
        if let Err(e) = self.store.delete_message(id) {
            log::warn!("永久删除邮件失败：{e}");
            ui.toast(format!("永久删除失败：{e}")).danger();
            return;
        }
        if !self.demo_mode
            && let Some(msg) = info
            && let Some(engine) = &self.sync_engine
        {
            engine.delete_message(msg.account_id, msg.folder_id, msg.uid);
        }
        if was_selected {
            self.finish_removal(next);
        } else {
            self.refresh_snapshot();
            self.reload_list();
        }
        ui.toast("已永久删除邮件");
    }

    fn plain_text_for(&self, message: &MessageSummary) -> String {
        if self.selected == Some(message.id) {
            return self.current_plain_text(message);
        }
        if let Ok(Some(body)) = self.store.body(message.id) {
            let text = mail_core::content::Document::from_body(&body).plain_text();
            if !text.trim().is_empty() {
                return text;
            }
        }
        message.preview.clone()
    }

    fn next_after_removal(&self, id: MessageId) -> Option<MessageId> {
        let visible = self.visible_message_ids();
        visible
            .iter()
            .position(|&vid| vid == id)
            .and_then(|i| {
                visible
                    .get(i + 1)
                    .or_else(|| i.checked_sub(1).and_then(|j| visible.get(j)))
            })
            .copied()
    }

    fn finish_removal(&mut self, next: Option<MessageId>) {
        self.refresh_snapshot();
        self.reload_list();
        self.selected = None;
        self.clear_opened_body();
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
        state.set_initial_signature_body(&body);
        state.body = body;
        state.mark_clean();
        state
    }

    fn save_compose_draft_silently(&mut self) -> Result<MessageId, String> {
        let fallback = self.accounts.first().map_or(0, |a| a.id);
        if fallback == 0 {
            return Err("请先添加邮箱账户再保存草稿".into());
        }
        let saved = self.compose.to_saved_draft(fallback);
        match self.store.save_draft(&saved) {
            Ok(id) => {
                self.compose.mark_saved(id);
                self.refresh_snapshot();
                self.reload_list();
                Ok(id)
            }
            Err(err) => Err(format!("保存草稿失败：{err}")),
        }
    }

    fn open_compose(&mut self, ui: &mut Ui<'_>, mut draft: ComposeState) {
        if self.compose_open {
            if self.compose.is_sending() {
                ui.toast("上一封邮件正在发送中，请稍候完成后再新建或回复")
                    .warning();
                return;
            }
            if self.compose.is_dirty() && self.compose.has_meaningful_content() {
                match self.save_compose_draft_silently() {
                    Ok(_) => {
                        ui.toast("原写信内容已自动保存到「草稿箱」");
                    }
                    Err(err) => {
                        ui.toast(format!("保护原草稿失败：{err}")).danger();
                        return;
                    }
                }
            }
        }
        if draft.account_id.is_none() {
            draft.account_id = self.new_draft().account_id;
        }
        draft.mark_clean();
        self.compose = draft;
        self.compose_open = true;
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
                self.clear_opened_body();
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
        self.compose.allow_close();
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

        let action = self.compose.show(
            ui,
            &self.accounts,
            &self.known_contacts_cache,
            self.demo_mode,
            self.reduced_motion,
        );

        match action {
            ComposeAction::None => {}
            ComposeAction::SaveDraft {
                silent,
                close_after,
            } => match self.save_compose_draft_silently() {
                Ok(_) => {
                    if close_after {
                        self.compose.allow_close();
                        self.compose_open = false;
                        self.pending_main_toast = Some(("草稿已保存到「草稿箱」".into(), true));
                        ui.close_window();
                    } else if !silent {
                        ui.toast("草稿已保存到「草稿箱」").success();
                    }
                }
                Err(err) => {
                    self.compose.set_error(err);
                }
            },
            ComposeAction::DiscardDraft => {
                if let Some(id) = self.compose.draft_id.take() {
                    let _ = self.store.delete_draft(id);
                    if self.selected == Some(id) {
                        self.selected = None;
                        self.clear_opened_body();
                    }
                    self.refresh_snapshot();
                    self.reload_list();
                    self.pending_main_toast = Some(("草稿已丢弃".into(), false));
                }
                self.compose.allow_close();
                self.compose_open = false;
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
    folder_role: Option<FolderRole>,
    location_badge: Option<&'m str>,
    selected: bool,
    compact: bool,
    reduced_motion: bool,
    quick_action: &'m mut Option<RowAction>,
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

        let quick_action = self.quick_action;
        let row_h = if self.compact {
            MESSAGE_ROW_COMPACT_H
        } else {
            MESSAGE_ROW_H
        };
        let bar_slot_h = if self.compact { 38.0 } else { 64.0 };
        let bar_max_h = if self.compact { 28.0 } else { 44.0 };
        // 外层整行（含行间留白）都可点击；内层是带圆角的卡片，四周留 6px / 2px 让选中态浮起来。
        let (_, response) = ui
            .row()
            .w_fill()
            .h(row_h)
            .px(6)
            .py(2)
            .children_with_response(|ui| {
                ui.row()
                    .w_fill()
                    .h_fill()
                    .pl(4)
                    .pr(12)
                    .py(if self.compact { 6 } else { 8 })
                    .gap(6)
                    .items_start()
                    .rounded(8)
                    .bg(bg)
                    .children(|ui| {
                        // 左侧 3px 圆角选中指示条：在独立 canvas 中绘制，不触发布局抖动。
                        let accent = t.accent;
                        let reduced = self.reduced_motion;
                        ui.canvas(3, bar_slot_h).paint(|p| {
                            if sel > 0.01 {
                                let bar_h = if reduced {
                                    bar_max_h
                                } else {
                                    10.0 + (bar_max_h - 10.0) * sel
                                };
                                let y = (bar_slot_h - bar_h) * 0.5;
                                p.rounded(Rect::new(0.0, y, 3.0, bar_h), 1.5, accent.alpha(sel));
                            }
                        });
                        message_row(
                            ui,
                            self.message,
                            self.folder_role,
                            self.location_badge,
                            hov,
                            self.compact,
                            reduced,
                            quick_action,
                        );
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

/// 列表行对应的联系人显示文案、头像名与配色键。
///
/// 在「已发送」与「草稿箱」中显示收件人（带「致：」前缀），其他文件夹显示发件人。
fn row_correspondent(m: &MessageSummary, role: Option<FolderRole>) -> (String, String, String) {
    if matches!(role, Some(FolderRole::Sent | FolderRole::Drafts)) {
        if let Some(first) = m.to.first() {
            let short = first.short().to_owned();
            let display = if m.to.len() > 1 {
                format!("致：{short} 等 {} 人", m.to.len())
            } else {
                format!("致：{short}")
            };
            return (display, short, first.email.clone());
        }
        return ("致：（无收件人）".to_owned(), "?".to_owned(), String::new());
    }
    match &m.from {
        Some(a) => {
            let short = a.short().to_owned();
            (short.clone(), short, a.email.clone())
        }
        None => ("（无发件人）".to_owned(), "?".to_owned(), String::new()),
    }
}

/// 邮件行给辅助技术的名称：“未读，发件人/致：收件人，主题，时间”。
fn row_label(m: &MessageSummary, role: Option<FolderRole>) -> String {
    let (who, _, _) = row_correspondent(m, role);
    let subject = if m.subject.is_empty() {
        "（无主题）"
    } else {
        &m.subject
    };
    let unread = if m.flags.seen { "" } else { "未读，" };
    format!("{unread}{who}，{subject}，{}", format::list_date(m.date))
}

/// 邮件行的内容：未读圆点 | 头像 | 联系人、时间/悬停快捷操作 / 主题 / 预览（紧凑模式下隐藏预览）。
#[allow(clippy::too_many_arguments)]
fn message_row(
    ui: &mut Ui<'_>,
    m: &MessageSummary,
    folder_role: Option<FolderRole>,
    location_badge: Option<&str>,
    hover_t: f32,
    compact: bool,
    reduced_motion: bool,
    quick_action: &mut Option<RowAction>,
) {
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

    ui.column()
        .w(8)
        .pt(if compact { 5 } else { 7 })
        .children(|ui| {
            if unread_t > 0.01 {
                ui.canvas(8, 8).paint(|p| {
                    let r = if reduced_motion { 4.0 } else { 4.0 * unread_t };
                    let d = r * 2.0;
                    let o = 4.0 - r;
                    p.rounded(Rect::new(o, o, d, d), r, accent.alpha(unread_t));
                });
            }
        });
    let (who_display, avatar_name, avatar_key) = row_correspondent(m, folder_role);
    ui.column().pt(2).children(|ui| {
        sender_avatar(
            ui,
            &avatar_name,
            &avatar_key,
            if compact { 26.0 } else { 32.0 },
        );
    });
    ui.column().w_fill().gap(2).pl(4).children(|ui| {
        ui.row()
            .w_fill()
            .h(22)
            .gap(6)
            .items_center()
            .children(|ui| {
                ui.text(&who_display)
                    .truncate()
                    .when(unread, |t| t.font_semibold());
                ui.spacer();
                if hover_t > 0.08 {
                    // 悬停时在时间位置平滑淡入星标 / 已读未读 / 删除三个快捷按钮。
                    let mut compact_theme = theme;
                    compact_theme.control_height_sm = 22.0;
                    let star_color_now = if m.flags.flagged {
                        star_color(&theme)
                    } else {
                        theme.muted_foreground
                    };
                    let inactive = hover_t < 0.35;
                    ui.with_theme(compact_theme, |ui| {
                        ui.row()
                            .gap(2)
                            .items_center()
                            .opacity(hover_t)
                            .children(|ui| {
                                let mut star_th = ui.theme();
                                star_th.foreground = star_color_now;
                                let star_tip = if m.flags.flagged {
                                    "取消星标"
                                } else {
                                    "加星标"
                                };
                                if ui.with_theme(star_th, |ui| {
                                    ui.button(star_tip)
                                        .icon(IconName::Star)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .disabled(inactive)
                                        .tooltip(star_tip)
                                        .clicked()
                                }) {
                                    *quick_action = Some(RowAction::ToggleFlag);
                                }
                                let seen_tip = if m.flags.seen {
                                    "标为未读"
                                } else {
                                    "标为已读"
                                };
                                let seen_icon = if m.flags.seen {
                                    IconName::Mail
                                } else {
                                    IconName::Check
                                };
                                if ui
                                    .button(seen_tip)
                                    .icon(seen_icon)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .disabled(inactive)
                                    .tooltip(seen_tip)
                                    .clicked()
                                {
                                    *quick_action = Some(RowAction::ToggleSeen);
                                }
                                let del_tip = if folder_role == Some(FolderRole::Trash) {
                                    "永久删除"
                                } else {
                                    "删除"
                                };
                                if ui
                                    .button(del_tip)
                                    .icon(IconName::Trash)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .disabled(inactive)
                                    .tooltip(del_tip)
                                    .clicked()
                                {
                                    *quick_action = Some(RowAction::Delete);
                                }
                            });
                    });
                } else {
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
                }
            });
        let subject = if m.subject.is_empty() {
            "（无主题）"
        } else {
            &m.subject
        };
        if compact {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.text(subject)
                    .text_sm()
                    .truncate()
                    .when(unread, |t| t.font_semibold());
                if let Some(loc) = location_badge {
                    ui.spacer();
                    ui.row()
                        .px(5)
                        .py(1)
                        .rounded_sm()
                        .bg(theme.muted)
                        .border(1, theme.border)
                        .layout_priority(1.0)
                        .children(|ui| {
                            ui.text(loc).text_size(11).muted().truncate();
                        });
                }
            });
        } else {
            ui.text(subject)
                .truncate()
                .when(unread, |t| t.font_semibold());
            if let Some(loc) = location_badge {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.row()
                        .px(5)
                        .py(1)
                        .rounded_sm()
                        .bg(theme.muted)
                        .border(1, theme.border)
                        .layout_priority(1.0)
                        .children(|ui| {
                            ui.text(loc).text_size(11).muted().truncate();
                        });
                    ui.text(&m.preview).text_sm().muted().truncate();
                });
            } else {
                ui.text(&m.preview).text_sm().muted().truncate();
            }
        }
    });
}

/// 按筛选条件过滤邮件并插入时间分组标题（今天 / 昨天 / 本周 / 更早）。
fn build_list_entries(list: &[MessageSummary], filter: ListFilter) -> Vec<ListRowItem> {
    let mut entries = Vec::new();
    let mut current_group: Option<&'static str> = None;
    for (idx, msg) in list.iter().enumerate() {
        if !filter.matches(msg) {
            continue;
        }
        let group = format::date_group(msg.date);
        if current_group != Some(group) {
            current_group = Some(group);
            entries.push(ListRowItem::Group(group));
        }
        entries.push(ListRowItem::Message(idx));
    }
    entries
}

/// 计算侧栏账户下可见的文件夹树节点，支持按分隔符折叠自定义子文件夹。
fn visible_folder_tree<'a>(
    folders: &[&'a Folder],
    collapsed: &HashSet<FolderId>,
) -> Vec<FolderTreeRow<'a>> {
    let path_to_id: HashMap<&str, FolderId> =
        folders.iter().map(|f| (f.path.as_str(), f.id)).collect();
    let parent_of = |f: &Folder| -> Option<FolderId> {
        if f.role != FolderRole::Other {
            return None;
        }
        let delim = f.delimiter?;
        let (parent_path, _) = f.path.rsplit_once(delim)?;
        path_to_id.get(parent_path).copied()
    };

    let mut parents_with_children: HashSet<FolderId> = HashSet::new();
    for f in folders {
        if let Some(pid) = parent_of(f) {
            parents_with_children.insert(pid);
        }
    }

    let id_map: HashMap<FolderId, &Folder> = folders.iter().map(|&f| (f.id, f)).collect();
    let mut out = Vec::with_capacity(folders.len());
    for &f in folders {
        let mut hidden = false;
        let mut cur = parent_of(f);
        let mut depth = 0usize;
        while let Some(pid) = cur {
            depth += 1;
            if collapsed.contains(&pid) {
                hidden = true;
                break;
            }
            cur = id_map.get(&pid).and_then(|pf| parent_of(pf));
        }
        if !hidden {
            out.push(FolderTreeRow {
                folder: f,
                depth: depth.max(f.depth()),
                has_children: parents_with_children.contains(&f.id),
            });
        }
    }
    out
}

/// 把 URL 拆成 `(协议前缀, 加粗域名/目标, 路径后缀)`，供阅读区左下角防钓鱼链接状态栏渲染。
fn split_url_for_display(url: &str) -> (&str, &str, &str) {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("mailto:") {
        let end = rest.find('?').unwrap_or(rest.len());
        return ("mailto:", &rest[..end], &rest[end..]);
    }
    if let Some(scheme_pos) = trimmed.find("://") {
        let prefix_end = scheme_pos + 3;
        let rest = &trimmed[prefix_end..];
        let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        return (&trimmed[..prefix_end], &rest[..host_end], &rest[host_end..]);
    }
    ("", trimmed, "")
}

/// 阅读区左下角链接悬停预览条：协议次色 + 真实域名加粗高对比 + 路径截断，兼作防钓鱼校验。
fn render_link_status_bar(ui: &mut Ui<'_>, url: &str, max_w: f32) {
    let t = ui.theme();
    let (prefix, host, tail) = split_url_for_display(url);
    let bg = t.surface.mix(t.background, 0.08);
    ui.row()
        .self_end()
        .justify_self_start()
        .m(10)
        .max_w(max_w)
        .px(10)
        .py(4)
        .gap(0)
        .items_center()
        .bg(bg)
        .border(1, t.border_strong)
        .rounded_md()
        .shadow(
            10,
            2,
            Color::hex(0x000000).alpha(if t.is_dark() { 0.35 } else { 0.12 }),
        )
        .children(|ui| {
            if !prefix.is_empty() {
                ui.text(prefix).text_size(12).muted();
            }
            if !host.is_empty() {
                ui.text(host)
                    .text_size(12)
                    .font_semibold()
                    .text_color(t.foreground)
                    .layout_priority(2.0);
            }
            if !tail.is_empty() {
                ui.text(tail).text_size(12).muted().truncate();
            }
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

/// 侧栏账户分组标题上的操作。
enum AccountMenu {
    ToggleCollapse,
    Sync,
    Remove,
}

/// 侧栏账户分组标题：折叠按钮 + 彩色首字母头像 + 邮箱 + 账户级未读数 + 同步状态点 + “更多”菜单。
fn account_header(
    ui: &mut Ui<'_>,
    account: &Account,
    state: Option<&AccountSyncState>,
    unread: u32,
    collapsed: bool,
) -> Option<AccountMenu> {
    let mut action = None;
    let name = if account.display_name.trim().is_empty() {
        account.email.as_str()
    } else {
        account.display_name.as_str()
    };
    let t = ui.theme();
    ui.row()
        .w_fill()
        .items_center()
        .pl(2)
        .pr(2)
        .pt(12)
        .pb(4)
        .gap(5)
        .children(|ui| {
            let mut tiny = t;
            tiny.control_height_sm = 20.0;
            let chev = if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            let chev_tip = if collapsed {
                "展开账户文件夹"
            } else {
                "收起账户文件夹"
            };
            if ui.with_theme(tiny, |ui| {
                ui.button(format!("{chev_tip} {}", account.email))
                    .icon(chev)
                    .small()
                    .ghost()
                    .icon_only()
                    .tooltip(chev_tip)
                    .clicked()
            }) {
                action = Some(AccountMenu::ToggleCollapse);
            }
            sender_avatar(ui, name, &account.email, 22.0);
            ui.column().w_fill().children(|ui| {
                ui.text(&account.email)
                    .text_sm()
                    .font_semibold()
                    .muted()
                    .truncate();
            });
            if unread > 0 {
                ui.row()
                    .px(5)
                    .py(1)
                    .rounded_full()
                    .bg(t.accent.alpha(if t.is_dark() { 0.22 } else { 0.12 }))
                    .children(|ui| {
                        ui.text(unread)
                            .text_size(11)
                            .font_semibold()
                            .tabular_nums(true)
                            .text_color(t.accent);
                    });
            }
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

/// 邮件头展开详情中的一条可复制字段行。
fn header_detail_row(ui: &mut Ui<'_>, label: &str, value: &str) {
    ui.row().w_fill().gap(10).items_start().children(|ui| {
        ui.text(label).text_sm().muted().w(48);
        ui.text(value).text_sm().selectable();
    });
}

/// 邮件头摘要里的地址简称：本账户简化显示为“我”。
fn format_address_short(addr: &Address, self_email: &str) -> String {
    if !self_email.is_empty() && addr.email.trim().eq_ignore_ascii_case(self_email.trim()) {
        "我".to_owned()
    } else {
        addr.short().to_owned()
    }
}

/// 邮件头展开详情里的完整地址，本账户附加“（我）”。
fn format_address_detail(addr: &Address, self_email: &str) -> String {
    let full = addr.to_string();
    if !self_email.is_empty() && addr.email.trim().eq_ignore_ascii_case(self_email.trim()) {
        format!("{full}（我）")
    } else {
        full
    }
}

fn is_previewable_image(filename: &str, mime_type: &str) -> bool {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
        return true;
    }
    matches!(
        mime_type.trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp"
    )
}

fn decode_attachment_thumbnail(filename: &str, mime_type: &str, bytes: &[u8]) -> Option<Bitmap> {
    if bytes.is_empty() || bytes.len() > MAX_THUMB_RAW_BYTES {
        return None;
    }
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let mime = mime_type.trim().to_ascii_lowercase();
    if ext == "png" || mime == "image/png" {
        Bitmap::from_png(bytes).ok()
    } else if matches!(ext.as_str(), "jpg" | "jpeg")
        || matches!(mime.as_str(), "image/jpeg" | "image/jpg")
    {
        Bitmap::from_jpeg(bytes).ok()
    } else if ext == "webp" || mime == "image/webp" {
        Bitmap::from_webp(bytes).ok()
    } else {
        None
    }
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
    state.to.set_raw(&to_list.join(", "));
    state.cc.set_raw(&cc_list.join(", "));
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
    state.initial_focus = ComposeFocus::Body;
    state.mark_clean();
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
    state.mark_clean();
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
        for &cmd in ComposeCommand::all() {
            assert!(
                map.keys(cmd).next().is_some(),
                "compose command `{}` should have at least one valid shortcut",
                cmd.name()
            );
        }
    }

    #[test]
    fn split_url_highlights_domain_for_phishing_check() {
        assert_eq!(
            split_url_for_display("https://example.com:8443/team?a=1"),
            ("https://", "example.com:8443", "/team?a=1")
        );
        assert_eq!(
            split_url_for_display("mailto:han@example.com?subject=hi"),
            ("mailto:", "han@example.com", "?subject=hi")
        );
        assert_eq!(
            split_url_for_display("javascript:alert(1)"),
            ("", "javascript:alert(1)", "")
        );
    }

    #[test]
    fn row_correspondent_shows_recipient_for_sent_and_drafts() {
        use mail_core::model::{Address, Flags};
        let msg = MessageSummary {
            id: 1,
            account_id: 1,
            folder_id: 1,
            uid: 1,
            message_id: None,
            subject: "测试".into(),
            from: Some(Address::new("李雷", "lilei@qq.com")),
            to: vec![
                Address::new("韩梅梅", "han@example.com"),
                Address::new("张伟", "zw@example.com"),
            ],
            cc: vec![],
            date: 0,
            preview: String::new(),
            flags: Flags::default(),
            has_attachments: false,
            size: 0,
        };
        assert_eq!(row_correspondent(&msg, Some(FolderRole::Inbox)).0, "李雷");
        assert_eq!(
            row_correspondent(&msg, Some(FolderRole::Sent)).0,
            "致：韩梅梅 等 2 人"
        );
        assert_eq!(
            row_correspondent(&msg, Some(FolderRole::Drafts)).1,
            "韩梅梅"
        );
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

    #[test]
    fn list_entries_filter_and_group_by_date() {
        use mail_core::model::Flags;
        let now = chrono::Utc::now().timestamp();
        let make = |id: i64, date: i64, seen: bool, flagged: bool, has_att: bool| MessageSummary {
            id,
            account_id: 1,
            folder_id: 1,
            uid: id as u32,
            message_id: None,
            subject: format!("m{id}"),
            from: None,
            to: vec![],
            cc: vec![],
            date,
            preview: String::new(),
            flags: Flags {
                seen,
                flagged,
                ..Flags::default()
            },
            has_attachments: has_att,
            size: 0,
        };
        let list = vec![
            make(1, now - 60, false, false, true),
            make(2, now - 36 * 3600, true, true, false),
            make(3, now - 20 * 86400, false, false, false),
        ];
        let all = build_list_entries(&list, ListFilter::All);
        assert!(all.contains(&ListRowItem::Group("今天")));
        assert!(all.contains(&ListRowItem::Group("更早")));
        assert_eq!(
            all.iter()
                .filter(|e| matches!(e, ListRowItem::Message(_)))
                .count(),
            3
        );
        let unread = build_list_entries(&list, ListFilter::Unread);
        assert_eq!(
            unread
                .iter()
                .filter(|e| matches!(e, ListRowItem::Message(_)))
                .count(),
            2
        );
        let flagged = build_list_entries(&list, ListFilter::Flagged);
        assert_eq!(
            flagged
                .iter()
                .filter(|e| matches!(e, ListRowItem::Message(_)))
                .count(),
            1
        );
        let att = build_list_entries(&list, ListFilter::HasAttachments);
        assert_eq!(
            att.iter()
                .filter(|e| matches!(e, ListRowItem::Message(_)))
                .count(),
            1
        );
    }

    #[test]
    fn visible_folder_tree_collapses_subfolders() {
        let f1 = Folder {
            id: 1,
            account_id: 1,
            path: "INBOX".into(),
            delimiter: Some('/'),
            role: FolderRole::Inbox,
            selectable: true,
            unread: 2,
            total: 5,
        };
        let f2 = Folder {
            id: 2,
            account_id: 1,
            path: "工作".into(),
            delimiter: Some('/'),
            role: FolderRole::Other,
            selectable: true,
            unread: 0,
            total: 1,
        };
        let f3 = Folder {
            id: 3,
            account_id: 1,
            path: "工作/项目A".into(),
            delimiter: Some('/'),
            role: FolderRole::Other,
            selectable: true,
            unread: 1,
            total: 2,
        };
        let list = [&f1, &f2, &f3];
        let expanded = visible_folder_tree(&list, &HashSet::new());
        assert_eq!(expanded.len(), 3);
        assert!(expanded[1].has_children);
        assert_eq!(expanded[2].depth, 1);

        let mut collapsed = HashSet::new();
        collapsed.insert(2);
        let hidden = visible_folder_tree(&list, &collapsed);
        assert_eq!(hidden.len(), 2);
        assert_eq!(hidden[0].folder.id, 1);
        assert_eq!(hidden[1].folder.id, 2);
    }

    #[test]
    fn address_formatting_replaces_self_with_me() {
        let me = Address::new("李雷", "lilei@qq.com");
        let other = Address::new("韩梅梅", "han@example.com");
        assert_eq!(format_address_short(&me, "LILEI@QQ.COM"), "我");
        assert_eq!(format_address_short(&other, "lilei@qq.com"), "韩梅梅");
        assert!(format_address_detail(&me, "lilei@qq.com").ends_with("（我）"));
        assert!(!format_address_detail(&other, "lilei@qq.com").ends_with("（我）"));
        assert!(is_previewable_image(
            "photo.PNG",
            "application/octet-stream"
        ));
        assert!(is_previewable_image("pic.bin", "image/webp"));
        assert!(!is_previewable_image("invoice.pdf", "application/pdf"));
    }

    #[test]
    fn select_message_updates_unread_and_opened_cache_in_memory() {
        let mut app = MailApp::new(None, false, true);
        let initial_unread = app.inbox_unread;
        let unseen_id = app
            .list
            .iter()
            .find(|m| !m.flags.seen)
            .expect("演示收件箱应有未读邮件")
            .id;

        app.select_message(unseen_id);
        assert_eq!(app.inbox_unread, initial_unread.saturating_sub(1));
        assert!(
            app.list
                .iter()
                .find(|m| m.id == unseen_id)
                .unwrap()
                .flags
                .seen
        );

        // 再次选中同一封已读邮件不会二次扣减未读数。
        app.select_message(unseen_id);
        assert_eq!(app.inbox_unread, initial_unread.saturating_sub(1));

        // 切到带图片附件的订单邮件，ensure_opened_cache 应解码出缩略图。
        let order_id = app
            .list
            .iter()
            .find(|m| m.has_attachments && m.subject.contains("订单"))
            .expect("演示收件箱应有带附件的订单邮件")
            .id;
        app.select_message(order_id);
        app.ensure_opened_cache(order_id);
        let cache = app.opened_cache.as_ref().expect("已建立打开邮件缓存");
        assert!(cache.has_body);
        assert!(cache.attachments.len() >= 2);
        assert!(
            !cache.thumbs.is_empty(),
            "PNG 附件应解码出图片缩略图 Bitmap"
        );
    }

    #[test]
    fn search_debounce_shrinking_list_does_not_panic() {
        let mut app = MailApp::new(None, false, true);
        let initial_len = app.list.len();
        assert!(initial_len > 1, "演示收件箱应包含多封邮件");
        let kept_id = app.list[0].id;
        app.select_message(kept_id);

        // 模拟防抖到期：此时 self.list 仍为完整列表，首帧渲染期间到期搜索会缩短 self.list。
        app.query = "进度同步".into();
        app.search_dirty_at = Some(Instant::now() - SEARCH_DEBOUNCE - Duration::from_millis(50));

        let mut target = cpui::Offscreen::new(1280.0, 820.0, 1.0).expect("创建离屏画布失败");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(keymap());
        ctx.frame(&mut target, &mut app);

        assert!(app.search_dirty_at.is_none());
        assert!(app.list.len() < initial_len, "搜索应缩小结果集");
        assert_eq!(app.selected, Some(kept_id), "搜索不应清空当前阅读区选中态");
    }
}
