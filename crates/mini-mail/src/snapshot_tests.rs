//! 离屏界面快照：不开窗口、不碰桌面，用 CPUI 的 `Offscreen` 把主要界面画成 PNG，便于审阅布局。
//!
//! 运行：`cargo test -p mini-mail ui_snapshots -- --ignored --nocapture`，
//! 图片写到 `target/ui-snapshots/`（可用 `MINI_MAIL_SNAPSHOT_DIR` 覆盖）。
//! 动效用真实时钟推进：每个场景连续出帧约 0.8 秒，等入场过渡落定后再截图。

use std::path::{Path, PathBuf};
use std::time::Duration;

use cpui::{App, Context, Frame, Offscreen, Rect, Theme, Ui};
use mail_core::model::{Account, AccountId, AccountSource, AuthMethod, MailServerId, ThemeMode};
use mail_core::preset::{ProviderId, preset_by_id};
use mail_core::relay::proto::AccountSyncStatus;
use mail_core::relay::setup::annotate_remote_accounts;

use crate::relay_ui::{PairFailure, PairFailureKind, ServerInfoState, remote_info_for_test};
use crate::settings::SettingsTab;

use super::MailApp;

#[derive(Clone, Copy, PartialEq)]
enum Scene {
    Main,
    Compose,
    Settings(SettingsTab),
    Wizard,
    WizardStep {
        provider: ProviderId,
        password_mode: bool,
        step: usize,
        guide_opened: bool,
    },
    ReauthPassword(ProviderId),
    EditNote,
    NotifyPopup,
    /// 点击正文链接 `(href, 可见文字)` 后的打开确认。
    OpenLink(&'static str, &'static str),
    /// 点击附件（文件名）后的打开确认。
    OpenAttachment(&'static str),
    /// 「连接邮件服务器」配对页：是否分别填写，以及要显示的配对失败。
    RelayPair {
        manual: bool,
        failure: Option<PairFailureKind>,
    },
    /// 「连接邮件服务器」选择账户页（服务器取应用里的第一台）。
    RelayAccounts,
    /// 设置「账户与签名」：选中某个账户、展开某台服务器的移除确认。
    RelaySettings {
        account: Option<AccountId>,
        confirm_remove: Option<MailServerId>,
    },
}

struct Harness {
    app: MailApp,
    scene: Scene,
    opened: bool,
}

impl App for Harness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        match self.scene {
            Scene::Compose => self.app.compose(ui),
            Scene::Main => self.app.main_window(ui),
            Scene::Settings(tab) => {
                if !self.opened {
                    self.opened = true;
                    self.app
                        .settings_dialog
                        .open(ui, &self.app.accounts, &self.app.settings);
                    self.app.settings_dialog.set_tab_for_test(tab);
                }
                self.app.main_window(ui);
            }
            Scene::Wizard => {
                if !self.opened {
                    self.opened = true;
                    self.app.wizard.open(ui);
                }
                self.app.main_window(ui);
            }
            Scene::WizardStep {
                provider,
                password_mode,
                step,
                guide_opened,
            } => {
                if !self.opened {
                    self.opened = true;
                    self.app.wizard.open_step_for_test(
                        ui,
                        provider,
                        password_mode,
                        step,
                        guide_opened,
                    );
                }
                self.app.main_window(ui);
            }
            Scene::ReauthPassword(provider) => {
                if !self.opened {
                    self.opened = true;
                    let preset = preset_by_id(provider);
                    let email = match provider {
                        ProviderId::Gmail => "alice@gmail.com",
                        ProviderId::Qq => "alice@qq.com",
                        ProviderId::Outlook => "alice@outlook.com",
                        _ => "alice@example.com",
                    };
                    let account = Account {
                        id: 99,
                        display_name: "Alice".into(),
                        email: email.into(),
                        login: email.into(),
                        imap: preset.imap_config(),
                        smtp: preset.smtp_config(),
                        auth: AuthMethod::Password,
                        signature: String::new(),
                        note: String::new(),
                        group_id: None,
                        sort_order: 0,
                        source: AccountSource::Direct,
                    };
                    self.app.reauth_dialog.open(ui, account, None, None);
                }
                self.app.main_window(ui);
            }
            Scene::EditNote => {
                if !self.opened {
                    self.opened = true;
                    if let Some(acc) = self.app.accounts.first().cloned() {
                        self.app.open_edit_account_note(ui, &acc);
                    }
                }
                self.app.main_window(ui);
            }
            Scene::OpenLink(href, text) => {
                if !self.opened {
                    self.opened = true;
                    let hit = mail_html::LinkHit {
                        href: href.into(),
                        text: text.into(),
                    };
                    self.app.follow_link(ui, &hit);
                }
                self.app.main_window(ui);
            }
            Scene::OpenAttachment(filename) => {
                if !self.opened {
                    self.opened = true;
                    self.app.request_open_attachment(ui, 1, 0, filename, 48_620);
                }
                self.app.main_window(ui);
            }
            Scene::NotifyPopup => {
                self.app.render_notify_popup(ui);
            }
            Scene::RelayPair { manual, failure } => {
                if !self.opened {
                    self.opened = true;
                    self.app.wizard.open_relay(ui);
                    let form = self.app.wizard.relay_form_for_test();
                    form.manual = manual;
                    if manual {
                        form.server_url = "https://mail-relay.home-lab.example.test:8443".into();
                        form.code = "K7QF-2M9X".into();
                        form.pin = format!("sha256:{}", "3f9a".repeat(16));
                    } else {
                        form.link = "minimail://pair?url=https%3A%2F%2Fmail-relay.home-lab.example.test%3A8443&code=K7QF-2M9X".into();
                    }
                    if let Some(kind) = failure {
                        let message = match kind {
                            PairFailureKind::InvalidCode => {
                                "配对码无效、已使用或已过期，请在服务器上重新生成配对码".to_owned()
                            }
                            PairFailureKind::PinMismatch => {
                                "服务器证书与配对链接里的指纹不一致，请确认链接确实来自这台服务器"
                                    .to_owned()
                            }
                            _ => "配对失败: 无法连接邮件服务器：tcp connect error: 由于目标计算机积极拒绝，无法连接。 (os error 10061)".to_owned(),
                        };
                        self.app
                            .wizard
                            .relay_show_failure_for_test(PairFailure { kind, message });
                    }
                }
                self.app.main_window(ui);
            }
            Scene::RelayAccounts => {
                if !self.opened {
                    self.opened = true;
                    self.app.wizard.open_relay(ui);
                    let servers = self.app.mail_servers.clone();
                    let server = servers[0].clone();
                    let direct_email = self.app.accounts[0].email.clone();
                    let mut alice = remote_info_for_test(102, "alice@example.test");
                    alice.display_name = "Alice Wang".into();
                    let mut bob = remote_info_for_test(103, "bob.zhang@example.test");
                    bob.display_name = "张伯".into();
                    bob.sync = AccountSyncStatus::AuthFailed {
                        message: "AUTHENTICATE failed: Invalid credentials".into(),
                    };
                    let infos = vec![
                        alice,
                        bob,
                        remote_info_for_test(104, &direct_email),
                        remote_info_for_test(
                            101,
                            "carol.li.long-mailbox-name@relay-example-company.test",
                        ),
                        remote_info_for_test(105, "dave@example.test"),
                    ];
                    let accounts =
                        annotate_remote_accounts(&self.app.store, server.id, infos).unwrap();
                    self.app.wizard.relay_show_accounts_for_test(
                        server,
                        accounts,
                        &servers,
                        &[102],
                    );
                }
                self.app.main_window(ui);
            }
            Scene::RelaySettings {
                account,
                confirm_remove,
            } => {
                if !self.opened {
                    self.opened = true;
                    self.app
                        .settings_dialog
                        .open(ui, &self.app.accounts, &self.app.settings);
                    self.app
                        .settings_dialog
                        .set_tab_for_test(SettingsTab::Accounts);
                    if let Some(id) = account {
                        self.app
                            .settings_dialog
                            .select_account_for_test(&self.app.accounts, id);
                    }
                    if let Some(id) = confirm_remove {
                        self.app.settings_dialog.confirm_remove_server_for_test(id);
                    }
                }
                self.app.main_window(ui);
            }
        }
    }

    fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
        self.app.paint(tag, frame, rect);
    }
}

