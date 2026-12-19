//! 应用状态与界面。
//!
//! 进程用 `cpui::run_in_background` 启动：主窗口只是“打开的界面”，关掉后进程留在托盘里
//! 继续收信与提醒。窗口相关的缓存（正文的 Blitz 文档与像素块）在窗口关闭时释放。
//!
//! 数据源统一走 `mail_core::store::Store`（SQLite）+ `mail_core::vault::Vault`（AES-256-GCM + DPAPI）：
//! - 普通模式读写 `dirs::data_dir()/mini-mail`（可用 `MINI_MAIL_DATA_DIR` 覆盖）；
//! - `--demo` 参数或欢迎页“体验演示邮箱”使用内存 SQLite 与内存凭据，不碰磁盘上的真实数据。

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate};

use cpui::accesskit::Role;
use cpui::{
    Align, App, AppControl, Appearance, Bitmap, Color, CursorIcon, FileDialog, FileDialogOutcome,
    Font, FontWeight, Frame, IconName, Key, Keymap, Motion, Options, Rect, Scrollbar, Shortcut,
    Sizing, Ui, Waker, Window,
};
use cpui_desktop::{SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use mail_core::calendar::sync::CalendarEngine;
use mail_core::mcp::{McpEvent, McpHttpHandle, McpServerStatus, generate_mcp_token};
use mail_core::model::{
    Account, AccountGroup, AccountGroupId, AccountId, Address, AppSettings, Attachment, Folder,
    FolderId, FolderRole, MailServer, MailServerId, MessageId, MessageSummary, MotionPreference,
    ThemeMode,
};
use mail_core::otp::{self, DetectedOtp};
use mail_core::remote_fetch::RemoteImageLoader;
use mail_core::search::{
    DatePreset, HighlightTerms, SearchFilterForm, SearchHit, SearchQuery, match_ranges,
    parse_query, remove_query_span,
};
use mail_core::security::{
    InspectedLink, build_references_chain, inspect_link, is_dangerous_attachment_ext,
    sanitize_attachment_filename,
};
use mail_core::smtp::{OutgoingAttachment, OutgoingMessage, build_mime_message};
use mail_core::store::{SearchScope, Store, default_data_dir};
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::update::{
    GITHUB_REPO_URL, ReleaseInfo, compare_versions, resolve_include_prerelease, should_announce,
};
use mail_core::vault::{Credential, Vault};
use mail_html::{Appearance as BodyAppearance, BodyScheme, FindMatch, LinkHit};

use crate::body::{
    BODY_TAG, BodyView, COMPOSE_PREVIEW_TAG, RemoteImageSource, render_fallback_body,
};
use crate::compose::{
    ComposeAction, ComposeCommand, ComposeFocus, ComposeState, SendFailure, SendOutcome, SendRoute,
    select_send_route, spawn_send,
};
use crate::notify_popup::{
    IncomingNotice, NotifyPopupState, PopupAction, popup_options, popup_window,
};
use crate::reauth::{ReauthAction, ReauthDialog};
use crate::settings::{self, SettingsAction, SettingsDialog};
use crate::update_dialog::{self, UpdateDialogAction};
use crate::updater::{
    InstallMode, UpdateStage, UpdaterEvent, UpdaterService, should_recheck_on_prerelease_toggle,
    spawn_windows_silent_installer,
};
use crate::wizard::{AccountWizard, WizardAction, WizardSubmission};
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
/// 侧栏拖拽调宽的上限。
const SIDEBAR_MAX_W: f32 = 340.0;
/// 侧栏折叠为紧凑图标栏时的固定宽度。
const SIDEBAR_COLLAPSED_W: f32 = 56.0;
/// 侧栏与右侧主内容区之间的分隔条宽度（与 `cpui::Resizable` 一致）。
const SIDEBAR_SPLITTER_W: f32 = 5.0;
const LIST_MIN_W: f32 = 300.0;
const READER_MIN_W: f32 = 360.0;
/// 侧栏文件夹树的网格：折叠箭头尺寸、每级子文件夹缩进。
const TREE_CHEVRON_W: f32 = 20.0;
const TREE_INDENT: f32 = 24.0;
/// 侧栏分组内账户相对顶层的缩进。
const GROUP_ACCOUNT_INDENT: f32 = 10.0;
/// 与 CPUI `sidebar_item` 的内边距一致（图标前 8px，图标与文字间 8px），用来对齐叠在上层的名称与连线。
const SIDEBAR_ITEM_PAD: f32 = 8.0;
/// 阅读区正文（Blitz 区域）左右留白；Blitz 自带 16px 页边距，合起来与标题区的 24px 左缘对齐。
const BODY_GUTTER: f32 = 8.0;
/// 白底正文“信纸”的圆角半径。
const BODY_RADIUS: f32 = 8.0;
/// 筛选条滑动胶囊上层裁剪文本的 `custom_area` 标签（与 `BODY_TAG = 1` 区分）。
const FILTER_PILL_TAG: u32 = 2;
/// 邮件列表快速筛选胶囊高度与项间距。
const FILTER_CHIP_H: f32 = 24.0;
const FILTER_CHIP_GAP: f32 = 4.0;

const EDIT_ACCOUNT_NOTE_DIALOG: &str = "edit-account-note";
const DELETE_ACCOUNT_DIALOG: &str = "delete-account";
const PERMANENT_DELETE_DIALOG: &str = "permanent-delete-message";
const BATCH_PERMANENT_DELETE_DIALOG: &str = "batch-permanent-delete-messages";
const CREATE_FOLDER_DIALOG: &str = "create-folder";
const RENAME_FOLDER_DIALOG: &str = "rename-folder";
const DELETE_FOLDER_DIALOG: &str = "delete-folder";
const CREATE_GROUP_DIALOG: &str = "create-account-group";
const RENAME_GROUP_DIALOG: &str = "rename-account-group";
const DELETE_GROUP_DIALOG: &str = "delete-account-group";
const RESET_VAULT_DIALOG: &str = "confirm-reset-vault";
const REBUILD_STORAGE_DIALOG: &str = "confirm-rebuild-storage";
const DISCARD_DRAFT_DIALOG: &str = "confirm-discard-draft";
const SAVE_ATTACHMENT_DIALOG: &str = "save-attachment";
const SAVE_ALL_ATTACHMENTS_DIALOG: &str = "save-all-attachments";
const DANGEROUS_ATTACHMENT_DIALOG: &str = "confirm-dangerous-attachment";
const CONFIRM_OPEN_DIALOG: &str = "confirm-open-target";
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
/// 附件图片缩略图降采样最大边长（像素），避免高像素原图直接常驻数十 MB 内存。
const MAX_THUMB_SIDE: u32 = 128;
/// 普通文件夹列表本地单页默认上限，避免数万封邮件一次全部拉进内存；用户可点击底部按钮翻倍展开。
const DEFAULT_LIST_PAGE_LIMIT: usize = 200;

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
        ToggleSidebar = "toggle-sidebar",
        Fetch = "fetch",
        Delete = "delete",
        Find = "find",
        FindInBody = "find-in-body",
        Settings = "settings",
        PageDown = "page-down",
        PageUp = "page-up",
        NextMessage = "next-message",
        PrevMessage = "prev-message",
        Reply = "reply",
        ReplyAll = "reply-all",
        Forward = "forward",
        Archive = "archive",
        ToggleFlag = "toggle-flag",
        ToggleSeen = "toggle-seen",
        TogglePlainText = "toggle-plain-text",
        Undo = "undo",
        ZoomIn = "zoom-in",
        ZoomOut = "zoom-out",
        ZoomReset = "zoom-reset",
        SwitchMail = "switch-mail",
        SwitchCalendar = "switch-calendar",
    }
}

