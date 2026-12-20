//! 应用设置弹窗：常规（外观主题 / 关闭行为 / 开机自启 / 轮询间隔 / 通知 / 动效偏好）、
//! 阅读与隐私（默认纯文本视图 / 远程图片信任发件人管理）、账户与签名编辑、快捷键总览，以及关于与检查更新。
//!
//! 动效遵循 `motion` 令牌：
//! - 弹窗使用 CPUI 原生 `dialog`（居中柔和淡入 + 8px 上浮）。
//! - 分页切换使用 200ms 方向感知平移（`motion::slide()`，减弱动效折叠为纯淡入），随时可打断。

use std::collections::{BTreeSet, HashMap};

use cpui::{IconName, Scrollbar, Theme, Ui};
use mail_core::mcp::{McpServerStatus, generate_mcp_token};
use mail_core::model::{
    Account, AccountId, AppSettings, AuthMethod, ComposeFormat, MailServerId, MotionPreference,
    OAuthProvider, Security, ServerConfig, ThemeMode,
};
use mail_core::update::{
    GITHUB_REPO_URL, ReleaseInfo, compare_versions, format_published_at, format_size,
    is_prerelease, is_valid_download_template, match_asset, resolve_include_prerelease,
};

use crate::motion;
use crate::relay_ui::{ServerHealth, ServerInfoState, ServerView, pin_tooltip, short_pin};
use crate::update_dialog::{
    render_release_notes_box, render_update_status, sanitize_release_notes,
};
use crate::updater::{self, ManualCheckState, UpdateStage, UpdaterService};

/// 设置弹窗的 key。
pub const DIALOG_KEY: &str = "settings";

/// 设置弹窗分页内容区的默认目标高度（逻辑像素，按字号缩放）：
/// 刚好完整容纳「常规」页（含自定义系统通知与验证码设置项，另留少量跨平台字体余量）而不出现滚动条，
/// 并让 5 个分页保持等高，切换时不上下跳动。
const TAB_BODY_TARGET_H: f32 = 492.0;
/// 窗口较矮时内容区允许收缩到的最小高度，避免弹窗整体滚出标题栏和底部按钮。
const TAB_BODY_MIN_H: f32 = 180.0;
/// 滚动容器内边距，用来容纳焦点环（3px）与右侧悬浮滚动条，避免裁切焦点环或遮挡卡片内容。
const SCROLL_PAD_LEFT: f32 = 4.0;
const SCROLL_PAD_RIGHT: f32 = 14.0;
const SCROLL_PAD_Y: f32 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub(crate) enum SettingsTab {
    #[default]
    General,
    Reading,
    Accounts,
    Mcp,
    Shortcuts,
    About,
}

impl SettingsTab {
    fn index(self) -> usize {
        match self {
            SettingsTab::General => 0,
            SettingsTab::Reading => 1,
            SettingsTab::Accounts => 2,
            SettingsTab::Mcp => 3,
            SettingsTab::Shortcuts => 4,
            SettingsTab::About => 5,
        }
    }
}

/// 设置弹窗本帧产出的持久化或系统动作，由 [`MailApp`](crate::app::MailApp) 执行。
pub enum SettingsAction {
    None,
    UpdateSettings(AppSettings),
    SetAutostart(bool),
    UntrustSender(String),
    SaveAccountSettings {
        account: Account,
        server_changed: bool,
    },
    CheckUpdate,
    UnignoreUpdateVersion,
    StartUpdateDownload(ReleaseInfo),
    CancelUpdateDownload,
    InstallReadyUpdate(String),
    RevealDownloadedUpdate(String),
    OpenUrl(String),
    /// 打开添加账户向导的「连接邮件服务器」。
    ConnectServer,
    RenameServer {
        server_id: MailServerId,
        name: String,
    },
    /// 打开配对界面重新配对（预填地址）。
    RepairServer(MailServerId),
    /// 打开向导列出这台服务器上的账户供添加。
    AddAccountsFromServer(MailServerId),
    /// 把本机直连账户连同凭据推送到服务器（需要 admin 权限）。
    PushAccountsToServer {
        request: u64,
        server_id: MailServerId,
        account_ids: Vec<AccountId>,
    },
    /// 已二次确认：移除服务器并删除名下账户的本地缓存。
    RemoveServer(MailServerId),
    /// 重新检查服务器信息（权限）。
    RecheckServer(MailServerId),
}

/// 推送账户到服务器的进度。
#[derive(Clone, Debug, PartialEq, Eq)]
enum PushStatus {
    Running(u64),
    Done(Result<String, String>),
}

/// 存在未保存的账户修改时，用户尝试关闭设置或切换账户所挂起的确认目标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingUnsavedAction {
    CloseDialog,
    SwitchAccount(AccountId),
}

/// 设置弹窗界面状态。
#[derive(Default)]
pub struct SettingsDialog {
    tab: SettingsTab,
    tab_direction: i8,
    selected_account: Option<AccountId>,
    edit_note: String,
    edit_display_name: String,
    edit_signature: String,
    edit_login: String,
    edit_imap_host: String,
    edit_imap_port: String,
    edit_imap_security: Security,
    edit_smtp_host: String,
    edit_smtp_port: String,
    edit_smtp_security: Security,
    server_editor_expanded: bool,
    profile_dirty: bool,
    pending_unsaved: Option<PendingUnsavedAction>,
    edit_mirror_url: String,
    mirror_dirty: bool,
    edit_mcp_port: String,
    mcp_port_dirty: bool,
    show_mcp_token: bool,
    /// 正在改名的服务器与草稿名称。
    renaming_server: Option<(MailServerId, String)>,
    /// 展开了「推送直连账户」面板的服务器与勾选的直连账户。
    push_panel: Option<MailServerId>,
    push_selected: BTreeSet<AccountId>,
    push_status: HashMap<MailServerId, PushStatus>,
    next_push_request: u64,
    /// 等待二次确认移除的服务器。
    confirm_remove_server: Option<MailServerId>,
    #[cfg(test)]
    last_layout: Option<LayoutMetrics>,
    #[cfg(test)]
    last_mcp_error_rect: Option<cpui::Rect>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct LayoutMetrics {
    content: cpui::Rect,
    done_button: cpui::Rect,
    scroll: Option<cpui::ScrollMetrics>,
}

impl SettingsDialog {
    /// 打开设置弹窗并同步当前选中的账户编辑草稿与更新镜像 / MCP 配置。
    pub fn open(&mut self, ui: &mut Ui<'_>, accounts: &[Account], settings: &AppSettings) {
        self.open_tab(ui, SettingsTab::General, accounts, settings);
    }

    /// 打开设置弹窗并直接定位到指定分页。
    pub fn open_tab(
        &mut self,
        ui: &mut Ui<'_>,
        tab: SettingsTab,
        accounts: &[Account],
        settings: &AppSettings,
    ) {
        self.tab = tab;
        self.tab_direction = 1;
        self.server_editor_expanded = false;
        self.pending_unsaved = None;
        self.sync_selected_account(accounts, true);
        self.edit_mirror_url = settings.update_download_url.clone().unwrap_or_default();
        self.mirror_dirty = false;
        self.edit_mcp_port = settings.mcp.port.to_string();
        self.mcp_port_dirty = false;
        self.show_mcp_token = false;
        self.renaming_server = None;
        self.push_panel = None;
        self.push_selected.clear();
        self.confirm_remove_server = None;
        self.push_status
            .retain(|_, s| matches!(s, PushStatus::Running(_)));
        ui.open_dialog(DIALOG_KEY);
    }

    #[cfg(test)]
    pub(crate) fn set_tab_for_test(&mut self, tab: SettingsTab) {
        self.tab = tab;
    }

    /// 快照用：选中要编辑的账户。
    #[cfg(test)]
    pub(crate) fn select_account_for_test(&mut self, accounts: &[Account], id: AccountId) {
        self.selected_account = Some(id);
        self.sync_selected_account(accounts, true);
    }

    /// 快照用：展开某台服务器的移除确认。
    #[cfg(test)]
    pub(crate) fn confirm_remove_server_for_test(&mut self, server_id: MailServerId) {
        self.confirm_remove_server = Some(server_id);
    }

    /// 是否停在「账户与签名」分页（主应用据此检查各服务器的权限）。
    pub fn on_accounts_tab(&self) -> bool {
        self.tab == SettingsTab::Accounts
    }

    /// 推送账户的结果到了：显示在对应服务器下，成功时收起推送面板。
    pub fn relay_push_finished(
        &mut self,
        request: u64,
        server_id: MailServerId,
        result: Result<String, String>,
    ) {
        if self.push_status.get(&server_id) != Some(&PushStatus::Running(request)) {
            return;
        }
        if result.is_ok() && self.push_panel == Some(server_id) {
            self.push_panel = None;
            self.push_selected.clear();
        }
        self.push_status.insert(server_id, PushStatus::Done(result));
    }