fn demo_app(theme: ThemeMode) -> MailApp {
    let mut app = MailApp::new(None, false, true);
    app.settings.theme = theme;
    app.applied_theme = None;
    app.reduced_motion = false;
    app
}

fn select_first(app: &mut MailApp) {
    if let Some(id) = app.list.first().map(|m| m.id) {
        app.select_message(id);
    }
}

fn select_by_sender(app: &mut MailApp, sender: &str) {
    let id = app
        .list
        .iter()
        .find(|m| m.from.as_ref().is_some_and(|a| a.short() == sender))
        .map(|m| m.id)
        .expect("演示邮箱里应有这位发件人的邮件");
    app.select_message(id);
}

fn render(name: &str, app: MailApp, scene: Scene, size: (f32, f32)) {
    render_scrolled(name, app, scene, size, 0.0);
}

/// 同 [`render`]，入场落定后在窗口中央向下滚动 `scroll` 逻辑像素再截图（看弹窗里靠下的内容）。
fn render_scrolled(name: &str, app: MailApp, scene: Scene, size: (f32, f32), scroll: f32) {
    let mut harness = Harness {
        app,
        scene,
        opened: false,
    };
    let mut target = Offscreen::new(size.0, size.1, 1.0).expect("创建离屏目标失败");
    let mut ctx = Context::new(Theme::light());
    // Context::new 把明暗两套都设成同一个主题；补上深色，`Appearance::Dark` 才会生效。
    ctx.set_themes(Theme::light(), Theme::dark());
    for i in 0..50 {
        if scroll != 0.0 && i == 25 {
            ctx.input.pointer = Some((size.0 * 0.5, size.1 * 0.5));
            ctx.input.scroll = scroll;
        }
        ctx.frame(&mut target, &mut harness);
        if ctx.input.scroll != 0.0 {
            // 滚完移开指针，免得截图里出现悬停提示。
            ctx.input.scroll = 0.0;
            ctx.input.pointer = None;
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    let snap = target.snapshot();
    let path = out_dir().join(format!("{name}.png"));
    write_png(&path, snap.width, snap.height, &snap.pixels).expect("写入 PNG 失败");
    println!("{}", path.display());
}

fn out_dir() -> PathBuf {
    let dir = std::env::var_os("MINI_MAIL_SNAPSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-snapshots"));
    std::fs::create_dir_all(&dir).expect("创建快照目录失败");
    dir
}

#[test]
#[ignore = "生成界面快照 PNG，需手动运行"]
fn ui_snapshots() {
    let full = (1240.0, 780.0);
    let narrow = (860.0, 580.0);

    let mut welcome = demo_app(ThemeMode::Light);
    welcome.accounts.clear();
    welcome.demo_mode = false;
    render("01-welcome", welcome, Scene::Main, full);

    let mut main = demo_app(ThemeMode::Light);
    select_first(&mut main);
    render("02-main-light", main, Scene::Main, full);

    let mut dark = demo_app(ThemeMode::Dark);
    if let Some(id) = dark
        .list
        .iter()
        .find(|m| m.has_attachments && m.subject.contains("订单"))
        .map(|m| m.id)
    {
        dark.select_message(id);
    } else {
        select_first(&mut dark);
    }
    render("03-main-dark", dark, Scene::Main, full);

    let empty = demo_app(ThemeMode::Light);
    render("04-main-no-selection", empty, Scene::Main, full);

    let mut narrow_app = demo_app(ThemeMode::Light);
    select_first(&mut narrow_app);
    render("05-main-narrow", narrow_app, Scene::Main, narrow);

    let mut search = demo_app(ThemeMode::Light);
    search.query = "构建".into();
    search.reload_list();
    render("06-search", search, Scene::Main, full);

    let mut compose = demo_app(ThemeMode::Light);
    compose.compose = compose.new_draft();
    compose
        .compose
        .to
        .set_raw("韩梅梅 <han@example.com>, team@example.com");
    compose.compose.subject = "周会纪要".into();
    render("07-compose", compose, Scene::Compose, (720.0, 600.0));

    render(
        "08-settings",
        demo_app(ThemeMode::Light),
        Scene::Settings(SettingsTab::General),
        full,
    );
    render("09-wizard", demo_app(ThemeMode::Light), Scene::Wizard, full);

    let mut compose_dark = demo_app(ThemeMode::Dark);
    compose_dark.compose = compose_dark.new_draft();
    render(
        "10-compose-dark",
        compose_dark,
        Scene::Compose,
        (720.0, 600.0),
    );

    // 关键词只在正文里：预览行换成正文命中处的片段并高亮；阅读区是转成深色的正文。
    let mut search_dark = demo_app(ThemeMode::Dark);
    search_dark.query = "设计稿".into();
    search_dark.reload_list();
    select_first(&mut search_dark);
    render("11-search-body-dark", search_dark, Scene::Main, full);

    // 普通 HTML 回执：转成深底浅字。
    let mut receipt_dark = demo_app(ThemeMode::Dark);
    select_by_sender(&mut receipt_dark, "云购商城");
    render("12-receipt-dark", receipt_dark, Scene::Main, full);

    // 设计型营销邮件：保持白纸原样。
    let mut newsletter_dark = demo_app(ThemeMode::Dark);
    select_by_sender(&mut newsletter_dark, "极客周刊");
    render("13-newsletter-dark", newsletter_dark, Scene::Main, full);

    // 侧栏文件夹树：多个子项（├ / └）、二级子项（祖先竖线穿过）、带未读数的父文件夹、超长名称截断。
    let mut tree = demo_app(ThemeMode::Light);
    add_tree_folders(&mut tree);
    render("14-folder-tree", tree, Scene::Main, full);
    let mut tree_dark = demo_app(ThemeMode::Dark);
    add_tree_folders(&mut tree_dark);
    render("15-folder-tree-dark", tree_dark, Scene::Main, full);

    let mut edit_note = demo_app(ThemeMode::Light);
    select_first(&mut edit_note);
    render("16-edit-account-note", edit_note, Scene::EditNote, full);
}

/// 演示应用加两台邮件服务器：「家里的服务器」（本设备有管理权限）名下一个长邮箱账户，
/// 名字和地址都很长的「实验室」服务器（没有管理权限）名下一个账户。
fn relay_demo_app(theme: ThemeMode) -> (MailApp, Vec<MailServerId>, AccountId) {
    let mut app = demo_app(theme);
    let (home, home_accounts) = app.add_relay_server_for_test(
        "家里的服务器",
        "https://mail-relay.home-lab.example.test:8443",
        Some(&format!("sha256:{}", "3f9a".repeat(16))),
        &["carol.li.long-mailbox-name@relay-example-company.test"],
    );
    let (lab, _) = app.add_relay_server_for_test(
        "实验室机房的 mail-server（北京亦庄第二数据中心 3 号机柜）",
        "https://relay-gateway-cluster-02.research-lab.internal.example.test:18443/mail",
        None,
        &["dave@example.test"],
    );
    app.relay_server_info.insert(
        home.id,
        ServerInfoState::Ready {
            admin: true,
            version: "0.3.1".into(),
        },
    );
    app.relay_server_info.insert(
        lab.id,
        ServerInfoState::Ready {
            admin: false,
            version: "0.3.1".into(),
        },
    );
    (app, vec![home.id, lab.id], home_accounts[0].id)
}

#[test]
#[ignore = "生成经邮件服务器收发相关界面快照 PNG：配对页、选择账户、服务器管理、只读服务器信息"]
fn relay_ui_snapshots() {
    let full = (1240.0, 780.0);
    let min_win = (860.0, 580.0);

    render(
        "relay-01-pair-link",
        demo_app(ThemeMode::Light),
        Scene::RelayPair {
            manual: false,
            failure: None,
        },
        full,
    );
    render(
        "relay-02-pair-invalid-code-dark",
        demo_app(ThemeMode::Dark),
        Scene::RelayPair {
            manual: false,
            failure: Some(PairFailureKind::InvalidCode),
        },
        full,
    );
    render(
        "relay-03-pair-manual-pin-mismatch",
        demo_app(ThemeMode::Light),
        Scene::RelayPair {
            manual: true,
            failure: Some(PairFailureKind::PinMismatch),
        },
        full,
    );
    render(
        "relay-04-pair-manual-unreachable-min",
        demo_app(ThemeMode::Light),
        Scene::RelayPair {
            manual: true,
            failure: Some(PairFailureKind::Unreachable),
        },
        min_win,
    );

    for (name, theme, size) in [
        ("relay-05-pick-accounts", ThemeMode::Light, full),
        ("relay-06-pick-accounts-dark", ThemeMode::Dark, full),
        ("relay-07-pick-accounts-min", ThemeMode::Light, min_win),
    ] {
        let (app, _, _) = relay_demo_app(theme);
        render(name, app, Scene::RelayAccounts, size);
    }

    for (name, theme, size, confirm) in [
        ("relay-08-settings-servers", ThemeMode::Light, full, false),
        (
            "relay-09-settings-servers-dark",
            ThemeMode::Dark,
            full,
            true,
        ),
        (
            "relay-10-settings-servers-min",
            ThemeMode::Light,
            min_win,
            true,
        ),
    ] {
        let (app, servers, _) = relay_demo_app(theme);
        let scene = Scene::RelaySettings {
            account: None,
            confirm_remove: confirm.then_some(servers[1]),
        };
        render_scrolled(name, app, scene, size, 4000.0);
    }

    for (name, theme, size) in [
        ("relay-11-relay-account-readonly", ThemeMode::Light, full),
        (
            "relay-12-relay-account-readonly-dark",
            ThemeMode::Dark,
            full,
        ),
        (
            "relay-13-relay-account-readonly-min",
            ThemeMode::Light,
            min_win,
        ),
    ] {
        let (app, _, relay_account) = relay_demo_app(theme);
        let scene = Scene::RelaySettings {
            account: Some(relay_account),
            confirm_remove: None,
        };
        render(name, app, scene, size);
    }

    // 侧栏：经服务器的账户在名称后带服务器标记。
    let (sidebar, _, _) = relay_demo_app(ThemeMode::Light);
    render("relay-14-sidebar", sidebar, Scene::Main, full);

    // 服务器停掉：错误条、侧栏和设置页写明是哪台服务器、出了什么事，os error 只在悬停提示与日志里。
    let server_down = |theme: ThemeMode| {
        use mail_core::relay::error_text::{RetryHint, relay_error_text};
        use mail_core::relay::transport::{NetworkErrorKind, RelayError};
        let (mut app, servers, carol) = relay_demo_app(theme);
        app.demo_mode = false;
        let err = RelayError::network(
            NetworkErrorKind::Reset,
            "TLS 握手失败: 远程主机强迫关闭了一个现有的连接。 (os error 10054)",
        );
        app.account_states.insert(
            carol,
            crate::app::AccountSyncState::Error(
                relay_error_text(&err, "家里的服务器", RetryHint::Automatic).message,
            ),
        );
        app.relay_server_info.insert(
            servers[0],
            ServerInfoState::Failed(relay_error_text(&err, "家里的服务器", RetryHint::Manual)),
        );
        app.open_account_inbox(carol);
        app
    };
    render(
        "relay-15-server-down-main",
        server_down(ThemeMode::Light),
        Scene::Main,
        full,
    );
    render(
        "relay-16-server-down-main-min",
        server_down(ThemeMode::Dark),
        Scene::Main,
        min_win,
    );
    render_scrolled(
        "relay-17-server-down-settings",
        server_down(ThemeMode::Light),
        Scene::RelaySettings {
            account: None,
            confirm_remove: None,
        },
        full,
        300.0,
    );
}

#[test]
#[ignore = "生成日历工作区与会议邀请卡片离屏快照 PNG，供视觉审查"]
fn calendar_snapshots() {
    use crate::calendar_ui::CalendarViewMode;
    let full = (1240.0, 780.0);

    // 1. 日历月视图（浅色 + 深色）
    for (name, theme) in [
        ("cal-01-month-light", ThemeMode::Light),
        ("cal-02-month-dark", ThemeMode::Dark),
    ] {
        let mut app = demo_app(theme);
        app.set_workspace_mode(super::WorkspaceMode::Calendar, true);
        app.calendar_ui.set_view(CalendarViewMode::Month, true);
        render(name, app, Scene::Main, full);
    }

    // 2. 日历周视图 + 右侧日程详情抽屉展开
    let mut week = demo_app(ThemeMode::Light);
    week.set_workspace_mode(super::WorkspaceMode::Calendar, true);
    week.calendar_ui.set_view(CalendarViewMode::Week, true);
    week.calendar_ui.ensure_occurrences_loaded(&week.store);
    if let Some(first) = week.calendar_ui.occurrences.first().map(|o| o.event_id) {
        week.open_calendar_event(first, None);
    }
    render("cal-03-week-detail-light", week, Scene::Main, full);

    // 3. 邮件阅读区嵌入式会议邀请卡片（含时间冲突提示与 RSVP 按钮）
    let mut invite = demo_app(ThemeMode::Light);
    let gmail_id = invite.accounts[1].id;
    let gmail_inbox = invite
        .folders_of(gmail_id)
        .into_iter()
        .find(|f| f.role == mail_core::model::FolderRole::Inbox)
        .unwrap()
        .id;
    invite.select_folder(gmail_inbox);
    if let Some(id) = invite
        .list
        .iter()
        .find(|m| m.subject.contains("Q4 客户端路线图"))
        .map(|m| m.id)
    {
        invite.select_message(id);
    }
    render("cal-04-mail-invite-card-light", invite, Scene::Main, full);

    // 4. 已应答的会议邀请卡片：三个应答按钮收起为结果 + 「更改回复」
    for (name, theme) in [
        ("cal-05-invite-accepted-light", ThemeMode::Light),
        ("cal-06-invite-accepted-dark", ThemeMode::Dark),
    ] {
        let mut app = demo_app(theme);
        app.select_folder(gmail_inbox);
        let id = app
            .list
            .iter()
            .find(|m| m.subject.contains("Q4 客户端路线图"))
            .map(|m| m.id)
            .expect("演示 Gmail 收件箱应包含会议邀请邮件");
        let mut event = app
            .store
            .extract_message_invite(id)
            .unwrap()
            .expect("应能解析出会议邀请")
            .event;
        event.calendar_id = app.store.ensure_default_calendar().unwrap();
        event.my_status = mail_core::calendar::model::ParticipationStatus::Accepted;
        app.store.upsert_calendar_event(&event, false).unwrap();
        app.select_message(id);
        render(name, app, Scene::Main, full);
    }

    // 5. 详情抽屉：备注与地点含整行下划线、超长链接时应在抽屉内折行
    let mut long = demo_app(ThemeMode::Light);
    long.set_workspace_mode(super::WorkspaceMode::Calendar, true);
    long.calendar_ui.ensure_occurrences_loaded(&long.store);
    let eid = long.calendar_ui.occurrences[0].event_id;
    let mut event = long.store.calendar_event(eid).unwrap().unwrap();
    let url = format!(
        "https://teams.example.com/l/meetup-join/{}",
        "19%3ameeting_".repeat(12)
    );
    event.location = url.clone();
    event.description = format!(
        "Hi All，本周升级例会照常进行，请各位提前准备好各自模块的进度与风险说明，会后由项目组统一整理纪要。\n\n{}\nMicrosoft Teams meeting\nJoin: {url}\nMeeting ID: 123 456 789 012\n{}",
        "_".repeat(80),
        "_".repeat(80)
    );
    long.store.upsert_calendar_event(&event, false).unwrap();
    long.open_calendar_event(eid, None);
    render("cal-07-detail-long-text-light", long, Scene::Main, full);
}

#[test]
#[ignore = "生成授权码 / 应用专用密码浏览器申请引导界面快照 PNG，用于人工肉眼检视排版"]
fn secret_guide_snapshots() {
    let full = (1240.0, 780.0);
    for (name, theme, scene) in [
        (
            "wizard-gmail-app-password-light",
            ThemeMode::Light,
            Scene::WizardStep {
                provider: ProviderId::Gmail,
                password_mode: true,
                step: 1,
                guide_opened: false,
            },
        ),
        (
            "wizard-gmail-app-password-dark",
            ThemeMode::Dark,
            Scene::WizardStep {
                provider: ProviderId::Gmail,
                password_mode: true,
                step: 1,
                guide_opened: false,
            },
        ),
        (
            "wizard-gmail-app-password-opened",
            ThemeMode::Light,
            Scene::WizardStep {
                provider: ProviderId::Gmail,
                password_mode: true,
                step: 1,
                guide_opened: true,
            },
        ),
        (
            "wizard-gmail-oauth-light",
            ThemeMode::Light,
            Scene::WizardStep {
                provider: ProviderId::Gmail,
                password_mode: false,
                step: 1,
                guide_opened: false,
            },
        ),
        (
            "wizard-qq-light",
            ThemeMode::Light,
            Scene::WizardStep {
                provider: ProviderId::Qq,
                password_mode: true,
                step: 1,
                guide_opened: false,
            },
        ),
        (
            "wizard-outlook-app-password-light",
            ThemeMode::Light,
            Scene::WizardStep {
                provider: ProviderId::Outlook,
                password_mode: true,
                step: 1,
                guide_opened: false,
            },
        ),
        (
            "reauth-gmail-light",
            ThemeMode::Light,
            Scene::ReauthPassword(ProviderId::Gmail),
        ),
    ] {
        let mut app = demo_app(theme);
        select_first(&mut app);
        render(name, app, scene, full);
    }
}

#[test]
#[ignore = "生成打开链接 / 附件确认弹窗快照 PNG，用于人工肉眼检视排版"]
fn open_confirm_snapshots() {
    let long_url: &'static str = Box::leak(
        format!(
            "https://click.example.com/track?utm_source=newsletter&token={}",
            "a1B2c3D4".repeat(250)
        )
        .into_boxed_str(),
    );
    let phishing = Scene::OpenLink(
        "https://paypal.com@evil.example/login?next=%2Faccount",
        "https://paypal.com/verify",
    );
    let full = (1240.0, 780.0);
    for (name, theme, scene, size) in [
        (
            "link",
            ThemeMode::Light,
            Scene::OpenLink("https://example.com/read?id=128", "阅读全文 →"),
            full,
        ),
        (
            "link-long-narrow",
            ThemeMode::Light,
            Scene::OpenLink(long_url, "查看"),
            (860.0, 580.0),
        ),
        ("link-phishing", ThemeMode::Light, phishing, full),
        ("link-phishing-dark", ThemeMode::Dark, phishing, full),
        (
            "mailto",
            ThemeMode::Light,
            Scene::OpenLink("mailto:service@example.com?subject=hi", "联系客服"),
            full,
        ),
        (
            "attachment",
            ThemeMode::Light,
            Scene::OpenAttachment(
                "2026年第四季度华东区域销售数据汇总与同比环比分析报告（财务部终审版）.pdf",
            ),
            full,
        ),
        (
            "attachment-risky-dark",
            ThemeMode::Dark,
            Scene::OpenAttachment("报价单.docm"),
            full,
        ),
    ] {
        let mut app = demo_app(theme);
        select_first(&mut app);
        render(&format!("open-confirm-{name}"), app, scene, size);
    }
}