cpui::actions! {
    /// 后台更新 Toast 的动作按钮（不绑定全局快捷键）。
    enum UpdateToastAction {
        OpenUpdate = "open-update",
    }
}

pub fn keymap() -> Keymap {
    Keymap::new()
        .bind("mod-n", Command::Compose)
        .bind("mod-\\", Command::ToggleSidebar)
        .bind("f5", Command::Fetch)
        .bind("delete", Command::Delete)
        .bind("mod-f", Command::Find)
        .bind("mod-shift-h", Command::FindInBody)
        .bind("mod-,", Command::Settings)
        .bind("pagedown", Command::PageDown)
        .bind("pageup", Command::PageUp)
        .bind("alt-down", Command::NextMessage)
        .bind("alt-up", Command::PrevMessage)
        .bind("mod-r", Command::Reply)
        .bind("mod-shift-r", Command::ReplyAll)
        .bind("mod-shift-f", Command::Forward)
        .bind("mod-e", Command::Archive)
        .bind("mod-shift-s", Command::ToggleFlag)
        .bind("mod-u", Command::ToggleSeen)
        .bind("mod-l", Command::TogglePlainText)
        .bind("mod-z", Command::Undo)
        .bind("mod-=", Command::ZoomIn)
        .bind("mod--", Command::ZoomOut)
        .bind("mod-0", Command::ZoomReset)
        .bind("mod-1", Command::SwitchMail)
        .bind("mod-2", Command::SwitchCalendar)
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
    CopyToCompose,
    TogglePlainText,
    /// 深色主题下在“深色呈现”与“邮件原样”之间切换。
    ToggleOriginalColors,
    ToggleFindInBody,
    CopyBody,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Archive,
    MoveTo(FolderId),
    ToggleFlag,
    Delete,
    ToggleSeen,
    CreateEvent,
}

