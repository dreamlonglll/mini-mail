//! 添加账户向导：服务商预设（QQ / 163 / 126 / Gmail / Outlook / 自定义）、凭据配置与异步连接测试。
//!
//! 动效与交互遵循 `motion` 令牌：
//! - 弹窗使用自定义模态遮罩层（居中柔和淡入 + 8px 上浮），点击遮罩（mask）不会关闭，
//!   避免填写配置或浏览器授权途中误触丢失输入；关闭后立即卸载不吞点击。
//! - 支持「取消」按钮与 Esc 键关闭，并在打开期间锁定 Tab 焦点循环与屏蔽底层快捷键。
//! - 步骤切换带方向感知平移（前进右入、后退左入，200ms `EASE_DRAWER`，减弱动效仅 150ms 淡入）。
//! - 单容器入场：步骤内表单字段不逐个 stagger，不拖慢填写。
//! - 测试连接在后台线程异步执行，测试中随时可点「上一步」或「取消」中断。
//! - 第一步还可以选「连接邮件服务器」，改走经 mail-server 收发的流程（配对 → 选择账户），见 [`relay`]。

mod relay;

pub use relay::RelayRequest;

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use cpui::accesskit::Role;
use cpui::{IconName, Key, Place, Rect, Response, Ui, Widget};
use mail_core::model::{Account, AccountSource, AuthMethod, OAuthProvider, Security, ServerConfig};
use mail_core::oauth::{
    OAuthCancel, OAuthConfig, OAuthToken, authorize_loopback_blocking, cancel_pair,
};
use mail_core::preset::{
    PRESETS, ProviderId, ProviderPreset, SecretApplyGuide, detect_preset_by_email,
    normalize_secret_for_provider, preset_by_id,
};
use mail_core::probe::{ProbeConfig, ProbeReport, probe_account_blocking};
use mail_core::vault::Credential;
use zeroize::Zeroize;

use crate::{motion, platform};

/// 与 CPUI 原生 Dialog 对齐的几何令牌（基准字号 14px）。
const DIALOG_WIDTH: f32 = 512.0;
const DIALOG_MARGIN: f32 = 16.0;
const DIALOG_RISE: f32 = 8.0;

/// 向导提交后交回给主应用的账户与加密凭据。
pub struct WizardSubmission {
    pub account: Account,
    pub credential: Credential,
}

/// 添加账户向导本帧产出的动作，由主应用统一执行。
pub enum WizardAction {
    None,
    Submit(Box<WizardSubmission>),
    OpenUrl(String),
    /// 经邮件服务器收发的流程要在后台执行的请求（配对、列出账户、添加账户）。
    Relay(RelayRequest),
}

/// 向导走哪条流程：直连邮箱（选服务商 → 凭据 → 验证），或经邮件服务器（配对 → 选择账户）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WizardFlow {
    Direct,
    Relay,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WizardAuthMode {
    OAuth2,
    Password,
}

enum OAuthFlowState {
    Idle,
    Running {
        rx: Receiver<Result<OAuthToken, String>>,
        cancel: Option<OAuthCancel>,
    },
    Done(OAuthToken),
}

enum ProbeState {
    Idle,
    Running { rx: Receiver<ProbeReport> },
    Done(ProbeReport),
}

pub struct AccountWizard {
    open: bool,
    /// 每次打开单调递增，驱动模态入场淡入/上浮过渡。
    open_seq: u64,
    step: usize,
    /// +1 前进，-1 后退，用于决定步骤内容的水平入场方向。
    direction: i8,
    provider: ProviderId,
    auth_mode: WizardAuthMode,
    display_name: String,
    email: String,
    login: String,
    login_edited: bool,
    secret: String,
    oauth_client_id: String,
    oauth_client_secret: String,
    oauth_state: OAuthFlowState,
    oauth_seq: u64,
    imap_host: String,
    imap_port: String,
    imap_security: Security,
    smtp_host: String,
    smtp_port: String,
    smtp_security: Security,
    advanced_open: bool,
    /// 当前服务商是否已点击「前往浏览器申请」，用于展示贴心回填提示。
    guide_opened: bool,
    #[cfg(test)]
    last_guide_open_rect: Option<Rect>,
    #[cfg(test)]
    last_probe_detail_rects: Vec<Rect>,
    error: Option<String>,
    probe: ProbeState,
    /// 供连接测试结果面板入场过渡使用。
    probe_seq: u64,
    flow: WizardFlow,
    relay: relay::RelayFlow,
}

impl Default for AccountWizard {
    fn default() -> Self {
        let mut wizard = AccountWizard {
            open: false,
            open_seq: 0,
            step: 0,
            direction: 1,
            provider: ProviderId::Qq,
            auth_mode: WizardAuthMode::Password,
            display_name: String::new(),
            email: String::new(),
            login: String::new(),
            login_edited: false,
            secret: String::new(),
            oauth_client_id: String::new(),
            oauth_client_secret: String::new(),
            oauth_state: OAuthFlowState::Idle,
            oauth_seq: 0,
            imap_host: String::new(),
            imap_port: String::new(),
            imap_security: Security::Tls,
            smtp_host: String::new(),
            smtp_port: String::new(),
            smtp_security: Security::Tls,
            advanced_open: false,
            guide_opened: false,
            #[cfg(test)]
            last_guide_open_rect: None,
            #[cfg(test)]
            last_probe_detail_rects: Vec::new(),
            error: None,
            probe: ProbeState::Idle,
            probe_seq: 0,
            flow: WizardFlow::Direct,
            relay: relay::RelayFlow::default(),
        };
        wizard.apply_preset(ProviderId::Qq);
        wizard
    }
}

impl Drop for AccountWizard {
    fn drop(&mut self) {
        self.cancel_oauth();
        clear_secret(&mut self.secret);
        clear_secret(&mut self.oauth_client_secret);
        if let OAuthFlowState::Done(tok) = &mut self.oauth_state {
            tok.access_token.zeroize();
            tok.refresh_token.zeroize();
        }
    }
}

impl AccountWizard {
    /// 弹窗当前是否打开。
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// 重置向导状态（并清空内存中的明文密码）后打开弹窗。
    pub fn open(&mut self, ui: &mut Ui<'_>) {
        let next_seq = self.open_seq.wrapping_add(1);
        self.reset();
        self.open_seq = next_seq;
        self.open = true;
        ui.clear_focus();
    }

    pub fn reset(&mut self) {
        let open_seq = self.open_seq;
        self.cancel_oauth();
        clear_secret(&mut self.secret);
        clear_secret(&mut self.oauth_client_secret);
        if let OAuthFlowState::Done(tok) = &mut self.oauth_state {
            tok.access_token.zeroize();
            tok.refresh_token.zeroize();
        }
        *self = AccountWizard::default();
        self.open_seq = open_seq;
    }

