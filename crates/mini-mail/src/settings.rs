//! 应用设置弹窗：常规（外观主题 / 关闭行为 / 开机自启 / 轮询间隔 / 通知 / 动效偏好）、
//! 阅读与隐私（默认纯文本视图 / 远程图片信任发件人管理）、账户与签名编辑，以及快捷键总览。
//!
//! 动效遵循 `motion` 令牌：
//! - 弹窗使用 CPUI 原生 `dialog`（居中柔和淡入 + 8px 上浮）。
//! - 分页切换使用 200ms 方向感知平移（`motion::slide()`，减弱动效折叠为纯淡入），随时可打断。

use cpui::{IconName, Ui};
use mail_core::model::{
    Account, AccountId, AppSettings, AuthMethod, MotionPreference, OAuthProvider, ThemeMode,
};

use crate::motion;

/// 设置弹窗的 key。
pub const DIALOG_KEY: &str = "settings";

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    General,
    Reading,
    Accounts,
    Shortcuts,
}

impl SettingsTab {
    fn index(self) -> usize {
        match self {
            SettingsTab::General => 0,
            SettingsTab::Reading => 1,
            SettingsTab::Accounts => 2,
            SettingsTab::Shortcuts => 3,
        }
    }
}

/// 设置弹窗本帧产出的持久化或系统动作，由 [`MailApp`](crate::app::MailApp) 执行。
pub enum SettingsAction {
    None,
    UpdateSettings(AppSettings),
    SetAutostart(bool),
    UntrustSender(String),
    SaveAccountProfile {
        account_id: AccountId,
        display_name: String,
        signature: String,
    },
}

/// 设置弹窗界面状态。
#[derive(Default)]
pub struct SettingsDialog {
    tab: SettingsTab,
    tab_direction: i8,
    selected_account: Option<AccountId>,
    edit_display_name: String,
    edit_signature: String,
    profile_dirty: bool,
}

impl SettingsDialog {
    /// 打开设置弹窗并同步当前选中的账户编辑草稿。
    pub fn open(&mut self, ui: &mut Ui<'_>, accounts: &[Account]) {
        self.tab = SettingsTab::General;
        self.tab_direction = 1;
        self.sync_selected_account(accounts, true);
        ui.open_dialog(DIALOG_KEY);
    }

    fn sync_selected_account(&mut self, accounts: &[Account], force: bool) {
        let valid = self
            .selected_account
            .filter(|id| accounts.iter().any(|a| a.id == *id))
            .or_else(|| accounts.first().map(|a| a.id));
        if force || valid != self.selected_account {
            self.selected_account = valid;
            if let Some(acc) = valid.and_then(|id| accounts.iter().find(|a| a.id == id)) {
                self.edit_display_name = acc.display_name.clone();
                self.edit_signature = acc.signature.clone();
                self.profile_dirty = false;
            } else {
                self.edit_display_name.clear();
                self.edit_signature.clear();
                self.profile_dirty = false;
            }
        }
    }

