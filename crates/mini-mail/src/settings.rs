//! 应用设置弹窗：常规（外观主题 / 关闭行为 / 开机自启 / 轮询间隔 / 通知 / 动效偏好）、
//! 阅读与隐私（默认纯文本视图 / 远程图片信任发件人管理）、账户与签名编辑、快捷键总览，以及关于与检查更新。
//!
//! 动效遵循 `motion` 令牌：
//! - 弹窗使用 CPUI 原生 `dialog`（居中柔和淡入 + 8px 上浮）。
//! - 分页切换使用 200ms 方向感知平移（`motion::slide()`，减弱动效折叠为纯淡入），随时可打断。

use cpui::{IconName, Ui};
use mail_core::model::{
    Account, AccountId, AppSettings, AuthMethod, MotionPreference, OAuthProvider, ThemeMode,
};
use mail_core::update::{
    GITHUB_REPO_URL, ReleaseInfo, compare_versions, format_published_at, format_size,
    is_prerelease, is_valid_download_template, match_asset, resolve_include_prerelease,
};

use crate::motion;
use crate::update_dialog::{
    render_release_notes_box, render_update_status, sanitize_release_notes,
};
use crate::updater::{self, ManualCheckState, UpdateStage, UpdaterService};

/// 设置弹窗的 key。
pub const DIALOG_KEY: &str = "settings";

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    General,
    Reading,
    Accounts,
    Shortcuts,
    About,
}