#[test]
#[ignore = "生成高级搜索条件胶囊与筛选面板快照 PNG，用于人工肉眼检视排版"]
fn search_ui_snapshots() {
    use std::time::Instant;

    let full = (1240.0, 780.0);
    // 1. 浅色模式：条件胶囊 + 附件命中片段高亮
    let mut chips = demo_app(ThemeMode::Light);
    chips.query = "from:云购商城 filename:pdf has:attachment -促销".into();
    chips.reload_list();
    select_first(&mut chips);
    render("17-search-chips-light", chips, Scene::Main, full);

    // 2. 浅色与深色模式：点击高级筛选按钮展开 Popover 面板（含自定义日期区间展开态）
    for (name, mode, theme_base, show_custom_date) in [
        (
            "18-search-popover-light",
            ThemeMode::Light,
            Theme::light(),
            false,
        ),
        (
            "19-search-popover-dark",
            ThemeMode::Dark,
            Theme::dark(),
            true,
        ),
    ] {
        let mut harness = Harness {
            app: demo_app(mode),
            scene: Scene::Main,
            opened: false,
        };
        harness.app.query = if show_custom_date {
            "from:云购商城 filename:pdf has:attachment after:2026-12-01 before:2026-12-31".into()
        } else {
            "from:云购商城 filename:pdf has:attachment after:7d -促销".into()
        };
        harness.app.reload_list();
        select_first(&mut harness.app);

        let mut target = Offscreen::new(full.0, full.1, 1.0).expect("创建离屏目标失败");
        let mut ctx = Context::new(theme_base);
        ctx.set_themes(Theme::light(), Theme::dark());
        let mut now = Instant::now();
        let mut step = |ctx: &mut Context, target: &mut Offscreen, harness: &mut Harness, ms| {
            now += Duration::from_millis(ms);
            ctx.input.time = Some(now);
            ctx.frame(target, harness);
        };
        for _ in 0..35 {
            step(&mut ctx, &mut target, &mut harness, 16);
        }
        let r = harness.app.search_filter_btn_rect;
        assert!(r.w > 0.0, "应测量到高级筛选按钮矩形");
        ctx.input.pointer = Some((r.x + r.w * 0.5, r.y + r.h * 0.5));
        ctx.input.pressed = true;
        step(&mut ctx, &mut target, &mut harness, 16);
        ctx.input.released = true;
        step(&mut ctx, &mut target, &mut harness, 16);
        ctx.input.pointer = None;
        for _ in 0..30 {
            step(&mut ctx, &mut target, &mut harness, 16);
        }
        assert!(
            harness.app.search_filter_popover_open,
            "高级筛选浮层应处于打开态"
        );
        let snap = target.snapshot();
        let path = out_dir().join(format!("{name}.png"));
        write_png(&path, snap.width, snap.height, &snap.pixels).expect("写入 PNG 失败");
        println!("{}", path.display());
    }
}