    /// 渲染设置弹窗，返回本帧需要主状态执行的动作。
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        settings: &AppSettings,
        autostart: bool,
        trusted_senders: &[String],
        accounts: &[Account],
        demo_mode: bool,
        reduced_motion: bool,
    ) -> SettingsAction {
        self.sync_selected_account(accounts, false);

        let mut action = SettingsAction::None;
        let mut close = false;

        ui.dialog(DIALOG_KEY).title("设置").children(|ui| {
            ui.column().w_fill().gap(14).children(|ui| {
                let prev_tab = self.tab;
                ui.segmented(&mut self.tab)
                    .aria_label("设置分类")
                    .children(|group| {
                        group.item(SettingsTab::General, "常规");
                        group.item(SettingsTab::Reading, "阅读与隐私");
                        group.item(SettingsTab::Accounts, "账户与签名");
                        group.item(SettingsTab::Shortcuts, "快捷键");
                    });
                if self.tab != prev_tab {
                    self.tab_direction = if self.tab.index() >= prev_tab.index() {
                        1
                    } else {
                        -1
                    };
                }

                let p = motion::enter_on_change(
                    ui,
                    "settings-tab-body",
                    self.tab.index(),
                    0.0,
                    motion::slide(),
                    reduced_motion,
                );
                let shift_x =
                    motion::settle_offset(12.0 * f32::from(self.tab_direction), p, reduced_motion);

                ui.column()
                    .w_fill()
                    .gap(12)
                    .opacity(p)
                    .offset(shift_x, 0.0)
                    .children(|ui| match self.tab {
                        SettingsTab::General => {
                            self.tab_general(ui, settings, autostart, &mut action);
                        }
                        SettingsTab::Reading => {
                            self.tab_reading(ui, settings, trusted_senders, &mut action);
                        }
                        SettingsTab::Accounts => {
                            self.tab_accounts(ui, accounts, demo_mode, &mut action);
                        }
                        SettingsTab::Shortcuts => {
                            tab_shortcuts(ui);
                        }
                    });

                ui.separator();
                ui.row().w_fill().justify_end().children(|ui| {
                    if ui.button("完成").primary().clicked() {
                        close = true;
                    }
                });
            });
        });

        if close {
            ui.close_dialog(DIALOG_KEY);
        }
        action
    }

    fn tab_general(
        &mut self,
        ui: &mut Ui<'_>,
        settings: &AppSettings,
        autostart: bool,
        action: &mut SettingsAction,
    ) {
        let mut next = settings.clone();
        let mut next_autostart = autostart;

        settings_group(ui, |ui| {
            setting_row(
                ui,
                "外观主题",
                "浅色、深色，或跟随 Windows 设置",
                |ui| {
                    ui.segmented(&mut next.theme)
                        .small()
                        .aria_label("外观主题")
                        .children(|g| {
                            g.item(ThemeMode::System, "跟随系统");
                            g.item(ThemeMode::Light, "浅色");
                            g.item(ThemeMode::Dark, "深色");
                        });
                },
            );
            ui.separator();
            setting_row(
                ui,
                "动效偏好",
                "减弱动效时去掉位移，只保留淡入淡出",
                |ui| {
                    ui.segmented(&mut next.motion)
                        .small()
                        .aria_label("动效偏好")
                        .children(|g| {
                            g.item(MotionPreference::System, "跟随系统");
                            g.item(MotionPreference::Standard, "标准");
                            g.item(MotionPreference::Reduced, "减弱");
                        });
                },
            );
        });
        settings_group(ui, |ui| {
            setting_row(
                ui,
                "关闭主窗口",
                "留在托盘时仍会在后台收信并提醒",
                |ui| {
                    ui.segmented(&mut next.close_to_tray)
                        .small()
                        .aria_label("关闭主窗口行为")
                        .children(|g| {
                            g.item(true, "最小化到托盘");
                            g.item(false, "直接退出");
                        });
                },
            );
            ui.separator();
            setting_row(
                ui,
                "新邮件通知",
                "新邮件到达时弹出系统通知",
                |ui| {
                    ui.segmented(&mut next.notifications_enabled)
                        .small()
                        .aria_label("新邮件桌面通知")
                        .children(|g| {
                            g.item(true, "开启");
                            g.item(false, "关闭");
                        });
                },
            );
            ui.separator();
            setting_row(
                ui,
                "轮询间隔",
                "服务器支持 IMAP IDLE 时实时推送，不支持时按此间隔轮询",
                |ui| {
                    ui.segmented(&mut next.poll_interval_mins)
                        .small()
                        .aria_label("轮询间隔")
                        .children(|g| {
                            g.item(1, "1 分");
                            g.item(5, "5 分");
                            g.item(15, "15 分");
                            g.item(30, "30 分");
                        });
                },
            );
            ui.separator();
            setting_row(
                ui,
                "开机自启",
                "写入当前用户启动项，开机后静默启动到托盘，不弹主窗口",
                |ui| {
                    ui.segmented(&mut next_autostart)
                        .small()
                        .aria_label("开机自启")
                        .children(|g| {
                            g.item(true, "开启");
                            g.item(false, "关闭");
                        });
                },
            );
        });

        if next != *settings {
            *action = SettingsAction::UpdateSettings(next);
        } else if next_autostart != autostart {
            *action = SettingsAction::SetAutostart(next_autostart);
        }
    }

    fn tab_reading(
        &mut self,
        ui: &mut Ui<'_>,
        settings: &AppSettings,
        trusted_senders: &[String],
        action: &mut SettingsAction,
    ) {
        let mut next = settings.clone();
        settings_group(ui, |ui| {
            setting_row(
                ui,
                "默认阅读视图",
                "纯文本视图不加载任何 HTML 样式、脚本与图片",
                |ui| {
                    ui.segmented(&mut next.default_plain_text)
                        .small()
                        .aria_label("默认阅读视图")
                        .children(|g| {
                            g.item(false, "HTML 富文本");
                            g.item(true, "纯文本");
                        });
                },
            );
            ui.separator();
            setting_row(
                ui,
                "邮件列表密度",
                "紧凑模式隐藏正文预览，一屏可浏览更多邮件",
                |ui| {
                    ui.segmented(&mut next.compact_list)
                        .small()
                        .aria_label("邮件列表密度")
                        .children(|g| {
                            g.item(false, "舒适");
                            g.item(true, "紧凑");
                        });
                },
            );
        });
        if next != *settings {
            *action = SettingsAction::UpdateSettings(next);
        }

        let success = ui.theme().success;
        ui.row()
            .w_fill()
            .gap(8)
            .pt(4)
            .items_center()
            .children(|ui| {
                ui.icon(IconName::ShieldCheck).text_color(success);
                ui.text("远程图片信任发件人").font_semibold();
                ui.spacer();
                ui.text(format_args!("{} 位", trusted_senders.len()))
                    .text_sm()
                    .muted();
            });
        if trusted_senders.is_empty() {
            ui.text("尚未信任任何发件人；阅读带远程图片的邮件时，可点击「始终信任此发件人」加入。")
                .text_sm()
                .muted();
        } else {
            let mut remove_email: Option<String> = None;
            settings_group(ui, |ui| {
                for (i, sender) in trusted_senders.iter().enumerate() {
                    ui.key(sender.as_str(), |ui| {
                        if i > 0 {
                            ui.separator();
                        }
                        ui.row()
                            .w_fill()
                            .py(6)
                            .gap(8)
                            .items_center()
                            .children(|ui| {
                                ui.text(sender).text_sm().truncate();
                                ui.spacer();
                                if ui
                                    .button(format!("移除信任 {sender}"))
                                    .icon(IconName::Close)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .tooltip("取消信任此发件人")
                                    .clicked()
                                {
                                    remove_email = Some(sender.clone());
                                }
                            });
                    });
                }
            });
            if let Some(email) = remove_email {
                *action = SettingsAction::UntrustSender(email);
            }
        }
    }

    fn tab_accounts(
        &mut self,
        ui: &mut Ui<'_>,
        accounts: &[Account],
        demo_mode: bool,
        action: &mut SettingsAction,
    ) {
        if accounts.is_empty() {
            ui.empty("尚未添加邮箱账户，请先在主界面点击「添加账户」。");
            return;
        }
        let options: Vec<(AccountId, String)> = accounts
            .iter()
            .map(|a| (a.id, format!("{} <{}>", a.display_name, a.email)))
            .collect();
        let mut active_id = self.selected_account.unwrap_or_else(|| accounts[0].id);
        let prev_id = active_id;

        if accounts.len() > 1 {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text("选择账户").text_sm().muted();
                ui.select(&mut active_id, &options).w_fill();
            });
        }
        if active_id != prev_id {
            self.selected_account = Some(active_id);
            self.sync_selected_account(accounts, true);
        }

        let Some(acc) = accounts.iter().find(|a| a.id == active_id) else {
            return;
        };

        let theme = ui.theme();
        ui.row()
            .w_fill()
            .px(10)
            .py(8)
            .gap(8)
            .items_center()
            .bg(theme.muted)
            .rounded_md()
            .children(|ui| {
                ui.icon(IconName::Mail).text_color(theme.accent);
                ui.text(&acc.email).font_bold();
                ui.spacer();
                ui.badge(auth_badge_label(acc.auth)).primary();
            });

        let mut name_changed = false;
        let mut sig_changed = false;
        ui.form().children(|ui| {
            ui.field("发件人名称").children(|ui| {
                let res = ui
                    .text_input(&mut self.edit_display_name)
                    .placeholder("发信时显示的姓名")
                    .w_fill()
                    .response();
                name_changed = res.changed();
            });
            ui.field("邮件签名").children(|ui| {
                let res = ui
                    .text_input(&mut self.edit_signature)
                    .placeholder("新建、回复或转发邮件时自动附带的纯文本签名")
                    .multiline(4)
                    .w_fill()
                    .response();
                sig_changed = res.changed();
            });
        });

        if name_changed || sig_changed {
            self.profile_dirty = true;
        }

        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if demo_mode {
                ui.text("演示模式下的修改仅在当前会话生效")
                    .text_sm()
                    .muted();
            } else {
                ui.text(format_args!(
                    "IMAP {}:{} · SMTP {}:{}",
                    acc.imap.host, acc.imap.port, acc.smtp.host, acc.smtp.port
                ))
                .text_sm()
                .muted();
            }
            ui.spacer();
            if ui
                .button("保存签名与名称")
                .icon(IconName::Check)
                .primary()
                .disabled(!self.profile_dirty)
                .clicked()
            {
                self.profile_dirty = false;
                *action = SettingsAction::SaveAccountProfile {
                    account_id: acc.id,
                    display_name: self.edit_display_name.clone(),
                    signature: self.edit_signature.clone(),
                };
            }
        });
    }
}