/// 邮件列表行上的悬停快捷操作或右键菜单动作。
#[derive(Clone, Copy)]
enum RowAction {
    EditDraft,
    DiscardDraft,
    Reply,
    ReplyAll,
    Forward,
    /// 把已发送邮件的收件人、抄送、密送、主题、正文和附件复制进一封新邮件。
    CopyToCompose,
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

const LIST_FILTERS: [ListFilter; 4] = [
    ListFilter::All,
    ListFilter::Unread,
    ListFilter::Flagged,
    ListFilter::HasAttachments,
];

impl ListFilter {
    fn index(self) -> usize {
        match self {
            ListFilter::All => 0,
            ListFilter::Unread => 1,
            ListFilter::Flagged => 2,
            ListFilter::HasAttachments => 3,
        }
    }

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

/// 筛选条滑动胶囊上层裁剪文本的绘制快照（按帧在 `filter_bar` 刷新，供 `App::paint` 绘制）。
#[derive(Clone, Copy, Debug)]
struct FilterPillPaint {
    /// 各筛选项相对于筛选行左缘的 `(x, width)`。
    slots: [(f32, f32); 4],
    /// 当前胶囊相对于筛选行左缘的 `(x, width)`。
    pill: (f32, f32),
    font_size: f32,
    text_color: Color,
}

impl Default for FilterPillPaint {
    fn default() -> Self {
        Self {
            slots: [(0.0, 0.0); 4],
            pill: (0.0, 0.0),
            font_size: 12.0,
            text_color: Color::hex(0x2563eb),
        }
    }
}

impl FilterPillPaint {
    fn revision(&self) -> u64 {
        let mut h = DefaultHasher::new();
        for (x, w) in self.slots {
            x.to_bits().hash(&mut h);
            w.to_bits().hash(&mut h);
        }
        self.pill.0.to_bits().hash(&mut h);
        self.pill.1.to_bits().hash(&mut h);
        self.font_size.to_bits().hash(&mut h);
        for c in [
            self.text_color.r,
            self.text_color.g,
            self.text_color.b,
            self.text_color.a,
        ] {
            c.to_bits().hash(&mut h);
        }
        h.finish()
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
    /// 是否是父文件夹下最后一个子项：连线画成 └，否则画成 ├。
    last: bool,
    /// 祖先层的竖线是否穿过本行：`rails[j]` 对应第 j 级文件夹图标下方那一列，
    /// 该级下面还有后续兄弟时为真。长度为 `depth - 1`（顶层与一级子项为空）。
    rails: Vec<bool>,
}

/// 当前打开邮件的头部附件、图片缩略图、验证码与会议邀请缓存（避免每帧查 SQLite 与重复解码/扫描）。
struct OpenedMessageCache {
    message_id: MessageId,
    has_body: bool,
    attachments: Vec<Attachment>,
    thumbs: HashMap<usize, Bitmap>,
    detected_otp: Option<DetectedOtp>,
    calendar_invite: Option<OpenedInviteSnapshot>,
}

/// 修改账户备注弹窗的编辑草稿。
#[derive(Clone, Debug)]
struct EditAccountNoteState {
    account_id: AccountId,
    email: String,
    note: String,
    had_note: bool,
    focus_requested: bool,
}

/// 后台本地搜索线程的请求（按代际号丢弃过时结果，避免大邮箱搜索阻塞 UI 渲染线程）。
struct LocalSearchRequest {
    generation: u64,
    db_path: PathBuf,
    scope: SearchScope,
    query: String,
}

/// 后台本地搜索线程返回的命中结果。
struct LocalSearchResponse {
    generation: u64,
    scope: SearchScope,
    query: String,
    hits: Vec<SearchHit>,
}

/// 独立线程承载 SQLite FTS5 / 结构化搜索，支持队列合并（只跑最新一次输入）。
struct LocalSearchWorker {
    tx: mpsc::Sender<LocalSearchRequest>,
    rx: mpsc::Receiver<LocalSearchResponse>,
}

/// 搜索串解析与高亮关键词缓存，避免每帧重复调用 `parse_query`。
struct ParsedQueryCache {
    query: String,
    parsed: SearchQuery,
    highlights: HighlightTerms,
}

impl Default for ParsedQueryCache {
    fn default() -> Self {
        let parsed = parse_query("");
        let highlights = parsed.highlight_terms();
        Self {
            query: String::new(),
            parsed,
            highlights,
        }
    }
}

/// 邮件列表扁平分组条目、未读计数与本地化短时间缓存，只在列表版本/筛选条件/会话开关/本地日期变化时重算。
struct ListEntriesCache {
    valid: bool,
    list_revision: u64,
    filter: ListFilter,
    thread_view: bool,
    today: NaiveDate,
    entries: Vec<ListRowItem>,
    thread_counts: HashMap<MessageId, usize>,
    visible_count: usize,
    unread_count: usize,
    date_labels: Vec<String>,
}

impl Default for ListEntriesCache {
    fn default() -> Self {
        Self {
            valid: false,
            list_revision: 0,
            filter: ListFilter::All,
            thread_view: false,
            today: NaiveDate::MIN,
            entries: Vec::new(),
            thread_counts: HashMap::new(),
            visible_count: 0,
            unread_count: 0,
            date_labels: Vec::new(),
        }
    }
}

/// 拖拽邮件到侧栏文件夹时携带的载荷。
#[derive(Clone, Debug)]
struct DraggedMessages {
    account_id: AccountId,
    from_folder: FolderId,
    ids: Vec<MessageId>,
}

/// 拖拽侧栏账户到分组（或未分组区域）时携带的载荷。
#[derive(Clone, Debug)]
struct DraggedAccount {
    account_id: AccountId,
    from_group: Option<AccountGroupId>,
}

/// 拖拽侧栏分组以调整排序时携带的载荷。
#[derive(Clone, Debug)]
struct DraggedGroup {
    group_id: AccountGroupId,
}

/// 新建账户分组弹窗草稿。
#[derive(Clone, Debug)]
struct CreateGroupState {
    name: String,
    /// 从某账户菜单触发「新建分组并移入…」时携带目标账户 `(id, 显示标签)`。
    assign_account: Option<(AccountId, String)>,
    focus_requested: bool,
}

/// 重命名账户分组弹窗草稿。
#[derive(Clone, Debug)]
struct RenameGroupState {
    group_id: AccountGroupId,
    name: String,
    focus_requested: bool,
}

/// 删除账户分组二次确认状态。
#[derive(Clone, Debug)]
struct DeleteGroupState {
    group_id: AccountGroupId,
    name: String,
    account_count: usize,
}

/// 新建文件夹 / 子文件夹弹窗草稿。
#[derive(Clone, Debug)]
struct CreateFolderState {
    account_id: AccountId,
    parent_path: Option<String>,
    delimiter: char,
    name: String,
    focus_requested: bool,
}

/// 重命名自定义文件夹弹窗草稿。
#[derive(Clone, Debug)]
struct RenameFolderState {
    folder_id: FolderId,
    account_id: AccountId,
    old_path: String,
    parent_prefix: Option<String>,
    new_leaf_name: String,
    focus_requested: bool,
}

/// 删除自定义文件夹二次确认状态。
#[derive(Clone, Debug)]
struct DeleteFolderState {
    folder_id: FolderId,
    account_id: AccountId,
    display_name: String,
    path: String,
}

/// 文件夹角色与账户移动目标缓存，避免每帧在列表中重建多个 HashMap。
#[derive(Default)]
struct FolderLookupCache {
    valid: bool,
    revision: u64,
    roles: HashMap<FolderId, FolderRole>,
    account_folders: HashMap<AccountId, Vec<(FolderId, String, IconName, FolderRole)>>,
}

/// 全库搜索下各行位置徽章的缓存 `(文案, 可选账户主题色)`。
#[derive(Default)]
struct LocationBadgeCache {
    valid: bool,
    list_revision: u64,
    folders_revision: u64,
    show_location: bool,
    badges: Vec<Option<(String, Option<Color>)>>,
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

/// 发信撤回缓冲队列中的待投递邮件：倒计时期间可随时撤销并无损恢复写信窗口。
pub(super) struct PendingSend {
    pub(super) id: u64,
    pub(super) account_id: AccountId,
    pub(super) outgoing: OutgoingMessage,
    pub(super) draft_id: Option<MessageId>,
    pub(super) reply_to_message: Option<MessageId>,
    pub(super) compose_snapshot: Box<ComposeState>,
    pub(super) deadline: Instant,
    pub(super) total_duration: Duration,
}

/// 倒计时结束后在后台线程投递中的发信任务（直连 SMTP 或经邮件服务器）。
pub(super) struct InFlightSend {
    pub(super) subject: String,
    pub(super) compose_snapshot: Box<ComposeState>,
    pub(super) rx: mpsc::Receiver<Result<SendOutcome, SendFailure>>,
}

/// 后台投递失败后保留的邮件快照，支持主窗口一键“重新编辑”避免丢信。
pub(super) struct FailedSend {
    pub(super) subject: String,
    pub(super) error: String,
    pub(super) compose_snapshot: Box<ComposeState>,
    /// 经服务器发信因令牌失效或证书变化失败：失败条上给出「重新配对服务器」。
    pub(super) repair_server: Option<MailServerId>,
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
    /// 上一次通过 `Ui` 下发给 `cpui::Runner` 的应用级任务栏/Dock 角标文案。
    /// `cpui` 的全局 `Runner.badge` 与 Windows 静态 `BADGE` 跨窗口存活，但新建窗口的 `Context.badge`
    /// 初始为 `None`；记录已下发值以便在窗口关闭到托盘再重开或跨窗口变更时强制刷新 `Shown` 脏位。
    applied_badge: Option<String>,
    /// 单测观察点：记录最近一次 `refresh_tray()` 计算出的托盘状态。
    #[cfg(test)]
    test_last_tray_state: Option<(u32, bool, bool)>,
    notifications: Option<Notifications>,
    /// `MINI_MAIL_NO_NOTIFY` 环境变量为非空时，同时静默系统原生通知与自定义通知弹窗（供无头 E2E 隔离）。
    notify_suppressed_by_env: bool,
    /// 检测前台是否有其他应用全屏（全屏时不发新邮件提醒）。单测里换成固定值，不受跑测试时的前台窗口影响。
    fullscreen_probe: fn() -> bool,
    notify_popup: NotifyPopupState,
    /// 自定义通知弹窗请求打开并聚焦主窗口。
    pending_open_main: bool,
    /// 阅读区一键复制验证码按钮的短暂“已复制”视觉反馈 `(message_id, expires_at)`。
    otp_copied_feedback: Option<(MessageId, Instant)>,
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
    /// 联系人补全缓存是否需要刷新（打开写信窗口时按需查询，写信自动保存不再触发）。
    contacts_dirty: bool,
    /// 主窗口首帧是否已完成界面数据加载（`--background` 启动时延后到窗口真正打开再加载列表）。
    ui_hydrated: bool,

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
    account_groups: Vec<AccountGroup>,
    folders: Vec<Folder>,
    folders_revision: u64,
    /// 当前文件夹（或全局 FTS5 搜索）的邮件摘要，新的在前。
    list: Vec<MessageSummary>,
    list_revision: u64,
    /// 当前文件夹的本地分页加载上限，以及本地 SQLite 中是否还有更多未展示邮件。
    list_page_limit: usize,
    list_has_more_local: bool,
    /// 搜索结果里关键词只出现在正文中的邮件 → 正文命中处的片段（列表预览行显示它）。
    search_snippets: HashMap<MessageId, String>,
    /// 后台本地搜索线程、当前代际号（用于丢弃过期搜索结果）与进行中标记。
    local_search_worker: Option<LocalSearchWorker>,
    search_generation: u64,
    searching_local: bool,
    parsed_query_cache: ParsedQueryCache,
    list_entries_cache: ListEntriesCache,
    folder_lookup_cache: FolderLookupCache,
    location_badge_cache: LocationBadgeCache,
    inbox_unread: u32,

