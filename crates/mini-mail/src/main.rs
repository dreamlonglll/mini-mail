//! mini-mail：用 Rust + CPUI 编写的轻量邮箱客户端。
//!
//! 启动参数：
//! - `--background`：只出托盘图标、不开窗口（开机自启用）。

// release 构建不弹控制台窗口。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod body;
mod demo;
mod format;
mod icon;
mod platform;

use cpui::Options;
use cpui_desktop::{Acquired, SingleInstance};

use crate::app::{APP_ID, MailApp};

fn main() -> Result<(), cpui::Error> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let background = std::env::args().skip(1).any(|arg| arg == "--background");

    // 只允许一个实例：再次启动时把参数交给已运行的那个（它会把窗口带到前台），自己退出。
    let instance = match SingleInstance::acquire(APP_ID) {
        Ok(Acquired::Held(instance)) => Some(instance),
        Ok(Acquired::Forwarded) => return Ok(()),
        Err(error) => {
            log::warn!("无法确认是否已有实例在运行，继续启动：{error}");
            None
        }
    };

    let options = Options::new("mini-mail")
        .app_id(APP_ID)
        .keymap(app::keymap());
    cpui::run_in_background(options, MailApp::new(instance, background))
}
