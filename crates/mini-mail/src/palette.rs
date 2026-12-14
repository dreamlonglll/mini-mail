//! 全局命令面板（`Ctrl + K`）：快速执行常用邮件操作、切换统一视图或任意账户自定义文件夹，
//! 以及一键发起全库搜索。

use cpui::{IconName, Key, Scrollbar, Ui};
use mail_core::model::{Account, Folder, FolderId, FolderRole, ThemeMode};

use crate::motion;

/// 命令面板弹窗的 key。
pub const DIALOG_KEY: &str = "command-palette";

/// 命令面板选中后执行的动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    Compose,
    FetchAll,
    OpenSettings,
    OpenMcpSettings,
    SetTheme(ThemeMode),
    ToggleThreadView,
    ToggleCompactList,
    TogglePlainText,
    Reply,
    ReplyAll,
    Forward,
    Archive,
    ToggleFlag,
    ToggleSeen,
    Delete,
    SelectUnified(FolderRole),
    SelectFolder(FolderId),
    SearchAll(String),
}

/// 命令面板中的单条候选项。
#[derive(Clone, Debug)]
pub struct PaletteItem {
    pub id: String,
    pub category: &'static str,
    pub title: String,
    pub subtitle: Option<String>,
    pub icon: IconName,
    pub shortcut: Option<&'static str>,
    pub keywords: String,
    pub action: PaletteAction,
}

/// 构造命令面板条目所需的只读上下文。
pub struct PaletteContext<'a> {
    pub accounts: &'a [Account],
    pub folders: &'a [Folder],
    pub has_selection: bool,
    pub can_reply_or_forward: bool,
    pub can_archive: bool,
    pub thread_view: bool,
    pub compact_list: bool,
    pub prefer_plain_text: bool,
}

/// 全局命令面板界面状态。
#[derive(Default)]
pub struct CommandPalette {
    query: String,
    last_query: String,
    selected_index: usize,
    focus_requested: bool,
}

impl CommandPalette {
    /// 打开命令面板并重置查询与选中状态。
    pub fn open(&mut self, ui: &mut Ui<'_>) {
        self.query.clear();
        self.last_query.clear();
        self.selected_index = 0;
        self.focus_requested = true;
        ui.open_dialog(DIALOG_KEY);
    }

    /// 切换命令面板的开关状态。
    pub fn toggle(&mut self, ui: &mut Ui<'_>) {
        if ui.is_dialog_open(DIALOG_KEY) {
            ui.close_dialog(DIALOG_KEY);
        } else {
            self.open(ui);
        }
    }