#[test]
#[ignore = "生成设置弹窗各分页快照 PNG，需手动运行"]
fn settings_tab_snapshots() {
    let full = (1240.0, 780.0);
    let min_win = (860.0, 520.0);
    for (name, tab) in [
        ("settings-01-general", SettingsTab::General),
        ("settings-02-reading", SettingsTab::Reading),
        ("settings-03-accounts", SettingsTab::Accounts),
        ("settings-04-shortcuts", SettingsTab::Shortcuts),
        ("settings-05-about", SettingsTab::About),
    ] {
        render(name, demo_app(ThemeMode::Light), Scene::Settings(tab), full);
    }
    render(
        "settings-06-shortcuts-dark",
        demo_app(ThemeMode::Dark),
        Scene::Settings(SettingsTab::Shortcuts),
        full,
    );
    render(
        "settings-07-general-min",
        demo_app(ThemeMode::Light),
        Scene::Settings(SettingsTab::General),
        min_win,
    );
    render(
        "settings-08-shortcuts-min",
        demo_app(ThemeMode::Light),
        Scene::Settings(SettingsTab::Shortcuts),
        min_win,
    );
    let mut empty_accounts = demo_app(ThemeMode::Light);
    empty_accounts.accounts.clear();
    empty_accounts.demo_mode = false;
    render(
        "settings-09-accounts-empty",
        empty_accounts,
        Scene::Settings(SettingsTab::Accounts),
        full,
    );
}