    /// 渲染弹窗；返回本帧需主应用处理的动作（提交账户或打开内置申请页）。
    pub fn show(&mut self, ui: &mut Ui<'_>, reduced_motion: bool) -> WizardAction {
        if !self.open {
            return WizardAction::None;
        }

        self.poll_oauth();
        self.poll_probe();

        let mut action = match self.relay.queued.take() {
            Some(request) => WizardAction::Relay(request),
            None => WizardAction::None,
        };
        let mut close = false;
        let mut focus = FocusRing::default();
        let relay_flow = self.flow == WizardFlow::Relay;
        let (heading, step_labels, step_index): (&str, &[&str], usize) = if relay_flow {
            (
                self.relay.heading(),
                &["配对服务器", "选择账户"],
                self.relay.step,
            )
        } else {
            (
                "添加邮箱账户",
                &["选择服务商", "账号与凭据", "验证并完成"],
                self.step,
            )
        };
        // 两条流程的步骤编号分开，切换流程时也有方向感知的入场过渡。
        let step_key = if relay_flow {
            10 + self.relay.step
        } else {
            self.step
        };

        let shown = motion::enter_on_change(
            ui,
            "wizard-modal-enter",
            self.open_seq,
            0.0,
            motion::standard(),
            reduced_motion,
        );
        let theme = ui.theme();
        let (window_w, window_h) = ui.window_size();
        let base_w = if (theme.font_size - 14.0).abs() > 0.01 {
            (DIALOG_WIDTH * theme.font_size / 14.0 / 2.0).round() * 2.0
        } else {
            DIALOG_WIDTH
        };
        let width = base_w.min(window_w - 2.0 * DIALOG_MARGIN).max(0.0);
        let max_h = (window_h - 2.0 * DIALOG_MARGIN - 2.0).max(0.0);
        let shadow_color = theme.shadow.alpha((theme.shadow.a * 2.5).min(1.0));
        let rise = motion::settle_offset(DIALOG_RISE, shown, reduced_motion);

        // 全屏半透明遮罩拦截底层指针与滚轮输入，但点击遮罩本身不关闭向导弹窗。
        ui.overlay(Place::Fill)
            .bg(theme.scrim)
            .opacity(shown)
            .children(|_| {});

        ui.overlay(Place::Center)
            .w(width)
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded(theme.radius_lg)
            .shadow(40, 16, shadow_color)
            .opacity(shown)
            .offset(0.0, rise)
            .children(|ui| {
                ui.scroll()
                    .w_fill()
                    .max_h(max_h)
                    .p(theme.spacing * 2.5)
                    .gap(theme.spacing * 2.0)
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .gap(theme.spacing * 0.75)
                            .children(|ui| {
                                ui.heading(heading).text_size(18.0).font_semibold();
                            });

                        ui.column().w_fill().gap(14).children(|ui| {
                            ui.steps(step_index).children(|steps| {
                                for label in step_labels {
                                    steps.item(*label);
                                }
                            });

                            // 屏内进度条滑移（33% ↔ 66% ↔ 100%）：已存在元素在屏内变形，用强 ease-in-out；减弱动效下直接落位。
                            let target_ratio = (step_index + 1) as f32 / step_labels.len() as f32;
                            let ratio = ui.animate_with(
                                "wizard-progress",
                                target_ratio,
                                if reduced_motion {
                                    cpui::Motion::new(0.0)
                                } else {
                                    motion::glide()
                                },
                            );
                            let theme = ui.theme();
                            ui.canvas(cpui::Sizing::FILL, 3).paint(|p| {
                                let (w, h) = p.size();
                                p.rounded(Rect::new(0.0, 0.0, w, h), 1.5, theme.muted);
                                p.rounded(
                                    Rect::new(0.0, 0.0, (w * ratio).max(0.0), h),
                                    1.5,
                                    theme.accent,
                                );
                            });

                            // 单容器方向感知过渡：只动步骤主体，表单内各字段一起出现。
                            let p = motion::enter_on_change(
                                ui,
                                "wizard-step",
                                step_key,
                                0.0,
                                motion::slide(),
                                reduced_motion,
                            );
                            let shift_x = motion::settle_offset(
                                16.0 * f32::from(self.direction),
                                p,
                                reduced_motion,
                            );

                            ui.column()
                                .w_fill()
                                .gap(12)
                                .opacity(p)
                                .offset(shift_x, 0.0)
                                .children(|ui| match (self.flow, self.step) {
                                    (WizardFlow::Relay, _) => self.relay_step(
                                        ui,
                                        &mut action,
                                        &mut close,
                                        &mut focus,
                                        reduced_motion,
                                    ),
                                    (WizardFlow::Direct, 0) => self.step_provider(
                                        ui,
                                        &mut close,
                                        &mut focus,
                                        reduced_motion,
                                    ),
                                    (WizardFlow::Direct, 1) => self.step_credentials(
                                        ui,
                                        &mut action,
                                        &mut close,
                                        &mut focus,
                                        reduced_motion,
                                    ),
                                    (WizardFlow::Direct, _) => self.step_verify(
                                        ui,
                                        &mut action,
                                        &mut close,
                                        &mut focus,
                                        reduced_motion,
                                    ),
                                });
                        });
                    });
            });

        focus.trap(ui);

        if !close && ui.key_pressed(Key::Escape) && ui.take_key(Key::Escape) {
            close = true;
        }

        if close {
            self.reset();
            ui.clear_focus();
        }

        action
    }

    #[cfg(test)]
    pub(crate) fn open_step_for_test(
        &mut self,
        ui: &mut Ui<'_>,
        provider: ProviderId,
        use_password_mode: bool,
        step: usize,
        guide_opened: bool,
    ) {
        self.open(ui);
        self.apply_preset(provider);
        if use_password_mode {
            self.auth_mode = WizardAuthMode::Password;
        }
        self.step = step;
        self.guide_opened = guide_opened;
    }

    #[cfg(test)]
    pub(crate) fn set_probe_report_for_test(&mut self, report: ProbeReport) {
        self.probe_seq = self.probe_seq.wrapping_add(1);
        self.probe = ProbeState::Done(report);
    }

    #[cfg(test)]
    pub(crate) fn set_custom_account_for_test(
        &mut self,
        email: &str,
        imap_host: &str,
        imap_port: &str,
        smtp_host: &str,
        smtp_port: &str,
    ) {
        self.apply_preset(ProviderId::Custom);
        self.email = email.to_owned();
        self.login = email.to_owned();
        self.imap_host = imap_host.to_owned();
        self.imap_port = imap_port.to_owned();
        self.smtp_host = smtp_host.to_owned();
        self.smtp_port = smtp_port.to_owned();
    }

    fn oauth_provider(&self) -> Option<OAuthProvider> {
        match preset_by_id(self.provider).auth {
            AuthMethod::OAuth2(p) => Some(p),
            AuthMethod::Password => None,
        }
    }

    fn is_oauth_active(&self) -> bool {
        self.oauth_provider().is_some() && self.auth_mode == WizardAuthMode::OAuth2
    }

    fn cancel_oauth(&mut self) {
        if let OAuthFlowState::Running { cancel, .. } = &mut self.oauth_state {
            if let Some(handle) = cancel.take() {
                handle.cancel();
            }
            self.oauth_state = OAuthFlowState::Idle;
        }
    }

    fn apply_preset(&mut self, id: ProviderId) {
        self.cancel_oauth();
        let preset = preset_by_id(id);
        self.provider = id;
        match preset.auth {
            AuthMethod::OAuth2(p) => {
                self.auth_mode = WizardAuthMode::OAuth2;
                self.oauth_client_id = OAuthConfig::env_client_id(p);
                clear_secret(&mut self.oauth_client_secret);
                self.oauth_client_secret = OAuthConfig::env_client_secret(p);
            }
            AuthMethod::Password => {
                self.auth_mode = WizardAuthMode::Password;
                self.oauth_client_id.clear();
                clear_secret(&mut self.oauth_client_secret);
            }
        }
        self.oauth_state = OAuthFlowState::Idle;
        self.imap_host = preset.imap_host.to_owned();
        self.imap_port = preset.imap_port.to_string();
        self.imap_security = preset.imap_security;
        self.smtp_host = preset.smtp_host.to_owned();
        self.smtp_port = preset.smtp_port.to_string();
        self.smtp_security = preset.smtp_security;
        self.advanced_open = id == ProviderId::Custom;
        self.guide_opened = false;
        self.error = None;
        self.probe = ProbeState::Idle;
    }

    fn goto(&mut self, next: usize) {
        self.direction = if next >= self.step { 1 } else { -1 };
        self.step = next;
        self.guide_opened = false;
        self.error = None;
    }

    fn normalized_secret(&self) -> String {
        normalize_secret_for_provider(self.provider, &self.secret)
    }

    fn step_provider(
        &mut self,
        ui: &mut Ui<'_>,
        close: &mut bool,
        focus: &mut FocusRing,
        reduced_motion: bool,
    ) {
        ui.text("选择你的邮箱服务商，我们将自动填好 IMAP 与 SMTP 服务器地址。")
            .text_sm()
            .muted();

        let mut picked = None;
        // 2 列 × 3 行的服务商预设卡片。
        for pair in PRESETS.chunks(2) {
            ui.row().w_fill().gap(8).children(|ui| {
                for preset in pair {
                    ui.key(preset.id, |ui| {
                        let card = ProviderCard {
                            preset,
                            selected: self.provider == preset.id,
                            reduced_motion,
                        };
                        let res = ui
                            .add(card)
                            .aria_role(Role::Button)
                            .aria_label(format!("{}，{}", preset.name, preset.subtitle));
                        if res.clicked() {
                            picked = Some(preset.id);
                        }
                    });
                }
            });
        }
        if let Some(id) = picked
            && id != self.provider
        {
            self.apply_preset(id);
        }

        let current = preset_by_id(self.provider);
        ui.alert(current.secret_hint);

        // 另一条流程：经自己部署的邮件服务器收发（不进 Tab 焦点环，与服务商卡片一致）。
        if self.relay_entry_card(ui, reduced_motion) {
            self.start_relay_flow();
            return;
        }

        ui.row().w_fill().gap(8).justify_end().children(|ui| {
            let cancel_btn = ui.button("取消").outline().response();
            focus.track(cancel_btn);
            if cancel_btn.clicked() {
                *close = true;
            }
            let next_btn = ui
                .button("下一步")
                .icon_end(IconName::ArrowRight)
                .primary()
                .response();
            focus.track(next_btn);
            if next_btn.clicked() {
                self.goto(1);
            }
        });
    }

    fn step_credentials(
        &mut self,
        ui: &mut Ui<'_>,
        action: &mut WizardAction,
        close: &mut bool,
        focus: &mut FocusRing,
        reduced_motion: bool,
    ) {
        let preset = preset_by_id(self.provider);
        let oauth_provider = self.oauth_provider();
        let prev_mode = self.auth_mode;

        // 支持 OAuth2 的服务商将认证方式切换固定在顶行，切换时开关位置不动，避免下方引导区变化导致控件跳动。
        if oauth_provider.is_some() {
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                ui.text("认证方式").text_sm().font_medium();
                ui.spacer();
                let mut r_oauth = None;
                let mut r_pwd = None;
                ui.segmented(&mut self.auth_mode)
                    .small()
                    .aria_label("选择认证方式")
                    .children(|group| {
                        r_oauth = Some(
                            group
                                .item(WizardAuthMode::OAuth2, "浏览器 OAuth2")
                                .response(),
                        );
                        r_pwd = Some(group.item(WizardAuthMode::Password, "应用密码").response());
                    });
                if let (Some(a), Some(b)) = (r_oauth, r_pwd) {
                    let stop = match self.auth_mode {
                        WizardAuthMode::OAuth2 => a,
                        WizardAuthMode::Password => b,
                    };
                    focus.track_group(stop, &[a, b]);
                }
            });
        }

        if prev_mode != self.auth_mode {
            self.cancel_oauth();
            self.guide_opened = false;
            self.error = None;
            self.probe = ProbeState::Idle;
        }

        if self.is_oauth_active() {
            #[cfg(test)]
            {
                self.last_guide_open_rect = None;
            }
            ui.alert(preset.secret_hint);
        } else if let Some(guide) = &preset.secret_guide {
            let outcome = render_secret_apply_guide(ui, guide, self.guide_opened, reduced_motion);
            #[cfg(test)]
            {
                self.last_guide_open_rect = Some(outcome.open_btn.rect());
            }
            focus.track(outcome.open_btn);
            focus.track(outcome.copy_btn);
            if outcome.open_clicked {
                self.guide_opened = true;
                self.error = None;
                *action = WizardAction::OpenUrl(guide.url.to_owned());
            } else if outcome.copy_clicked {
                ui.copy_text(guide.url);
                ui.toast("已复制申请页链接，可粘贴到浏览器中打开").success();
            }
        } else {
            #[cfg(test)]
            {
                self.last_guide_open_rect = None;
            }
            ui.alert(preset.secret_hint);
        }

        let mut email_changed = false;
        let mut login_changed = false;
        let mut start_oauth = false;
        let mut cancel_oauth = false;

        ui.form().children(|ui| {
            ui.field("邮箱地址").children(|ui| {
                let res = ui
                    .text_input(&mut self.email)
                    .placeholder(email_placeholder(self.provider))
                    .w_fill()
                    .autofocus()
                    .response();
                focus.track(res);
                email_changed = res.changed();
            });

            if self.is_oauth_active() {
                ui.field("OAuth2 Client ID").children(|ui| {
                    let res = ui
                        .text_input(&mut self.oauth_client_id)
                        .placeholder("填写桌面应用 Client ID（或通过环境变量预设）")
                        .w_fill()
                        .response();
                    focus.track(res);
                });
                let (secret_label, secret_placeholder) = match oauth_provider {
                    Some(OAuthProvider::Google) => (
                        "OAuth2 Client Secret",
                        "Google 桌面应用必填（或通过环境变量预设）",
                    ),
                    _ => (
                        "OAuth2 Client Secret（选填）",
                        "公共桌面应用可留空（或通过环境变量预设）",
                    ),
                };
                ui.field(secret_label).children(|ui| {
                    let res = ui
                        .text_input(&mut self.oauth_client_secret)
                        .placeholder(secret_placeholder)
                        .password()
                        .w_fill()
                        .response();
                    focus.track(res);
                });
            } else {
                ui.field(preset.secret_label).children(|ui| {
                    let res = ui
                        .text_input(&mut self.secret)
                        .placeholder(format!("请输入{}", preset.secret_label))
                        .password()
                        .w_fill()
                        .response();
                    focus.track(res);
                });
            }

            ui.field("发件人名称").children(|ui| {
                let res = ui
                    .text_input(&mut self.display_name)
                    .placeholder("选填，默认使用邮箱前缀")
                    .w_fill()
                    .response();
                focus.track(res);
            });
        });

        if self.is_oauth_active() {
            match &self.oauth_state {
                OAuthFlowState::Idle => {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        let btn = ui
                            .button("打开浏览器授权")
                            .icon(IconName::ExternalLink)
                            .primary()
                            .response();
                        focus.track(btn);
                        if btn.clicked() {
                            start_oauth = true;
                        }
                        ui.text("使用本地回环端口与 PKCE 校验，不在本地保存明文密码")
                            .text_sm()
                            .muted();
                    });
                }
                OAuthFlowState::Running { .. } => {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.spinner();
                        ui.text("等待浏览器完成授权，完成后将自动返回…").text_sm();
                        ui.spacer();
                        let btn = ui.button("取消授权").small().outline().response();
                        focus.track(btn);
                        if btn.clicked() {
                            cancel_oauth = true;
                        }
                    });
                }
                OAuthFlowState::Done(_) => {
                    let reveal = motion::enter_on_change(
                        ui,
                        "wizard-oauth-done",
                        self.oauth_seq,
                        0.0,
                        motion::standard(),
                        reduced_motion,
                    );
                    let dy = motion::settle_offset(6.0, reveal, reduced_motion);
                    ui.column()
                        .w_fill()
                        .gap(6)
                        .opacity(reveal)
                        .offset(0.0, dy)
                        .children(|ui| {
                            ui.alert("浏览器 OAuth2 授权已完成，请点击「下一步」验证服务器连接。")
                                .success();
                            ui.row().w_fill().justify_end().children(|ui| {
                                let btn = ui.button("重新授权").small().ghost().response();
                                focus.track(btn);
                                if btn.clicked() {
                                    start_oauth = true;
                                }
                            });
                        });
                }
            }
        }

        if cancel_oauth {
            self.cancel_oauth();
            self.error = Some("已取消浏览器授权".into());
        } else if start_oauth && let Some(provider) = oauth_provider {
            self.start_oauth(ui, provider);
        }

        if email_changed {
            self.error = None;
            if !self.login_edited {
                self.login = self.email.trim().to_owned();
            }
            // 自定义模式下如果输入了已知域名，自动带入主机但保留用户展开状态。
            if self.provider == ProviderId::Custom
                && self.imap_host.trim().is_empty()
                && let Some(detected) = detect_preset_by_email(&self.email)
            {
                self.imap_host = detected.imap_host.to_owned();
                self.imap_port = detected.imap_port.to_string();
                self.imap_security = detected.imap_security;
                self.smtp_host = detected.smtp_host.to_owned();
                self.smtp_port = detected.smtp_port.to_string();
                self.smtp_security = detected.smtp_security;
            }
        }

        // 高级服务器配置：使用可完整无障碍触发的切换按钮，避免折叠控件在键盘/辅助技术下不可展开。
        ui.row().w_fill().items_center().children(|ui| {
            let toggle_label = if self.advanced_open {
                "收起服务器高级设置"
            } else {
                "服务器高级设置"
            };
            let btn = ui
                .button(toggle_label)
                .icon(IconName::Settings)
                .small()
                .ghost()
                .response();
            focus.track(btn);
            if btn.clicked() {
                self.advanced_open = !self.advanced_open;
            }
        });
        if self.advanced_open {
            let reveal = motion::enter_on_change(
                ui,
                "wizard-advanced-open",
                self.advanced_open,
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
                    ui.form().children(|ui| {
                        ui.field("登录用户名").children(|ui| {
                            let res = ui
                                .text_input(&mut self.login)
                                .placeholder("通常与邮箱地址相同")
                                .w_fill()
                                .response();
                            focus.track(res);
                            login_changed = res.changed();
                        });
                        ui.field("IMAP 服务器").children(|ui| {
                            ui.row().w_fill().gap(8).children(|ui| {
                                let host = ui
                                    .text_input(&mut self.imap_host)
                                    .placeholder("imap.example.com")
                                    .w_fill()
                                    .response();
                                focus.track(host);
                                let port = ui
                                    .text_input(&mut self.imap_port)
                                    .placeholder("993")
                                    .w(76)
                                    .response();
                                focus.track(port);
                            });
                        });
                        ui.field("IMAP 加密").children(|ui| {
                            security_picker(ui, &mut self.imap_security, "IMAP 加密方式", focus);
                        });
                        ui.field("SMTP 服务器").children(|ui| {
                            ui.row().w_fill().gap(8).children(|ui| {
                                let host = ui
                                    .text_input(&mut self.smtp_host)
                                    .placeholder("smtp.example.com")
                                    .w_fill()
                                    .response();
                                focus.track(host);
                                let port = ui
                                    .text_input(&mut self.smtp_port)
                                    .placeholder("465")
                                    .w(76)
                                    .response();
                                focus.track(port);
                            });
                        });
                        ui.field("SMTP 加密").children(|ui| {
                            security_picker(ui, &mut self.smtp_security, "SMTP 加密方式", focus);
                        });
                    });
                });
        }

        if login_changed {
            self.login_edited = true;
        }

        if let Some(error) = &self.error {
            let rev = motion::enter_on_change(
                ui,
                "wizard-err-reveal",
                error.clone(),
                0.0,
                motion::fast(),
                reduced_motion,
            );
            let dy = -motion::settle_offset(4.0, rev, reduced_motion);
            ui.column()
                .w_fill()
                .opacity(rev)
                .offset(0.0, dy)
                .children(|ui| {
                    ui.alert(error).danger();
                });
        }

        ui.row().w_fill().gap(8).children(|ui| {
            let prev_btn = ui
                .button("上一步")
                .icon(IconName::ArrowLeft)
                .outline()
                .response();
            focus.track(prev_btn);
            if prev_btn.clicked() {
                self.cancel_oauth();
                self.goto(0);
            }
            ui.spacer();
            let cancel_btn = ui.button("取消").ghost().response();
            focus.track(cancel_btn);
            if cancel_btn.clicked() {
                *close = true;
            }
            let next_btn = ui
                .button("下一步")
                .icon_end(IconName::ArrowRight)
                .primary()
                .response();
            focus.track(next_btn);
            if next_btn.clicked() {
                match self.validate() {
                    Ok(()) => {
                        self.probe = ProbeState::Idle;
                        self.goto(2);
                    }
                    Err(msg) => self.error = Some(msg),
                }
            }
        });
    }

    fn step_verify(
        &mut self,
        ui: &mut Ui<'_>,
        action: &mut WizardAction,
        close: &mut bool,
        focus: &mut FocusRing,
        reduced_motion: bool,
    ) {
        let theme = ui.theme();
        let account_preview = self.build_account();
        let testing = matches!(self.probe, ProbeState::Running { .. });

        // 账户配置摘要卡片。
        ui.column()
            .w_fill()
            .p(12)
            .gap(6)
            .bg(theme.muted)
            .rounded_md()
            .border(1, theme.border)
            .children(|ui| {
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.icon(IconName::Mail).text_color(theme.accent);
                    ui.text(&account_preview.email).font_bold();
                    ui.spacer();
                    ui.badge(preset_by_id(self.provider).name).primary();
                });
                ui.text(format_args!(
                    "收信 IMAP：{}:{}（{}）",
                    account_preview.imap.host,
                    account_preview.imap.port,
                    security_label(account_preview.imap.security)
                ))
                .text_sm()
                .muted();
                ui.text(format_args!(
                    "发信 SMTP：{}:{}（{}）",
                    account_preview.smtp.host,
                    account_preview.smtp.port,
                    security_label(account_preview.smtp.security)
                ))
                .text_sm()
                .muted();
                ui.text(if self.is_oauth_active() {
                    "认证方式：OAuth2（XOAUTH2 令牌，到期自动刷新）"
                } else {
                    "认证方式：密码 / 授权码"
                })
                .text_sm()
                .muted();
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Lock).text_color(theme.muted_foreground);
                    ui.text("凭据将经 AES-256-GCM 加密，并由 Windows DPAPI 保护主密钥后存入本地 vault.bin")
                        .text_sm()
                        .muted();
                });
            });

        // 测试连接操作行。
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let label = if testing {
                "正在测试连接…"
            } else if matches!(self.probe, ProbeState::Done(_)) {
                "重新测试连接"
            } else {
                "测试连接"
            };
            let probe_btn = ui
                .button(label)
                .icon(IconName::Wifi)
                .outline()
                .loading(testing)
                .response();
            if !testing {
                focus.track(probe_btn);
            }
            if probe_btn.clicked() {
                self.start_probe(ui);
            }
            ui.text("验证 IMAP 登录与 SMTP 握手；离线也可直接保存")
                .text_sm()
                .muted();
        });

        // 测试结果面板（平滑入场，可随时打断重试）。
        #[cfg(test)]
        self.last_probe_detail_rects.clear();
        if let ProbeState::Done(report) = &self.probe {
            let p = motion::enter_on_change(
                ui,
                "wizard-probe-result",
                self.probe_seq,
                0.0,
                motion::standard(),
                reduced_motion,
            );
            let dy = motion::settle_offset(6.0, p, reduced_motion);
            let mut probe_rects = Vec::new();
            ui.column()
                .w_fill()
                .gap(6)
                .opacity(p)
                .offset(0.0, dy)
                .children(|ui| {
                    probe_rects.push(probe_result_row(
                        ui,
                        "IMAP",
                        report.imap_ok,
                        &report.imap_detail,
                    ));
                    probe_rects.push(probe_result_row(
                        ui,
                        "SMTP",
                        report.smtp_ok,
                        &report.smtp_detail,
                    ));
                    if report.all_ok() {
                        ui.alert("服务器连通性与凭据均已验证通过，点击「完成添加」保存账户。")
                            .success();
                    } else {
                        ui.alert(
                            "连接测试未完全通过，你可以返回上一步调整配置，或先离线保存稍后再试。",
                        )
                        .warning();
                    }
                });
            #[cfg(test)]
            {
                self.last_probe_detail_rects = probe_rects;
            }
            #[cfg(not(test))]
            let _ = probe_rects;
        }

        if let Some(error) = &self.error {
            let rev = motion::enter_on_change(
                ui,
                "wizard-err-reveal",
                error.clone(),
                0.0,
                motion::fast(),
                reduced_motion,
            );
            let dy = -motion::settle_offset(4.0, rev, reduced_motion);
            ui.column()
                .w_fill()
                .opacity(rev)
                .offset(0.0, dy)
                .children(|ui| {
                    ui.alert(error).danger();
                });
        }

        let passed = matches!(&self.probe, ProbeState::Done(r) if r.all_ok());
        ui.row().w_fill().gap(8).children(|ui| {
            let prev_btn = ui
                .button("上一步")
                .icon(IconName::ArrowLeft)
                .outline()
                .response();
            focus.track(prev_btn);
            if prev_btn.clicked() {
                // 随时可中断正在进行的连接测试。
                self.probe = ProbeState::Idle;
                self.goto(1);
            }
            ui.spacer();
            let cancel_btn = ui.button("取消").ghost().response();
            focus.track(cancel_btn);
            if cancel_btn.clicked() {
                *close = true;
            }
            let save_label = if passed {
                "完成添加"
            } else {
                "保存账户"
            };
            let save_btn = ui
                .button(save_label)
                .icon(IconName::Check)
                .primary()
                .response();
            focus.track(save_btn);
            if save_btn.clicked() {
                match self.validate() {
                    Ok(()) => {
                        let credential = self.build_credential();
                        *action = WizardAction::Submit(Box::new(WizardSubmission {
                            account: self.build_account(),
                            credential,
                        }));
                        *close = true;
                    }
                    Err(msg) => self.error = Some(msg),
                }
            }
        });
    }

    fn start_oauth(&mut self, ui: &Ui<'_>, provider: OAuthProvider) {
        self.cancel_oauth();
        let client_id = self.oauth_client_id.trim().to_owned();
        if client_id.is_empty() {
            self.error = Some("请先填写 OAuth2 Client ID，或切换为「应用密码」".into());
            return;
        }
        let cfg = OAuthConfig::for_provider_with_secret(
            provider,
            client_id,
            Some(self.oauth_client_secret.as_str()),
        );
        if provider == OAuthProvider::Google && cfg.client_secret.is_none() {
            self.error = Some(
                "Google 桌面应用 OAuth2 需要同时填写 Client Secret，或切换为「应用密码」".into(),
            );
            return;
        }
        let hint = {
            let trimmed = self.email.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let (tx, rx) = mpsc::channel();
        let (cancel_handle, cancel_rx) = cancel_pair();
        let waker = ui.waker();
        std::thread::Builder::new()
            .name("mini-mail-oauth".into())
            .spawn(move || {
                let res = authorize_loopback_blocking(
                    &cfg,
                    hint.as_deref(),
                    |url| platform::open_oauth_url(&url),
                    cancel_rx,
                )
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(res);
                waker.wake();
            })
            .ok();
        self.oauth_state = OAuthFlowState::Running {
            rx,
            cancel: Some(cancel_handle),
        };
        self.error = None;
    }

    fn poll_oauth(&mut self) {
        let OAuthFlowState::Running { rx, .. } = &self.oauth_state else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(token)) => {
                self.oauth_seq = self.oauth_seq.wrapping_add(1);
                self.oauth_state = OAuthFlowState::Done(token);
                self.error = None;
            }
            Ok(Err(err)) => {
                self.oauth_state = OAuthFlowState::Idle;
                self.error = Some(err);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.oauth_state = OAuthFlowState::Idle;
                self.error = Some("浏览器授权线程意外中止".into());
            }
        }
    }

    fn start_probe(&mut self, ui: &Ui<'_>) {
        let account = self.build_account();
        let (secret, use_xoauth2) = if self.is_oauth_active() {
            let tok = match &self.oauth_state {
                OAuthFlowState::Done(t) => t.access_token.clone(),
                _ => String::new(),
            };
            (tok, true)
        } else {
            (self.normalized_secret(), false)
        };
        let config = ProbeConfig {
            imap: account.imap,
            smtp: account.smtp,
            login: account.login,
            secret,
            use_xoauth2,
            timeout: Duration::from_secs(10),
        };
        let (tx, rx) = mpsc::channel();
        let waker = ui.waker();
        std::thread::Builder::new()
            .name("mini-mail-probe".into())
            .spawn(move || {
                let report = probe_account_blocking(&config);
                let _ = tx.send(report);
                waker.wake();
            })
            .ok();
        self.probe = ProbeState::Running { rx };
        self.error = None;
    }

    fn poll_probe(&mut self) {
        let ProbeState::Running { rx } = &self.probe else {
            return;
        };
        match rx.try_recv() {
            Ok(report) => {
                self.probe_seq = self.probe_seq.wrapping_add(1);
                self.probe = ProbeState::Done(report);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.probe = ProbeState::Idle;
                self.error = Some("连接测试线程意外中止".into());
            }
        }
    }

    fn validate(&self) -> Result<(), String> {
        let email = self.email.trim();
        let Some((local, domain)) = email.split_once('@') else {
            return Err("请输入正确的邮箱地址（包含 @）".into());
        };
        if local.is_empty() || domain.is_empty() || !domain.contains('.') {
            return Err("请输入完整的邮箱地址，例如 name@qq.com".into());
        }
        if self.is_oauth_active() {
            if !matches!(self.oauth_state, OAuthFlowState::Done(_)) {
                return Err(
                    "请先点击「打开浏览器授权」完成 OAuth2 登录，或切换为「应用密码」".into(),
                );
            }
        } else if self.normalized_secret().is_empty() {
            let preset = preset_by_id(self.provider);
            if preset.secret_guide.is_some() {
                return Err(format!(
                    "请输入{}（可点击上方按钮前往浏览器申请）",
                    preset.secret_label
                ));
            }
            return Err(format!("请输入{}", preset.secret_label));
        }
        if self.imap_host.trim().is_empty() {
            return Err("请填写 IMAP 服务器主机名".into());
        }
        if self.smtp_host.trim().is_empty() {
            return Err("请填写 SMTP 服务器主机名".into());
        }
        if parse_port(&self.imap_port).is_none() {
            return Err("IMAP 端口需为 1–65535 之间的整数".into());
        }
        if parse_port(&self.smtp_port).is_none() {
            return Err("SMTP 端口需为 1–65535 之间的整数".into());
        }
        Ok(())
    }

    fn build_account(&self) -> Account {
        let email = self.email.trim().to_owned();
        let display_name = if self.display_name.trim().is_empty() {
            email.split('@').next().unwrap_or("新账户").to_owned()
        } else {
            self.display_name.trim().to_owned()
        };
        let login = if self.login.trim().is_empty() {
            email.clone()
        } else {
            self.login.trim().to_owned()
        };
        Account {
            id: 0,
            display_name,
            email,
            login,
            imap: ServerConfig {
                host: self.imap_host.trim().to_owned(),
                port: parse_port(&self.imap_port).unwrap_or(993),
                security: self.imap_security,
            },
            smtp: ServerConfig {
                host: self.smtp_host.trim().to_owned(),
                port: parse_port(&self.smtp_port).unwrap_or(465),
                security: self.smtp_security,
            },
            auth: if self.is_oauth_active() {
                AuthMethod::OAuth2(self.oauth_provider().unwrap_or(OAuthProvider::Google))
            } else {
                AuthMethod::Password
            },
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        }
    }

    fn build_credential(&self) -> Credential {
        if self.is_oauth_active()
            && let OAuthFlowState::Done(tok) = &self.oauth_state
        {
            let provider = self.oauth_provider().unwrap_or(tok.provider);
            let cfg = OAuthConfig::for_provider_with_secret(
                provider,
                self.oauth_client_id.trim(),
                Some(self.oauth_client_secret.as_str()),
            );
            return tok
                .clone()
                .into_credential_with_secret(self.oauth_client_id.trim(), cfg.client_secret);
        }
        Credential::Password {
            secret: self.normalized_secret(),
        }
    }
}