    fn sync_selected_account(&mut self, accounts: &[Account], force: bool) {
        let valid = self
            .selected_account
            .filter(|id| accounts.iter().any(|a| a.id == *id))
            .or_else(|| accounts.first().map(|a| a.id));
        if force || valid != self.selected_account {
            self.selected_account = valid;
            self.pending_unsaved = None;
            if let Some(acc) = valid.and_then(|id| accounts.iter().find(|a| a.id == id)) {
                self.edit_note = acc.note.clone();
                self.edit_display_name = acc.display_name.clone();
                self.edit_signature = acc.signature.clone();
                self.edit_login = acc.login.clone();
                self.edit_imap_host = acc.imap.host.clone();
                self.edit_imap_port = acc.imap.port.to_string();
                self.edit_imap_security = acc.imap.security;
                self.edit_smtp_host = acc.smtp.host.clone();
                self.edit_smtp_port = acc.smtp.port.to_string();
                self.edit_smtp_security = acc.smtp.security;
                self.profile_dirty = false;
            } else {
                self.edit_note.clear();
                self.edit_display_name.clear();
                self.edit_signature.clear();
                self.edit_login.clear();
                self.edit_imap_host.clear();
                self.edit_imap_port.clear();
                self.edit_imap_security = Security::Tls;
                self.edit_smtp_host.clear();
                self.edit_smtp_port.clear();
                self.edit_smtp_security = Security::Tls;
                self.profile_dirty = false;
            }
        }
    }

    /// 校验当前账户草稿（含服务器设置）并构造待保存的 [`Account`] 与“服务器配置是否有变更”标记。
    ///
    /// 经邮件服务器收发的账户，登录名与 IMAP / SMTP 只是服务器上的展示值，原样保留，不算服务器配置变更。
    fn build_updated_account(&self, original: &Account) -> Result<(Account, bool), String> {
        if !original.source.is_direct() {
            let mut updated = original.clone();
            updated.note = self.edit_note.clone();
            updated.display_name = self.edit_display_name.clone();
            updated.signature = self.edit_signature.clone();
            return Ok((updated, false));
        }
        let imap_host = self.edit_imap_host.trim();
        let smtp_host = self.edit_smtp_host.trim();
        if imap_host.is_empty() || imap_host.chars().any(char::is_whitespace) {
            return Err("IMAP 服务器地址不能为空且不能包含空白字符".into());
        }
        if smtp_host.is_empty() || smtp_host.chars().any(char::is_whitespace) {
            return Err("SMTP 服务器地址不能为空且不能包含空白字符".into());
        }
        let imap_port = parse_port(&self.edit_imap_port)
            .ok_or_else(|| "IMAP 端口必须是 1 到 65535 之间的整数".to_owned())?;
        let smtp_port = parse_port(&self.edit_smtp_port)
            .ok_or_else(|| "SMTP 端口必须是 1 到 65535 之间的整数".to_owned())?;
        let login = if self.edit_login.trim().is_empty() {
            original.email.clone()
        } else {
            self.edit_login.trim().to_owned()
        };
        let mut updated = original.clone();
        updated.note = self.edit_note.clone();
        updated.display_name = self.edit_display_name.clone();
        updated.signature = self.edit_signature.clone();
        updated.login = login;
        updated.imap = ServerConfig {
            host: imap_host.to_owned(),
            port: imap_port,
            security: self.edit_imap_security,
        };
        updated.smtp = ServerConfig {
            host: smtp_host.to_owned(),
            port: smtp_port,
            security: self.edit_smtp_security,
        };
        let server_changed = updated.login != original.login
            || updated.imap != original.imap
            || updated.smtp != original.smtp;
        Ok((updated, server_changed))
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
        servers: &[ServerView],
        updater: &UpdaterService,
        mcp_status: &McpServerStatus,
        demo_mode: bool,
        reduced_motion: bool,
    ) -> SettingsAction {
        self.sync_selected_account(accounts, false);
        if self
            .renaming_server
            .as_ref()
            .is_some_and(|(id, _)| !servers.iter().any(|s| s.server.id == *id))
        {
            self.renaming_server = None;
        }
        if self
            .confirm_remove_server
            .is_some_and(|id| !servers.iter().any(|s| s.server.id == id))
        {
            self.confirm_remove_server = None;
        }

        let mut action = SettingsAction::None;
        let mut close = false;

        ui.dialog(DIALOG_KEY).title("设置").children(|ui| {
            let ((body_res, done_res), content_res) =
                ui.column().w_fill().gap(14).children_with_response(|ui| {
                    let prev_tab = self.tab;
                    settings_tab_bar(ui, &mut self.tab, reduced_motion);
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
                    let shift_x = motion::settle_offset(
                        12.0 * f32::from(self.tab_direction),
                        p,
                        reduced_motion,
                    );

                    let theme = ui.theme();
                    let body_h = tab_body_height(ui.window_size().1, &theme);
                    let inner_h = (body_h - SCROLL_PAD_Y * 2.0).max(0.0);

                    // 按分页分键：切换分页时重置滚动位置并停止上一页的惯性滚动；
                    // 微负外边距配合等量内边距，把焦点环与滚动条放到弹窗内边距里，既不裁切焦点环也不挤窄卡片。
                    let body_res = ui.key(self.tab, |ui| {
                        ui.scroll()
                            .w_fill()
                            .h(body_h)
                            .ml(-SCROLL_PAD_LEFT)
                            .mr(-SCROLL_PAD_RIGHT)
                            .my(-SCROLL_PAD_Y)
                            .pl(SCROLL_PAD_LEFT)
                            .pr(SCROLL_PAD_RIGHT)
                            .py(SCROLL_PAD_Y)
                            .scrollbar(Scrollbar::Auto)
                            .children_with_response(|ui| {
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
                                            self.tab_reading(
                                                ui,
                                                settings,
                                                trusted_senders,
                                                &mut action,
                                            );
                                        }
                                        SettingsTab::Accounts => {
                                            self.tab_accounts(
                                                ui,
                                                accounts,
                                                servers,
                                                demo_mode,
                                                reduced_motion,
                                                inner_h,
                                                &mut action,
                                            );
                                        }
                                        SettingsTab::Mcp => {
                                            self.tab_mcp(
                                                ui,
                                                settings,
                                                accounts,
                                                mcp_status,
                                                demo_mode,
                                                reduced_motion,
                                                &mut action,
                                            );
                                        }
                                        SettingsTab::Shortcuts => {
                                            tab_shortcuts(ui);
                                        }
                                        SettingsTab::About => {
                                            self.tab_about(
                                                ui,
                                                settings,
                                                updater,
                                                &mut action,
                                                &mut close,
                                            );
                                        }
                                    });
                            })
                            .1
                    });

                    ui.separator();
                    if let Some(pending) = self.pending_unsaved {
                        let reveal = motion::enter_on_change(
                            ui,
                            "settings-unsaved-bar",
                            pending,
                            0.0,
                            motion::fast(),
                            reduced_motion,
                        );
                        let dy = motion::settle_offset(4.0, reveal, reduced_motion);
                        let active_acc = self
                            .selected_account
                            .and_then(|id| accounts.iter().find(|a| a.id == id));
                        let validation = active_acc.map(|acc| self.build_updated_account(acc));
                        let can_save = matches!(validation, Some(Ok(_)));
                        let t = ui.theme();
                        let (prompt, save_label, discard_label) = match pending {
                            PendingUnsavedAction::CloseDialog => {
                                ("「账户与签名」有尚未保存的修改", "保存并关闭", "放弃修改")
                            }
                            PendingUnsavedAction::SwitchAccount(_) => (
                                "当前账户有尚未保存的修改，切换前是否保存？",
                                "保存并切换",
                                "放弃并切换",
                            ),
                        };
                        let mut do_save = false;
                        let mut do_discard = false;
                        let mut do_cancel = false;
                        ui.row()
                            .w_fill()
                            .px(10)
                            .py(8)
                            .gap(8)
                            .items_center()
                            .rounded_md()
                            .bg(t.warning.alpha(0.12))
                            .border(1, t.warning.alpha(0.40))
                            .opacity(reveal)
                            .offset(0.0, dy)
                            .children(|ui| {
                                ui.icon(IconName::Warning).text_color(t.warning);
                                ui.text(prompt).text_sm().text_color(t.warning);
                                ui.spacer();
                                if motion::animated_action(
                                    ui,
                                    "settings-unsaved-cancel",
                                    false,
                                    reduced_motion,
                                    |ui| ui.button("继续编辑").small().ghost().response(),
                                )
                                .clicked()
                                {
                                    do_cancel = true;
                                }
                                if motion::animated_action(
                                    ui,
                                    "settings-unsaved-discard",
                                    false,
                                    reduced_motion,
                                    |ui| ui.button(discard_label).small().outline().response(),
                                )
                                .clicked()
                                {
                                    do_discard = true;
                                }
                                if motion::animated_action(
                                    ui,
                                    "settings-unsaved-save",
                                    false,
                                    reduced_motion,
                                    |ui| {
                                        ui.button(save_label)
                                            .icon(IconName::Check)
                                            .small()
                                            .primary()
                                            .disabled(!can_save)
                                            .response()
                                    },
                                )
                                .clicked()
                                {
                                    do_save = true;
                                }
                            });
                        if do_save {
                            if let Some(Ok((updated, server_changed))) = validation {
                                action = SettingsAction::SaveAccountSettings {
                                    account: updated,
                                    server_changed,
                                };
                                self.profile_dirty = false;
                                self.pending_unsaved = None;
                                match pending {
                                    PendingUnsavedAction::CloseDialog => close = true,
                                    PendingUnsavedAction::SwitchAccount(next_id) => {
                                        self.selected_account = Some(next_id);
                                        self.sync_selected_account(accounts, true);
                                    }
                                }
                            }
                        } else if do_discard {
                            self.profile_dirty = false;
                            self.pending_unsaved = None;
                            match pending {
                                PendingUnsavedAction::CloseDialog => {
                                    self.sync_selected_account(accounts, true);
                                    close = true;
                                }
                                PendingUnsavedAction::SwitchAccount(next_id) => {
                                    self.selected_account = Some(next_id);
                                    self.sync_selected_account(accounts, true);
                                }
                            }
                        } else if do_cancel {
                            self.pending_unsaved = None;
                            self.tab = SettingsTab::Accounts;
                        }
                    }
                    let done_res = ui.row().w_fill().justify_end().children(|ui| {
                        motion::animated_action(ui, "settings-done", false, reduced_motion, |ui| {
                            ui.button("完成").primary().response()
                        })
                    });
                    if done_res.clicked() {
                        if self.profile_dirty {
                            self.pending_unsaved = Some(PendingUnsavedAction::CloseDialog);
                        } else {
                            close = true;
                        }
                    }
                    (body_res, done_res)
                });