fn tab_shortcuts(ui: &mut Ui<'_>) {
    let items: &[(&str, &str)] = &[
        ("Ctrl + N", "新建邮件（打开写信窗口）"),
        ("F5 / Ctrl + R", "立即收取全部账户新邮件"),
        ("Ctrl + F", "聚焦搜索框（支持 FTS5 正文全文搜索）"),
        ("Ctrl + ,", "打开应用设置"),
        ("↑ / ↓ / Home / End", "在邮件列表中上下切换或跳至首尾"),
        ("Alt + ↑ / Alt + ↓", "全局切换上一封 / 下一封邮件"),
        ("PageUp / PageDown", "在阅读区上下翻页浏览正文"),
        ("Ctrl + Shift + R", "全部回复当前选中的邮件"),
        ("Ctrl + L", "切换当前邮件的 HTML 视图 / 纯文本视图"),
        (
            "Ctrl + = / - / 0",
            "放大、缩小或重置正文阅读缩放（也支持 Ctrl + 滚轮）",
        ),
        (
            "Delete",
            "删除当前选中的邮件（首次移入已删除，再次彻底删除）",
        ),
        ("Ctrl + Z", "撤销最近一次移动或移入已删除（5 秒内有效）"),
        ("Ctrl + Enter（写信）", "发送当前邮件"),
        ("Ctrl + S（写信）", "保存当前草稿"),
        ("Esc（写信）", "关闭写信窗口"),
    ];
    settings_group(ui, |ui| {
        for (i, (keys, desc)) in items.iter().enumerate() {
            if i > 0 {
                ui.separator();
            }
            ui.row()
                .w_fill()
                .py(7)
                .gap(12)
                .items_center()
                .children(|ui| {
                    ui.text(*desc).text_sm();
                    ui.spacer();
                    ui.kbd(*keys);
                });
        }
    });
}