    folder: Option<FolderId>,
    /// 顶部 `Accounts` 块当前选中的账户：侧栏标准目录、自定义文件夹与邮件列表都只展示它的内容。
    sidebar_account: Option<AccountId>,
    selected: Option<MessageId>,
    /// 多选批量操作状态：是否显式开启多选模式、已勾选邮件集合及 Shift 连选锚点。
    selection_mode: bool,
    selected_ids: HashSet<MessageId>,
    selection_anchor: Option<MessageId>,
    pending_scroll_to_selected: bool,
    reset_reader_scroll: bool,
    query: String,
    search_dirty_at: Option<Instant>,
    search_all_folders: bool,
    search_filter_form: SearchFilterForm,
    search_filter_error: Option<String>,
    search_filter_popover_open: bool,
    #[cfg(test)]
    search_filter_btn_rect: Rect,
    #[cfg(test)]
    sidebar_account_rects: HashMap<AccountId, Rect>,
    #[cfg(test)]
    sidebar_group_rects: HashMap<AccountGroupId, Rect>,
    #[cfg(test)]
    sidebar_role_rects: HashMap<FolderRole, Rect>,
    #[cfg(test)]
    sidebar_add_account_rect: Rect,
    #[cfg(test)]
    sidebar_create_group_rect: Rect,
    #[cfg(test)]
    sidebar_toggle_rect: Rect,
    #[cfg(test)]
    sidebar_pane_rect: Rect,
    #[cfg(test)]
    list_row_rects: HashMap<MessageId, Rect>,
    #[cfg(test)]
    list_hover_t: HashMap<MessageId, f32>,
    #[cfg(test)]
    list_hover_shuttle_rect: Option<(Rect, f32)>,
    list_filter: ListFilter,
    filter_pill_paint: FilterPillPaint,
    collapsed_accounts: HashSet<AccountId>,
    collapsed_folders: HashSet<FolderId>,
    demo_card_collapsed: bool,
    /// 键盘快捷键切换侧栏时即时落位（遵循动效规范：快捷键不做过渡动画），指针点击则正常播放抽屉动画。
    sidebar_snap_next: bool,
    sidebar_width: f32,
    list_width: f32,

    body: Option<BodyView>,
    opened_cache: Option<OpenedMessageCache>,
    /// 阅读区会话视图缓存 `(当前选中邮件 id, 列表版本, 同会话按时间升序邮件列表)` 与已展开历史邮件集合。
    cached_thread: Option<(MessageId, u64, Vec<MessageSummary>)>,
    expanded_thread_ids: HashSet<MessageId>,
    header_details_expanded: bool,
    body_zoom: f32,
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
    /// 正文链接或附件打开前的二次确认。
    pending_open: Option<PendingOpen>,
    /// 鼠标当前悬停在正文链接上的规范化信息（用于在阅读区底部预览真实域名与地址）。
    hovered_link: Option<InspectedLink>,
    /// 上一帧阅读区滚动视口与正文区域在窗口里的位置，用来算该渲染哪几块。
    reader_viewport: Option<Rect>,
    body_rect: Option<Rect>,
    /// HTML 正文鼠标划词选区拖拽状态。
    body_selecting: bool,
    body_select_origin: Option<(f32, f32)>,
    /// 阅读区正文内查找状态（支持 HTML 与纯文本后备视图）。
    body_find_open: bool,
    body_find_query: String,
    body_find_applied_query: String,
    body_find_focus_requested: bool,
    body_find_matches: Vec<FindMatch>,
    body_find_plain_count: usize,
    body_find_index: usize,
    body_find_scroll_target: Option<f32>,
    /// 阅读区底色：绘制正文时用它修圆白底“信纸”的四角（深色主题下才看得出来）。
    reader_background: Color,

    wizard: AccountWizard,
    reauth_dialog: ReauthDialog,
    /// 已配对的邮件中转服务器快照（与账户快照一起刷新）。
    mail_servers: Vec<MailServer>,
    /// 经服务器收发的后台请求（配对、列出 / 添加账户、推送、服务器信息）。
    relay_jobs: relay_glue::RelayJobs,
    /// 设置页打开期间各服务器信息的检查结果（判断有没有 admin 权限）。
    relay_server_info: HashMap<MailServerId, crate::relay_ui::ServerInfoState>,
    /// 写信窗口里点了「重新配对服务器」，等主窗口出帧时打开配对界面。
    pending_repair_server: Option<MailServerId>,
    /// 修改账户备注弹窗状态。
    pending_edit_note: Option<EditAccountNoteState>,
    /// 等待二次确认删除的账户 `(id, label)`。
    pending_delete_account: Option<(AccountId, String)>,
    /// 等待二次确认永久删除的邮件 `(id, subject)`。
    pending_permanent_delete: Option<(MessageId, String)>,
    /// 等待二次确认批量永久删除的邮件 id 列表。
    pending_batch_permanent_delete: Option<Vec<MessageId>>,
    /// 新建/重命名/删除自定义文件夹的弹窗状态。
    pending_create_folder: Option<CreateFolderState>,
    pending_rename_folder: Option<RenameFolderState>,
    pending_delete_folder: Option<DeleteFolderState>,
    /// 新建/重命名/删除侧栏账户分组的弹窗状态。
    pending_create_group: Option<CreateGroupState>,
    pending_rename_group: Option<RenameGroupState>,
    pending_delete_group: Option<DeleteGroupState>,
    /// 等待二次确认重置凭据文件。
    pending_reset_vault: bool,
    /// 等待二次确认重建本地数据库。
    pending_rebuild_storage: bool,
    /// 等待二次确认丢弃的草稿 `(id, subject)`。
    pending_discard_draft: Option<(MessageId, String)>,
    /// 5 秒撤销窗口内挂起的移动/软删除操作。
    pending_undo: Option<PendingUndo>,
    /// 发信撤回缓冲队列（待投递）、后台投递中任务与投递失败可恢复快照。
    pending_sends: Vec<PendingSend>,
    next_pending_send_id: u64,
    in_flight_sends: Vec<InFlightSend>,
    failed_send: Option<FailedSend>,