            #[cfg(test)]
            {
                self.last_layout = Some(LayoutMetrics {
                    content: content_res.rect(),
                    done_button: done_res.rect(),
                    scroll: ui.scroll_metrics(&body_res),
                });
            }
            #[cfg(not(test))]
            let _ = (content_res, body_res, done_res);
        });

        if close {
            ui.close_dialog(DIALOG_KEY);
            ui.request_repaint();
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
                "浅色、深色，或跟随系统设置",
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
                "新邮件到达时发送桌面提醒",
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
                "自定义系统通知",
                "在右下角弹出自定义卡片，含验证码时支持一键复制",
                |ui| {
                    ui.segmented(&mut next.custom_notifications)
                        .small()
                        .aria_label("自定义系统通知")
                        .children(|g| {
                            g.item(true, "开启");
                            g.item(false, "关闭");
                        });
                },
            );
            ui.separator();
            setting_row(
                ui,
                "复制验证码后标为已读",
                "一键复制验证码后自动将对应邮件标为已读",
                |ui| {
                    ui.segmented(&mut next.mark_read_on_copy_otp)
                        .small()
                        .aria_label("复制验证码后标为已读")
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
            ui.separator();
            setting_row(
                ui,
                "默认写信格式",
                "Markdown 支持加粗、表格、代码块、贴图与实时预览，发信自动转为高兼容 HTML",
                |ui| {
                    ui.segmented(&mut next.default_compose_format)
                        .small()
                        .aria_label("默认写信格式")
                        .children(|g| {
                            g.item(ComposeFormat::Markdown, "Markdown");
                            g.item(ComposeFormat::Plain, "纯文本");
                        });
                },
            );
            ui.separator();
            setting_row(
                ui,
                "发信撤回缓冲",
                "点击发送后延迟投递，期间可随时撤销并回到写信窗口继续修改",
                |ui| {
                    ui.segmented(&mut next.undo_send_secs)
                        .small()
                        .aria_label("发信撤回缓冲")
                        .children(|g| {
                            g.item(0, "关闭");
                            g.item(5, "5 秒");
                            g.item(10, "10 秒");
                            g.item(15, "15 秒");
                            g.item(30, "30 秒");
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
                                    .tooltip("取消信任")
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

    #[allow(clippy::too_many_arguments)]
    fn tab_accounts(
        &mut self,
        ui: &mut Ui<'_>,
        accounts: &[Account],
        servers: &[ServerView],
        demo_mode: bool,
        reduced_motion: bool,
        inner_h: f32,
        action: &mut SettingsAction,
    ) {
        if accounts.is_empty() && servers.is_empty() {
            ui.column().w_fill().h(inner_h).children(|ui| {
                ui.empty("尚未添加邮箱账户，请先在主界面点击「添加账户」。");
            });
            return;
        }
        if !accounts.is_empty() {
            self.account_editor(ui, accounts, servers, demo_mode, reduced_motion, action);
        }
        self.server_section(ui, accounts, servers, reduced_motion, action);
    }

    fn account_editor(
        &mut self,
        ui: &mut Ui<'_>,
        accounts: &[Account],
        servers: &[ServerView],
        demo_mode: bool,
        reduced_motion: bool,
        action: &mut SettingsAction,
    ) {
        let options: Vec<(AccountId, String)> = accounts
            .iter()
            .map(|a| (a.id, a.selector_label()))
            .collect();
        let mut active_id = self.selected_account.unwrap_or_else(|| accounts[0].id);
        let prev_id = active_id;

        if accounts.len() > 1 {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text("选择账户").text_sm().muted();
                ui.select(&mut active_id, &options)
                    .aria_label("选择要编辑的账户")
                    .w_fill();
            });
        }
        if active_id != prev_id {
            if self.profile_dirty {
                // 防止未保存的账户修改在切换账户时被静默丢弃：挂起目标并提示确认。
                self.pending_unsaved = Some(PendingUnsavedAction::SwitchAccount(active_id));
                active_id = prev_id;
            } else {
                self.selected_account = Some(active_id);
                self.sync_selected_account(accounts, true);
            }
        }

        let Some(acc) = accounts.iter().find(|a| a.id == active_id) else {
            return;
        };
        // 经服务器收发的账户：服务器名称（服务器记录缺失时用 id）。
        let relay_server: Option<String> = acc.source.server_id().map(|id| {
            servers
                .iter()
                .find(|s| s.server.id == id)
                .map_or_else(|| format!("服务器 {id}"), |s| s.server.name.clone())
        });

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
                if let Some(note) = acc.normalized_note() {
                    ui.text(note).font_bold().truncate();
                    ui.text(&acc.email).text_sm().muted().truncate();
                } else {
                    ui.text(&acc.email).font_bold().truncate();
                }
                ui.spacer();
                if relay_server.is_some() {
                    ui.badge("经服务器收发").primary();
                } else {
                    ui.badge(auth_badge_label(acc.auth)).primary();
                }
            });

        let mut note_changed = false;
        let mut name_changed = false;
        let mut sig_changed = false;
        ui.form().children(|ui| {
            ui.field("账户备注").children(|ui| {
                let res = ui
                    .text_input(&mut self.edit_note)
                    .placeholder("仅本地界面展示，例如：工作邮箱、个人主号")
                    .w_fill()
                    .response();
                note_changed = res.changed();
            });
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
                    .multiline(3)
                    .w_fill()
                    .response();
                sig_changed = res.changed();
            });
        });

        let mut server_changed_input = false;
        if let Some(server_name) = &relay_server {
            relay_server_fields(ui, acc, server_name);
        } else if self.server_editor_expanded {
            let reveal = motion::enter_on_change(
                ui,
                ("settings-server-editor", acc.id),
                self.server_editor_expanded,
                0.0,
                motion::fast(),
                reduced_motion,
            );
            let dy = motion::settle_offset(4.0, reveal, reduced_motion);
            ui.column()
                .w_fill()
                .opacity(reveal)
                .offset(0.0, dy)
                .children(|ui| {
                    settings_group(ui, |ui| {
                        ui.column().w_fill().py(8).gap(8).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.icon(IconName::Settings).text_color(theme.accent);
                                ui.text("服务器与登录设置").text_sm().font_semibold();
                            });
                            ui.form().children(|ui| {
                                ui.field("登录用户名").children(|ui| {
                                    let res = ui
                                        .text_input(&mut self.edit_login)
                                        .placeholder("通常与邮箱地址一致")
                                        .w_fill()
                                        .response();
                                    server_changed_input |= res.changed();
                                });
                                ui.field("IMAP 收信服务器").children(|ui| {
                                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                                        let h = ui
                                            .text_input(&mut self.edit_imap_host)
                                            .placeholder("imap.example.com")
                                            .w_fill()
                                            .response();
                                        let p = ui
                                            .text_input(&mut self.edit_imap_port)
                                            .placeholder("993")
                                            .w(78)
                                            .response();
                                        let prev_sec = self.edit_imap_security;
                                        ui.segmented(&mut self.edit_imap_security)
                                            .small()
                                            .aria_label("IMAP 加密方式")
                                            .children(|g| {
                                                g.item(Security::Tls, "TLS");
                                                g.item(Security::StartTls, "STARTTLS");
                                                g.item(Security::None, "无");
                                            });
                                        server_changed_input |= h.changed()
                                            || p.changed()
                                            || self.edit_imap_security != prev_sec;
                                    });
                                });
                                ui.field("SMTP 发信服务器").children(|ui| {
                                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                                        let h = ui
                                            .text_input(&mut self.edit_smtp_host)
                                            .placeholder("smtp.example.com")
                                            .w_fill()
                                            .response();
                                        let p = ui
                                            .text_input(&mut self.edit_smtp_port)
                                            .placeholder("465")
                                            .w(78)
                                            .response();
                                        let prev_sec = self.edit_smtp_security;
                                        ui.segmented(&mut self.edit_smtp_security)
                                            .small()
                                            .aria_label("SMTP 加密方式")
                                            .children(|g| {
                                                g.item(Security::Tls, "TLS");
                                                g.item(Security::StartTls, "STARTTLS");
                                                g.item(Security::None, "无");
                                            });
                                        server_changed_input |= h.changed()
                                            || p.changed()
                                            || self.edit_smtp_security != prev_sec;
                                    });
                                });
                            });
                        });
                    });
                });
        }

        if note_changed || name_changed || sig_changed || server_changed_input {
            self.profile_dirty = true;
            if self.pending_unsaved.is_some() {
                // 用户重新编辑时收起旧确认条，避免挡视线。
                self.pending_unsaved = None;
            }
        }

        let validation = self.build_updated_account(acc);
        if let Err(err) = &validation {
            ui.text(err).text_sm().text_color(theme.danger).w_fill();
        }

        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if let Some(server_name) = &relay_server {
                ui.text(format!("经服务器 {server_name} 收发"))
                    .text_sm()
                    .muted()
                    .truncate();
            } else if demo_mode {
                ui.text("演示模式下的修改仅在当前会话生效")
                    .text_sm()
                    .muted();
            } else {
                ui.text(format_args!(
                    "IMAP {}:{} · SMTP {}:{}",
                    acc.imap.host, acc.imap.port, acc.smtp.host, acc.smtp.port
                ))
                .text_sm()
                .muted()
                .truncate();
            }
            ui.spacer();
            let toggle_label = if self.server_editor_expanded {
                "收起服务器设置"
            } else {
                "服务器设置"
            };
            // 经服务器的账户直接显示只读的服务器信息，没有可编辑的服务器设置。
            if relay_server.is_none()
                && motion::animated_action(
                    ui,
                    ("settings-toggle-server", acc.id),
                    self.server_editor_expanded,
                    reduced_motion,
                    |ui| {
                        ui.button(toggle_label)
                            .icon(IconName::Settings)
                            .small()
                            .outline()
                            .response()
                    },
                )
                .clicked()
            {
                self.server_editor_expanded = !self.server_editor_expanded;
            }
            if motion::animated_action(
                ui,
                ("settings-save-account", acc.id),
                false,
                reduced_motion,
                |ui| {
                    ui.button("保存账户设置")
                        .icon(IconName::Check)
                        .primary()
                        .disabled(!self.profile_dirty || validation.is_err())
                        .response()
                },
            )
            .clicked()
                && let Ok((updated, server_changed)) = validation
            {
                self.profile_dirty = false;
                self.pending_unsaved = None;
                *action = SettingsAction::SaveAccountSettings {
                    account: updated,
                    server_changed,
                };
            }
        });
    }

    /// 「邮件服务器」：已连接的服务器与每台服务器的操作（改名、重新配对、添加账户、推送直连账户、移除）。
    fn server_section(
        &mut self,
        ui: &mut Ui<'_>,
        accounts: &[Account],
        servers: &[ServerView],
        reduced_motion: bool,
        action: &mut SettingsAction,
    ) {
        let t = ui.theme();
        ui.row()
            .w_fill()
            .pt(4)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.icon(IconName::Server).text_color(t.accent);
                ui.text("邮件服务器").font_semibold();
                ui.spacer();
                if motion::animated_action(
                    ui,
                    "settings-connect-server",
                    false,
                    reduced_motion,
                    |ui| {
                        ui.button("连接邮件服务器…")
                            .icon(IconName::Plus)
                            .small()
                            .outline()
                            .response()
                    },
                )
                .clicked()
                {
                    *action = SettingsAction::ConnectServer;
                }
            });
        if servers.is_empty() {
            ui.text("还没有连接邮件服务器。经服务器收发时，邮箱凭据保存在你自己部署的 mail-server 上，本机只保存设备令牌。")
                .text_sm()
                .muted()
                .w_fill();
            return;
        }
        let direct: Vec<&Account> = accounts.iter().filter(|a| a.source.is_direct()).collect();
        for view in servers {
            ui.key(("relay-server", view.server.id), |ui| {
                self.server_card(ui, view, &direct, action);
            });
        }
    }

    fn server_card(
        &mut self,
        ui: &mut Ui<'_>,
        view: &ServerView,
        direct: &[&Account],
        action: &mut SettingsAction,
    ) {
        let t = ui.theme();
        let id = view.server.id;
        let name = view.server.name.as_str();
        let busy_push = matches!(self.push_status.get(&id), Some(PushStatus::Running(_)));
        let (push_enabled, push_hint, offer_recheck) = match &view.info {
            None | Some(ServerInfoState::Checking) => (
                false,
                Some("正在检查这台设备在服务器上的权限…".to_owned()),
                false,
            ),
            Some(ServerInfoState::Failed(err)) => (
                false,
                Some(format!(
                    "无法确认这台设备的权限，暂时不能推送账户：{}",
                    err.message
                )),
                true,
            ),
            Some(ServerInfoState::Ready { admin: false, .. }) => (
                false,
                Some("这台设备没有管理权限（admin），或只能访问部分账户，不能推送账户。需要时请在服务器上执行 mail-server pair --scopes read,write,send,admin（不带 --accounts）生成新的配对码，再用「重新配对」更新。".to_owned()),
                false,
            ),
            Some(ServerInfoState::Ready { admin: true, .. }) if direct.is_empty() => (
                false,
                Some("本机没有可以推送的直连账户。".to_owned()),
                false,
            ),
            Some(ServerInfoState::Ready { admin: true, .. }) => (true, None, false),
        };
        // 检查失败的底层原因（os error 等）放在提示文字的悬停提示里。
        let hint_detail = match &view.info {
            Some(ServerInfoState::Failed(err)) => err.detail.as_deref(),
            _ => None,
        };
        if !push_enabled && self.push_panel == Some(id) {
            self.push_panel = None;
        }

        settings_group(ui, |ui| {
            ui.column().w_fill().py(10).gap(6).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Server).text_color(t.accent);
                    ui.text(name).font_semibold().truncate().tooltip(name);
                    ui.spacer();
                    health_badge(ui, &view.health);
                });
                ui.text(format!("地址：{}", view.server.base_url))
                    .text_sm()
                    .mono()
                    .muted()
                    .truncate()
                    .tooltip(&view.server.base_url);
                ui.text(format!("证书：{}", short_pin(view.server.tls_pin.as_deref())))
                    .text_sm()
                    .muted()
                    .truncate()
                    .tooltip(pin_tooltip(view.server.tls_pin.as_deref()));
                if view.accounts.is_empty() {
                    ui.text("名下账户：还没有添加").text_sm().muted().truncate();
                } else {
                    let list = view.accounts.join("、");
                    ui.text(format!("名下账户：{} 个（{list}）", view.accounts.len()))
                        .text_sm()
                        .muted()
                        .truncate()
                        .tooltip(list.clone());
                }
                if let Some(detail) = view.health.detail() {
                    let color = if matches!(view.health, ServerHealth::NeedsRepair(_)) {
                        t.warning
                    } else {
                        t.danger
                    };
                    ui.text(detail).text_sm().text_color(color).w_fill();
                }

                // 改名：就地编辑。
                let mut rename_commit = None;
                let mut rename_cancel = false;
                if let Some((rid, draft)) = &mut self.renaming_server
                    && *rid == id
                {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        let res = ui
                            .text_input(draft)
                            .placeholder("服务器名称")
                            .aria_label("服务器名称")
                            .small()
                            .w_fill()
                            .response();
                        let save = ui
                            .button("保存名称")
                            .icon(IconName::Check)
                            .small()
                            .primary()
                            .disabled(draft.trim().is_empty())
                            .response();
                        if (save.clicked() || res.submitted()) && !draft.trim().is_empty() {
                            rename_commit = Some(draft.clone());
                        }
                        if ui.button("取消改名").small().ghost().clicked() {
                            rename_cancel = true;
                        }
                    });
                }
                if let Some(new_name) = rename_commit {
                    self.renaming_server = None;
                    *action = SettingsAction::RenameServer {
                        server_id: id,
                        name: new_name,
                    };
                } else if rename_cancel {
                    self.renaming_server = None;
                }

                // 操作按钮分两行，最小窗口宽度下也不挤出卡片。
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if ui
                        .button("改名")
                        .icon(IconName::Edit)
                        .small()
                        .outline()
                        .aria_label(format!("改名 {name}"))
                        .clicked()
                    {
                        self.renaming_server = Some((id, name.to_owned()));
                    }
                    if ui
                        .button("重新配对…")
                        .icon(IconName::Link)
                        .small()
                        .outline()
                        .aria_label(format!("重新配对 {name}"))
                        .clicked()
                    {
                        *action = SettingsAction::RepairServer(id);
                    }
                    if ui
                        .button("添加账户…")
                        .icon(IconName::Plus)
                        .small()
                        .outline()
                        .aria_label(format!("从 {name} 添加账户"))
                        .clicked()
                    {
                        *action = SettingsAction::AddAccountsFromServer(id);
                    }
                });
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if ui
                        .button("推送直连账户…")
                        .icon(IconName::Upload)
                        .small()
                        .outline()
                        .disabled(!push_enabled || busy_push)
                        .aria_label(format!("推送直连账户到 {name}"))
                        .clicked()
                    {
                        self.push_panel = if self.push_panel == Some(id) {
                            None
                        } else {
                            Some(id)
                        };
                        self.push_selected.clear();
                        self.confirm_remove_server = None;
                    }
                    ui.spacer();
                    if ui
                        .button("移除服务器…")
                        .icon(IconName::Trash)
                        .small()
                        .ghost()
                        .aria_label(format!("移除服务器 {name}"))
                        .clicked()
                    {
                        self.confirm_remove_server = Some(id);
                        self.push_panel = None;
                    }
                });
                if let Some(hint) = &push_hint {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        match hint_detail {
                            Some(detail) => {
                                ui.text(hint)
                                    .text_sm()
                                    .muted()
                                    .w_fill()
                                    .tooltip(format!("原因：{detail}"));
                            }
                            None => {
                                ui.text(hint).text_sm().muted().w_fill();
                            }
                        }
                        if offer_recheck
                            && ui
                                .button("重新检查权限")
                                .icon(IconName::Refresh)
                                .small()
                                .ghost()
                                .aria_label(format!("重新检查权限 {name}"))
                                .clicked()
                        {
                            *action = SettingsAction::RecheckServer(id);
                        }
                    });
                }

                if self.push_panel == Some(id) {
                    self.push_panel_ui(ui, view, direct, busy_push, action);
                }
                match self.push_status.get(&id) {
                    Some(PushStatus::Running(_)) => {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.spinner();
                            ui.text("正在推送账户到服务器…").text_sm();
                        });
                    }
                    Some(PushStatus::Done(Ok(text))) => {
                        ui.text(text).text_sm().text_color(t.success).w_fill();
                    }
                    Some(PushStatus::Done(Err(err))) => {
                        ui.alert(err).danger().title("推送账户失败");
                    }
                    None => {}
                }

                if self.confirm_remove_server == Some(id) {
                    let mut confirm = false;
                    let mut cancel = false;
                    ui.column()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(6)
                        .rounded_md()
                        .bg(t.danger.alpha(if t.is_dark() { 0.14 } else { 0.07 }))
                        .border(1, t.danger.alpha(0.38))
                        .children(|ui| {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.icon(IconName::Warning).text_color(t.danger);
                                ui.text(format!("移除「{name}」？"))
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(t.danger)
                                    .truncate();
                            });
                            ui.text(format!(
                                "会删除名下 {} 个账户在本机的文件夹、邮件和还没同步的修改，并清除本机保存的设备令牌；服务器上的邮件不受影响。以后要再用，需要重新配对。",
                                view.accounts.len()
                            ))
                            .text_sm()
                            .w_fill();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.spacer();
                                cancel = ui
                                    .button("取消")
                                    .small()
                                    .ghost()
                                    .aria_label("取消移除")
                                    .clicked();
                                confirm = ui
                                    .button("确认移除")
                                    .icon(IconName::Trash)
                                    .small()
                                    .danger()
                                    .aria_label(format!("确认移除 {name}"))
                                    .clicked();
                            });
                        });
                    if confirm {
                        self.confirm_remove_server = None;
                        *action = SettingsAction::RemoveServer(id);
                    } else if cancel {
                        self.confirm_remove_server = None;
                    }
                }
            });
        });
    }

    /// 勾选要推送到服务器的直连账户。
    fn push_panel_ui(
        &mut self,
        ui: &mut Ui<'_>,
        view: &ServerView,
        direct: &[&Account],
        busy: bool,
        action: &mut SettingsAction,
    ) {
        let t = ui.theme();
        let id = view.server.id;
        let mut cancel = false;
        let mut push = false;
        ui.column()
            .w_fill()
            .p(10)
            .gap(6)
            .rounded_md()
            .bg(t.muted)
            .border(1, t.border)
            .children(|ui| {
                ui.text(format!(
                    "把本机的直连账户连同凭据推送到「{}」。推送后服务器开始代收代发这些邮箱，本机的账户仍然直连。",
                    view.server.name
                ))
                .text_sm()
                .muted()
                .w_fill();
                for acc in direct {
                    let mut checked = self.push_selected.contains(&acc.id);
                    ui.key(("push-acc", acc.id), |ui| {
                        ui.checkbox(&mut checked, acc.title_label())
                            .aria_label(format!("推送 {}", acc.email))
                            .disabled(busy);
                    });
                    if checked {
                        self.push_selected.insert(acc.id);
                    } else {
                        self.push_selected.remove(&acc.id);
                    }
                }
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.spacer();
                    cancel = ui
                        .button("取消")
                        .small()
                        .ghost()
                        .aria_label("取消推送")
                        .clicked();
                    push = ui
                        .button("推送到服务器")
                        .icon(IconName::Upload)
                        .small()
                        .primary()
                        .loading(busy)
                        .disabled(self.push_selected.is_empty() || busy)
                        .clicked();
                });
            });
        if cancel {
            self.push_panel = None;
            self.push_selected.clear();
        } else if push && !self.push_selected.is_empty() && !busy {
            self.next_push_request = self.next_push_request.wrapping_add(1);
            let request = self.next_push_request;
            self.push_status.insert(id, PushStatus::Running(request));
            *action = SettingsAction::PushAccountsToServer {
                request,
                server_id: id,
                account_ids: direct
                    .iter()
                    .map(|a| a.id)
                    .filter(|aid| self.push_selected.contains(aid))
                    .collect(),
            };
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn tab_mcp(
        &mut self,
        ui: &mut Ui<'_>,
        settings: &AppSettings,
        accounts: &[Account],
        mcp_status: &McpServerStatus,
        demo_mode: bool,
        reduced_motion: bool,
        action: &mut SettingsAction,
    ) {
        let mut next = settings.clone();
        let t = ui.theme();

        if self.edit_mcp_port.is_empty() && !self.mcp_port_dirty {
            self.edit_mcp_port = settings.mcp.port.to_string();
        }

        // 顶部安全边界说明。
        ui.row()
            .w_fill()
            .px(12)
            .py(9)
            .gap(8)
            .items_center()
            .rounded_md()
            .bg(t.accent.alpha(if t.is_dark() { 0.16 } else { 0.08 }))
            .border(1, t.accent.alpha(0.28))
            .children(|ui| {
                ui.icon(IconName::ShieldCheck).text_color(t.accent);
                ui.text("仅监听 127.0.0.1 本机回环 · 按账户粒度授权 · 绝不暴露凭据与静默发信（AI 仅可建本地草稿）。")
                    .text_sm()
                    .muted();
            });

        if demo_mode {
            ui.alert("演示模式下不启动本地 MCP 监听；切换到真实数据目录后即可启用。");
        }

        let mut regen_token = false;
        let mut copy_token = false;
        let mut toggle_show_token = false;
        let mut apply_port = false;
        let mut select_all_accounts = false;
        let mut clear_all_accounts = false;
        let mut copy_http_cfg = false;
        let mut copy_stdio_cfg = false;

        let parsed_port = parse_port(&self.edit_mcp_port);
        settings_group(ui, |ui| {
            setting_row(
                ui,
                "启用本地 MCP 服务",
                "关闭时不监听任何端口，--mcp 入口也会拒绝工具调用",
                |ui| {
                    ui.segmented(&mut next.mcp.enabled)
                        .small()
                        .aria_label("启用本地 MCP 服务")
                        .children(|g| {
                            g.item(false, "关闭");
                            g.item(true, "开启");
                        });
                },
            );
            ui.separator();
            ui.column().w_fill().py(8).gap(6).children(|ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    ui.text("运行状态").text_sm();
                    ui.spacer();
                    match mcp_status {
                        McpServerStatus::Running { port } => {
                            ui.badge(format!("运行中 · http://127.0.0.1:{port}/mcp"))
                                .success();
                        }
                        McpServerStatus::Stopped => {
                            ui.badge("未启动");
                        }
                        McpServerStatus::Error(_) => {
                            ui.badge("启动失败").danger();
                        }
                    }
                });
                if let McpServerStatus::Error(err) = mcp_status {
                    let rect = ui
                        .text(err)
                        .text_sm()
                        .text_color(t.danger)
                        .w_fill()
                        .selectable()
                        .response()
                        .rect();
                    #[cfg(test)]
                    {
                        self.last_mcp_error_rect = Some(rect);
                    }
                    #[cfg(not(test))]
                    let _ = rect;
                } else {
                    #[cfg(test)]
                    {
                        self.last_mcp_error_rect = None;
                    }
                }
            });
            ui.separator();
            ui.row()
                .w_fill()
                .py(8)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text("本机端口（127.0.0.1）");
                        ui.text("Streamable HTTP 端点为 http://127.0.0.1:<端口>/mcp")
                            .text_sm()
                            .muted();
                    });
                    let port_res = ui
                        .text_input(&mut self.edit_mcp_port)
                        .aria_label("MCP 监听端口")
                        .mono()
                        .w(88)
                        .small()
                        .response();
                    if port_res.changed() {
                        self.mcp_port_dirty = true;
                    }
                    if motion::animated_action(ui, "mcp-apply-port", false, reduced_motion, |ui| {
                        ui.button("应用")
                            .small()
                            .outline()
                            .disabled(!self.mcp_port_dirty || parsed_port.is_none())
                            .response()
                    })
                    .clicked()
                    {
                        apply_port = true;
                    }
                });
            ui.separator();
            ui.column().w_fill().py(8).gap(6).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("访问令牌（Bearer Token）");
                    ui.spacer();
                    if ui
                        .button(if self.show_mcp_token {
                            "隐藏"
                        } else {
                            "显示"
                        })
                        .small()
                        .ghost()
                        .disabled(settings.mcp.auth_token.is_empty())
                        .clicked()
                    {
                        toggle_show_token = true;
                    }
                    if motion::animated_action(ui, "mcp-copy-token", false, reduced_motion, |ui| {
                        ui.button("复制")
                            .icon(IconName::Copy)
                            .small()
                            .outline()
                            .disabled(settings.mcp.auth_token.is_empty())
                            .response()
                    })
                    .clicked()
                    {
                        copy_token = true;
                    }
                    if motion::animated_action(ui, "mcp-regen-token", false, reduced_motion, |ui| {
                        ui.button("重置令牌")
                            .icon(IconName::Refresh)
                            .small()
                            .outline()
                            .response()
                    })
                    .clicked()
                    {
                        regen_token = true;
                    }
                });
                let shown_token = if settings.mcp.auth_token.is_empty() {
                    "首次开启 MCP 服务时自动生成".to_owned()
                } else if self.show_mcp_token {
                    settings.mcp.auth_token.clone()
                } else {
                    let prefix: String = settings.mcp.auth_token.chars().take(8).collect();
                    format!("{prefix}••••••••••••••••••••••••••••••••")
                };
                ui.text(shown_token).text_sm().mono().muted().truncate();
            });
        });

        settings_group(ui, |ui| {
            setting_row(
                ui,
                "允许 AI 标记已读 / 星标",
                "关闭时 MCP 仅允许检索阅读与创建本地草稿，禁止修改邮件状态",
                |ui| {
                    ui.segmented(&mut next.mcp.allow_modify_flags)
                        .small()
                        .aria_label("允许 AI 修改邮件标记")
                        .children(|g| {
                            g.item(false, "禁止");
                            g.item(true, "允许");
                        });
                },
            );
            ui.separator();
            ui.column().w_fill().py(8).gap(6).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("授权访问的邮箱账户").font_medium();
                    ui.spacer();
                    if !accounts.is_empty() {
                        if ui.button("全选").small().ghost().clicked() {
                            select_all_accounts = true;
                        }
                        if ui.button("清空").small().ghost().clicked() {
                            clear_all_accounts = true;
                        }
                    }
                });
                if accounts.is_empty() {
                    ui.text("尚未添加邮箱账户。").text_sm().muted();
                } else {
                    for acc in accounts {
                        let mut allowed = next.mcp.allowed_account_ids.contains(&acc.id);
                        let prev = allowed;
                        ui.key(("mcp-acc", acc.id), |ui| {
                            ui.checkbox(&mut allowed, acc.title_label());
                        });
                        if allowed != prev {
                            if allowed {
                                if !next.mcp.allowed_account_ids.contains(&acc.id) {
                                    next.mcp.allowed_account_ids.push(acc.id);
                                }
                            } else {
                                next.mcp.allowed_account_ids.retain(|&id| id != acc.id);
                            }
                        }
                    }
                }
            });
        });

        settings_group(ui, |ui| {
            ui.column().w_fill().py(8).gap(8).children(|ui| {
                ui.text("客户端快速接入（Claude Code / Cursor / Antigravity）")
                    .font_medium();
                ui.text("复制配置片段后粘贴到 AI 工具的 mcpServers 配置中即可使用。")
                    .text_sm()
                    .muted();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if motion::animated_action(
                        ui,
                        "mcp-copy-http-cfg",
                        false,
                        reduced_motion,
                        |ui| {
                            ui.button("复制 HTTP 配置")
                                .icon(IconName::Copy)
                                .small()
                                .primary()
                                .disabled(settings.mcp.auth_token.is_empty())
                                .response()
                        },
                    )
                    .clicked()
                    {
                        copy_http_cfg = true;
                    }
                    if motion::animated_action(
                        ui,
                        "mcp-copy-stdio-cfg",
                        false,
                        reduced_motion,
                        |ui| {
                            ui.button("复制 Stdio 配置 (--mcp)")
                                .icon(IconName::Copy)
                                .small()
                                .outline()
                                .response()
                        },
                    )
                    .clicked()
                    {
                        copy_stdio_cfg = true;
                    }
                });
            });
        });

        if toggle_show_token {
            self.show_mcp_token = !self.show_mcp_token;
        }
        if copy_token && !settings.mcp.auth_token.is_empty() {
            ui.copy_text(&settings.mcp.auth_token);
            ui.toast("已复制 MCP Bearer Token").success();
        }
        if copy_http_cfg {
            let cfg = serde_json::json!({
                "mcpServers": {
                    "mini-mail": {
                        "url": format!("http://127.0.0.1:{}/mcp", settings.mcp.port),
                        "headers": {
                            "Authorization": format!("Bearer {}", settings.mcp.auth_token)
                        }
                    }
                }
            });
            if let Ok(s) = serde_json::to_string_pretty(&cfg) {
                ui.copy_text(&s);
                ui.toast("已复制 Streamable HTTP MCP 配置").success();
            }
        }
        if copy_stdio_cfg {
            let exe = std::env::current_exe()
                .ok()
                .and_then(|p| p.to_str().map(str::to_owned))
                .unwrap_or_else(|| "mini-mail".to_owned());
            let cfg = serde_json::json!({
                "mcpServers": {
                    "mini-mail": {
                        "command": exe,
                        "args": ["--mcp"]
                    }
                }
            });
            if let Ok(s) = serde_json::to_string_pretty(&cfg) {
                ui.copy_text(&s);
                ui.toast("已复制 Stdio (--mcp) 配置").success();
            }
        }

        if next.mcp.enabled && next.mcp.auth_token.is_empty() {
            next.mcp.auth_token = generate_mcp_token();
        }
        if regen_token {
            next.mcp.auth_token = generate_mcp_token();
            self.show_mcp_token = true;
        }
        if apply_port && let Some(p) = parsed_port {
            next.mcp.port = p;
            self.mcp_port_dirty = false;
        }
        if select_all_accounts {
            next.mcp.allowed_account_ids = accounts.iter().map(|a| a.id).collect();
        }
        if clear_all_accounts {
            next.mcp.allowed_account_ids.clear();
        }

        if next != *settings {
            *action = SettingsAction::UpdateSettings(next);
        }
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
                        .text_color(danger)
                        .w_fill();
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
            ui.column()
                .w_fill()
                .px(12)
                .py(10)
                .gap(4)
                .rounded_md()
                .bg(t.danger.alpha(0.10))
                .border(1, t.danger.alpha(0.45))
                .children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::Error).text_color(t.danger);
                        ui.text("检查更新失败")
                            .text_sm()
                            .font_medium()
                            .text_color(t.danger);
                    });
                    ui.text(err)
                        .text_sm()
                        .text_color(t.danger)
                        .w_fill()
                        .selectable();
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
        ("Ctrl + N", "新建邮件 / 在日历视图中新建日程"),
        ("Ctrl + 1 / Ctrl + 2", "在「邮件」与「日历」工作区之间切换"),
        (
            "T / ← / →（日历）",
            "日历视图回到今天 / 切换上一周期与下一周期",
        ),
        (
            "1 / 2 / 3 / 4（日历）",
            "日历视图切换月 / 周 / 日 / 日程列表",
        ),
        ("Ctrl + \\", "折叠 / 展开左侧导航栏"),
        ("F5", "立即收取全部账户新邮件"),
        (
            "Ctrl + F",
            "聚焦搜索框（支持正文、收件人、附件名与筛选语法）",
        ),
        ("Ctrl + Shift + H", "在当前邮件正文内查找"),
        ("Ctrl + C", "复制 HTML 正文中划词选中的文本"),
        ("Ctrl + ,", "打开应用设置"),
        ("↑ / ↓ / Home / End", "在邮件列表中上下切换或跳至首尾"),
        ("Alt + ↑ / Alt + ↓", "全局切换上一封 / 下一封邮件"),
        ("PageUp / PageDown", "在阅读区上下翻页浏览正文"),
        ("Ctrl + R", "回复当前选中的邮件"),
        ("Ctrl + Shift + R", "全部回复当前选中的邮件"),
        ("Ctrl + Shift + F", "转发当前选中的邮件"),
        ("Ctrl + E", "归档当前选中的邮件"),
        ("Ctrl + Shift + S", "为当前邮件加星标 / 取消星标"),
        ("Ctrl + U", "切换当前邮件已读 / 未读状态"),
        ("Ctrl + L", "切换当前邮件的 HTML 视图 / 纯文本视图"),
        (
            "Ctrl + = / - / 0",
            "放大、缩小或重置正文阅读缩放（也支持 Ctrl + 滚轮）",
        ),
        (
            "Delete",
            "删除当前选中的邮件（首次移入已删除，再次彻底删除）",
        ),
        ("Ctrl + Z", "撤销最近一次移动、删除或撤回缓冲中的发信"),
        (
            "Ctrl + B / I / K（写信）",
            "Markdown 加粗 / 斜体 / 插入链接",
        ),
        (
            "Ctrl + V（写信）",
            "在 Markdown 正文中直接粘贴剪贴板截图为内嵌图",
        ),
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

