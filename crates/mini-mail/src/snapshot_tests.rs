//! 离屏界面快照：不开窗口、不碰桌面，用 CPUI 的 `Offscreen` 把主要界面画成 PNG，便于审阅布局。
//!
//! 运行：`cargo test -p mini-mail ui_snapshots -- --ignored --nocapture`，
//! 图片写到 `target/ui-snapshots/`（可用 `MINI_MAIL_SNAPSHOT_DIR` 覆盖）。
//! 动效用真实时钟推进：每个场景连续出帧约 0.8 秒，等入场过渡落定后再截图。

use std::path::{Path, PathBuf};
use std::time::Duration;

use cpui::{App, Context, Frame, Offscreen, Rect, Theme, Ui};
use mail_core::model::ThemeMode;

use super::MailApp;

#[derive(Clone, Copy, PartialEq)]
enum Scene {
    Main,
    Compose,
    Settings,
    Wizard,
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
            Scene::Settings => {
                if !self.opened {
                    self.opened = true;
                    self.app
                        .settings_dialog
                        .open(ui, &self.app.accounts, &self.app.settings);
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
    let mut harness = Harness {
        app,
        scene,
        opened: false,
    };
    let mut target = Offscreen::new(size.0, size.1, 1.0).expect("创建离屏目标失败");
    let mut ctx = Context::new(Theme::light());
    // Context::new 把明暗两套都设成同一个主题；补上深色，`Appearance::Dark` 才会生效。
    ctx.set_themes(Theme::light(), Theme::dark());
    for _ in 0..50 {
        ctx.frame(&mut target, &mut harness);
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
        Scene::Settings,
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