    compose: ComposeState,
    compose_open: bool,
    close_compose_requested: bool,
    /// 「复制到写信」时正文还没下载，等这封邮件的正文到了再打开写信窗口。
    pending_copy_to_compose: Option<MessageId>,
    /// 需要在主窗口展示的提示队列 `(文案, 是否成功态)`，避免连续事件相互覆盖。
    pending_main_toasts: VecDeque<(String, bool)>,
    /// 通知弹窗里点击的外部链接，等主窗口绘制时弹出打开确认。
    pending_external_link: Option<String>,
    incoming: u32,
    updater: UpdaterService,
    update_dialog_release: Option<ReleaseInfo>,
    /// 可选启用的本机 Streamable HTTP MCP 服务句柄、状态与事件通道。
    mcp_server: Option<McpHttpHandle>,
    mcp_status: McpServerStatus,
    mcp_events_rx: Option<mpsc::Receiver<McpEvent>>,
    /// 当前主工作区（邮件 / 日历）及日历后台同步与前端状态。
    workspace_mode: WorkspaceMode,
    workspace_snap_next: bool,
    calendar_engine: Option<CalendarEngine>,
    calendar_ui: crate::calendar_ui::CalendarUiState,
}

mod actions;
mod attachments;
mod calendar_glue;
mod compose_glue;
mod list;
mod mailbox;
mod open_confirm;
mod reader;
mod relay_glue;
mod search;
mod sidebar;
mod system;
mod widgets;

#[allow(unused_imports)]
use self::attachments::*;
#[allow(unused_imports)]
use self::calendar_glue::*;
#[allow(unused_imports)]
use self::compose_glue::*;
#[allow(unused_imports)]
use self::list::*;
#[allow(unused_imports)]
use self::mailbox::*;
#[allow(unused_imports)]
use self::open_confirm::*;
#[allow(unused_imports)]
use self::reader::*;
#[allow(unused_imports)]
use self::search::*;
#[allow(unused_imports)]
use self::sidebar::*;
#[allow(unused_imports)]
use self::system::*;
#[allow(unused_imports)]
use self::widgets::*;
pub(crate) use self::widgets::{avatar_hue, avatar_initial};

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
            applied_badge: None,
            #[cfg(test)]
            test_last_tray_state: None,
            notifications: None,
            notify_suppressed_by_env: false,
            fullscreen_probe: if cfg!(test) {
                || false
            } else {
                platform::foreground_fullscreen
            },
            notify_popup: NotifyPopupState::default(),
            pending_open_main: false,
            otp_copied_feedback: None,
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
            contacts_dirty: true,
            ui_hydrated: false,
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
            account_groups: Vec::new(),
            folders: Vec::new(),
            folders_revision: 0,
            list: Vec::new(),
            list_revision: 0,
            list_page_limit: DEFAULT_LIST_PAGE_LIMIT,
            list_has_more_local: false,
            search_snippets: HashMap::new(),
            local_search_worker: None,
            search_generation: 0,
            searching_local: false,
            parsed_query_cache: ParsedQueryCache::default(),
            list_entries_cache: ListEntriesCache::default(),
            folder_lookup_cache: FolderLookupCache::default(),
            location_badge_cache: LocationBadgeCache::default(),
            inbox_unread: 0,
            folder: None,
            sidebar_account: None,
            selected: None,
            selection_mode: false,
            selected_ids: HashSet::new(),
            selection_anchor: None,
            pending_scroll_to_selected: false,
            reset_reader_scroll: false,
            query: String::new(),
            search_dirty_at: None,
            search_all_folders: false,
            search_filter_form: SearchFilterForm::default(),
            search_filter_error: None,
            search_filter_popover_open: false,
            #[cfg(test)]
            search_filter_btn_rect: Rect::default(),
            #[cfg(test)]
            sidebar_account_rects: HashMap::new(),
            #[cfg(test)]
            sidebar_group_rects: HashMap::new(),
            #[cfg(test)]
            sidebar_role_rects: HashMap::new(),
            #[cfg(test)]
            sidebar_add_account_rect: Rect::default(),
            #[cfg(test)]
            sidebar_create_group_rect: Rect::default(),
            #[cfg(test)]
            sidebar_toggle_rect: Rect::default(),
            #[cfg(test)]
            sidebar_pane_rect: Rect::default(),
            #[cfg(test)]
            list_row_rects: HashMap::new(),
            #[cfg(test)]
            list_hover_t: HashMap::new(),
            #[cfg(test)]
            list_hover_shuttle_rect: None,
            list_filter: ListFilter::All,
            filter_pill_paint: FilterPillPaint::default(),
            collapsed_accounts: HashSet::new(),
            collapsed_folders: HashSet::new(),
            demo_card_collapsed: false,
            sidebar_snap_next: false,
            sidebar_width: 244.0,
            list_width: 380.0,
            body: None,
            opened_cache: None,
            cached_thread: None,
            expanded_thread_ids: HashSet::new(),
            header_details_expanded: false,
            body_zoom: 1.0,
            remote_loader: None,
            allowed_remote_messages: HashSet::new(),
            prefer_plain_text,
            original_colors_messages: HashSet::new(),
            pending_save_attachment: None,
            pending_save_all: None,
            pending_dangerous_attachment: None,
            pending_open: None,
            hovered_link: None,
            reader_viewport: None,
            body_rect: None,
            body_selecting: false,
            body_select_origin: None,
            body_find_open: false,
            body_find_query: String::new(),
            body_find_applied_query: String::new(),
            body_find_focus_requested: false,
            body_find_matches: Vec::new(),
            body_find_plain_count: 0,
            body_find_index: 0,
            body_find_scroll_target: None,
            reader_background: Color::hex(0xffffff),
            wizard: AccountWizard::default(),
            reauth_dialog: ReauthDialog::default(),
            mail_servers: Vec::new(),
            relay_jobs: relay_glue::RelayJobs::new(),
            relay_server_info: HashMap::new(),
            pending_repair_server: None,
            pending_edit_note: None,
            pending_delete_account: None,
            pending_permanent_delete: None,
            pending_batch_permanent_delete: None,
            pending_create_folder: None,
            pending_rename_folder: None,
            pending_delete_folder: None,
            pending_create_group: None,
            pending_rename_group: None,
            pending_delete_group: None,
            pending_reset_vault: false,
            pending_rebuild_storage: false,
            pending_discard_draft: None,
            pending_undo: None,
            pending_sends: Vec::new(),
            next_pending_send_id: 1,
            in_flight_sends: Vec::new(),
            failed_send: None,
            compose: ComposeState::default(),
            compose_open: false,
            close_compose_requested: false,
            pending_copy_to_compose: None,
            pending_main_toasts: VecDeque::new(),
            pending_external_link: None,
            incoming: 0,
            updater: UpdaterService::new(),
            update_dialog_release: None,
            mcp_server: None,
            mcp_status: McpServerStatus::Stopped,
            mcp_events_rx: None,
            workspace_mode: WorkspaceMode::Mail,
            workspace_snap_next: false,
            calendar_engine: None,
            calendar_ui: crate::calendar_ui::CalendarUiState::default(),
        };
        app.refresh_calendars_snapshot();
        if start_hidden && !app.demo_mode {
            // `--background` 托盘启动时只读账户与未读数，列表与联系人延后到主窗口首次打开时再加载。
            app.refresh_accounts_and_folders();
            app.pick_default_folder();
        } else {
            app.refresh_snapshot();
            app.pick_default_folder();
            app.reload_list();
            app.ui_hydrated = true;
        }
        app
    }