/// 设置弹窗顶部分类横向穿梭导航栏：高度与 `theme.control_height` 严格一致，
/// 切换分类时背景浮卡与底部强调微条按 `motion::glide()`（240ms 强 `ease-in-out`）平滑穿梭，
/// 减弱动效下回退为 160ms 柔和底色/文字色淡入淡出。
fn settings_tab_bar(ui: &mut Ui<'_>, current: &mut SettingsTab, reduced_motion: bool) {
    const TABS: [(SettingsTab, &str); 6] = [
        (SettingsTab::General, "常规"),
        (SettingsTab::Reading, "阅读与隐私"),
        (SettingsTab::Accounts, "账户与签名"),
        (SettingsTab::Mcp, "MCP 服务"),
        (SettingsTab::Shortcuts, "快捷键"),
        (SettingsTab::About, "关于"),
    ];
    let t = ui.theme();
    let inset = 3.0;
    let bar_h = t.control_height;
    let pill_h = (bar_h - inset * 2.0).max(20.0);
    let prev_tab = *current;
    let mut next_tab = prev_tab;
    let prev_slots = ui.local("settings-tab-slots", || [(0.0f32, 0.0f32); TABS.len()]);
    let shuttle_ready = !reduced_motion && prev_slots.iter().all(|&(_, w)| w > 0.0);
    let mut rects = [cpui::Rect::default(); TABS.len()];

    let mut btn_th = t;
    btn_th.control_height_sm = pill_h;
    let active_card_bg = if t.is_dark() {
        t.surface.mix(t.foreground, 0.07)
    } else {
        t.surface
    };

    ui.with_theme(btn_th, |ui| {
        ui.stack()
            .h(bar_h)
            .p(inset)
            .rounded(t.radius)
            .bg(t.muted)
            .children(|ui| {
                ui.key("tab-pill", |ui| {
                    if shuttle_ready {
                        let cur_slot = prev_slots[prev_tab.index()];
                        let (pill_x, pill_w) = motion::glide_span(
                            ui,
                            "settings-tab-pill",
                            (prev_tab, cur_slot.0, cur_slot.1),
                            prev_tab,
                            cur_slot.0,
                            cur_slot.1,
                            motion::glide(),
                            reduced_motion,
                        );
                        let bar_w = (pill_w - 18.0).clamp(14.0, 36.0);
                        ui.stack()
                            .absolute()
                            .left(pill_x + inset)
                            .top(inset)
                            .w(pill_w)
                            .h(pill_h)
                            .rounded((t.radius - 2.0).max(4.0))
                            .bg(active_card_bg)
                            .border(1, t.border.alpha(if t.is_dark() { 0.65 } else { 0.85 }))
                            .shadow(4, 1, t.shadow)
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .h_fill()
                                    .items_end()
                                    .justify_center()
                                    .pb(1)
                                    .children(|ui| {
                                        ui.row()
                                            .w(bar_w)
                                            .h(2)
                                            .rounded(1)
                                            .bg(t.accent.alpha(0.85))
                                            .children(|_| {});
                                    });
                            });
                    }
                });

                ui.key("tab-btns", |ui| {
                    ui.row().h(pill_h).gap(2).items_center().children(|ui| {
                        for (i, (tab, label)) in TABS.into_iter().enumerate() {
                            let active = prev_tab == tab;
                            let sel = ui.animate_with(
                                ("settings-tab-sel", i),
                                if active { 1.0 } else { 0.0 },
                                motion::fast(),
                            );
                            let resp = if shuttle_ready {
                                let mut item_th = ui.theme();
                                item_th.foreground = t.muted_foreground.mix(t.foreground, sel);
                                item_th.muted = if active {
                                    t.background.alpha(0.0)
                                } else {
                                    t.foreground.alpha(if t.is_dark() { 0.06 } else { 0.05 })
                                };
                                ui.with_theme(item_th, |ui| {
                                    ui.button(label).small().ghost().response()
                                })
                            } else if sel > 0.01 {
                                let mut act_th = ui.theme();
                                act_th.secondary = t.muted.mix(active_card_bg, sel);
                                act_th.secondary_foreground =
                                    t.muted_foreground.mix(t.foreground, sel);
                                ui.with_theme(act_th, |ui| ui.button(label).small().response())
                            } else {
                                let mut item_th = ui.theme();
                                item_th.foreground = t.muted_foreground;
                                item_th.muted =
                                    t.foreground.alpha(if t.is_dark() { 0.06 } else { 0.05 });
                                ui.with_theme(item_th, |ui| {
                                    ui.button(label).small().ghost().response()
                                })
                            };
                            rects[i] = resp.rect();
                            if resp.clicked() {
                                next_tab = tab;
                            }
                        }
                    });
                });
            });
    });

    if rects.iter().all(|r| r.w > 0.0) {
        let origin_x = rects[0].x;
        let mut slots = [(0.0f32, 0.0f32); TABS.len()];
        for i in 0..TABS.len() {
            slots[i] = (rects[i].x - origin_x, rects[i].w);
        }
        let need_init = !reduced_motion && !shuttle_ready;
        ui.local_mut(
            "settings-tab-slots",
            || [(0.0f32, 0.0f32); TABS.len()],
            |s| *s = slots,
        );
        if need_init {
            ui.request_repaint();
        }
    }
    *current = next_tab;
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