    /// 渲染命令面板；若用户触发了某条命令则返回 `Some(PaletteAction)`。
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        ctx: &PaletteContext<'_>,
        reduced_motion: bool,
    ) -> Option<PaletteAction> {
        if !ui.is_dialog_open(DIALOG_KEY) {
            return None;
        }

        let items = build_palette_items(ctx, &self.query);
        if self.query != self.last_query {
            self.last_query = self.query.clone();
            self.selected_index = 0;
        }
        if !items.is_empty() {
            self.selected_index = self.selected_index.min(items.len() - 1);
        } else {
            self.selected_index = 0;
        }

        let mut picked: Option<PaletteAction> = None;
        let mut close_now = false;

        if ui.take_key(Key::Escape) {
            close_now = true;
        } else if !items.is_empty() {
            if ui.take_key(Key::Down) {
                self.selected_index = (self.selected_index + 1) % items.len();
            } else if ui.take_key(Key::Up) {
                self.selected_index = if self.selected_index == 0 {
                    items.len() - 1
                } else {
                    self.selected_index - 1
                };
            } else if ui.take_key(Key::Enter) {
                picked = items.get(self.selected_index).map(|i| i.action.clone());
                close_now = true;
            }
        }

        let mut input_resp = None;
        ui.dialog(DIALOG_KEY).title("命令面板").children(|ui| {
            let t = ui.theme();
            let sel_bg = t
                .surface
                .mix(t.accent, if t.is_dark() { 0.24 } else { 0.12 });
            let hover_bg = t
                .surface
                .mix(t.foreground, if t.is_dark() { 0.08 } else { 0.04 });

            let reveal = motion::enter_on_change(
                ui,
                "palette-body",
                1u8,
                0.0,
                motion::fast(),
                reduced_motion,
            );
            let dy = motion::settle_offset(4.0, reveal, reduced_motion);

            ui.column()
                .w_fill()
                .gap(10)
                .opacity(reveal)
                .offset(0.0, dy)
                .children(|ui| {
                    input_resp = Some(
                        ui.text_input(&mut self.query)
                            .placeholder("输入命令、邮箱、文件夹名或全库搜索词…")
                            .aria_label("命令面板搜索")
                            .icon(IconName::Search)
                            .clearable()
                            .w_fill()
                            .response(),
                    );

                    ui.scroll()
                        .w_fill()
                        .h(320)
                        .gap(2)
                        .scrollbar(Scrollbar::Auto)
                        .children(|ui| {
                            if items.is_empty() {
                                ui.column().fill().center().py(32).children(|ui| {
                                    ui.text("没有匹配的命令或文件夹").text_sm().muted();
                                });
                            } else {
                                let mut last_cat: Option<&'static str> = None;
                                for (idx, item) in items.iter().enumerate() {
                                    if last_cat != Some(item.category) {
                                        last_cat = Some(item.category);
                                        ui.row()
                                            .w_fill()
                                            .px(8)
                                            .pt(if idx == 0 { 2 } else { 8 })
                                            .pb(2)
                                            .children(|ui| {
                                                ui.text(item.category)
                                                    .text_size(11)
                                                    .font_semibold()
                                                    .muted();
                                            });
                                    }
                                    let is_selected = idx == self.selected_index;
                                    let row_bg = if is_selected {
                                        sel_bg
                                    } else {
                                        t.surface.alpha(0.0)
                                    };
                                    let icon_color = if is_selected {
                                        t.accent
                                    } else {
                                        t.muted_foreground
                                    };
                                    let resp = ui.key(item.id.as_str(), |ui| {
                                        let (_, resp) = ui
                                            .row()
                                            .w_fill()
                                            .px(10)
                                            .py(7)
                                            .gap(10)
                                            .items_center()
                                            .rounded_md()
                                            .bg(row_bg)
                                            .hover(|s| {
                                                s.bg(if is_selected { sel_bg } else { hover_bg })
                                            })
                                            .children_with_response(|ui| {
                                                ui.icon(item.icon).size(15).text_color(icon_color);
                                                ui.column().w_fill().gap(1).children(|ui| {
                                                    ui.text(&item.title)
                                                        .text_sm()
                                                        .font_medium()
                                                        .truncate();
                                                    if let Some(sub) = &item.subtitle {
                                                        ui.text(sub)
                                                            .text_size(11)
                                                            .muted()
                                                            .truncate();
                                                    }
                                                });
                                                if let Some(kbd) = item.shortcut {
                                                    ui.kbd(kbd);
                                                }
                                            });
                                        resp
                                    });
                                    if resp.hovered() {
                                        self.selected_index = idx;
                                    }
                                    if resp.clicked() {
                                        picked = Some(item.action.clone());
                                        close_now = true;
                                    }
                                }
                            }
                        });

                    ui.separator();
                    ui.row().w_fill().gap(12).items_center().children(|ui| {
                        ui.text("↑↓ 选择").text_size(11).muted();
                        ui.text("Enter 执行").text_size(11).muted();
                        ui.text("Esc 关闭").text_size(11).muted();
                        ui.spacer();
                        ui.text(format!("{} 项", items.len()))
                            .text_size(11)
                            .tabular_nums(true)
                            .muted();
                    });
                });
        });

        if std::mem::take(&mut self.focus_requested)
            && let Some(resp) = input_resp
        {
            ui.focus(&resp);
        }

        if close_now {
            ui.close_dialog(DIALOG_KEY);
        }
        picked
    }
}