    fn main_window(&mut self, ui: &mut Ui<'_>) {
        self.ensure_ui_hydrated();
        self.drain_local_search_results();
        self.drain_relay_results();
        self.apply_appearance(ui);
        if let Some(server_id) = self.pending_repair_server.take() {
            self.open_repair_wizard(ui, server_id);
        }

        let has_accounts = !self.accounts.is_empty();
        let selected_msg = self.selected.and_then(|id| self.message_by_id(id));
        let has_selection = selected_msg.is_some();
        let can_reply_or_forward = selected_msg.as_ref().is_some_and(|m| {
            !m.flags.draft
                && !self
                    .folder_by_id(m.folder_id)
                    .is_some_and(|f| f.role == FolderRole::Drafts)
        });
        let can_archive = selected_msg.as_ref().is_some_and(|m| {
            self.archive_folder_for(m.account_id)
                .is_some_and(|dest| dest != m.folder_id)
        });
        self.flush_expired_undo();
        if let Some(undo) = &self.pending_undo {
            let remaining = undo.expires_at.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                ui.request_repaint_after(remaining);
            }
        }
        ui.set_action_enabled(
            Command::Compose,
            has_accounts || self.workspace_mode == WorkspaceMode::Calendar,
        );
        ui.set_action_enabled(
            Command::ToggleSidebar,
            has_accounts || self.workspace_mode == WorkspaceMode::Calendar,
        );
        ui.set_action_enabled(
            Command::Fetch,
            has_accounts || self.workspace_mode == WorkspaceMode::Calendar,
        );
        ui.set_action_enabled(Command::SwitchMail, true);
        ui.set_action_enabled(Command::SwitchCalendar, true);
        ui.set_action_enabled(Command::Delete, has_selection);
        ui.set_action_enabled(Command::NextMessage, !self.list.is_empty());
        ui.set_action_enabled(Command::PrevMessage, !self.list.is_empty());
        ui.set_action_enabled(Command::Reply, can_reply_or_forward);
        ui.set_action_enabled(Command::ReplyAll, can_reply_or_forward);
        ui.set_action_enabled(Command::Forward, can_reply_or_forward);
        ui.set_action_enabled(Command::Archive, can_archive);
        ui.set_action_enabled(Command::ToggleFlag, has_selection);
        ui.set_action_enabled(Command::ToggleSeen, has_selection);
        ui.set_action_enabled(Command::TogglePlainText, has_selection);
        ui.set_action_enabled(Command::FindInBody, has_selection);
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

        if ui.action(UpdateToastAction::OpenUpdate)
            && let Some(release) = self.announced_or_active_update()
        {
            self.open_update_dialog(ui, release);
        }