/// 经服务器收发的账户：登录名与 IMAP / SMTP 只读显示，并注明经哪台服务器收发。
fn relay_server_fields(ui: &mut Ui<'_>, acc: &Account, server_name: &str) {
    let t = ui.theme();
    let mut login = acc.login.clone();
    let mut imap = format!(
        "{}:{}（{}）",
        acc.imap.host,
        acc.imap.port,
        security_text(acc.imap.security)
    );
    let mut smtp = format!(
        "{}:{}（{}）",
        acc.smtp.host,
        acc.smtp.port,
        security_text(acc.smtp.security)
    );
    settings_group(ui, |ui| {
        ui.column().w_fill().py(8).gap(8).children(|ui| {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.icon(IconName::Server).text_color(t.accent);
                ui.text(format!("经服务器 {server_name} 收发"))
                    .text_sm()
                    .font_semibold()
                    .truncate();
                ui.spacer();
                ui.badge("只读");
            });
            ui.text("收信、发信都由这台邮件服务器完成。下面是服务器上这个邮箱的设置，只能在服务器上修改。")
                .text_sm()
                .muted()
                .w_fill();
            ui.form().children(|ui| {
                ui.field("登录用户名").children(|ui| {
                    ui.text_input(&mut login)
                        .read_only()
                        .aria_label("登录用户名（只读）")
                        .w_fill();
                });
                ui.field("IMAP 收信服务器").children(|ui| {
                    ui.text_input(&mut imap)
                        .read_only()
                        .aria_label("IMAP 收信服务器（只读）")
                        .w_fill();
                });
                ui.field("SMTP 发信服务器").children(|ui| {
                    ui.text_input(&mut smtp)
                        .read_only()
                        .aria_label("SMTP 发信服务器（只读）")
                        .w_fill();
                });
            });
        });
    });
}

