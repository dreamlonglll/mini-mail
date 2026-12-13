//! mini-mail：用 Rust + CPUI 编写的轻量邮箱客户端。
//!
//! 启动参数：
//! - `--background`：只出托盘图标、不开窗口（开机自启用）。
//! - `--demo`：以内存演示邮箱启动，不读写本地数据库与凭据文件（供试用与 E2E 测试）。
//! - `--quit`：经单实例通道请求正在运行的正式实例优雅退出（供安装器升级/卸载清场用）；
//!   若当前没有正在运行的实例则直接退出。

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
mod reauth;
mod settings;
mod update_dialog;
mod updater;
mod wizard;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use cpui::Options;
use cpui_desktop::{Acquired, SingleInstance};
use mail_core::store::default_data_dir;

use crate::app::{APP_ID, MailApp};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LOG_FILES: usize = 3;

/// 按大小滚动的本地文件日志器（写入 `data_dir/logs/mini-mail.log`，debug 模式同时输出到 stderr）。
struct RollingFileLogger {
    level: log::LevelFilter,
    log_path: Option<PathBuf>,
    file_lock: Mutex<()>,
}

impl RollingFileLogger {
    fn init(demo_mode: bool) {
        let level = std::env::var("RUST_LOG")
            .ok()
            .and_then(|v| v.parse::<log::LevelFilter>().ok())
            .unwrap_or(log::LevelFilter::Info);
        let log_path = if demo_mode {
            None
        } else {
            let dir = default_data_dir().join("logs");
            if fs::create_dir_all(&dir).is_ok() {
                Some(dir.join("mini-mail.log"))
            } else {
                None
            }
        };
        let logger = Box::new(RollingFileLogger {
            level,
            log_path,
            file_lock: Mutex::new(()),
        });
        if log::set_boxed_logger(logger).is_ok() {
            log::set_max_level(level);
        }
    }

    fn rotate_if_needed(&self, path: &PathBuf) {
        let Ok(meta) = fs::metadata(path) else {
            return;
        };
        if meta.len() < MAX_LOG_BYTES {
            return;
        }
        for i in (1..MAX_LOG_FILES).rev() {
            let from = path.with_extension(format!("log.{i}"));
            let to = path.with_extension(format!("log.{}", i + 1));
            let _ = fs::rename(&from, &to);
        }
        let first = path.with_extension("log.1");
        let _ = fs::rename(path, &first);
    }
}

impl log::Log for RollingFileLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let line = format!(
            "[{} {:5} {}] {}\n",
            now,
            record.level(),
            record.target(),
            record.args()
        );
        #[cfg(debug_assertions)]
        {
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
        if let Some(path) = &self.log_path {
            let _guard = self.file_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.rotate_if_needed(path);
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }

    fn flush(&self) {}
}

fn main() -> Result<(), cpui::Error> {
    let mut background = false;
    let mut demo_mode = false;
    let mut quit_running = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--background" => background = true,
            "--demo" => demo_mode = true,
            "--quit" => quit_running = true,
            _ => {}
        }
    }

    RollingFileLogger::init(demo_mode);

    // 正式模式只允许一个实例：再次启动时把参数交给已运行的那个（它会把窗口带到前台或响应 `--quit`），自己退出。
    // `--demo` 演示/E2E 模式使用独立内存库，不与正式实例互斥，也不唤醒前台已有窗口。
    let instance = if demo_mode {
        None
    } else {
        match SingleInstance::acquire(APP_ID) {
            Ok(Acquired::Held(instance)) => {
                if quit_running {
                    // 没有其他正式实例在运行，`--quit` 无需再启动界面。
                    return Ok(());
                }
                Some(instance)
            }
            Ok(Acquired::Forwarded) => return Ok(()),
            Err(error) => {
                if quit_running {
                    return Ok(());
                }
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