        // 快捷键动作即时响应，不做任何入场延迟；添加账户向导打开期间屏蔽底层主窗快捷键。
        if !self.wizard.is_open() {
            self.handle_calendar_shortcuts(ui);
            if ui.action(Command::Compose) {
                if self.workspace_mode == WorkspaceMode::Calendar {
                    self.open_new_calendar_event_dialog(ui);
                } else if has_accounts {
                    self.open_compose(ui, self.new_draft());
                }
            }
            if ui.action(Command::ToggleSidebar)
                && (has_accounts || self.workspace_mode == WorkspaceMode::Calendar)
            {
                self.toggle_sidebar_collapsed(true);
            }
            if ui.action(Command::Fetch) {
                if self.workspace_mode == WorkspaceMode::Calendar {
                    self.handle_calendar_ui_action(
                        ui,
                        crate::calendar_ui::CalendarUiAction::SyncCalendar(None),
                    );
                } else if let Some(msg) = self.fetch_now() {
                    ui.toast(msg);
                }
            }
            if ui.action(Command::Settings) {
                self.autostart_cached = platform::autostart_enabled();
                self.settings_dialog
                    .open(ui, &self.accounts, &self.settings);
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
            if ui.action(Command::FindInBody) && has_selection {
                self.body_find_open = true;
                self.body_find_focus_requested = true;
                self.body_find_applied_query.clear();
            }
            if ui.action(Command::Reply)
                && can_reply_or_forward
                && let Some(message) = selected_msg.as_ref()
            {
                self.open_reply(ui, message, false);
            }
            if ui.action(Command::ReplyAll)
                && can_reply_or_forward
                && let Some(message) = selected_msg.as_ref()
            {
                self.open_reply(ui, message, true);
            }
            if ui.action(Command::Forward)
                && can_reply_or_forward
                && let Some(message) = selected_msg.as_ref()
            {
                self.open_forward(ui, message);
            }
            if ui.action(Command::Archive)
                && let Some(message) = selected_msg.as_ref()
                && let Some(dest_id) = self
                    .archive_folder_for(message.account_id)
                    .filter(|&fid| fid != message.folder_id)
            {
                self.move_message_with_undo(ui, message.id, dest_id);
            }
            if ui.action(Command::ToggleFlag)
                && let Some(id) = self.selected
            {
                self.toggle_flag_for(ui, id);
            }
            if ui.action(Command::ToggleSeen)
                && let Some(id) = self.selected
            {
                self.toggle_seen_for(ui, id);
            }
        }

        // 不再有横跨整窗的工具栏：三栏各自带一条等高（PANE_HEADER_H）的标题栏，底边对齐成一条线；
        // 写邮件 / 添加账户 / 设置在侧栏，收取与搜索在邮件列表，邮件操作在阅读区。
        self.poll_pending_and_inflight_sends(Some(ui));
        self.drain_mcp_events();
        self.drain_calendar_events();
        ui.column().fill().children(|ui| {
            ui.column().fill().children(|ui| {
                if self.storage_error.is_some() {
                    self.storage_error_screen(ui);
                } else if self.accounts.is_empty() && self.workspace_mode == WorkspaceMode::Mail {
                    self.welcome_empty_state(ui);
                } else {
                    // 窗口变窄时先收邮件列表、再收侧栏，保证阅读区至少 READER_MIN_W；
                    // 折叠态或 240ms 抽屉动画过渡期间保持同一容器树结构，确保右侧列表与阅读区滚动/焦点零重置。
                    let window_w = ui.window_size().0;
                    let (fit_sidebar, _) = fit_panes(window_w, self.sidebar_width, self.list_width);
                    let target_expand = if self.settings.sidebar_collapsed {
                        0.0
                    } else {
                        1.0
                    };
                    let snap_instant = std::mem::take(&mut self.sidebar_snap_next);
                    let expand_t = if snap_instant || self.reduced_motion {
                        ui.animate_with("sidebar-expand-t", target_expand, Motion::new(0.0))
                    } else {
                        ui.animate_with("sidebar-expand-t", target_expand, motion::drawer())
                    };
                    // 键盘快捷键切换零动效；减弱动效下指针切换不做横向扫动，保留 150ms 柔和淡入使状态变化可读。
                    let reduced_fade = if snap_instant {
                        let _ = motion::fade_on_change(
                            ui,
                            "sidebar-reduced-fade",
                            self.settings.sidebar_collapsed,
                            0.99,
                            Motion::new(0.0),
                            true,
                        );
                        let _ = ui.animate_with(
                            ("fade-val", "sidebar-reduced-fade"),
                            1.0,
                            Motion::new(0.0),
                        );
                        1.0
                    } else if self.reduced_motion {
                        motion::fade_on_change(
                            ui,
                            "sidebar-reduced-fade",
                            self.settings.sidebar_collapsed,
                            0.35,
                            motion::fast(),
                            true,
                        )
                    } else {
                        let _ = motion::fade_on_change(
                            ui,
                            "sidebar-reduced-fade",
                            self.settings.sidebar_collapsed,
                            0.99,
                            Motion::new(0.0),
                            false,
                        );
                        1.0
                    };

                    let shown_sidebar = sidebar_shown_width(fit_sidebar, expand_t);
                    let fit_list = fit_list_for_sidebar(window_w, shown_sidebar, self.list_width);
                    let mut list = fit_list;
                    let can_resize_sidebar = !self.settings.sidebar_collapsed && expand_t >= 0.999;
                    let prev_split_x = ui.local("main-split-origin-x", || 0.0f32);
                    let (_, split_resp) = ui.row().fill().children_with_response(|ui| {
                        let (_, pane_resp) = ui.key("main-sidebar-pane", |ui| {
                            ui.column()
                                .w(shown_sidebar)
                                .h_fill()
                                .overflow_hidden()
                                .children_with_response(|ui| {
                                    self.sidebar(ui, fit_sidebar, expand_t, reduced_fade);
                                })
                        });
                        #[cfg(test)]
                        {
                            self.sidebar_pane_rect = pane_resp.rect();
                        }
                        #[cfg(not(test))]
                        let _ = pane_resp;

                        let mut drag_sidebar = fit_sidebar;
                        sidebar_split_divider(
                            ui,
                            can_resize_sidebar,
                            prev_split_x,
                            window_w,
                            &mut drag_sidebar,
                        );
                        if can_resize_sidebar && (drag_sidebar - fit_sidebar).abs() > 0.5 {
                            self.sidebar_width = drag_sidebar;
                        }

                        let ws_snap = std::mem::take(&mut self.workspace_snap_next);
                        let ws_fade = if ws_snap {
                            let _ = motion::fade_on_change(
                                ui,
                                "ws-content-fade",
                                self.workspace_mode,
                                0.99,
                                Motion::new(0.0),
                                true,
                            );
                            1.0
                        } else {
                            motion::fade_on_change(
                                ui,
                                "ws-content-fade",
                                self.workspace_mode,
                                0.35,
                                motion::popover_in(),
                                self.reduced_motion,
                            )
                        };
                        ui.key("main-content-pane", |ui| {
                            ui.column()
                                .fill()
                                .overflow_hidden()
                                .opacity(ws_fade)
                                .children(|ui| match self.workspace_mode {
                                    WorkspaceMode::Mail => {
                                        ui.resizable(&mut list)
                                            .min(LIST_MIN_W)
                                            .max(560)
                                            .min_rest(READER_MIN_W)
                                            .first(|ui| self.message_list(ui))
                                            .second(|ui| self.reader(ui));
                                    }
                                    WorkspaceMode::Calendar => {
                                        self.render_calendar_pane(ui);
                                    }
                                });
                        });
                    });
                    let split_x_now = split_resp.rect().x;
                    ui.local_mut("main-split-origin-x", || 0.0f32, |x| *x = split_x_now);
                    if (list - fit_list).abs() > 0.5 {
                        self.list_width = list;
                    }
                }
            });
            self.pending_send_bar(ui);
        });

        // 模态弹窗：添加账户向导 + 更新凭据 + 修改账户备注 + 设置弹窗 + 各类确认框。
        match self.wizard.show(ui, self.reduced_motion) {
            WizardAction::None => {}
            WizardAction::Submit(submission) => match self.save_wizard_account(*submission) {
                Ok(saved) => {
                    ui.toast(format!("已添加账户 {}", saved.email)).success();
                }
                Err(error) => {
                    ui.toast(format!("保存账户失败：{error:#}")).danger();
                }
            },
            WizardAction::OpenUrl(url) => {
                self.open_app_url(ui, &url);
            }
            WizardAction::Relay(request) => {
                self.handle_wizard_relay_request(request);
            }
        }
        match self.reauth_dialog.show(ui, self.reduced_motion) {
            ReauthAction::None => {}
            ReauthAction::Completed(acc_id, cred) => match self.vault.set(acc_id, cred) {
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
            },
            ReauthAction::OpenUrl(url) => {
                self.open_app_url(ui, &url);
            }
        }
        // 设置页只在打开时需要服务器列表；停在「账户与签名」时检查各服务器的权限。
        let relay_servers = if ui.is_dialog_open(settings::DIALOG_KEY) {
            if self.settings_dialog.on_accounts_tab() {
                self.request_server_info();
            }
            self.relay_server_views()
        } else {
            self.relay_server_info.clear();
            Vec::new()
        };
        let settings_action = self.settings_dialog.show(
            ui,
            &self.settings,
            self.autostart_cached,
            &self.trusted_senders_cache,
            &self.accounts,
            &relay_servers,
            &self.updater,
            &self.mcp_status,
            self.demo_mode,
            self.reduced_motion,
        );
        self.handle_settings_action(ui, settings_action);
        let update_stage = self
            .update_dialog_release
            .as_ref()
            .map(|r| self.updater.stage_for(&r.version))
            .unwrap_or(UpdateStage::Idle);
        let update_action = update_dialog::show(
            ui,
            self.update_dialog_release.as_ref(),
            &update_stage,
            self.reduced_motion,
        );
        self.handle_update_dialog_action(ui, update_action);
        self.drain_updater_events(ui);
        self.edit_account_note_dialog(ui);
        self.delete_account_dialog(ui);
        self.permanent_delete_dialog(ui);
        self.batch_permanent_delete_dialog(ui);
        self.create_folder_dialog(ui);
        self.rename_folder_dialog(ui);
        self.delete_folder_dialog(ui);
        self.create_group_dialog(ui);
        self.rename_group_dialog(ui);
        self.delete_group_dialog(ui);
        self.confirm_reset_vault_dialog(ui);
        self.confirm_rebuild_storage_dialog(ui);
        self.confirm_discard_draft_dialog(ui);
        self.confirm_dangerous_attachment_dialog(ui);
        if let Some(href) = self.pending_external_link.take() {
            self.follow_link(
                ui,
                &LinkHit {
                    href,
                    text: String::new(),
                },
            );
        }
        if let Some(target) = self.confirm_open_dialog(ui) {
            self.open_confirmed_target(ui, target);
        }
        self.poll_attachment_dialogs(ui);
        self.poll_pending_copy_to_compose(ui);
        self.render_all_calendar_dialogs(ui);
        while let Some((text, ok)) = self.pending_main_toasts.pop_front() {
            if ok {
                ui.toast(text).success();
            } else {
                ui.toast(text);
            }
        }
        // 在本帧全部点击、快捷键与弹窗动作落地后再同步标题与角标，避免未读变化滞后一帧。
        self.sync_main_window_title(ui);
        self.sync_app_badge(ui);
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
                                .w_fill()
                                .selectable();
                            ui.text(format!("数据库路径：{}", info.db_path.display()))
                                .text_sm()
                                .mono()
                                .w_fill()
                                .selectable();
                            ui.text(format!("错误详情：{}", info.error))
                                .text_sm()
                                .text_color(t.danger)
                                .w_fill()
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
                        if motion::animated_action(
                            ui,
                            "storage-rebuild-btn",
                            false,
                            self.reduced_motion,
                            |ui| {
                                ui.button("备份旧文件并重建数据库")
                                    .icon(IconName::Refresh)
                                    .primary()
                                    .response()
                            },
                        )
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
            self.pending_rebuild_storage = true;
            ui.open_dialog(REBUILD_STORAGE_DIALOG);
        }
        if try_demo {
            self.enter_demo_mode();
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
        // 没有账户时没有侧栏，设置与更新入口放在右上角。
        let mut open_update: Option<ReleaseInfo> = None;
        ui.row()
            .w_fill()
            .h(PANE_HEADER_H)
            .px(12)
            .gap(4)
            .items_center()
            .children(|ui| {
                ui.spacer();
                if let Some(rel) = self.update_badge_button(ui) {
                    open_update = Some(rel);
                }
                ui.button("设置")
                    .icon(IconName::Settings)
                    .ghost()
                    .icon_only()
                    .action(Command::Settings)
                    .tooltip("设置 (Ctrl+,)");
            });
        if let Some(rel) = open_update {
            self.open_update_dialog(ui, rel);
        }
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
                            if ui
                                .button("打开本地日历")
                                .icon(IconName::Calendar)
                                .ghost()
                                .large()
                                .clicked()
                            {
                                self.set_workspace_mode(WorkspaceMode::Calendar, false);
                            }
                        });
                });
        });
    }
}