/// 一组设置项：浅底圆角卡片，组内各项用细线分隔（Windows 11 / macOS 设置页的版式）。
fn settings_group(ui: &mut Ui<'_>, content: impl FnOnce(&mut Ui<'_>)) {
    let t = ui.theme();
    let bg = t
        .background
        .mix(t.muted, if t.is_dark() { 0.5 } else { 0.55 });
    ui.column()
        .w_fill()
        .px(14)
        .py(4)
        .rounded(10)
        .bg(bg)
        .border(1, t.border)
        .children(content);
}

/// 一条设置项：左侧标题 + 一行说明，右侧控件。
fn setting_row(ui: &mut Ui<'_>, title: &str, hint: &str, control: impl FnOnce(&mut Ui<'_>)) {
    ui.row()
        .w_fill()
        .py(10)
        .gap(16)
        .items_center()
        .children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                ui.text(title);
                ui.text(hint).text_sm().muted();
            });
            control(ui);
        });
}

fn auth_badge_label(auth: AuthMethod) -> &'static str {
    match auth {
        AuthMethod::Password => "密码 / 授权码",
        AuthMethod::OAuth2(OAuthProvider::Google) => "OAuth2 · Google",
        AuthMethod::OAuth2(OAuthProvider::Microsoft) => "OAuth2 · Microsoft",
    }
}