/// 浏览器中申请授权码 / 应用专用密码的引导卡片交互结果。
pub(crate) struct SecretGuideOutcome {
    pub open_clicked: bool,
    pub copy_clicked: bool,
    pub open_btn: Response,
    pub copy_btn: Response,
}

/// 渲染「在浏览器中申请授权码 / 应用专用密码」引导卡片（添加账户向导与更新凭据弹窗共用）。
pub(crate) fn render_secret_apply_guide(
    ui: &mut Ui<'_>,
    guide: &SecretApplyGuide,
    opened: bool,
    reduced_motion: bool,
) -> SecretGuideOutcome {
    let t = ui.theme();
    let card_bg = t
        .background
        .mix(t.muted, if t.is_dark() { 0.55 } else { 0.7 });
    let mut open_btn = None;
    let mut copy_btn = None;

    ui.column()
        .w_fill()
        .p(12)
        .gap(8)
        .bg(card_bg)
        .border(1, t.border)
        .rounded_md()
        .children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(IconName::Key).text_color(t.accent);
                ui.text(guide.title).font_semibold();
            });
            ui.column().w_fill().gap(3).children(|ui| {
                for (idx, step) in guide.steps.iter().enumerate() {
                    ui.text(format!("{}. {step}", idx + 1)).text_sm().muted();
                }
            });
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                let open = motion::animated_action(
                    ui,
                    ("secret-guide-open", guide.url),
                    false,
                    reduced_motion,
                    |ui| {
                        ui.button(guide.action_label)
                            .icon(IconName::ExternalLink)
                            .small()
                            .outline()
                            .tooltip(guide.url)
                            .response()
                    },
                );
                ui.spacer();
                ui.row().gap(4).items_center().children(|ui| {
                    ui.text(guide.display_url)
                        .text_sm()
                        .muted()
                        .truncate()
                        .tooltip(guide.url);
                    let copy = motion::animated_action(
                        ui,
                        ("secret-guide-copy", guide.url),
                        false,
                        reduced_motion,
                        |ui| {
                            ui.button("复制申请页链接")
                                .icon(IconName::Copy)
                                .small()
                                .ghost()
                                .icon_only()
                                .tooltip("复制链接")
                                .response()
                        },
                    );
                    copy_btn = Some(copy);
                });
                open_btn = Some(open);
            });
            if opened {
                let reveal = motion::enter_on_change(
                    ui,
                    ("secret-guide-opened", guide.url),
                    opened,
                    0.0,
                    motion::fast(),
                    reduced_motion,
                );
                let dy = motion::settle_offset(4.0, reveal, reduced_motion);
                ui.row()
                    .w_fill()
                    .gap(6)
                    .items_center()
                    .opacity(reveal)
                    .offset(0.0, dy)
                    .children(|ui| {
                        ui.icon(IconName::Success).text_color(t.success);
                        ui.text("已在浏览器中打开，生成后请复制并粘贴到下方输入框")
                            .text_sm()
                            .muted();
                    });
            }
        });

    let open_btn = open_btn.expect("引导卡片应渲染打开申请页按钮");
    let copy_btn = copy_btn.expect("引导卡片应渲染复制链接按钮");
    SecretGuideOutcome {
        open_clicked: open_btn.clicked(),
        copy_clicked: copy_btn.clicked(),
        open_btn,
        copy_btn,
    }
}