#[test]
#[ignore = "生成自定义通知弹窗与阅读区验证码横条快照 PNG，用于人工肉眼检视"]
fn otp_and_notify_snapshots() {
    let full = (1240.0, 780.0);
    for (suffix, mode) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
        let mut app = demo_app(mode);
        let _ = app.fetch_now(); // Link 041 305 -> 041305
        let _ = app.fetch_now(); // GitHub K7M9P2
        let _ = app.fetch_now(); // 普通新邮件
        let size = app.notify_popup.estimated_window_size(1.0);
        render(
            &format!("otp-notify-popup-{suffix}"),
            app,
            Scene::NotifyPopup,
            size,
        );

        let mut reader_app = demo_app(mode);
        let _ = reader_app.fetch_now();
        if let Some(link_id) = reader_app
            .list
            .iter()
            .find(|m| m.subject.contains("Link verification code"))
            .map(|m| m.id)
        {
            reader_app.select_message(link_id);
        }
        render(
            &format!("otp-reader-{suffix}"),
            reader_app,
            Scene::Main,
            full,
        );
    }
}

#[test]
#[ignore = "生成筛选条滑移动效逐帧快照 PNG，用于人工肉眼检视裁剪对齐与过渡质感"]
fn filter_bar_motion_frames() {
    use std::time::Instant;

    let size = (1240.0, 780.0);
    for (suffix, mode, theme_base) in [
        ("light", ThemeMode::Light, Theme::light()),
        ("dark", ThemeMode::Dark, Theme::dark()),
    ] {
        let mut harness = Harness {
            app: demo_app(mode),
            scene: Scene::Main,
            opened: false,
        };
        select_first(&mut harness.app);
        let mut target = Offscreen::new(size.0, size.1, 2.0).expect("创建离屏画布失败");
        let mut ctx = Context::new(theme_base);
        ctx.set_themes(Theme::light(), Theme::dark());
        let mut now = Instant::now();
        let mut step = |ctx: &mut Context, target: &mut Offscreen, harness: &mut Harness, ms| {
            now += Duration::from_millis(ms);
            ctx.input.time = Some(now);
            ctx.frame(target, harness);
        };

        for _ in 0..45 {
            step(&mut ctx, &mut target, &mut harness, 16);
        }

        let button_center = |ctx: &Context, label: &str| {
            let tree = ctx.accessibility();
            let b = tree
                .nodes
                .iter()
                .map(|(_, n)| n)
                .find(|n| n.role() == cpui::accesskit::Role::Button && n.label() == Some(label))
                .and_then(|n| n.bounds())
                .expect("应找到筛选按钮");
            (((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32)
        };
        let all_bounds = ctx
            .accessibility()
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == cpui::accesskit::Role::Button && n.label() == Some("全部"))
            .and_then(|n| n.bounds())
            .expect("应找到「全部」按钮");

        // 裁剪包含筛选条与上方一点搜索框、下方第一行邮件的区域（2x HiDPI，便于像素级检视）。
        let crop_x = ((all_bounds.x0 - 16.0).max(0.0) * 2.0) as u32;
        let crop_y = ((all_bounds.y0 - 16.0).max(0.0) * 2.0) as u32;
        let crop_w = (360.0 * 2.0) as u32;
        let crop_h = (64.0 * 2.0) as u32;

        let mut strips: Vec<Vec<u32>> = Vec::new();
        let mut capture = |target: &Offscreen| {
            let snap = target.snapshot();
            let mut buf = vec![0u32; (crop_w * crop_h) as usize];
            for y in 0..crop_h {
                let sy = (crop_y + y).min(snap.height - 1);
                for x in 0..crop_w {
                    let sx = (crop_x + x).min(snap.width - 1);
                    buf[(y * crop_w + x) as usize] = snap.pixels[(sy * snap.width + sx) as usize];
                }
            }
            strips.push(buf);
        };

        // Frame 0: 静止在「全部」
        capture(&target);

        // 点击「有附件」，截取 ~25% / ~45% / ~65% / 100% 关键帧。
        let target_pos = button_center(&ctx, "有附件");
        ctx.input.pointer = Some(target_pos);
        ctx.input.pressed = true;
        step(&mut ctx, &mut target, &mut harness, 16);
        ctx.input.released = true;
        step(&mut ctx, &mut target, &mut harness, 16);
        ctx.input.pointer = None;

        for frame_i in 1..=16 {
            step(&mut ctx, &mut target, &mut harness, 16);
            if matches!(frame_i, 3 | 6 | 9 | 16) {
                capture(&target);
            }
        }

        // 把 5 帧纵向拼成一张条带图（帧间加 4px 分隔线）。
        let gap = 4u32;
        let total_h = crop_h * strips.len() as u32 + gap * (strips.len() as u32 - 1);
        let sep_color = if mode == ThemeMode::Dark {
            0x0033_3338
        } else {
            0x00d4_d4d8
        };
        let mut combined = vec![sep_color; (crop_w * total_h) as usize];
        for (idx, frame_buf) in strips.iter().enumerate() {
            let y_off = idx as u32 * (crop_h + gap);
            for y in 0..crop_h {
                let dst = ((y_off + y) * crop_w) as usize;
                let src = (y * crop_w) as usize;
                combined[dst..dst + crop_w as usize]
                    .copy_from_slice(&frame_buf[src..src + crop_w as usize]);
            }
        }
        let path = out_dir().join(format!("filter-bar-motion-{suffix}.png"));
        write_png(&path, crop_w, total_h, &combined).expect("写入动效逐帧图失败");
        println!("{}", path.display());
    }
}

#[test]
#[ignore = "生成侧栏账户分组与折叠汇总快照 PNG，用于人工肉眼检视排版"]
fn account_groups_ui_snapshots() {
    use mail_core::model::{Account, AccountSource, AuthMethod, Security, ServerConfig};

    let build_grouped_app = |theme: ThemeMode| {
        let mut app = demo_app(theme);
        // 补充一个第 3 账户，展示多分组（展开 + 折叠汇总未读 + 空分组）与未分组并存。
        let extra = app
            .store
            .add_account(&Account {
                id: 0,
                display_name: "个人主号".into(),
                email: "dreamlong80@gmail.com".into(),
                login: "dreamlong80@gmail.com".into(),
                imap: ServerConfig {
                    host: "imap.gmail.com".into(),
                    port: 993,
                    security: Security::Tls,
                },
                smtp: ServerConfig {
                    host: "smtp.gmail.com".into(),
                    port: 465,
                    security: Security::Tls,
                },
                auth: AuthMethod::OAuth2(mail_core::model::OAuthProvider::Google),
                signature: String::new(),
                note: "个人Gmail".into(),
                group_id: None,
                sort_order: 0,
                source: AccountSource::Direct,
            })
            .expect("添加演示账户失败");
        let work_group = app.store.create_account_group("工作").unwrap();
        let personal_group = app.store.create_account_group("个人常用").unwrap();
        let _empty_group = app.store.create_account_group("客户项目").unwrap();

        let qq_id = app.accounts[0].id;
        let gmail_id = app.accounts[1].id;
        app.store
            .set_account_group(qq_id, Some(work_group.id))
            .unwrap();
        app.store
            .set_account_group(extra.id, Some(personal_group.id))
            .unwrap();
        app.store
            .set_account_group(gmail_id, Some(personal_group.id))
            .unwrap();
        // 让「个人常用」处于折叠态（展示组内聚合未读徽标），再加一个未分组账户验证底部未分组区。
        app.store
            .set_account_group_collapsed(personal_group.id, true)
            .unwrap();
        let _ungrouped = app
            .store
            .add_account(&Account {
                id: 0,
                display_name: "备用".into(),
                email: "backup@163.com".into(),
                login: "backup@163.com".into(),
                imap: ServerConfig {
                    host: "imap.163.com".into(),
                    port: 993,
                    security: Security::Tls,
                },
                smtp: ServerConfig {
                    host: "smtp.163.com".into(),
                    port: 465,
                    security: Security::Tls,
                },
                auth: AuthMethod::Password,
                signature: String::new(),
                note: "备用 163".into(),
                group_id: None,
                sort_order: 0,
                source: AccountSource::Direct,
            })
            .expect("添加未分组演示账户失败");
        app.refresh_snapshot();
        app.collapsed_accounts.insert(_ungrouped.id);
        select_first(&mut app);
        app
    };

    render(
        "20-account-groups-light",
        build_grouped_app(ThemeMode::Light),
        Scene::Main,
        (1240.0, 780.0),
    );
    render(
        "21-account-groups-dark",
        build_grouped_app(ThemeMode::Dark),
        Scene::Main,
        (1240.0, 780.0),
    );
    render(
        "22-account-groups-narrow",
        build_grouped_app(ThemeMode::Light),
        Scene::Main,
        (860.0, 580.0),
    );

    // 4. 拖拽中实时视觉快照：把未分组账户「备用 163」拖悬在「工作」分组上方，检视跟随预览卡、源行淡化与投放区高亮。
    for (name, mode) in [
        ("23-account-drag-preview-light", ThemeMode::Light),
        ("24-account-drag-preview-dark", ThemeMode::Dark),
    ] {
        let app = build_grouped_app(mode);
        let ungrouped_id = app
            .accounts
            .iter()
            .find(|a| a.group_id.is_none())
            .expect("应有未分组账户")
            .id;
        let work_group_id = app.account_groups[0].id;
        let mut harness = Harness {
            app,
            scene: Scene::Main,
            opened: false,
        };
        let mut target = Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏目标失败");
        let mut ctx = Context::new(Theme::light());
        ctx.set_themes(Theme::light(), Theme::dark());
        for _ in 0..8 {
            ctx.frame(&mut target, &mut harness);
            std::thread::sleep(Duration::from_millis(16));
        }
        let src_rect = harness.app.sidebar_account_rects[&ungrouped_id];
        let dst_rect = harness.app.sidebar_group_rects[&work_group_id];
        let start = (src_rect.x + src_rect.w * 0.5, src_rect.y + src_rect.h * 0.5);
        let dest = (dst_rect.x + dst_rect.w * 0.5, dst_rect.y + dst_rect.h * 0.5);

        ctx.input.pointer = Some(start);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut harness);
        ctx.input.pressed = false;

        ctx.input.pointer = Some((start.0, start.1 - 24.0));
        ctx.frame(&mut target, &mut harness);

        ctx.input.pointer = Some(dest);
        for _ in 0..18 {
            ctx.frame(&mut target, &mut harness);
            std::thread::sleep(Duration::from_millis(16));
        }
        let snap = target.snapshot();
        let path = out_dir().join(format!("{name}.png"));
        write_png(&path, snap.width, snap.height, &snap.pixels).expect("写入拖拽快照 PNG 失败");
        println!("{}", path.display());
    }
}