fn security_text(security: Security) -> &'static str {
    match security {
        Security::Tls => "SSL/TLS",
        Security::StartTls => "STARTTLS",
        Security::None => "不加密",
    }
}

/// 服务器状态徽标：按名下账户同步状态汇总的颜色。
fn health_badge(ui: &mut Ui<'_>, health: &ServerHealth) {
    let badge = ui.badge(health.label());
    match health {
        ServerHealth::Connected => {
            badge.success();
        }
        ServerHealth::Syncing => {
            badge.primary();
        }
        ServerHealth::NeedsRepair(_) => {
            badge.warning();
        }
        ServerHealth::Error(_) => {
            badge.danger();
        }
        ServerHealth::NoAccounts | ServerHealth::Idle => {}
    }
}

/// 一条设置项：左侧标题 + 一行说明，右侧控件。
fn setting_row(ui: &mut Ui<'_>, title: &str, hint: &str, control: impl FnOnce(&mut Ui<'_>)) {
    ui.row()
        .w_fill()
        .py(8)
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

fn parse_port(raw: &str) -> Option<u16> {
    let port: u16 = raw.trim().parse().ok()?;
    (port > 0).then_some(port)
}

fn auth_badge_label(auth: AuthMethod) -> &'static str {
    match auth {
        AuthMethod::Password => "密码 / 授权码",
        AuthMethod::OAuth2(OAuthProvider::Google) => "OAuth2 · Google",
        AuthMethod::OAuth2(OAuthProvider::Microsoft) => "OAuth2 · Microsoft",
    }
}