/// 服务商预设选择卡片：带平滑的悬停/选中边框与选中指示点动画。
struct ProviderCard {
    preset: &'static ProviderPreset,
    selected: bool,
    reduced_motion: bool,
}

impl Widget for ProviderCard {
    fn show(self, ui: &mut Ui<'_>) -> Response {
        let t = ui.theme();
        let key = self.preset.id;
        let sel = ui.animate_with(
            ("provider-sel", key),
            if self.selected { 1.0 } else { 0.0 },
            motion::fast(),
        );
        let (was_hovered, was_pressed) = motion::read_interaction(ui, ("provider", key));
        let hov = motion::hover_fade(ui, ("provider-hov", key), was_hovered);
        let prs = ui.animate_with(
            ("provider-prs", key),
            if was_pressed { 1.0 } else { 0.0 },
            motion::press(),
        );

        let selected_bg = t.background.mix(t.accent, 0.08);
        let base_bg = t.surface.mix(t.muted, hov * 0.85).mix(selected_bg, sel);
        let bg = base_bg.mix(t.foreground, prs * 0.04);
        let border = t.border.mix(t.border_strong, hov).mix(t.accent, sel);
        let dy = motion::press_offset(prs * 0.5, self.reduced_motion);

        let (_, response) = ui
            .row()
            .w_fill()
            .px(12)
            .py(10)
            .gap(10)
            .items_center()
            .bg(bg)
            .border(1, border)
            .rounded_md()
            .offset(0.0, dy)
            .children_with_response(|ui| {
                let icon_color = t.muted_foreground.mix(t.accent, sel);
                let icon = match self.preset.id {
                    ProviderId::Custom => IconName::Server,
                    _ => IconName::Mail,
                };
                ui.icon(icon).text_color(icon_color);
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.text(self.preset.name).font_bold();
                    ui.text(self.preset.subtitle).text_sm().muted().truncate();
                });
                // 选中指示圆点：用 canvas 独立绘制，不触发行高/宽度重排。
                let reduced = self.reduced_motion;
                ui.canvas(14, 14).paint(|p| {
                    let ring = t.border_strong.mix(t.accent, sel);
                    p.circle((7.0, 7.0), 5.5, 1.5, ring);
                    if sel > 0.01 {
                        let r = if reduced { 3.2 } else { 3.2 * sel };
                        let d = r * 2.0;
                        let o = 7.0 - r;
                        p.rounded(Rect::new(o, o, d, d), r, t.accent.alpha(sel));
                    }
                });
            });

        motion::sync_interaction(ui, ("provider", key), &response);
        response
    }
}