/// 按当前状态与查询词构建并排序命令面板候选列表。
pub fn build_palette_items(ctx: &PaletteContext<'_>, query: &str) -> Vec<PaletteItem> {
    let mut all = Vec::with_capacity(48);
    let has_accounts = !ctx.accounts.is_empty();

    if has_accounts {
        all.push(PaletteItem {
            id: "act-compose".into(),
            category: "常用操作",
            title: "写新邮件".into(),
            subtitle: Some("打开写信窗口".into()),
            icon: IconName::Edit,
            shortcut: Some("Ctrl+N"),
            keywords: "compose new write mail xieyoujian 新建 写信".into(),
            action: PaletteAction::Compose,
        });
        all.push(PaletteItem {
            id: "act-fetch".into(),
            category: "常用操作",
            title: "立即收取全部新邮件".into(),
            subtitle: Some("同步所有已配置的邮箱账户".into()),
            icon: IconName::Refresh,
            shortcut: Some("F5"),
            keywords: "fetch sync refresh receive 收取 刷新 同步".into(),
            action: PaletteAction::FetchAll,
        });
    }

    if ctx.has_selection {
        if ctx.can_reply_or_forward {
            all.push(PaletteItem {
                id: "msg-reply".into(),
                category: "当前邮件",
                title: "回复当前邮件".into(),
                subtitle: None,
                icon: IconName::Rollback,
                shortcut: Some("Ctrl+R"),
                keywords: "reply huifu 回复".into(),
                action: PaletteAction::Reply,
            });
            all.push(PaletteItem {
                id: "msg-reply-all".into(),
                category: "当前邮件",
                title: "全部回复当前邮件".into(),
                subtitle: None,
                icon: IconName::Users,
                shortcut: Some("Ctrl+Shift+R"),
                keywords: "reply all 全部回复".into(),
                action: PaletteAction::ReplyAll,
            });
            all.push(PaletteItem {
                id: "msg-forward".into(),
                category: "当前邮件",
                title: "转发当前邮件".into(),
                subtitle: None,
                icon: IconName::ArrowUpRight,
                shortcut: Some("Ctrl+Shift+F"),
                keywords: "forward zhuanfa 转发".into(),
                action: PaletteAction::Forward,
            });
        }
        if ctx.can_archive {
            all.push(PaletteItem {
                id: "msg-archive".into(),
                category: "当前邮件",
                title: "归档当前邮件".into(),
                subtitle: None,
                icon: IconName::Archive,
                shortcut: Some("Ctrl+E"),
                keywords: "archive guidang 归档".into(),
                action: PaletteAction::Archive,
            });
        }
        all.push(PaletteItem {
            id: "msg-seen".into(),
            category: "当前邮件",
            title: "切换已读 / 未读".into(),
            subtitle: None,
            icon: IconName::Mail,
            shortcut: Some("Ctrl+U"),
            keywords: "read unread seen 已读 未读".into(),
            action: PaletteAction::ToggleSeen,
        });
        all.push(PaletteItem {
            id: "msg-flag".into(),
            category: "当前邮件",
            title: "切换星标".into(),
            subtitle: None,
            icon: IconName::Star,
            shortcut: Some("Ctrl+Shift+S"),
            keywords: "star flag 星标 标星".into(),
            action: PaletteAction::ToggleFlag,
        });
        all.push(PaletteItem {
            id: "msg-delete".into(),
            category: "当前邮件",
            title: "删除当前邮件".into(),
            subtitle: None,
            icon: IconName::Trash,
            shortcut: Some("Delete"),
            keywords: "delete trash remove 删除".into(),
            action: PaletteAction::Delete,
        });
    }

    if ctx.accounts.len() > 1 {
        for (role, icon, kw) in [
            (
                FolderRole::Inbox,
                IconName::Inbox,
                "all inbox unified 统一 收件箱 全部",
            ),
            (
                FolderRole::Drafts,
                IconName::Edit,
                "all drafts unified 统一 草稿箱 全部",
            ),
            (
                FolderRole::Sent,
                IconName::Send,
                "all sent unified 统一 已发送 全部",
            ),
            (
                FolderRole::Junk,
                IconName::Ban,
                "all junk spam unified 统一 垃圾邮件 全部",
            ),
            (
                FolderRole::Trash,
                IconName::Trash,
                "all trash deleted unified 统一 已删除 全部",
            ),
        ] {
            let label = role.label().unwrap_or("文件夹");
            all.push(PaletteItem {
                id: format!("unified-{role:?}"),
                category: "全部邮箱",
                title: format!("全部{label}"),
                subtitle: Some("跨所有账户聚合视图".into()),
                icon,
                shortcut: None,
                keywords: kw.into(),
                action: PaletteAction::SelectUnified(role),
            });
        }
    }

    for acc in ctx.accounts {
        let acc_label = acc.short_label();
        let mut acc_folders: Vec<&Folder> = ctx
            .folders
            .iter()
            .filter(|f| f.account_id == acc.id && f.selectable)
            .collect();
        acc_folders.sort_by(|a, b| (a.role.order(), &a.path).cmp(&(b.role.order(), &b.path)));
        for f in acc_folders {
            let name = f.display_name();
            let icon = match f.role {
                FolderRole::Inbox => IconName::Inbox,
                FolderRole::Sent => IconName::Send,
                FolderRole::Drafts => IconName::Edit,
                FolderRole::Trash => IconName::Trash,
                FolderRole::Junk => IconName::Ban,
                FolderRole::Archive => IconName::Archive,
                FolderRole::Flagged => IconName::Star,
                FolderRole::Other => IconName::Folder,
            };
            all.push(PaletteItem {
                id: format!("folder-{}", f.id),
                category: "跳转到文件夹",
                title: format!("{acc_label} · {name}"),
                subtitle: Some(format!("{} · {}", acc.email, f.path)),
                icon,
                shortcut: None,
                keywords: format!(
                    "{} {} {} {} {}",
                    acc.email, acc.note, acc.display_name, f.path, name
                ),
                action: PaletteAction::SelectFolder(f.id),
            });
        }
    }

    all.push(PaletteItem {
        id: "view-thread".into(),
        category: "视图与设置",
        title: if ctx.thread_view {
            "关闭会话聚合视图（切换为平铺列表）".into()
        } else {
            "开启会话聚合视图".into()
        },
        subtitle: None,
        icon: IconName::MessageSquare,
        shortcut: None,
        keywords: "thread conversation 会话 聚合 列表".into(),
        action: PaletteAction::ToggleThreadView,
    });
    all.push(PaletteItem {
        id: "view-compact".into(),
        category: "视图与设置",
        title: if ctx.compact_list {
            "切换列表密度：舒适模式".into()
        } else {
            "切换列表密度：紧凑模式".into()
        },
        subtitle: None,
        icon: IconName::Layers,
        shortcut: None,
        keywords: "compact density 紧凑 舒适 密度".into(),
        action: PaletteAction::ToggleCompactList,
    });
    if ctx.has_selection {
        all.push(PaletteItem {
            id: "view-plain".into(),
            category: "视图与设置",
            title: if ctx.prefer_plain_text {
                "切换正文视图：HTML 富文本".into()
            } else {
                "切换正文视图：纯文本安全视图".into()
            },
            subtitle: None,
            icon: IconName::Code,
            shortcut: Some("Ctrl+L"),
            keywords: "plain text html 纯文本 富文本".into(),
            action: PaletteAction::TogglePlainText,
        });
    }
    all.push(PaletteItem {
        id: "theme-light".into(),
        category: "视图与设置",
        title: "切换外观主题：浅色".into(),
        subtitle: None,
        icon: IconName::Sun,
        shortcut: None,
        keywords: "theme light 主题 浅色 白天".into(),
        action: PaletteAction::SetTheme(ThemeMode::Light),
    });
    all.push(PaletteItem {
        id: "theme-dark".into(),
        category: "视图与设置",
        title: "切换外观主题：深色".into(),
        subtitle: None,
        icon: IconName::Moon,
        shortcut: None,
        keywords: "theme dark 主题 深色 夜间 暗黑".into(),
        action: PaletteAction::SetTheme(ThemeMode::Dark),
    });
    all.push(PaletteItem {
        id: "theme-system".into(),
        category: "视图与设置",
        title: "切换外观主题：跟随系统".into(),
        subtitle: None,
        icon: IconName::Monitor,
        shortcut: None,
        keywords: "theme system auto 主题 跟随系统".into(),
        action: PaletteAction::SetTheme(ThemeMode::System),
    });
    all.push(PaletteItem {
        id: "act-mcp-settings".into(),
        category: "视图与设置",
        title: "打开 MCP 服务设置".into(),
        subtitle: Some("启用本地 AI 助手只读检索与安全起草（支持按账户授权）".into()),
        icon: IconName::Code,
        shortcut: None,
        keywords: "mcp ai claude cursor antigravity 本地服务 助手 授权".into(),
        action: PaletteAction::OpenMcpSettings,
    });
    all.push(PaletteItem {
        id: "act-settings".into(),
        category: "视图与设置",
        title: "打开应用设置".into(),
        subtitle: Some("外观、读写偏好、账户与签名、快捷键".into()),
        icon: IconName::Settings,
        shortcut: Some("Ctrl+,"),
        keywords: "settings preferences config 设置 偏好 配置".into(),
        action: PaletteAction::OpenSettings,
    });

    let trimmed = query.trim();
    if trimmed.is_empty() {
        return all;
    }

    let tokens: Vec<String> = trimmed.split_whitespace().map(str::to_lowercase).collect();
    let mut scored: Vec<(i32, usize, PaletteItem)> = all
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            score_palette_item(&tokens, &item).map(|score| (score, idx, item))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut out: Vec<PaletteItem> = scored.into_iter().map(|(_, _, item)| item).collect();

    if has_accounts {
        out.push(PaletteItem {
            id: "search-all-fallback".into(),
            category: "全库搜索",
            title: format!("在全部邮件中搜索「{trimmed}」"),
            subtitle: Some("使用 FTS5 跨所有账户与文件夹检索".into()),
            icon: IconName::Search,
            shortcut: Some("Enter"),
            keywords: trimmed.to_owned(),
            action: PaletteAction::SearchAll(trimmed.to_owned()),
        });
    }
    out
}