#[test]
#[ignore = "生成侧栏折叠/展开与过渡中段快照 PNG，需手动运行"]
fn sidebar_collapse_snapshots() {
    let full = (1240.0, 780.0);
    let narrow = (860.0, 580.0);

    // 1. 展开态（含左上角固定锚点折叠开关）
    let mut expanded = demo_app(ThemeMode::Light);
    select_first(&mut expanded);
    render("sidebar-expanded-light", expanded, Scene::Main, full);

    // 2. 折叠稳态（浅色 / 深色 / 窄窗）
    let mut collapsed_light = demo_app(ThemeMode::Light);
    collapsed_light.settings.sidebar_collapsed = true;
    select_first(&mut collapsed_light);
    render(
        "sidebar-collapsed-light",
        collapsed_light,
        Scene::Main,
        full,
    );

    let mut collapsed_dark = demo_app(ThemeMode::Dark);
    collapsed_dark.settings.sidebar_collapsed = true;
    select_first(&mut collapsed_dark);
    render("sidebar-collapsed-dark", collapsed_dark, Scene::Main, full);

    let mut collapsed_narrow = demo_app(ThemeMode::Light);
    collapsed_narrow.settings.sidebar_collapsed = true;
    select_first(&mut collapsed_narrow);
    render(
        "sidebar-collapsed-narrow",
        collapsed_narrow,
        Scene::Main,
        narrow,
    );

    // 3. 240ms 折叠动画中段帧（点击折叠后推进 ~80ms，验证无文本换行与平滑交接）
    let mut mid_app = demo_app(ThemeMode::Light);
    select_first(&mut mid_app);
    let mut target = Offscreen::new(full.0, full.1, 1.0).expect("创建离屏目标失败");
    let mut ctx = Context::new(Theme::light());
    ctx.set_themes(Theme::light(), Theme::dark());
    ctx.set_keymap(super::keymap());
    let mut now = std::time::Instant::now();
    let step = |ctx: &mut Context,
                target: &mut Offscreen,
                app: &mut MailApp,
                now: &mut std::time::Instant,
                dt_ms: u64| {
        *now += Duration::from_millis(dt_ms);
        ctx.input.time = Some(*now);
        ctx.frame(target, app);
    };
    for _ in 0..25 {
        step(&mut ctx, &mut target, &mut mid_app, &mut now, 16);
    }
    let toggle = mid_app.sidebar_toggle_rect;
    ctx.input.pointer = Some((toggle.x + toggle.w * 0.5, toggle.y + toggle.h * 0.5));
    ctx.input.pressed = true;
    step(&mut ctx, &mut target, &mut mid_app, &mut now, 16);
    ctx.input.pressed = false;
    ctx.input.released = true;
    step(&mut ctx, &mut target, &mut mid_app, &mut now, 16);
    ctx.input.released = false;
    ctx.input.pointer = None;
    step(&mut ctx, &mut target, &mut mid_app, &mut now, 16);
    let snap_early = target.snapshot();
    let path_early = out_dir().join("sidebar-morph-early-light.png");
    write_png(
        &path_early,
        snap_early.width,
        snap_early.height,
        &snap_early.pixels,
    )
    .expect("写入早期过渡快照失败");
    println!("{}", path_early.display());
    for _ in 0..3 {
        step(&mut ctx, &mut target, &mut mid_app, &mut now, 16);
    }
    let snap = target.snapshot();
    let path = out_dir().join("sidebar-morph-mid-light.png");
    write_png(&path, snap.width, snap.height, &snap.pixels).expect("写入过渡中段快照失败");
    println!("{}", path.display());
}

