//! 应用状态与界面。
//!
//! 进程用 `cpui::run_in_background` 启动：主窗口只是“打开的界面”，关掉后进程留在托盘里
//! 继续收信与提醒。窗口相关的缓存（正文的 Blitz 文档与像素块）在窗口关闭时释放。

use cpui::accesskit::Role;
use cpui::{App, AppControl, Color, Frame, IconName, Keymap, Options, Rect, Sizing, Ui, Window};
use cpui_desktop::{SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use mail_core::model::{Folder, FolderId, FolderRole, MessageId, MessageSummary};

use crate::body::{BODY_TAG, BodyView};
use crate::demo::{self, Mailbox};
use crate::{format, icon, platform};

/// 单实例、托盘、通知共用的应用标识。
pub const APP_ID: &str = "io.github.dreamlonglll.minimail";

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

    mailbox: Mailbox,
    folder: FolderId,
    /// 当前文件夹（经搜索过滤）的邮件 id，新的在前。
    list: Vec<MessageId>,
    selected: Option<MessageId>,
    query: String,
    sidebar_width: f32,
    list_width: f32,

    body: Option<BodyView>,
    /// 上一帧阅读区滚动视口与正文区域在窗口里的位置，用来算该渲染哪几块。
    reader_viewport: Option<Rect>,
    body_rect: Option<Rect>,

    draft: Draft,
    incoming: u32,
}

impl MailApp {
    pub fn new(instance: Option<SingleInstance>, start_hidden: bool) -> MailApp {
        let mailbox = demo::mailbox();
        let folder = (mailbox.folders.iter())
            .find(|f| f.role == FolderRole::Inbox)
            .map_or(0, |f| f.id);
        let mut app = MailApp {
            instance,
            start_hidden,
            started: false,
            tray: None,
            tray_state: None,
            notifications: None,
            close_hint_shown: false,
            quit_requested: false,
            mailbox,
            folder,
            list: Vec::new(),
            selected: None,
            query: String::new(),
            sidebar_width: 220.0,
            list_width: 380.0,
            body: None,
            reader_viewport: None,
            body_rect: None,
            draft: Draft::default(),
            incoming: 0,
        };
        app.reload_list();
        app
    }

    fn reload_list(&mut self) {
        self.list = self.mailbox.list(self.folder, &self.query);
    }

    fn select_folder(&mut self, folder: FolderId) {
        self.folder = folder;
        self.selected = None;
        self.body = None;
        self.reload_list();
    }

    fn select_message(&mut self, id: MessageId) {
        if self.selected != Some(id) {
            self.selected = Some(id);
            self.body = None;
            self.body_rect = None;
        }
        self.mailbox.set_seen(id, true);
    }

    /// 打开（或带到前台）主窗口。
    fn open_main(app: &mut AppControl<'_>) {
        app.open_window(Window::MAIN, main_options());
    }

    /// 托盘“立即收取”：M0 里模拟收到一封新邮件并提醒。
    fn fetch_now(&mut self) {
        self.incoming += 1;
        let id = self.mailbox.simulate_incoming(self.incoming);
        self.reload_list();
        self.notify_new_mail(id);
    }