fn score_palette_item(tokens: &[String], item: &PaletteItem) -> Option<i32> {
    let title = item.title.to_lowercase();
    let subtitle = item
        .subtitle
        .as_deref()
        .map(str::to_lowercase)
        .unwrap_or_default();
    let keywords = item.keywords.to_lowercase();

    let mut total = 0i32;
    for tok in tokens {
        if title.starts_with(tok) {
            total += 120;
        } else if title.contains(tok) {
            total += 80;
        } else if subtitle.contains(tok) {
            total += 45;
        } else if keywords.contains(tok) {
            total += 30;
        } else {
            return None;
        }
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_core::model::{AuthMethod, Security, ServerConfig};

    fn sample_account(id: i64, note: &str, email: &str) -> Account {
        let srv = ServerConfig {
            host: "mail.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        Account {
            id,
            display_name: note.into(),
            email: email.into(),
            login: email.into(),
            imap: srv.clone(),
            smtp: srv,
            auth: AuthMethod::Password,
            signature: String::new(),
            note: note.into(),
            group_id: None,
            sort_order: id,
        }
    }

    fn sample_folder(id: i64, acc_id: i64, path: &str, role: FolderRole) -> Folder {
        Folder {
            id,
            account_id: acc_id,
            path: path.into(),
            delimiter: Some('/'),
            role,
            selectable: true,
            unread: 0,
            total: 0,
        }
    }

    #[test]
    fn palette_filters_unified_folders_custom_folders_and_global_search_fallback() {
        let accounts = vec![
            sample_account(1, "工作邮箱", "work@example.com"),
            sample_account(2, "个人", "me@gmail.com"),
        ];
        let folders = vec![
            sample_folder(10, 1, "INBOX", FolderRole::Inbox),
            sample_folder(11, 1, "工作/项目A", FolderRole::Other),
            sample_folder(20, 2, "INBOX", FolderRole::Inbox),
        ];
        let ctx = PaletteContext {
            accounts: &accounts,
            folders: &folders,
            has_selection: true,
            can_reply_or_forward: true,
            can_archive: false,
            thread_view: false,
            compact_list: false,
            prefer_plain_text: false,
        };

        let unified = build_palette_items(&ctx, "全部收件箱");
        assert!(matches!(
            unified.first().map(|i| &i.action),
            Some(PaletteAction::SelectUnified(FolderRole::Inbox))
        ));

        let custom = build_palette_items(&ctx, "项目A");
        assert!(matches!(
            custom.first().map(|i| &i.action),
            Some(PaletteAction::SelectFolder(11))
        ));
        assert!(matches!(
            custom.last().map(|i| &i.action),
            Some(PaletteAction::SearchAll(q)) if q == "项目A"
        ));

        let theme = build_palette_items(&ctx, "dark");
        assert!(
            theme
                .iter()
                .any(|i| i.action == PaletteAction::SetTheme(ThemeMode::Dark))
        );
    }
}