#[test]
#[ignore = "生成长错误信息换行展示快照 PNG，用于人工肉眼检视排版"]
fn error_message_wrapping_snapshots() {
    use mail_core::mcp::McpServerStatus;
    use mail_core::probe::ProbeReport;

    let full = (1240.0, 780.0);
    let narrow = (860.0, 580.0);

    // 1. 添加邮箱账户向导第 3 步：长 IMAP 连接测试错误（复现截图原问题）
    struct WizardErrHarness {
        app: MailApp,
        opened: bool,
    }
    impl App for WizardErrHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if !self.opened {
                self.opened = true;
                self.app
                    .wizard
                    .open_step_for_test(ui, ProviderId::Custom, true, 2, false);
                self.app.wizard.set_custom_account_for_test(
                    "long.tang@huoshen.info",
                    "imap.exmail.qq.com",
                    "993",
                    "smtp.exmail.qq.com",
                    "465",
                );
                self.app.wizard.set_probe_report_for_test(ProbeReport {
                    imap_ok: false,
                    imap_detail: "IMAP 登录失败（请检查账号与授权码）：Login fail. Account is abnormal, please go to https://exmail.qq.com/cgi-bin/help?subtype=1&id=28&no=1000585".into(),
                    smtp_ok: true,
                    smtp_detail: "SMTP 握手验证通过".into(),
                });
            }
            self.app.main_window(ui);
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }
    let mut target = Offscreen::new(full.0, full.1, 1.0).expect("创建离屏目标失败");
    let mut ctx = Context::new(Theme::light());
    ctx.set_themes(Theme::light(), Theme::dark());
    let mut wh = WizardErrHarness {
        app: demo_app(ThemeMode::Light),
        opened: false,
    };
    for _ in 0..40 {
        ctx.frame(&mut target, &mut wh);
        std::thread::sleep(Duration::from_millis(16));
    }
    let snap = target.snapshot();
    let p1 = out_dir().join("err-01-wizard-probe-fail.png");
    write_png(&p1, snap.width, snap.height, &snap.pixels).expect("写入 PNG 失败");
    println!("{}", p1.display());

    // 2. 主窗口全套错误提示条（侧栏 vault 错误 + 同步/认证错误 + 列表顶部同步横幅 + 底部发信失败）
    let make_main_err = |query: &str| {
        let mut app = demo_app(ThemeMode::Light);
        app.demo_mode = false;
        let acc0 = app.accounts[0].id;
        app.open_account_inbox(acc0);
        select_first(&mut app);
        app.vault_error = Some(
            "无法使用 Windows DPAPI 解密本地凭据主密钥（0x8009000B：Key not valid for use in specified state）".into(),
        );
        app.account_states.insert(
            acc0,
            crate::app::AccountSyncState::Error(
                "IMAP 登录失败（请检查账号与授权码）：Login fail. Account is abnormal, please visit https://exmail.qq.com/help".into(),
            ),
        );
        if let Some(acc1) = app.accounts.get(1) {
            app.account_states.insert(
                acc1.id,
                crate::app::AccountSyncState::AuthFailed(
                    "OAuth2 刷新令牌已失效（invalid_grant: Token has been expired or revoked），请重新授权".into(),
                ),
            );
        }
        app.failed_send = Some(crate::app::FailedSend {
            subject: "项目周报与线上问题复盘汇总".into(),
            error: "SMTP 投递失败：550 Mail content denied. https://service.mail.qq.com/cgi-bin/help?subtype=1&id=20022&no=1000726".into(),
            compose_snapshot: Box::new(crate::compose::ComposeState::default()),
            repair_server: None,
        });
        if !query.is_empty() {
            app.query = query.into();
            app.reload_list();
        }
        app
    };
    render("err-02-main-banners", make_main_err(""), Scene::Main, full);
    render(
        "err-03-main-narrow-search-warn",
        make_main_err("after:2026-13-45"),
        Scene::Main,
        narrow,
    );

    // 3. 设置 → MCP 启动失败长错误
    let mut mcp_app = demo_app(ThemeMode::Light);
    mcp_app.mcp_status = McpServerStatus::Error(
        "绑定 127.0.0.1:49152 失败：Only one usage of each socket address (protocol/network address/port) is normally permitted. (os error 10048)".into(),
    );
    render(
        "err-04-settings-mcp-error",
        mcp_app,
        Scene::Settings(SettingsTab::Mcp),
        full,
    );
}