/// 记录自定义模态内的首尾可聚焦控件，使 Tab / Shift+Tab 在弹窗内部循环而不逸出到遮罩下层。
#[derive(Default)]
struct FocusRing {
    first: Option<Response>,
    last: Option<Response>,
    any_focused: bool,
}

impl FocusRing {
    fn track(&mut self, res: Response) {
        if self.first.is_none() {
            self.first = Some(res);
        }
        self.last = Some(res);
        self.any_focused |= res.focused();
    }

    fn track_group(&mut self, stop: Response, items: &[Response]) {
        if self.first.is_none() {
            self.first = Some(stop);
        }
        self.last = Some(stop);
        self.any_focused |= items.iter().any(Response::focused);
    }

    fn trap(&self, ui: &mut Ui<'_>) {
        let (Some(first), Some(last)) = (self.first, self.last) else {
            return;
        };
        let shift = ui.input().shift;
        let wrap = if !self.any_focused {
            Some(if shift { last } else { first })
        } else if !shift && last.focused() {
            Some(first)
        } else if shift && first.focused() {
            Some(last)
        } else {
            None
        };
        if let Some(target) = wrap
            && ui.take_key(Key::Tab)
        {
            ui.focus(&target);
        }
    }
}

fn security_picker(ui: &mut Ui<'_>, value: &mut Security, label: &str, focus: &mut FocusRing) {
    let mut r_tls = None;
    let mut r_starttls = None;
    let mut r_none = None;
    ui.segmented(value)
        .small()
        .aria_label(label)
        .children(|group| {
            r_tls = Some(group.item(Security::Tls, "TLS").response());
            r_starttls = Some(group.item(Security::StartTls, "STARTTLS").response());
            r_none = Some(group.item(Security::None, "无加密").response());
        });
    if let (Some(a), Some(b), Some(c)) = (r_tls, r_starttls, r_none) {
        let stop = match *value {
            Security::Tls => a,
            Security::StartTls => b,
            Security::None => c,
        };
        focus.track_group(stop, &[a, b, c]);
    }
}