impl SettingsTab {
    fn index(self) -> usize {
        match self {
            SettingsTab::General => 0,
            SettingsTab::Reading => 1,
            SettingsTab::Accounts => 2,
            SettingsTab::Shortcuts => 3,
            SettingsTab::About => 4,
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
    CheckUpdate,
    UnignoreUpdateVersion,
    StartUpdateDownload(ReleaseInfo),
    CancelUpdateDownload,
    InstallReadyUpdate(String),
    RevealDownloadedUpdate(String),
    OpenUrl(String),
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
    edit_mirror_url: String,
    mirror_dirty: bool,
}

impl SettingsDialog {
    /// 打开设置弹窗并同步当前选中的账户编辑草稿与更新镜像配置。
    pub fn open(&mut self, ui: &mut Ui<'_>, accounts: &[Account], settings: &AppSettings) {
        self.tab = SettingsTab::General;
        self.tab_direction = 1;
        self.sync_selected_account(accounts, true);
        self.edit_mirror_url = settings.update_download_url.clone().unwrap_or_default();
        self.mirror_dirty = false;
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
        updater: &UpdaterService,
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
                        group.item(SettingsTab::About, "关于");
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
                        SettingsTab::About => {
                            self.tab_about(ui, settings, updater, &mut action, &mut close);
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

    fn tab_about(
        &mut self,
        ui: &mut Ui<'_>,
        settings: &AppSettings,
        updater: &UpdaterService,
        action: &mut SettingsAction,
        close: &mut bool,
    ) {
        let current = env!("CARGO_PKG_VERSION");
        let current_is_pre = is_prerelease(current);
        let include_prerelease =
            resolve_include_prerelease(settings.include_prerelease_updates, current);
        let mut next_prerelease = include_prerelease;

        settings_group(ui, |ui| {
            ui.row()
                .w_fill()
                .py(10)
                .gap(10)
                .items_center()
                .children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.text("Mini-Mail").font_semibold();
                            ui.badge(format!("v{current}")).primary();
                            if current_is_pre {
                                ui.badge("预览版").warning();
                            }
                        });
                        ui.text("Rust + CPUI 原生桌面邮箱客户端").text_sm().muted();
                    });
                    if ui
                        .button("GitHub")
                        .icon(IconName::ExternalLink)
                        .small()
                        .outline()
                        .clicked()
                    {
                        *action = SettingsAction::OpenUrl(GITHUB_REPO_URL.to_owned());
                    }
                });
            ui.separator();
            setting_row(
                ui,
                "接收预览版更新",
                "开启后同时检查预发布版本；关闭时仅提示正式版",
                |ui| {
                    ui.segmented(&mut next_prerelease)
                        .small()
                        .aria_label("接收预览版更新")
                        .children(|g| {
                            g.item(false, "仅正式版");
                            g.item(true, "含预览版");
                        });
                },
            );
        });

        if next_prerelease != include_prerelease {
            let mut next = settings.clone();
            next.include_prerelease_updates = Some(next_prerelease);
            *action = SettingsAction::UpdateSettings(next);
        }

        // 可选镜像加速模板
        let trimmed_mirror = self.edit_mirror_url.trim().to_owned();
        let mirror_valid = trimmed_mirror.is_empty() || is_valid_download_template(&trimmed_mirror);
        settings_group(ui, |ui| {
            ui.column().w_fill().py(10).gap(6).children(|ui| {
                ui.text("更新包下载源（可选镜像）");
                ui.text("留空则直连 GitHub 官方；可填写含 {tag} 与 {asset} 的镜像地址模板。SHA256 校验值始终直连官方 GitHub 验证。")
                    .text_sm()
                    .muted();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let res = ui
                        .text_input(&mut self.edit_mirror_url)
                        .placeholder("例如：https://mirror.example/releases/{tag}/{asset}")
                        .w_fill()
                        .response();
                    if res.changed() {
                        self.mirror_dirty = true;
                    }
                    if ui
                        .button("应用")
                        .small()
                        .primary()
                        .disabled(!self.mirror_dirty || !mirror_valid)
                        .clicked()
                    {
                        self.mirror_dirty = false;
                        let mut next = settings.clone();
                        next.update_download_url =
                            (!trimmed_mirror.is_empty()).then_some(trimmed_mirror.clone());
                        *action = SettingsAction::UpdateSettings(next);
                    }
                });
                if !mirror_valid {
                    let danger = ui.theme().danger;
                    ui.text("模板格式无效：需以 http(s):// 开头、包含 {asset} 且不含空白字符")
                        .text_sm()
                        .text_color(danger);
                }
            });
        });

        // 手动检查更新按钮与结果卡片
        let manual_state = updater.manual_state();
        let checking = matches!(manual_state, ManualCheckState::Checking);
        let active_release = updater.active_release().and_then(|(rel, stage)| {
            (!matches!(stage, UpdateStage::Idle) && compare_versions(&rel.version, current).is_gt())
                .then_some(rel)
        });
        let shown_release = match &manual_state {
            ManualCheckState::Result(rel) => Some(rel.clone()),
            _ => active_release,
        };

        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if ui
                .button(if checking {
                    "正在检查更新…"
                } else {
                    "检查更新"
                })
                .icon(IconName::Refresh)
                .primary()
                .disabled(checking)
                .clicked()
            {
                *action = SettingsAction::CheckUpdate;
            }
            if checking {
                ui.spinner();
            }
            if let Some(ignored) = settings.ignored_update_version.as_deref() {
                ui.spacer();
                ui.text(format!("已忽略 {ignored}")).text_sm().muted();
                if ui.button("不再忽略").small().ghost().clicked() {
                    *action = SettingsAction::UnignoreUpdateVersion;
                }
            }
        });

        if let ManualCheckState::Error(err) = &manual_state {
            let t = ui.theme();
            ui.row()
                .w_fill()
                .px(12)
                .py(10)
                .gap(8)
                .items_center()
                .rounded_md()
                .bg(t.danger.alpha(0.10))
                .border(1, t.danger.alpha(0.45))
                .children(|ui| {
                    ui.icon(IconName::Error).text_color(t.danger);
                    ui.text(err).text_sm().text_color(t.danger);
                });
        }

        if let Some(release) = shown_release {
            let has_update = compare_versions(&release.version, current).is_gt();
            let t = ui.theme();
            if has_update {
                let stage = updater.stage_for(&release.version);
                let matched_asset = match_asset(&release);
                let notes = sanitize_release_notes(&release.body);
                ui.column()
                    .w_fill()
                    .p(12)
                    .gap(10)
                    .rounded(10)
                    .bg(t.surface)
                    .border(1, t.accent.alpha(0.55))
                    .children(|ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text("发现新版本").font_semibold();
                            ui.badge(&release.version).primary();
                            if release.is_prerelease() {
                                ui.badge("预览版").warning();
                            }
                            ui.spacer();
                            ui.text(format!(
                                "发布于 {}",
                                format_published_at(&release.published_at)
                            ))
                            .text_sm()
                            .muted();
                        });
                        render_release_notes_box(ui, &notes, 150.0);
                        render_update_status(ui, &stage);
                        ui.row()
                            .w_fill()
                            .gap(8)
                            .items_center()
                            .children(|ui| match &stage {
                                UpdateStage::Idle => {
                                    if let Some(asset) = matched_asset.as_ref() {
                                        let label =
                                            format!("下载更新（{}）", format_size(asset.size));
                                        if ui
                                            .button(label)
                                            .icon(IconName::Download)
                                            .small()
                                            .primary()
                                            .clicked()
                                        {
                                            *action = SettingsAction::StartUpdateDownload(
                                                release.clone(),
                                            );
                                        }
                                        if ui
                                            .button("前往 GitHub")
                                            .icon(IconName::ExternalLink)
                                            .small()
                                            .ghost()
                                            .clicked()
                                        {
                                            *action = SettingsAction::OpenUrl(release.url.clone());
                                        }
                                    } else if ui
                                        .button("前往 GitHub 下载")
                                        .icon(IconName::ExternalLink)
                                        .small()
                                        .primary()
                                        .clicked()
                                    {
                                        *action = SettingsAction::OpenUrl(release.url.clone());
                                    }
                                }
                                UpdateStage::FetchingChecksum
                                | UpdateStage::Downloading { .. }
                                | UpdateStage::Verifying => {
                                    if ui.button("取消下载").small().outline().clicked() {
                                        *action = SettingsAction::CancelUpdateDownload;
                                    }
                                }
                                UpdateStage::Ready { mode, .. } => {
                                    if ui
                                        .button(updater::ready_action_label(*mode))
                                        .icon(IconName::Rocket)
                                        .small()
                                        .primary()
                                        .clicked()
                                    {
                                        *action = SettingsAction::InstallReadyUpdate(
                                            release.version.clone(),
                                        );
                                        *close = true;
                                    }
                                    if ui
                                        .button("打开所在文件夹")
                                        .icon(IconName::FolderOpen)
                                        .small()
                                        .outline()
                                        .clicked()
                                    {
                                        *action = SettingsAction::RevealDownloadedUpdate(
                                            release.version.clone(),
                                        );
                                    }
                                    if ui
                                        .button("前往 GitHub")
                                        .icon(IconName::ExternalLink)
                                        .small()
                                        .ghost()
                                        .clicked()
                                    {
                                        *action = SettingsAction::OpenUrl(release.url.clone());
                                    }
                                }
                                UpdateStage::Failed(_) => {
                                    if ui
                                        .button("重试下载")
                                        .icon(IconName::Refresh)
                                        .small()
                                        .primary()
                                        .clicked()
                                    {
                                        *action =
                                            SettingsAction::StartUpdateDownload(release.clone());
                                    }
                                    if ui
                                        .button("前往 GitHub")
                                        .icon(IconName::ExternalLink)
                                        .small()
                                        .ghost()
                                        .clicked()
                                    {
                                        *action = SettingsAction::OpenUrl(release.url.clone());
                                    }
                                }
                            });
                    });
            } else {
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(10)
                    .gap(8)
                    .items_center()
                    .rounded_md()
                    .bg(t.success.alpha(0.12))
                    .border(1, t.success.alpha(0.45))
                    .children(|ui| {
                        ui.icon(IconName::Success).text_color(t.success);
                        ui.text(format!("当前已是最新版本（v{current}）"))
                            .text_sm()
                            .text_color(t.success);
                    });
            }
        }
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
