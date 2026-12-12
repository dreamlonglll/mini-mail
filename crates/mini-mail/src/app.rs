//! 应用状态与界面。
//!
//! 进程用 `cpui::run_in_background` 启动：主窗口只是“打开的界面”，关掉后进程留在托盘里
//! 继续收信与提醒。窗口相关的缓存（正文的 Blitz 文档与像素块）在窗口关闭时释放。
//!
//! 数据源统一走 `mail_core::store::Store`（SQLite）+ `mail_core::vault::Vault`（AES-256-GCM + DPAPI）：
//! - 普通模式读写 `dirs::data_dir()/mini-mail`（可用 `MINI_MAIL_DATA_DIR` 覆盖）；
//! - `--demo` 参数或欢迎页“体验演示邮箱”使用内存 SQLite 与内存凭据，不碰磁盘上的真实数据。

use std::path::PathBuf;

use cpui::accesskit::Role;
use cpui::{App, AppControl, Color, Frame, IconName, Keymap, Options, Rect, Sizing, Ui, Window};
use cpui_desktop::{SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use mail_core::model::{
    Account, AccountId, Folder, FolderId, FolderRole, MessageId, MessageSummary,
};
use mail_core::store::{Store, default_data_dir};
use mail_core::vault::Vault;

use crate::body::{BODY_TAG, BodyView};
use crate::wizard::{AccountWizard, WizardSubmission};
use crate::{demo, format, icon, motion, platform};

/// 单实例、托盘、通知共用的应用标识。
pub const APP_ID: &str = "io.github.dreamlonglll.minimail";

const DELETE_ACCOUNT_DIALOG: &str = "delete-account";

cpui::actions! {
    /// 主窗口的命令。
    enum Command {
        Compose = "compose",
        Fetch = "fetch",
        Delete = "delete",
        Find = "find",
        PageDown = "page-down",
        PageUp = "page-up",
    }
}

pub fn keymap() -> Keymap {
    Keymap::new()
        .bind("mod-n", Command::Compose)
        .bind("f5", Command::Fetch)
        .bind("delete", Command::Delete)
        .bind("mod-f", Command::Find)
        .bind("pagedown", Command::PageDown)
        .bind("pageup", Command::PageUp)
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

/// 写信窗口里的草稿。
#[derive(Default)]
struct Draft {
    account_id: Option<AccountId>,
    to: String,
    subject: String,
    body: String,
}

/// 阅读区工具栏上的操作。
enum ReaderAction {
    Reply,
    ReplyAll,
    Forward,
    ToggleFlag,
    Delete,
    MarkUnread,
}

pub struct MailApp {
    instance: Option<SingleInstance>,
    /// 以 `--background` 启动（开机自启）：只出托盘图标，不开窗口。
    start_hidden: bool,
    started: bool,
    tray: Option<Tray>,
    /// 托盘上一次显示的（未读数，是否开机自启），变了才重设图标与菜单。
    tray_state: Option<(u32, bool)>,
    notifications: Option<Notifications>,
    close_hint_shown: bool,
    quit_requested: bool,
    reduced_motion: bool,

    data_dir: PathBuf,
    demo_mode: bool,
    store: Store,
    vault: Vault,

    /// 内存快照：界面按帧直接读，变更时从 `store` 同步刷新，避免 60fps 动效期间碰磁盘。
    accounts: Vec<Account>,
    folders: Vec<Folder>,
    /// 当前文件夹（经搜索过滤）的邮件摘要，新的在前。
    list: Vec<MessageSummary>,
    inbox_unread: u32,

    folder: Option<FolderId>,
    selected: Option<MessageId>,
    reset_reader_scroll: bool,
    query: String,
    sidebar_width: f32,
    list_width: f32,

    body: Option<BodyView>,
    /// 上一帧阅读区滚动视口与正文区域在窗口里的位置，用来算该渲染哪几块。
    reader_viewport: Option<Rect>,
    body_rect: Option<Rect>,

    wizard: AccountWizard,
    /// 等待二次确认删除的账户 `(id, email)`。
    pending_delete_account: Option<(AccountId, String)>,

    draft: Draft,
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

        let mut app = MailApp {
            instance,
            start_hidden,
            started: false,
            tray: None,
            tray_state: None,
            notifications: None,
            close_hint_shown: false,
            quit_requested: false,
            reduced_motion: platform::prefers_reduced_motion(),
            data_dir,
            demo_mode: actual_demo,
            store,
            vault,
            accounts: Vec::new(),
            folders: Vec::new(),
            list: Vec::new(),
            inbox_unread: 0,
            folder: None,
            selected: None,
            reset_reader_scroll: false,
            query: String::new(),
            sidebar_width: 228.0,
            list_width: 380.0,
            body: None,
            reader_viewport: None,
            body_rect: None,
            wizard: AccountWizard::default(),
            pending_delete_account: None,
            draft: Draft::default(),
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

    fn select_folder(&mut self, folder: FolderId) {
        self.folder = Some(folder);
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        self.reset_reader_scroll = true;
        self.reload_list();
    }

    fn select_message(&mut self, id: MessageId) {
        if self.selected != Some(id) {
            self.selected = Some(id);
            self.body = None;
            self.body_rect = None;
            self.reset_reader_scroll = true;
        }
        if let Err(e) = self.store.set_seen(id, true) {
            log::warn!("标记已读失败：{e}");
        }
        self.refresh_snapshot();
        self.reload_list();
    }

    fn enter_demo_mode(&mut self) {
        match demo::store() {
            Ok(store) => {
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
        self.folder = None;
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        self.query.clear();
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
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
        Ok(saved)
    }

    fn remove_account(&mut self, id: AccountId) -> anyhow::Result<()> {
        self.store.delete_account(id)?;
        self.vault.remove(id)?;
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
        Ok(())
    }

    /// 打开（或带到前台）主窗口。
    fn open_main(app: &mut AppControl<'_>) {
        app.open_window(Window::MAIN, main_options());
    }

    /// 立即收取：演示模式下模拟一封新邮件并提醒；真实模式下为 M2 IMAP 同步预留。
    fn fetch_now(&mut self) -> Option<String> {
        if self.demo_mode {
            self.incoming += 1;
            match demo::simulate_incoming(&mut self.store, self.incoming) {
                Ok(Some(id)) => {
                    self.refresh_snapshot();
                    self.reload_list();
                    self.notify_new_mail(id);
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
        Some("账户凭据已就绪，IMAP 增量同步与后台收信将在 M2 接入".into())
    }

    fn notify_new_mail(&self, id: MessageId) {
        let (Some(notifications), Some(message)) = (&self.notifications, self.message_by_id(id))
        else {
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
        let state = (self.inbox_unread, platform::autostart_enabled());
        if self.tray_state == Some(state) {
            return;
        }
        self.tray_state = Some(state);
        let (unread, autostart) = state;
        tray.set_icon(&icon::app_icon(32, unread > 0));
        tray.set_tooltip(&if unread > 0 {
            format!("mini-mail · {unread} 封未读")
        } else {
            "mini-mail".to_owned()
        });
        tray.set_menu(
            &TrayMenu::new()
                .item(TrayItem::new("open", "打开 mini-mail"))
                .item(TrayItem::new("fetch", "立即收取"))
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
            // 没有托盘就没有别的入口，后台启动也得开窗口。
            if !self.start_hidden || self.tray.is_none() {
                Self::open_main(app);
            }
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
            app.quit();
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == Window::MAIN {
            // 窗口关了就不再需要正文的排版与像素。
            self.body = None;
            self.body_rect = None;
            self.reader_viewport = None;
            if self.tray.is_none() {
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
        let unread = self.inbox_unread;
        let title = match (self.demo_mode, unread > 0) {
            (true, true) => format!("mini-mail（演示 · {unread} 封未读）"),
            (true, false) => "mini-mail（演示）".to_owned(),
            (false, true) => format!("mini-mail（{unread} 封未读）"),
            (false, false) => "mini-mail".to_owned(),
        };
        ui.set_title(title);

        let has_accounts = !self.accounts.is_empty();
        ui.set_action_enabled(Command::Compose, has_accounts);
        ui.set_action_enabled(Command::Fetch, has_accounts);
        ui.set_action_enabled(Command::Delete, self.selected.is_some());

        // 快捷键动作即时响应，不做任何入场延迟。
        if ui.action(Command::Compose) && has_accounts {
            self.open_compose(ui, self.new_draft());
        }
        if ui.action(Command::Fetch)
            && let Some(msg) = self.fetch_now()
        {
            ui.toast(msg);
        }
        if ui.action(Command::Delete)
            && let Some(id) = self.selected
        {
            self.delete(id);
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

        // 模态弹窗：添加账户向导 + 移除账户确认。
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
        self.delete_account_dialog(ui);
    }

    fn toolbar(&mut self, ui: &mut Ui<'_>) {
        let has_accounts = !self.accounts.is_empty();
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
                ui.button("收取")
                    .icon(IconName::Refresh)
                    .outline()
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
                    .placeholder("搜索主题、发件人、内容")
                    .w(280)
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
                            self.selected = None;
                            self.body = None;
                            self.reload_list();
                        }
                    }
                });
            });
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
        let mut open_wizard = false;

        ui.column().fill().children(|ui| {
            // 不给侧栏铺底色：选中项的高亮就是 theme.muted，铺了同色底就看不出选中了哪个文件夹。
            ui.scroll().fill().p(8).gap(2).children(|ui| {
                for account in &self.accounts {
                    ui.key(account.id, |ui| {
                        ui.row().w_fill().items_center().pr(2).children(|ui| {
                            ui.column().w_fill().children(|ui| {
                                ui.sidebar_label(&account.email);
                            });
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
        let title = self
            .folder
            .and_then(|id| self.folder_by_id(id))
            .map_or_else(String::new, |f| f.display_name().to_owned());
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
                    .opacity(p)
                    .offset(0.0, dy)
                    .children(|ui| {
                        let text = if self.query.trim().is_empty() {
                            if self.demo_mode {
                                "这个文件夹是空的"
                            } else {
                                "暂无本地缓存邮件（IMAP 同步将在 M2 接入）"
                            }
                        } else {
                            "没有匹配的邮件"
                        };
                        ui.empty(text);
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
        ui.column().fill().children(|ui| {
            ui.row().w_fill().px(16).py(8).gap(4).children(|ui| {
                let button = |ui: &mut Ui<'_>, text: &str, icon: IconName| {
                    ui.button(text).icon(icon).small().ghost().clicked()
                };
                if button(ui, "回复", IconName::ArrowLeft) {
                    action = Some(ReaderAction::Reply);
                }
                if button(ui, "全部回复", IconName::Users) {
                    action = Some(ReaderAction::ReplyAll);
                }
                if button(ui, "转发", IconName::ArrowRight) {
                    action = Some(ReaderAction::Forward);
                }
                ui.spacer();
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
            Some(ReaderAction::Reply) => {
                self.open_compose(ui, reply_draft(&message, false));
            }
            Some(ReaderAction::ReplyAll) => {
                self.open_compose(ui, reply_draft(&message, true));
            }
            Some(ReaderAction::Forward) => {
                let text = self
                    .body
                    .as_ref()
                    .map(BodyView::plain_text)
                    .unwrap_or_default();
                self.open_compose(ui, forward_draft(&message, &text));
            }
            Some(ReaderAction::ToggleFlag) => {
                if let Err(e) = self.store.toggle_flagged(message.id) {
                    log::warn!("切换星标失败：{e}");
                }
                self.reload_list();
            }
            Some(ReaderAction::MarkUnread) => {
                if let Err(e) = self.store.set_seen(message.id, false) {
                    log::warn!("标为未读失败：{e}");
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
        let attachments = self
            .store
            .body(message.id)
            .ok()
            .flatten()
            .map(|b| b.attachments)
            .unwrap_or_default();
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
                                    .clicked()
                                {
                                    ui.toast("保存附件将在 M3 实现");
                                }
                            });
                        }
                    });
                }
            });
    }

    /// 正文。返回本帧被点击的链接。
    fn reader_body(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) -> Option<String> {
        let width = ui.available_width().max(200.0);
        let scale = ui.scale_factor();

        if self.body.as_ref().is_none_or(|b| b.message != message.id) {
            let body = self
                .store
                .body(message.id)
                .ok()
                .flatten()
                .unwrap_or_default();
            self.body = Some(BodyView::new(message.id, &body, width, scale));
            self.body_rect = None;
        }
        let body = self.body.as_mut().expect("刚建好");
        body.layout(width, scale);

        // 上一帧的位置算出可见范围；第一帧还没有位置，先渲染一屏。
        let (top, bottom) = match (self.reader_viewport, self.body_rect) {
            (Some(viewport), Some(area)) => (viewport.y - area.y, viewport.y + viewport.h - area.y),
            _ => (0.0, ui.window_size().1),
        };
        body.ensure_visible(top, bottom);

        let blocked = body.blocked_remote();
        if blocked > 0 {
            ui.row().w_fill().px(20).pb(8).children(|ui| {
                ui.alert(format_args!(
                    "已拦截 {blocked} 张远程图片，保护你的隐私（加载远程图片将在 M3 实现）"
                ));
            });
        }

        // 宽度用 FILL 跟随容器，而不是把量到的宽度写死：写死的宽度会反过来撑住滚动内容，
        // 量出来的永远是首帧的窗口宽度（阅读区比它窄时右侧内容被裁掉，也再缩不回去）。
        let height = body.height();
        let area = ui
            .custom_area(BODY_TAG, Sizing::FILL, height)
            .revision(body.revision())
            .response();
        self.body_rect = Some(area.rect());

        if area.clicked()
            && let Some((x, y)) = ui.input().pointer
        {
            let rect = area.rect();
            return body.link_at(x - rect.x, y - rect.y);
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

    fn delete(&mut self, id: MessageId) {
        let next = (self.list.iter().position(|m| m.id == id))
            .and_then(|i| {
                self.list
                    .get(i + 1)
                    .or_else(|| i.checked_sub(1).and_then(|j| self.list.get(j)))
            })
            .map(|m| m.id);
        if let Err(e) = self.store.delete_message(id) {
            log::warn!("删除邮件失败：{e}");
        }
        self.refresh_snapshot();
        self.reload_list();
        self.selected = None;
        self.body = None;
        self.body_rect = None;
        if let Some(next) = next.filter(|n| self.list.iter().any(|m| m.id == *n)) {
            self.select_message(next);
        }
    }

    fn new_draft(&self) -> Draft {
        let current_account = self
            .folder
            .and_then(|fid| self.folder_by_id(fid))
            .map(|f| f.account_id)
            .or_else(|| self.accounts.first().map(|a| a.id));
        Draft {
            account_id: current_account,
            ..Draft::default()
        }
    }

    fn open_compose(&mut self, ui: &mut Ui<'_>, mut draft: Draft) {
        if draft.account_id.is_none() {
            draft.account_id = self.new_draft().account_id;
        }
        self.draft = draft;
        let options = Options::new("写邮件")
            .size(680, 560)
            .min_size(480, 360)
            .icon(icon::app_icon(64, false))
            .centered();
        ui.open_window(compose_window(), options);
    }
}

// ---------------------------------------------------------------------------
// 写信窗口（高频入口：打开即直接聚焦输入框，不做入场延迟；发送在 M4 实现）
// ---------------------------------------------------------------------------

impl MailApp {
    fn compose(&mut self, ui: &mut Ui<'_>) {
        let title = if self.draft.subject.trim().is_empty() {
            "写邮件".to_owned()
        } else {
            self.draft.subject.clone()
        };
        ui.set_title(title);

        let options: Vec<(AccountId, String)> = self
            .accounts
            .iter()
            .map(|a| (a.id, format!("{} <{}>", a.display_name, a.email)))
            .collect();
        let mut from_id = self
            .draft
            .account_id
            .filter(|id| options.iter().any(|(k, _)| k == id))
            .or_else(|| options.first().map(|(k, _)| *k))
            .unwrap_or(0);

        ui.column().fill().p(16).gap(10).children(|ui| {
            ui.form().children(|ui| {
                ui.field("发件人").children(|ui| {
                    if options.len() > 1 {
                        ui.select(&mut from_id, &options).w_fill();
                    } else if let Some((_, label)) = options.first() {
                        ui.text(label).muted();
                    }
                });
                ui.field("收件人").children(|ui| {
                    ui.text_input(&mut self.draft.to)
                        .placeholder("多个地址用逗号分隔")
                        .w_fill()
                        .autofocus();
                });
                ui.field("主题").children(|ui| {
                    ui.text_input(&mut self.draft.subject).w_fill();
                });
            });
            ui.text_input(&mut self.draft.body)
                .placeholder("正文")
                .multiline(12)
                .h_fill();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if ui.button("取消").outline().clicked() {
                    ui.close_window();
                }
                if ui.button("发送").icon(IconName::Send).primary().clicked() {
                    ui.toast("发送功能将在 M4 实现");
                }
            });
        });

        if from_id != 0 {
            self.draft.account_id = Some(from_id);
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

fn reply_draft(message: &MessageSummary, all: bool) -> Draft {
    let mut to: Vec<String> = message.from.iter().map(|a| a.email.clone()).collect();
    if all {
        to.extend(
            message
                .to
                .iter()
                .chain(&message.cc)
                .map(|a| a.email.clone()),
        );
        to.dedup();
    }
    let from = message
        .from
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    Draft {
        account_id: Some(message.account_id),
        to: to.join(", "),
        subject: reply_subject(&message.subject),
        body: format!(
            "\n\n在 {}，{} 写道：\n> {}",
            format::full_date(message.date),
            from,
            message.preview
        ),
    }
}

fn forward_draft(message: &MessageSummary, text: &str) -> Draft {
    let from = message
        .from
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let quoted: String = text.lines().map(|l| format!("> {l}\n")).collect();
    Draft {
        account_id: Some(message.account_id),
        to: String::new(),
        subject: forward_subject(&message.subject),
        body: format!(
            "\n\n---------- 转发的邮件 ----------\n发件人：{from}\n日期：{}\n主题：{}\n\n{quoted}",
            format::full_date(message.date),
            message.subject
        ),
    }
}