fn probe_result_row(ui: &mut Ui<'_>, proto: &str, ok: bool, detail: &str) -> Rect {
    let theme = ui.theme();
    if ok {
        let (_, resp) = ui
            .row()
            .w_fill()
            .px(10)
            .py(8)
            .gap(8)
            .items_center()
            .bg(theme.surface)
            .border(1, theme.border)
            .rounded_md()
            .children_with_response(|ui| {
                ui.icon(IconName::Success).text_color(theme.success);
                ui.text(proto).font_bold();
                ui.text(detail).text_sm().muted().w_fill();
            });
        resp.rect()
    } else {
        // 失败详情可能包含服务器返回的完整错误说明与长链接：单独占满一行并支持选中复制，
        // 放在列容器中配合 `.w_fill()` 可避免超长无空格串撑出弹窗边界。
        let (_, resp) = ui
            .column()
            .w_fill()
            .px(10)
            .py(8)
            .gap(4)
            .bg(theme
                .danger
                .alpha(if theme.is_dark() { 0.12 } else { 0.05 }))
            .border(1, theme.danger.alpha(0.38))
            .rounded_md()
            .children_with_response(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Error).text_color(theme.danger);
                    ui.text(proto).font_bold();
                });
                ui.text(detail)
                    .text_sm()
                    .text_color(theme.foreground)
                    .w_fill()
                    .selectable();
            });
        resp.rect()
    }
}

