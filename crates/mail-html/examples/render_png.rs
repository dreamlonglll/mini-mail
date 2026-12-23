//! 把 HTML 邮件渲染成 PNG，并打印各阶段耗时。用于验证 Blitz 的效果与性能。
//!
//! ```text
//! cargo run --release -p mail-html --example render_png -- <输出目录> <宽度> <缩放> <文件.html>...
//! ```
//!
//! 设置环境变量 `MAIL_HTML_DARK=1` 按深色主题渲染（纸色 #1b1b1f），并打印每封邮件判定出的配色。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use mail_html::{Appearance, HtmlView, Pixels, Resources};

fn main() -> anyhow::Result<()> {
    // 嵌套上限按 8 MB 栈定，Windows 上示例程序的主线程只有 1 MB。
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(run)?
        .join()
        .expect("渲染线程异常退出")
}

fn run() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let out_dir = PathBuf::from(args.next().unwrap_or_else(|| ".scratch/out".into()));
    let width: f32 = args.next().and_then(|a| a.parse().ok()).unwrap_or(720.0);
    let scale: f32 = args.next().and_then(|a| a.parse().ok()).unwrap_or(1.5);
    std::fs::create_dir_all(&out_dir)?;
    let appearance = match std::env::var_os("MAIL_HTML_DARK") {
        Some(v) if !v.is_empty() => Appearance::Dark {
            canvas: [0x1b, 0x1b, 0x1f],
        },
        _ => Appearance::Light,
    };

    for path in args {
        let path = PathBuf::from(path);
        let html = std::fs::read_to_string(&path)?;
        let resources = Arc::new(Resources::new().with_inline("logo@mini-mail", logo_png()));

        let t = Instant::now();
        let mut view = HtmlView::new(&html, resources, width, scale, appearance)?;
        let parse_layout = t.elapsed();
        if appearance != Appearance::Light {
            println!("{}: 深色主题下配色 {:?}", path.display(), view.scheme());
        }

        let height = view.content_height();
        let t = Instant::now();
        let tile = view.render(0.0, 900.0_f32.min(height));
        let tile_time = t.elapsed();

        let t = Instant::now();
        let full = view.render(0.0, height);
        let full_time = t.elapsed();

        let t = Instant::now();
        view.resize(380.0, scale);
        let relayout = t.elapsed();
        let narrow_height = view.content_height();
        let narrow = view.render(0.0, narrow_height);

        let link = find_first_link(&mut view);

        let name = path.file_stem().unwrap().to_string_lossy();
        write_png(&out_dir.join(format!("{name}.png")), &full)?;
        write_png(&out_dir.join(format!("{name}-narrow.png")), &narrow)?;
        println!(
            "{name}: 解析+排版 {:?}，首屏 {}x{} 渲染 {:?}，整页 {}x{} 渲染 {:?}，改宽重排 {:?}，\
             内容高 {height:.0} / 窄屏 {narrow_height:.0}，拦截远程 {}，首个链接 {:?}，文字 {} 字",
            parse_layout,
            tile.width,
            tile.height,
            tile_time,
            full.width,
            full.height,
            full_time,
            relayout,
            view.blocked_remote(),
            link,
            view.plain_text().chars().count(),
        );
    }
    Ok(())
}

/// 逐行扫描左半边找第一个链接，验证命中测试。
fn find_first_link(view: &mut HtmlView) -> Option<(f32, f32, String)> {
    let height = view.content_height();
    let mut y = 0.0;
    while y < height {
        let mut x = 0.0;
        while x < view.width() {
            if let Some(href) = view.link_at(x, y) {
                return Some((x, y, href));
            }
            x += 8.0;
        }
        y += 6.0;
    }
    None
}

fn write_png(path: &Path, pixels: &Pixels) -> anyhow::Result<()> {
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), pixels.width, pixels.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&pixels.rgba)?;
    Ok(())
}

/// 一张 40x40 的蓝色圆点 PNG，当作 `cid:` 内嵌 Logo。
fn logo_png() -> Vec<u8> {
    let size = 40u32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (dx, dy) = (x as f32 - 19.5, y as f32 - 19.5);
            let inside = dx * dx + dy * dy < 18.0 * 18.0;
            rgba.extend_from_slice(if inside {
                &[250, 204, 21, 255]
            } else {
                &[255, 255, 255, 0]
            });
        }
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, size, size);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&rgba).unwrap();
    }
    out
}