impl App for MailApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if !self.started {
            self.started = true;
            self.waker = Some(app.waker());
            // Toast 按用户会话投递：在隐藏桌面跑 E2E 时也会弹到用户的桌面上，用这个变量关掉。
            self.notify_suppressed_by_env =
                std::env::var_os("MINI_MAIL_NO_NOTIFY").is_some_and(|v| !v.is_empty());
            let notify = !self.notify_suppressed_by_env;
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
            self.ensure_calendar_engine();
            self.sync_mcp_server();
            self.updater.set_waker(app.waker());
            self.updater
                .set_download_template(self.settings.update_download_url.clone());
            if !self.demo_mode {
                self.updater.schedule_startup_cleanup();
                let no_update_check =
                    std::env::var_os("MINI_MAIL_NO_UPDATE_CHECK").is_some_and(|v| !v.is_empty());
                if !no_update_check {
                    let include_pre = resolve_include_prerelease(
                        self.settings.include_prerelease_updates,
                        env!("CARGO_PKG_VERSION"),
                    );
                    self.updater.check_startup(include_pre);
                }
            }
            // 没有托盘就没有别的入口，后台启动也得开窗口。
            if !self.start_hidden || self.tray.is_none() {
                Self::open_main(app);
            }
        }

        self.compose_open = app.windows().contains(&compose_window());
        self.flush_expired_undo();
        self.poll_pending_and_inflight_sends(None);
        self.drain_mcp_events();
        self.drain_sync_events();
        self.drain_calendar_events();
        self.drain_local_search_results();
        self.drain_relay_results();
        if let Some(outcome) = self.compose.poll_send() {
            self.finish_sent_mail(outcome, false, true);
        }

        if let Some(instance) = &self.instance {
            instance.wake_with(app.waker());
            let mut should_open = false;
            for activation in instance.activations() {
                if activation.args().iter().any(|arg| arg == "--quit") {
                    self.quit_requested = true;
                } else {
                    should_open = true;
                }
            }
            if should_open && !self.quit_requested {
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
            if let Some(rest) = key.strip_prefix("cal-") {
                let mut parts = rest.split('-');
                if let Some(eid) = parts.next().and_then(|s| s.parse::<i64>().ok()) {
                    let occ = parts.next().and_then(|s| s.parse::<i64>().ok());
                    self.open_calendar_event(eid, occ);
                }
            } else if let Some(id) = key.strip_prefix("msg-").and_then(|id| id.parse().ok())
                && let Some(folder) = self.message_by_id(id).map(|m| m.folder_id)
            {
                self.set_workspace_mode(WorkspaceMode::Mail, true);
                if !self.list.iter().any(|m| m.id == id) && self.folder != Some(folder) {
                    self.select_folder(folder);
                }
                self.select_message(id);
                self.pending_scroll_to_selected = true;
            }
            Self::open_main(app);
        }

        if std::mem::take(&mut self.pending_open_main) {
            Self::open_main(app);
            app.focus_window(Window::MAIN);
        }

        // 同步自定义通知弹窗的生命周期：有活跃卡片时弹出（不抢焦点），清空或超时后关闭。
        let popup_open = app.windows().contains(&popup_window());
        if !self.notify_popup.is_empty() {
            let still_active = self.notify_popup.tick(Instant::now());
            if still_active && !popup_open && !self.notify_suppressed_by_env {
                let size = self.notify_popup.estimated_window_size(1.0);
                app.open_window(popup_window(), popup_options(size));
            } else if !still_active && popup_open {
                app.close_window(popup_window());
                self.notify_popup.reset_geometry();
            }
        } else if popup_open {
            app.close_window(popup_window());
            self.notify_popup.reset_geometry();
        }

        self.refresh_tray();
        if self.quit_requested {
            self.flush_pending_undo();
            self.flush_pending_sends_to_drafts_on_quit();
            self.mcp_server = None;
            self.mcp_status = McpServerStatus::Stopped;
            self.sync_engine = None;
            self.calendar_engine = None;
            app.quit();
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == popup_window() {
            self.notify_popup.clear();
            return true;
        }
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
        if ui.window() == popup_window() {
            self.render_notify_popup(ui);
        } else if ui.window() == compose_window() {
            self.compose(ui);
        } else {
            self.main_window(ui);
        }
        self.sync_app_badge(ui);
        self.refresh_tray();
    }

    fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
        if tag == BODY_TAG
            && let Some(body) = &mut self.body
        {
            body.paint(frame, rect, self.reader_viewport);
            // 原样呈现的正文是白纸：修圆四角，深色主题下像一张浮在面板上的信纸，而不是生硬的白块。
            // 转成深色的正文纸色就是阅读区底色，修圆角看不出来，也无妨。
            frame.round_corners(rect, BODY_RADIUS, self.reader_background);
        } else if tag == FILTER_PILL_TAG {
            paint_filter_pill(frame, rect, &self.filter_pill_paint);
        } else if tag == COMPOSE_PREVIEW_TAG {
            self.compose.paint_preview(frame, rect);
        }
    }
}

#[cfg(test)]
#[path = "../snapshot_tests.rs"]
mod snapshot_tests;

#[cfg(test)]
mod tests;
