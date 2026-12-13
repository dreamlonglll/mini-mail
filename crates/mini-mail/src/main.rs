//! mini-mail：用 Rust + CPUI 编写的轻量邮箱客户端。
//!
//! 启动参数：
//! - `--background`：只出托盘图标、不开窗口（开机自启用）。
//! - `--demo`：以内存演示邮箱启动，不读写本地数据库与凭据文件（供试用与 E2E 测试）。

// release 构建不弹控制台窗口。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod body;
mod compose;
mod demo;
mod format;
mod icon;
mod motion;
mod platform;
mod settings;
mod wizard;

use cpui::Options;
use cpui_desktop::{Acquired, SingleInstance};

use crate::app::{APP_ID, MailApp};

fn main() -> Result<(), cpui::Error> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let mut background = false;
    let mut demo_mode = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--background" => background = true,
            "--demo" => demo_mode = true,
            _ => {}
        }
    }

    // 正式模式只允许一个实例：再次启动时把参数交给已运行的那个（它会把窗口带到前台），自己退出。
    // `--demo` 演示/E2E 模式使用独立内存库，不与正式实例互斥，也不唤醒前台已有窗口。
    let instance = if demo_mode {
        None
    } else {
        match SingleInstance::acquire(APP_ID) {
            Ok(Acquired::Held(instance)) => Some(instance),
            Ok(Acquired::Forwarded) => return Ok(()),
            Err(error) => {
                log::warn!("无法确认是否已有实例在运行，继续启动：{error}");
                None
            }
        }
    };

    let options = Options::new("mini-mail")
        .app_id(APP_ID)
        .keymap(app::keymap());
    cpui::run_in_background(options, MailApp::new(instance, background, demo_mode))
}
