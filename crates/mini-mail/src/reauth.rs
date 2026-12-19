//! 已有账户更新密码 / 重新授权弹窗（处理密码过期、授权码变更、OAuth2 令牌失效或 vault 重建后的凭据恢复）。

use std::sync::mpsc;
use std::time::Duration;

use cpui::{IconName, Ui};
use mail_core::model::{Account, AccountId, AuthMethod, OAuthProvider};
use mail_core::oauth::{
    OAuthCancel, OAuthConfig, OAuthToken, authorize_loopback_blocking, cancel_pair,
};
use mail_core::preset::{
    ProviderId, detect_preset_for_account, normalize_secret_for_provider, preset_by_id,
};
use mail_core::probe::{ProbeConfig, ProbeReport, probe_account_blocking};
use mail_core::vault::Credential;
use zeroize::Zeroize;

use crate::motion;
use crate::platform;
use crate::wizard::render_secret_apply_guide;

pub const DIALOG_KEY: &str = "reauth-account";
const REAUTH_DIALOG_KEY: &str = DIALOG_KEY;

/// 更新账户凭据弹窗本帧产出的动作。
pub enum ReauthAction {
    None,
    Completed(AccountId, Credential),
    OpenUrl(String),
}

/// 关闭退场期只读展示快照（仅保留非敏感 UI 文案，绝不缓存密码或 Client Secret）。
#[derive(Clone)]
struct ReauthClosingSnapshot {
    title: String,
    auth: AuthMethod,
    preset_id: Option<ProviderId>,
    error: Option<String>,
}

#[derive(Default)]
pub struct ReauthDialog {
    account: Option<Account>,
    secret: String,
    oauth_client_id: String,
    oauth_client_secret: String,
    guide_opened: bool,
    #[cfg(test)]
    last_guide_open_rect: Option<cpui::Rect>,
    #[cfg(test)]
    last_save_only_rect: Option<cpui::Rect>,
    error: Option<String>,
    probing: bool,
    probe_rx: Option<mpsc::Receiver<ProbeReport>>,
    oauth_busy: bool,
    oauth_rx: Option<mpsc::Receiver<Result<OAuthToken, String>>>,
    oauth_cancel: Option<OAuthCancel>,
}

impl Drop for ReauthDialog {
    fn drop(&mut self) {
        self.secret.zeroize();
        self.oauth_client_secret.zeroize();
        if let Some(cancel) = self.oauth_cancel.take() {
            cancel.cancel();
        }
    }
}