/// 计算设置弹窗在当前窗口与主题下的统一分页内容高度。
///
/// 优先采用能完整容纳默认「常规」页的目标高度；当主窗口较矮（例如接近最小高度 520px）时，
/// 按弹窗自身上下留白与标题/分页栏/底部栏高度自动收敛，保证 5 个分页始终等高且不触发外层弹窗滚动。
fn tab_body_height(window_height: f32, theme: &Theme) -> f32 {
    let title_h = ((theme.font_size + theme.font_size_heading) * 0.5) * 1.4;
    let chrome_h = 32.0
        + 2.0
        + theme.spacing * 7.0
        + title_h
        + theme.control_height * 2.0
        + 14.0 * 3.0
        + 1.0
        + 12.0;
    let target = (TAB_BODY_TARGET_H * theme.text_scale.max(1.0)).round();
    let max_body = (window_height - chrome_h).max(TAB_BODY_MIN_H);
    target.min(max_body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen};
    use mail_core::model::{AccountSource, Security, ServerConfig};

    struct TestHarness {
        dialog: SettingsDialog,
        settings: AppSettings,
        trusted_senders: Vec<String>,
        accounts: Vec<Account>,
        updater: UpdaterService,
        mcp_status: McpServerStatus,
        opened: bool,
    }

    impl App for TestHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if !self.opened {
                self.opened = true;
                let tab = self.dialog.tab;
                self.dialog.open(ui, &self.accounts, &self.settings);
                self.dialog.tab = tab;
            }
            self.dialog.show(
                ui,
                &self.settings,
                false,
                &self.trusted_senders,
                &self.accounts,
                &[],
                &self.updater,
                &self.mcp_status,
                true,
                true,
            );
        }
    }

    fn sample_accounts() -> Vec<Account> {
        let server = |host: &str, port: u16| ServerConfig {
            host: host.to_owned(),
            port,
            security: Security::Tls,
        };
        vec![
            Account {
                id: 1,
                display_name: "李雷".into(),
                email: "lilei@qq.com".into(),
                login: "lilei@qq.com".into(),
                imap: server("imap.qq.com", 993),
                smtp: server("smtp.qq.com", 465),
                auth: AuthMethod::Password,
                signature: "-- \n李雷".into(),
                note: "工作邮箱".into(),
                group_id: None,
                sort_order: 0,
                source: AccountSource::Direct,
            },
            Account {
                id: 2,
                display_name: "Li Lei".into(),
                email: "lilei.dev@gmail.com".into(),
                login: "lilei.dev@gmail.com".into(),
                imap: server("imap.gmail.com", 993),
                smtp: server("smtp.gmail.com", 465),
                auth: AuthMethod::OAuth2(OAuthProvider::Google),
                signature: String::new(),
                note: String::new(),
                group_id: None,
                sort_order: 0,
                source: AccountSource::Direct,
            },
        ]
    }

    fn sample_newer_release() -> ReleaseInfo {
        ReleaseInfo {
            version: "v99.0.0".into(),
            body: "## 更新内容\n- 修复多项问题\n- 改进阅读区性能\n- 优化设置弹窗布局\n- 补齐快捷键说明\n- 支持更多平台安装包"
                .into(),
            url: "https://github.com/example/mini-mail/releases/tag/v99.0.0".into(),
            published_at: "2026-12-13T10:00:00Z".into(),
            prerelease: false,
            assets: vec![],
        }
    }

    fn step_frames(
        ctx: &mut Context,
        target: &mut Offscreen,
        harness: &mut TestHarness,
    ) -> LayoutMetrics {
        for _ in 0..3 {
            ctx.frame(target, harness);
        }
        harness
            .dialog
            .last_layout
            .expect("应已产出设置弹窗布局信息")
    }

    fn assert_same_geometry(label: &str, actual: LayoutMetrics, expected: LayoutMetrics) {
        assert!(
            (actual.content.y - expected.content.y).abs() < 1e-3,
            "{label}: 弹窗顶部位置跳动 ({} vs {})",
            actual.content.y,
            expected.content.y
        );
        assert!(
            (actual.content.h - expected.content.h).abs() < 1e-3,
            "{label}: 弹窗总高度不一致 ({} vs {})",
            actual.content.h,
            expected.content.h
        );
        assert!(
            (actual.done_button.y - expected.done_button.y).abs() < 1e-3,
            "{label}: 底部完成按钮位置跳动 ({} vs {})",
            actual.done_button.y,
            expected.done_button.y
        );
        let actual_vp = actual.scroll.expect("应存在内容滚动区").viewport;
        let expected_vp = expected.scroll.expect("应存在内容滚动区").viewport;
        assert!(
            (actual_vp - expected_vp).abs() < 1e-3,
            "{label}: 分页内容视口高度不一致 ({actual_vp} vs {expected_vp})"
        );
    }

    #[test]
    fn all_settings_tabs_keep_exact_height_when_switching() {
        let tabs = [
            SettingsTab::General,
            SettingsTab::Reading,
            SettingsTab::Accounts,
            SettingsTab::Mcp,
            SettingsTab::Shortcuts,
            SettingsTab::About,
        ];
        let instant = |t: Theme| Theme { motion: 0.0, ..t };
        let scenarios = [
            ("default-window", (1240.0, 780.0), instant(Theme::light())),
            ("min-window", (860.0, 520.0), instant(Theme::light())),
            (
                "large-text-scale",
                (1240.0, 780.0),
                instant(Theme::light().with_text_scale(1.25)),
            ),
        ];

        for (name, size, theme) in scenarios {
            let mut harness = TestHarness {
                dialog: SettingsDialog::default(),
                settings: AppSettings::default(),
                trusted_senders: vec![],
                accounts: sample_accounts(),
                updater: UpdaterService::new(),
                mcp_status: McpServerStatus::Stopped,
                opened: false,
            };
            let mut target = Offscreen::new(size.0, size.1, 1.0).expect("创建离屏目标失败");
            let mut ctx = Context::new(theme);

            let baseline = step_frames(&mut ctx, &mut target, &mut harness);

            // 默认尺寸与标准字号下，「常规」页应完整显示而不出现滚动条。
            if name == "default-window" {
                let general_scroll = baseline.scroll.expect("常规页应有滚动区度量");
                assert_eq!(
                    general_scroll.max_offset(),
                    0.0,
                    "默认窗口下「常规」页不应溢出滚动：viewport={}, extent={}",
                    general_scroll.viewport,
                    general_scroll.extent
                );
            }

            // 弹窗主体（含完成按钮）应完整留在窗口上下边距之内，避免触发外层弹窗滚动。
            assert!(
                baseline.content.y > 16.0 && baseline.done_button.bottom() < size.1 - 16.0,
                "{name}: 弹窗超出窗口可视范围：content={:?}, done={:?}, window={size:?}",
                baseline.content,
                baseline.done_button
            );

            // 在同一个已打开的设置弹窗内依次切换全部 5 个分页，校验坐标和高度完全一致。
            for tab in tabs {
                harness.dialog.tab = tab;
                let m = step_frames(&mut ctx, &mut target, &mut harness);
                assert_same_geometry(&format!("{name}/{tab:?}"), m, baseline);
            }

            // 校验动态内容变化：空账户 / 单账户 / 大量信任发件人 / 关于页展示新版本卡片。
            harness.dialog.tab = SettingsTab::Accounts;
            harness.accounts.clear();
            let empty_acc = step_frames(&mut ctx, &mut target, &mut harness);
            assert_same_geometry(&format!("{name}/Accounts-empty"), empty_acc, baseline);

            harness.accounts = vec![sample_accounts().remove(0)];
            let one_acc = step_frames(&mut ctx, &mut target, &mut harness);
            assert_same_geometry(&format!("{name}/Accounts-one"), one_acc, baseline);

            harness.accounts = sample_accounts();
            harness.dialog.tab = SettingsTab::Reading;
            harness.trusted_senders = (0..15).map(|i| format!("sender{i}@example.com")).collect();
            let many_senders = step_frames(&mut ctx, &mut target, &mut harness);
            assert_same_geometry(&format!("{name}/Reading-many"), many_senders, baseline);

            harness.dialog.tab = SettingsTab::About;
            harness
                .updater
                .mark_launch_failed(sample_newer_release(), "测试错误提示".into());
            let about_update = step_frames(&mut ctx, &mut target, &mut harness);
            assert_same_geometry(&format!("{name}/About-update"), about_update, baseline);
        }
    }

    #[test]
    fn tab_body_height_scales_and_clamps_for_short_windows() {
        let theme = Theme::light();
        assert_eq!(tab_body_height(780.0, &theme), TAB_BODY_TARGET_H);
        let short = tab_body_height(520.0, &theme);
        assert!(short < TAB_BODY_TARGET_H);
        assert!(short >= TAB_BODY_MIN_H);
        assert_eq!(tab_body_height(200.0, &theme), TAB_BODY_MIN_H);
    }

    #[test]
    fn account_server_validation_and_dirty_guard_prevent_silent_discard() {
        let accounts = sample_accounts();
        let mut dialog = SettingsDialog::default();
        dialog.sync_selected_account(&accounts, true);

        // 修改服务器配置并校验结果。
        dialog.edit_imap_host = "imap.custom.example".into();
        dialog.edit_imap_port = "1993".into();
        dialog.edit_imap_security = Security::StartTls;
        dialog.edit_smtp_port = "587".into();
        dialog.profile_dirty = true;

        let (updated, server_changed) = dialog.build_updated_account(&accounts[0]).unwrap();
        assert!(server_changed);
        assert_eq!(updated.imap.host, "imap.custom.example");
        assert_eq!(updated.imap.port, 1993);
        assert_eq!(updated.imap.security, Security::StartTls);
        assert_eq!(updated.smtp.port, 587);

        // 非法端口与空主机名应被拦截。
        dialog.edit_imap_port = "0".into();
        assert!(dialog.build_updated_account(&accounts[0]).is_err());
        dialog.edit_imap_port = "993".into();
        dialog.edit_smtp_host = "   ".into();
        assert!(dialog.build_updated_account(&accounts[0]).is_err());
    }

    #[test]
    fn mcp_start_error_wraps_without_truncation_or_overflow() {
        let mut harness = TestHarness {
            dialog: SettingsDialog::default(),
            settings: AppSettings::default(),
            trusted_senders: vec![],
            accounts: sample_accounts(),
            updater: UpdaterService::new(),
            mcp_status: McpServerStatus::Error(
                "绑定 127.0.0.1:49152 失败：Only one usage of each socket address (protocol/network address/port) is normally permitted. (os error 10048) — 请在下方更换空闲端口后重新应用".into(),
            ),
            opened: false,
        };
        harness.dialog.set_tab_for_test(SettingsTab::Mcp);
        let mut target = Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏目标失败");
        let mut ctx = Context::new(Theme::light());

        let layout = step_frames(&mut ctx, &mut target, &mut harness);
        let err_rect = harness
            .dialog
            .last_mcp_error_rect
            .expect("MCP 启动失败时应渲染完整错误文本");
        assert!(
            err_rect.w > 0.0 && err_rect.right() <= layout.content.right() + 1.0,
            "MCP 错误文本不应超出设置弹窗右边界：err={err_rect:?}, content={:?}",
            layout.content
        );
        assert!(
            err_rect.h >= 34.0,
            "较长的 MCP 启动错误应自动折为多行展示而非单行截断：{err_rect:?}"
        );
    }
}