    fn notify_new_mail(&self, id: MessageId) {
        let (Some(notifications), Some(message)) = (&self.notifications, self.mailbox.message(id))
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
        let state = (self.mailbox.inbox_unread(), platform::autostart_enabled());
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
                    "fetch" => self.fetch_now(),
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
                && let Some(folder) = self.mailbox.message(id).map(|m| m.folder_id)
            {
                if folder != self.folder {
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
        let unread = self.mailbox.inbox_unread();
        ui.set_title(if unread > 0 {
            format!("mini-mail（{unread} 封未读）")
        } else {
            "mini-mail".to_owned()
        });

        if ui.action(Command::Compose) {
            self.open_compose(ui, Draft::default());
        }
        if ui.action(Command::Fetch) {
            self.fetch_now();
            ui.toast("已收取（演示：模拟了一封新邮件）");
        }
        if ui.action(Command::Delete)
            && let Some(id) = self.selected
        {
            self.delete(id);
        }

        ui.column().fill().children(|ui| {
            self.toolbar(ui);
            ui.separator();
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
        });
    }

    fn toolbar(&mut self, ui: &mut Ui<'_>) {
        ui.row().w_fill().px(12).py(8).gap(8).children(|ui| {
            ui.button("写邮件")
                .icon(IconName::Edit)
                .primary()
                .action(Command::Compose);
            ui.button("收取")
                .icon(IconName::Refresh)
                .outline()
                .action(Command::Fetch);
            ui.spacer();
            let search = ui
                .text_input(&mut self.query)
                .placeholder("搜索主题、发件人、内容")
                .w(300)
                .response();
            if search.changed() {
                self.selected = None;
                self.body = None;
                self.reload_list();
            }
            if ui.action(Command::Find) {
                ui.focus(&search);
            }
        });
    }

    fn sidebar(&mut self, ui: &mut Ui<'_>) {
        let mut folder = self.folder;
        // 不给侧栏铺底色：选中项的高亮就是 theme.muted，铺了同色底就看不出选中了哪个文件夹。
        ui.scroll().fill().p(8).gap(2).children(|ui| {
            for account in &self.mailbox.accounts {
                ui.key(account.id, |ui| {
                    ui.sidebar_label(&account.email);
                    for f in self.mailbox.folders_of(account.id) {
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
        if folder != self.folder {
            self.select_folder(folder);
        }
    }

    fn message_list(&mut self, ui: &mut Ui<'_>) {
        let title = (self.mailbox.folder(self.folder))
            .map_or_else(String::new, |f| f.display_name().to_owned());
        let mut clicked = None;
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
                ui.column().fill().center().children(|ui| {
                    let text = if self.query.trim().is_empty() {
                        "这个文件夹是空的"
                    } else {
                        "没有匹配的邮件"
                    };
                    ui.empty(text);
                });
                return;
            }
            let ids = &self.list;
            let mailbox = &self.mailbox;
            let selected = self.selected;
            ui.list(ids.len())
                .row_height(80)
                .fill()
                .row_key(|i| ids[i])
                .show(|ui, i| {
                    let Some(m) = mailbox.message(ids[i]) else {
                        return;
                    };
                    let row = MessageRow {
                        message: m,
                        selected: selected == Some(m.id),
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
        let Some(message) = self
            .selected
            .and_then(|id| self.mailbox.message(id))
            .cloned()
        else {
            ui.column().fill().center().children(|ui| {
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

            // 滚动区自己不进命中列表，Response::rect() 恒为空；外面包一层可响应的容器，
            // 用它上一帧的矩形当作视口（正文按需渲染的可见范围、翻页的页高都靠它）。
            let (scroll, viewport) = ui.column().fill().children_with_response(|ui| {
                let (_, scroll) = ui.scroll().fill().children_with_response(|ui| {
                    self.reader_header(ui, &message);
                    link = self.reader_body(ui, &message);
                });
                scroll
            });
            self.reader_viewport = Some(viewport.rect());

            // PageDown / PageUp 翻阅正文，和浏览器一样每页留出八分之一的上一屏。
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
            Some(ReaderAction::Reply) => self.open_compose(ui, reply_draft(&message, false)),
            Some(ReaderAction::ReplyAll) => self.open_compose(ui, reply_draft(&message, true)),
            Some(ReaderAction::Forward) => {
                let text = self
                    .body
                    .as_ref()
                    .map(BodyView::plain_text)
                    .unwrap_or_default();
                self.open_compose(ui, forward_draft(&message, &text));
            }
            Some(ReaderAction::ToggleFlag) => self.mailbox.toggle_flagged(message.id),
            Some(ReaderAction::MarkUnread) => {
                self.mailbox.set_seen(message.id, false);
                self.selected = None;
                self.body = None;
            }
            Some(ReaderAction::Delete) => self.delete(message.id),
            None => {}
        }
    }

    fn reader_header(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        let attachments = (self.mailbox.body(message.id))
            .map(|b| b.attachments.clone())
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
            let body = self.mailbox.body(message.id).cloned().unwrap_or_default();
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
            self.open_compose(
                ui,
                Draft {
                    to,
                    ..Draft::default()
                },
            );
            return;
        }
        if let Err(error) = platform::open_url(href) {
            ui.toast(error);
        }
    }

    fn delete(&mut self, id: MessageId) {
        let next = (self.list.iter().position(|m| *m == id))
            .and_then(|i| {
                self.list
                    .get(i + 1)
                    .or_else(|| i.checked_sub(1).and_then(|j| self.list.get(j)))
            })
            .copied();
        self.mailbox.delete(id);
        self.reload_list();
        self.selected = None;
        self.body = None;
        if let Some(next) = next.filter(|n| self.list.contains(n)) {
            self.select_message(next);
        }
    }

    fn open_compose(&mut self, ui: &mut Ui<'_>, draft: Draft) {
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
// 写信窗口（M0 只有界面，发送在 M4 实现）
// ---------------------------------------------------------------------------

impl MailApp {
    fn compose(&mut self, ui: &mut Ui<'_>) {
        let from = (self.mailbox.accounts.first())
            .map(|a| format!("{} <{}>", a.display_name, a.email))
            .unwrap_or_default();
        let title = if self.draft.subject.trim().is_empty() {
            "写邮件".to_owned()
        } else {
            self.draft.subject.clone()
        };
        ui.set_title(title);
        ui.column().fill().p(16).gap(10).children(|ui| {
            ui.form().children(|ui| {
                ui.field("发件人").children(|ui| {
                    ui.text(&from).muted();
                });
                ui.field("收件人").children(|ui| {
                    ui.text_input(&mut self.draft.to)
                        .placeholder("多个地址用逗号分隔")
                        .autofocus();
                });
                ui.field("主题").children(|ui| {
                    ui.text_input(&mut self.draft.subject);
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
    }
}

// ---------------------------------------------------------------------------
// 小部件与辅助函数
// ---------------------------------------------------------------------------

/// 邮件列表的一行。
///
/// 做成 [`Widget`](cpui::Widget) 是为了给整行无障碍角色与名称：读屏能读出整封邮件的摘要，
/// 辅助技术（以及隐藏桌面里的 UI Automation 测试）也能直接“点”它。
struct MessageRow<'m> {
    message: &'m MessageSummary,
    selected: bool,
}

impl cpui::Widget for MessageRow<'_> {
    fn show(self, ui: &mut Ui<'_>) -> cpui::Response {
        let t = ui.theme();
        let (bg, hover) = if self.selected {
            (t.secondary, t.secondary)
        } else {
            (t.background, t.muted)
        };
        let row = ui.row().w_fill().h_fill().px(12).py(8).gap(8).items_start();
        let row = row.bg(bg).hover(|s| s.bg(hover));
        row.children_with_response(|ui| message_row(ui, self.message))
            .1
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
fn message_row(ui: &mut Ui<'_>, m: &MessageSummary) {
    let unread = !m.flags.seen;
    let theme = ui.theme();
    let accent = theme.accent;
    ui.column().w(8).pt(7).children(|ui| {
        if unread {
            ui.canvas(8, 8).paint(|p| {
                p.rounded(Rect::new(0.0, 0.0, 8.0, 8.0), 4.0, accent);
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
            if m.flags.flagged {
                ui.icon(IconName::Star).text_color(Color::hex(0xf59e0b));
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
        to: String::new(),
        subject: forward_subject(&message.subject),
        body: format!(
            "\n\n---------- 转发的邮件 ----------\n发件人：{from}\n日期：{}\n主题：{}\n\n{quoted}",
            format::full_date(message.date),
            message.subject
        ),
    }
}