/// 给第一个演示账户的「工作」补几个子文件夹（只加在内存里的界面列表上）。
fn add_tree_folders(app: &mut MailApp) {
    let work = app
        .folders
        .iter()
        .find(|f| f.path == "工作")
        .cloned()
        .expect("演示数据里应有「工作」文件夹");
    let mut next_id = app.folders.iter().map(|f| f.id).max().unwrap_or(0) + 1;
    let mut add = |path: &str, unread: u32| {
        app.folders.push(mail_core::model::Folder {
            id: next_id,
            path: path.into(),
            unread,
            ..work.clone()
        });
        next_id += 1;
    };
    add("工作/项目A/2026 年度规划", 0);
    add("工作/项目A/归档", 0);
    add("工作/项目B", 3);
    add("工作/项目B/一个名字特别特别长需要被截断的子文件夹", 0);
    add("工作/周报", 0);
    if let Some(work) = app.folders.iter_mut().find(|f| f.path == "工作") {
        work.unread = 2;
    }
}

// ---------------------------------------------------------------------------
// 极简 PNG 编码（RGB8 + 未压缩 deflate 存储块），只给快照用，不引入新依赖。
// ---------------------------------------------------------------------------

fn write_png(path: &Path, width: u32, height: u32, pixels: &[u32]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity((width as usize * 3 + 1) * height as usize);
    for row in pixels.chunks(width as usize) {
        raw.push(0);
        for &p in row {
            raw.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
        }
    }

    let mut zlib = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (i, block) in blocks.iter().enumerate() {
        zlib.push(u8::from(i + 1 == blocks.len()));
        let len = block.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    std::fs::write(path, out)
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += u32::from(x);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    (b << 16) | a
}