fn parse_port(text: &str) -> Option<u16> {
    let port: u16 = text.trim().parse().ok()?;
    (port > 0).then_some(port)
}

fn security_label(s: Security) -> &'static str {
    match s {
        Security::Tls => "SSL/TLS",
        Security::StartTls => "STARTTLS",
        Security::None => "无加密",
    }
}

fn email_placeholder(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Qq => "example@qq.com",
        ProviderId::Netease163 => "example@163.com",
        ProviderId::Netease126 => "example@126.com",
        ProviderId::Gmail => "example@gmail.com",
        ProviderId::Outlook => "example@outlook.com",
        ProviderId::Custom => "name@company.com",
    }
}

fn clear_secret(secret: &mut String) {
    secret.zeroize();
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Key, Offscreen, Theme};

    struct WizardHarness {
        wizard: AccountWizard,
        open_once: bool,
        bg_clicks: usize,
        bg_focused: bool,
        opened_urls: Vec<String>,
    }

    impl WizardHarness {
        fn new() -> Self {
            Self {
                wizard: AccountWizard::default(),
                open_once: true,
                bg_clicks: 0,
                bg_focused: false,
                opened_urls: Vec::new(),
            }
        }
    }

    impl App for WizardHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().fill().p(16).children(|ui| {
                let bg_btn = ui.button("底层按钮").response();
                if bg_btn.clicked() {
                    self.bg_clicks += 1;
                }
                self.bg_focused = bg_btn.focused();
            });

            if self.open_once {
                self.open_once = false;
                self.wizard.open(ui);
            }
            if let WizardAction::OpenUrl(url) = self.wizard.show(ui, true) {
                self.opened_urls.push(url);
            }
        }
    }

    fn click(ctx: &mut Context, target: &mut Offscreen, app: &mut impl App, pos: (f32, f32)) {
        ctx.input.pointer = Some(pos);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);

        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(target, app);

        ctx.input.released = false;
        ctx.frame(target, app);
    }

    #[test]
    fn clicking_mask_does_not_close_wizard_or_leak_to_background() {
        let mut target = Offscreen::new(1240.0, 780.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        let mut harness = WizardHarness::new();

        // 打开弹窗并切到第 2 步，模拟用户已经输入了邮箱与授权码。
        ctx.frame(&mut target, &mut harness);
        assert!(harness.wizard.is_open());
        harness.wizard.goto(1);
        harness.wizard.email = "alice@qq.com".into();
        harness.wizard.secret = "app-secret-123".into();
        ctx.frame(&mut target, &mut harness);

        // 点击左上角遮罩区域（同时覆盖底层按钮）：弹窗不应关闭、输入不应丢失、底层按钮不应触发。
        click(&mut ctx, &mut target, &mut harness, (28.0, 28.0));
        assert!(
            harness.wizard.is_open(),
            "点击遮罩左上角不应关闭添加邮箱弹窗"
        );
        assert_eq!(harness.bg_clicks, 0, "遮罩应拦截点击，不能穿透到底层按钮");
        assert_eq!(harness.wizard.step, 1);
        assert_eq!(harness.wizard.email, "alice@qq.com");
        assert_eq!(harness.wizard.secret, "app-secret-123");

        // 再点击右下角遮罩区域：仍应保持打开且保留状态。
        click(&mut ctx, &mut target, &mut harness, (1210.0, 750.0));
        assert!(
            harness.wizard.is_open(),
            "点击遮罩右下角不应关闭添加邮箱弹窗"
        );
        assert_eq!(harness.wizard.email, "alice@qq.com");
        assert_eq!(harness.wizard.secret, "app-secret-123");

        // 按 Esc 仍应能关闭并清空敏感状态，且关闭后底层按钮立即恢复可点（不吞点击）。
        ctx.input.keys.push(Key::Escape);
        ctx.frame(&mut target, &mut harness);
        assert!(!harness.wizard.is_open(), "按 Esc 应关闭添加邮箱弹窗");
        assert_eq!(harness.wizard.step, 0);
        assert!(harness.wizard.email.is_empty());
        assert!(harness.wizard.secret.is_empty());

        click(&mut ctx, &mut target, &mut harness, (28.0, 28.0));
        assert_eq!(
            harness.bg_clicks, 1,
            "关闭向导弹窗后底层按钮应立即可点击，不能残留遮罩吞点击"
        );
    }

    #[test]
    fn tab_focus_stays_trapped_inside_wizard() {
        let mut target = Offscreen::new(1240.0, 780.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        let mut harness = WizardHarness::new();

        ctx.frame(&mut target, &mut harness);
        ctx.frame(&mut target, &mut harness);
        assert!(harness.wizard.is_open());

        // 连续按 Tab / Shift+Tab，焦点不得逸出到遮罩下方的「底层按钮」。
        for _ in 0..5 {
            ctx.input.shift = false;
            ctx.input.keys.push(Key::Tab);
            ctx.frame(&mut target, &mut harness);
            assert!(
                !harness.bg_focused,
                "向导弹窗打开时正向 Tab 焦点不得穿透到底层控件"
            );
        }
        for _ in 0..5 {
            ctx.input.shift = true;
            ctx.input.keys.push(Key::Tab);
            ctx.frame(&mut target, &mut harness);
            assert!(
                !harness.bg_focused,
                "向导弹窗打开时反向 Shift+Tab 焦点不得穿透到底层控件"
            );
        }

        // 在第 1 步聚焦「取消」按钮并按 Enter 应关闭弹窗。
        // 先清空焦点（模拟点击遮罩），再按一次 Tab 应落到第 1 个按钮「取消」，按 Enter 关闭。
        click(&mut ctx, &mut target, &mut harness, (20.0, 20.0));
        assert!(harness.wizard.is_open());
        ctx.input.shift = false;
        ctx.input.keys.push(Key::Tab);
        ctx.frame(&mut target, &mut harness);
        ctx.input.keys.push(Key::Enter);
        ctx.frame(&mut target, &mut harness);
        assert!(!harness.wizard.is_open(), "触发「取消」按钮应关闭弹窗");
    }

    #[test]
    fn clicking_secret_guide_emits_provider_apply_url_without_losing_input() {
        let mut target = Offscreen::new(1240.0, 780.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        let mut harness = WizardHarness::new();

        ctx.frame(&mut target, &mut harness);
        harness.wizard.apply_preset(ProviderId::Gmail);
        harness.wizard.auth_mode = WizardAuthMode::Password;
        harness.wizard.goto(1);
        harness.wizard.email = "alice@gmail.com".into();
        ctx.frame(&mut target, &mut harness);

        let rect = harness
            .wizard
            .last_guide_open_rect
            .expect("Gmail 应用密码模式下应渲染去浏览器申请按钮");
        assert!(rect.w > 0.0 && rect.h > 0.0);

        click(
            &mut ctx,
            &mut target,
            &mut harness,
            (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5),
        );
        assert_eq!(
            harness.opened_urls,
            vec!["https://myaccount.google.com/apppasswords".to_owned()]
        );
        assert!(harness.wizard.guide_opened);
        assert!(harness.wizard.is_open(), "点击申请页按钮后向导应保持打开");
        assert_eq!(harness.wizard.email, "alice@gmail.com");

        // 切回 OAuth2 模式时不再展示密码申请引导，并重置已打开状态。
        harness.wizard.auth_mode = WizardAuthMode::OAuth2;
        ctx.frame(&mut target, &mut harness);
        assert!(harness.wizard.last_guide_open_rect.is_none());

        // QQ 邮箱第 2 步直接提供网页版授权码入口。
        harness.wizard.apply_preset(ProviderId::Qq);
        harness.wizard.goto(1);
        ctx.frame(&mut target, &mut harness);
        let qq_rect = harness
            .wizard
            .last_guide_open_rect
            .expect("QQ 邮箱应渲染授权码申请按钮");
        click(
            &mut ctx,
            &mut target,
            &mut harness,
            (qq_rect.x + qq_rect.w * 0.5, qq_rect.y + qq_rect.h * 0.5),
        );
        assert_eq!(
            harness.opened_urls.last().map(String::as_str),
            Some("https://mail.qq.com/")
        );
    }

    #[test]
    fn app_password_normalization_strips_spaces_for_presets_but_not_custom() {
        let mut wizard = AccountWizard::default();
        wizard.apply_preset(ProviderId::Gmail);
        wizard.auth_mode = WizardAuthMode::Password;
        wizard.email = "alice@gmail.com".into();

        wizard.secret = "    ".into();
        let err = wizard.validate().expect_err("纯空格不能通过校验");
        assert!(
            err.contains("浏览器"),
            "缺少应用专用密码时应提示可在浏览器申请：{err}"
        );

        wizard.secret = "abcd efgh ijkl mnop".into();
        wizard.validate().expect("带空格的 16 位应用密码应通过校验");
        assert_eq!(
            wizard.build_credential(),
            Credential::Password {
                secret: "abcdefghijklmnop".into()
            }
        );

        wizard.apply_preset(ProviderId::Custom);
        wizard.email = "alice@corp.example".into();
        wizard.imap_host = "imap.corp.example".into();
        wizard.smtp_host = "smtp.corp.example".into();
        wizard.secret = "my pass word".into();
        wizard.validate().expect("自定义邮箱含空格密码应通过校验");
        assert_eq!(
            wizard.build_credential(),
            Credential::Password {
                secret: "my pass word".into()
            }
        );
    }

    #[test]
    fn probe_error_detail_wraps_to_multiple_lines_within_dialog_width() {
        let mut target = Offscreen::new(1240.0, 780.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        let mut harness = WizardHarness::new();

        ctx.frame(&mut target, &mut harness);
        harness.wizard.apply_preset(ProviderId::Custom);
        harness.wizard.email = "long.tang@huoshen.info".into();
        harness.wizard.imap_host = "imap.exmail.qq.com".into();
        harness.wizard.imap_port = "993".into();
        harness.wizard.smtp_host = "smtp.exmail.qq.com".into();
        harness.wizard.smtp_port = "465".into();
        harness.wizard.goto(2);
        harness.wizard.set_probe_report_for_test(ProbeReport {
            imap_ok: false,
            imap_detail: "IMAP 登录失败（请检查账号与授权码）：Login fail. Account is abnormal, please check https://service.exmail.qq.com/cgi-bin/help?subtype=1&id=28&no=1000585&detail=verylongunbreakabletoken0123456789abcdefghijklmnopqrstuvwxyz".into(),
            smtp_ok: true,
            smtp_detail: "SMTP 握手验证通过".into(),
        });

        for _ in 0..3 {
            ctx.frame(&mut target, &mut harness);
        }

        assert_eq!(harness.wizard.last_probe_detail_rects.len(), 2);
        let imap_rect = harness.wizard.last_probe_detail_rects[0];
        let smtp_rect = harness.wizard.last_probe_detail_rects[1];

        assert!(
            imap_rect.w > 0.0 && imap_rect.w <= DIALOG_WIDTH,
            "长 IMAP 错误卡片宽度不应超出向导弹窗宽度：{imap_rect:?}"
        );
        assert!(
            (imap_rect.w - smtp_rect.w).abs() < 1.0,
            "失败卡片与成功卡片应保持相同容器宽度，不被长链接撑宽：imap={imap_rect:?}, smtp={smtp_rect:?}"
        );
        assert!(
            smtp_rect.h > 0.0 && imap_rect.h >= smtp_rect.h * 2.0,
            "长 IMAP 错误信息应自动折为多行完整展示，而非被单行截断：imap={imap_rect:?}, smtp={smtp_rect:?}"
        );
    }
}