impl ReauthDialog {
    pub fn open(
        &mut self,
        ui: &mut Ui<'_>,
        account: Account,
        existing_client_id: Option<String>,
        existing_client_secret: Option<String>,
    ) {
        self.reset();
        let (default_cid, default_csec) = match account.auth {
            AuthMethod::OAuth2(p) => (
                existing_client_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| OAuthConfig::env_client_id(p)),
                existing_client_secret
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| OAuthConfig::env_client_secret(p)),
            ),
            AuthMethod::Password => (String::new(), String::new()),
        };
        self.account = Some(account);
        self.oauth_client_id = default_cid;
        self.oauth_client_secret = default_csec;
        ui.open_dialog(REAUTH_DIALOG_KEY);
    }

    fn reset(&mut self) {
        self.secret.zeroize();
        self.oauth_client_secret.zeroize();
        if let Some(cancel) = self.oauth_cancel.take() {
            cancel.cancel();
        }
        self.account = None;
        self.oauth_client_id.clear();
        self.guide_opened = false;
        self.error = None;
        self.probing = false;
        self.probe_rx = None;
        self.oauth_busy = false;
        self.oauth_rx = None;
    }

    /// 渲染更新凭据弹窗；返回本帧产出的动作（写入新凭据或打开官方申请页）。
    pub fn show(&mut self, ui: &mut Ui<'_>, reduced_motion: bool) -> ReauthAction {
        let Some(account) = self.account.clone() else {
            motion::render_closing_dialog::<ReauthClosingSnapshot>(
                ui,
                REAUTH_DIALOG_KEY,
                |s| s.title.clone(),
                |ui, snap| {
                    let mut dummy_secret = String::new();
                    let mut dummy_cid = String::new();
                    let mut dummy_csec = String::new();
                    let preset = snap.preset_id.map(preset_by_id);
                    ui.column().w(456).gap(12).children(|ui| {
                        if let Some(err) = &snap.error {
                            ui.alert(err).danger();
                        }
                        match snap.auth {
                            AuthMethod::Password => {
                                if let Some(guide) = preset.and_then(|p| p.secret_guide) {
                                    let _ = render_secret_apply_guide(
                                        ui,
                                        &guide,
                                        false,
                                        reduced_motion,
                                    );
                                } else {
                                    ui.text("请输入新的密码或邮箱客户端授权码：")
                                        .text_sm()
                                        .muted();
                                }
                                let label = preset.map_or("密码 / 授权码", |p| p.secret_label);
                                ui.field(label).children(|ui| {
                                    ui.text_input(&mut dummy_secret)
                                        .placeholder(format!("请输入新的{label}"))
                                        .password()
                                        .w_fill();
                                });
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.spacer();
                                    let _ = ui.button("取消").ghost();
                                    let _ = ui.button("仅保存").outline().disabled(true);
                                    let _ = ui.button("验证并保存").primary().disabled(true);
                                });
                            }
                            AuthMethod::OAuth2(provider) => {
                                ui.text("OAuth2 授权已失效或需要重新登录，请在浏览器中完成授权：")
                                    .text_sm()
                                    .muted();
                                ui.field("OAuth2 Client ID").children(|ui| {
                                    ui.text_input(&mut dummy_cid)
                                        .placeholder("填写桌面应用 Client ID（或环境变量预设）")
                                        .w_fill();
                                });
                                let (secret_label, secret_placeholder) = match provider {
                                    OAuthProvider::Google => (
                                        "OAuth2 Client Secret",
                                        "Google 桌面应用必填（或环境变量预设）",
                                    ),
                                    OAuthProvider::Microsoft => (
                                        "OAuth2 Client Secret（选填）",
                                        "公共桌面应用可留空（或环境变量预设）",
                                    ),
                                };
                                ui.field(secret_label).children(|ui| {
                                    ui.text_input(&mut dummy_csec)
                                        .placeholder(secret_placeholder)
                                        .password()
                                        .w_fill();
                                });
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.spacer();
                                    let _ = ui.button("取消").ghost();
                                    let _ = ui
                                        .button("在浏览器中重新授权")
                                        .icon(IconName::ExternalLink)
                                        .primary()
                                        .disabled(true);
                                });
                            }
                        }
                    });
                },
            );
            return ReauthAction::None;
        };
        let preset = detect_preset_for_account(&account.email, &account.imap.host);
        let preset_id = preset.map_or(ProviderId::Custom, |p| p.id);
        let mut action = ReauthAction::None;
        let mut close_now = false;

        // 轮询异步密码验证结果。
        if let Some(rx) = &self.probe_rx
            && let Ok(report) = rx.try_recv()
        {
            self.probing = false;
            self.probe_rx = None;
            if report.imap_ok {
                action = ReauthAction::Completed(
                    account.id,
                    Credential::Password {
                        secret: normalize_secret_for_provider(preset_id, &self.secret),
                    },
                );
                close_now = true;
            } else {
                self.error = Some(format!("验证失败：{}", report.imap_detail));
            }
        }

        // 轮询异步 OAuth2 授权结果。
        if let Some(rx) = &self.oauth_rx
            && let Ok(result) = rx.try_recv()
        {
            self.oauth_busy = false;
            self.oauth_rx = None;
            self.oauth_cancel = None;
            match result {
                Ok(tok) => {
                    let cid = self.oauth_client_id.trim().to_owned();
                    let cfg = match account.auth {
                        AuthMethod::OAuth2(p) => OAuthConfig::for_provider_with_secret(
                            p,
                            &cid,
                            Some(self.oauth_client_secret.as_str()),
                        ),
                        AuthMethod::Password => unreachable!(),
                    };
                    action = ReauthAction::Completed(
                        account.id,
                        tok.into_credential_with_secret(cid, cfg.client_secret),
                    );
                    close_now = true;
                }
                Err(err) => {
                    self.error = Some(err);
                }
            }
        }

        let mut start_probe = false;
        let mut save_direct = false;
        let mut start_oauth = false;
        let mut cancel_oauth = false;

        let title = format!("更新账户凭据 · {}", account.title_label());
        ui.key(REAUTH_DIALOG_KEY, |ui| {
            ui.dialog(REAUTH_DIALOG_KEY).title(&title).children(|ui| {
                ui.column().w(456).gap(12).children(|ui| {
                    if let Some(err) = &self.error {
                        let rev = motion::enter_on_change(
                            ui,
                            "reauth-err-reveal",
                            err.clone(),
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
                                ui.alert(err).danger();
                            });
                    }

                    match account.auth {
                        AuthMethod::Password => {
                            if let Some(guide) = preset.and_then(|p| p.secret_guide) {
                                let outcome = render_secret_apply_guide(
                                    ui,
                                    &guide,
                                    self.guide_opened,
                                    reduced_motion,
                                );
                                #[cfg(test)]
                                {
                                    self.last_guide_open_rect = Some(outcome.open_btn.rect());
                                }
                                if outcome.open_clicked {
                                    self.guide_opened = true;
                                    self.error = None;
                                    action = ReauthAction::OpenUrl(guide.url.to_owned());
                                } else if outcome.copy_clicked {
                                    ui.copy_text(guide.url);
                                    ui.toast("已复制申请页链接，可粘贴到浏览器中打开").success();
                                }
                            } else {
                                ui.text("请输入新的密码或邮箱客户端授权码：")
                                    .text_sm()
                                    .muted();
                            }
                            let secret_label =
                                preset.map_or("密码 / 授权码", |p| p.secret_label);
                            ui.field(secret_label).children(|ui| {
                                ui.text_input(&mut self.secret)
                                    .placeholder(format!("请输入新的{secret_label}"))
                                    .password()
                                    .w_fill();
                            });
                            let secret_empty =
                                normalize_secret_for_provider(preset_id, &self.secret).is_empty();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.spacer();
                                if motion::animated_action(
                                    ui,
                                    "reauth-cancel",
                                    false,
                                    reduced_motion,
                                    |ui| ui.button("取消").ghost().response(),
                                )
                                .clicked()
                                {
                                    close_now = true;
                                }
                                let save_only = motion::animated_action(
                                    ui,
                                    "reauth-save-only",
                                    false,
                                    reduced_motion,
                                    |ui| {
                                        ui.button("仅保存")
                                            .outline()
                                            .disabled(secret_empty || self.probing)
                                            .response()
                                    },
                                );
                                #[cfg(test)]
                                {
                                    self.last_save_only_rect = Some(save_only.rect());
                                }
                                if save_only.clicked() {
                                    save_direct = true;
                                }
                                if motion::animated_action(
                                    ui,
                                    "reauth-probe-save",
                                    false,
                                    reduced_motion,
                                    |ui| {
                                        ui.button(if self.probing {
                                            "验证中…"
                                        } else {
                                            "验证并保存"
                                        })
                                        .primary()
                                        .loading(self.probing)
                                        .disabled(secret_empty || self.probing)
                                        .response()
                                    },
                                )
                                .clicked()
                                {
                                    start_probe = true;
                                }
                            });
                        }
                        AuthMethod::OAuth2(provider) => {
                            ui.text("OAuth2 授权已失效或需要重新登录，请在浏览器中完成授权：")
                                .text_sm()
                                .muted();
                            ui.field("OAuth2 Client ID").children(|ui| {
                                ui.text_input(&mut self.oauth_client_id)
                                    .placeholder("填写桌面应用 Client ID（或环境变量预设）")
                                    .w_fill();
                            });
                            let (secret_label, secret_placeholder) = match provider {
                                OAuthProvider::Google => (
                                    "OAuth2 Client Secret",
                                    "Google 桌面应用必填（或环境变量预设）",
                                ),
                                OAuthProvider::Microsoft => (
                                    "OAuth2 Client Secret（选填）",
                                    "公共桌面应用可留空（或环境变量预设）",
                                ),
                            };
                            ui.field(secret_label).children(|ui| {
                                ui.text_input(&mut self.oauth_client_secret)
                                    .placeholder(secret_placeholder)
                                    .password()
                                    .w_fill();
                            });
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.spacer();
                                if self.oauth_busy {
                                    if motion::animated_action(
                                        ui,
                                        "reauth-cancel-oauth",
                                        false,
                                        reduced_motion,
                                        |ui| ui.button("取消授权").outline().response(),
                                    )
                                    .clicked()
                                    {
                                        cancel_oauth = true;
                                    }
                                } else if motion::animated_action(
                                    ui,
                                    "reauth-cancel",
                                    false,
                                    reduced_motion,
                                    |ui| ui.button("取消").ghost().response(),
                                )
                                .clicked()
                                {
                                    close_now = true;
                                }
                                if motion::animated_action(
                                    ui,
                                    "reauth-start-oauth",
                                    false,
                                    reduced_motion,
                                    |ui| {
                                        ui.button(if self.oauth_busy {
                                            "等待浏览器授权…"
                                        } else {
                                            "在浏览器中重新授权"
                                        })
                                        .icon(IconName::ExternalLink)
                                        .primary()
                                        .loading(self.oauth_busy)
                                        .disabled(
                                            self.oauth_busy
                                                || self.oauth_client_id.trim().is_empty(),
                                        )
                                        .response()
                                    },
                                )
                                .clicked()
                                {
                                    start_oauth = true;
                                }
                            });
                        }
                    }
                });
            });
        });
        motion::cache_dialog_snapshot(
            ui,
            REAUTH_DIALOG_KEY,
            &ReauthClosingSnapshot {
                title,
                auth: account.auth,
                preset_id: preset.map(|p| p.id),
                error: self.error.clone(),
            },
        );

        if start_probe {
            self.error = None;
            self.probing = true;
            let cfg = ProbeConfig {
                imap: account.imap.clone(),
                smtp: account.smtp.clone(),
                login: account.login.clone(),
                secret: normalize_secret_for_provider(preset_id, &self.secret),
                use_xoauth2: false,
                timeout: Duration::from_secs(15),
            };
            let (tx, rx) = mpsc::channel();
            let waker = ui.waker();
            std::thread::spawn(move || {
                let report = probe_account_blocking(&cfg);
                let _ = tx.send(report);
                waker.wake();
            });
            self.probe_rx = Some(rx);
        }

        if save_direct {
            action = ReauthAction::Completed(
                account.id,
                Credential::Password {
                    secret: normalize_secret_for_provider(preset_id, &self.secret),
                },
            );
            close_now = true;
        }

        if start_oauth && let AuthMethod::OAuth2(provider) = account.auth {
            let cfg = OAuthConfig::for_provider_with_secret(
                provider,
                self.oauth_client_id.trim(),
                Some(self.oauth_client_secret.as_str()),
            );
            if provider == OAuthProvider::Google && cfg.client_secret.is_none() {
                self.error = Some("Google 桌面应用 OAuth2 需要同时填写 Client Secret".into());
            } else {
                self.error = None;
                self.oauth_busy = true;
                let login_hint = Some(account.email.clone());
                let (cancel, cancel_rx) = cancel_pair();
                self.oauth_cancel = Some(cancel);
                let (tx, rx) = mpsc::channel();
                let waker = ui.waker();
                std::thread::spawn(move || {
                    let res = authorize_loopback_blocking(
                        &cfg,
                        login_hint.as_deref(),
                        |url| platform::open_oauth_url(&url),
                        cancel_rx,
                    )
                    .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(res);
                    waker.wake();
                });
                self.oauth_rx = Some(rx);
            }
        }

        if cancel_oauth {
            if let Some(cancel) = self.oauth_cancel.take() {
                cancel.cancel();
            }
            self.oauth_busy = false;
            self.oauth_rx = None;
        }

        if close_now || ui.dialog_dismissed(REAUTH_DIALOG_KEY) {
            ui.close_dialog(REAUTH_DIALOG_KEY);
            ui.request_repaint();
            self.reset();
        }

        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme};
    use mail_core::preset::{ProviderId, preset_by_id};

    struct ReauthHarness {
        dialog: ReauthDialog,
        open_account: Option<Account>,
        opened_urls: Vec<String>,
        completed: Vec<(AccountId, Credential)>,
    }

    impl App for ReauthHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(acc) = self.open_account.take() {
                self.dialog.open(ui, acc, None, None);
            }
            match self.dialog.show(ui, true) {
                ReauthAction::None => {}
                ReauthAction::OpenUrl(url) => self.opened_urls.push(url),
                ReauthAction::Completed(id, cred) => self.completed.push((id, cred)),
            }
        }
    }

    fn step(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut impl App,
        now: &mut std::time::Instant,
    ) {
        *now += Duration::from_millis(16);
        ctx.input.time = Some(*now);
        ctx.frame(target, app);
    }

    fn click(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut impl App,
        now: &mut std::time::Instant,
        pos: (f32, f32),
    ) {
        ctx.input.pointer = Some(pos);
        ctx.input.pressed = true;
        ctx.input.down = true;
        step(ctx, target, app, now);

        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        step(ctx, target, app, now);

        ctx.input.released = false;
        step(ctx, target, app, now);
    }

    #[test]
    fn reauth_password_dialog_guides_browser_apply_and_strips_app_password_spaces() {
        let preset = preset_by_id(ProviderId::Gmail);
        let account = Account {
            id: 7,
            display_name: "Alice".into(),
            email: "alice@gmail.com".into(),
            login: "alice@gmail.com".into(),
            imap: preset.imap_config(),
            smtp: preset.smtp_config(),
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: mail_core::model::AccountSource::Direct,
        };
        let mut harness = ReauthHarness {
            dialog: ReauthDialog::default(),
            open_account: Some(account),
            opened_urls: Vec::new(),
            completed: Vec::new(),
        };
        let mut target = Offscreen::new(1240.0, 780.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        let mut now = std::time::Instant::now();

        for _ in 0..30 {
            step(&mut ctx, &mut target, &mut harness, &mut now);
        }
        let open_rect = harness
            .dialog
            .last_guide_open_rect
            .expect("Gmail 应用密码更新弹窗应渲染去浏览器申请按钮");
        click(
            &mut ctx,
            &mut target,
            &mut harness,
            &mut now,
            (
                open_rect.x + open_rect.w * 0.5,
                open_rect.y + open_rect.h * 0.5,
            ),
        );
        assert_eq!(
            harness.opened_urls,
            vec!["https://myaccount.google.com/apppasswords".to_owned()]
        );
        assert!(harness.dialog.guide_opened);

        harness.dialog.secret = "abcd efgh ijkl mnop".into();
        for _ in 0..10 {
            step(&mut ctx, &mut target, &mut harness, &mut now);
        }
        let save_rect = harness
            .dialog
            .last_save_only_rect
            .expect("应测量到「仅保存」按钮");
        click(
            &mut ctx,
            &mut target,
            &mut harness,
            &mut now,
            (
                save_rect.x + save_rect.w * 0.5,
                save_rect.y + save_rect.h * 0.5,
            ),
        );
        assert_eq!(
            harness.completed,
            vec![(
                7,
                Credential::Password {
                    secret: "abcdefghijklmnop".into()
                }
            )]
        );
    }
}
