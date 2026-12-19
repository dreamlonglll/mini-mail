//! 启动：日志、打开数据目录、同步事件流；后台收信（WorkManager 周期任务）的入口。

use std::sync::Arc;
use std::time::Duration;

use crate::api::models::{MailEvent, SyncRoundReport};
use crate::background::RoundTiming;
use crate::frb_generated::StreamSink;
use crate::service::EventSink;
use crate::state;

/// flutter_rust_bridge 初始化时自动调用（`RustLib.init()`）。
#[flutter_rust_bridge::frb(init)]
pub fn init_app() {
    // Android：先装自己的 logger（tag mini-mail、Info 级）。不能先调 `setup_default_user_utils`——它会抢先装一个
    // 没有 tag（按模块路径当 tag）、Trace 级的 android_logger，之后这里的 `init_once` 成了空操作，
    // rustls 等依赖的 trace 日志还会刷满 logcat（mini-todo 踩过的坑）
    #[cfg(target_os = "android")]
    {
        android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(log::LevelFilter::Info)
                .with_tag("mini-mail"),
        );
        flutter_rust_bridge::setup_backtrace();
    }
    #[cfg(not(target_os = "android"))]
    flutter_rust_bridge::setup_default_user_utils();
}

pub struct InitInfo {
    /// 实际使用的数据目录
    pub data_dir: String,
    /// 本地已有的账户数（0 = 首次使用，界面进入「添加账户」）
    pub account_count: u32,
}

/// 打开数据目录（Dart 传 `getApplicationSupportDirectory()`）：本地库 `mail.db`、凭据 `vault.bin` / `vault.key`，
/// 并启动同步引擎。重复调用（Flutter 热重启）复用已打开的内核；数据目录不能更换。
///
/// Android 上 `dirs` 拿不到默认数据目录，所以必须由宿主显式传入。
pub fn init(data_dir: String) -> Result<InitInfo, String> {
    let service = state::open(&data_dir)?;
    let account_count = u32::try_from(service.list_accounts()?.len()).unwrap_or(u32::MAX);
    Ok(InitInfo {
        data_dir: service.data_dir().display().to_string(),
        account_count,
    })
}

/// 同步事件流。Dart 侧拿到 `Stream<MailEvent>`；`init` 之后、订阅之前产生的事件会在订阅时补发。
/// 再次调用时新的 Stream 替换旧的（热重启后旧 isolate 的 Stream 已失效）。
pub fn mail_events(sink: StreamSink<MailEvent>) -> Result<(), String> {
    let forward: EventSink = Arc::new(move |event| sink.add(event).is_ok());
    state::service()?.set_event_sink(forward);
    Ok(())
}

/// 后台收信（界面不在时由 WorkManager 的后台 isolate 调用）：进程里还没打开邮件内核时打开它、启动同步引擎，
/// 等一轮同步（各账户都同步完且安静几秒，或到 `timeout_secs`），返回收到的新邮件，再关闭内核；
/// 已经打开（界面开过、进程还在）时复用、立即同步一轮，不关闭。
///
/// 同一进程里的界面 isolate 与后台 isolate 共用一个内核，不会出现两个同步引擎；后台任务不要订阅 [`mail_events`]
/// （那会抢走界面的事件流）。界面在等待期间启动的话会接管内核，这里就不再关闭。
pub fn run_background_sync(data_dir: String, timeout_secs: u32) -> Result<SyncRoundReport, String> {
    let (service, opened) = state::open_for_background(&data_dir)?;
    let timing = RoundTiming::with_timeout(Duration::from_secs(u64::from(timeout_secs.max(1))));
    let mut report = service.sync_round(timing, !opened);
    drop(service);
    report.opened_engine = opened && state::close_background();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::accounts;

    /// 进程级单例只在这一个测试里打开（其它测试直接用 `MailService`）。
    #[test]
    fn init_opens_data_dir_once() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("mini-mail").display().to_string();

        // 界面不在：后台收信自己打开内核，没有账户时立即结束，并把内核关掉
        let report = run_background_sync(data_dir.clone(), 5).unwrap();
        assert_eq!(report.account_count, 0);
        assert!(report.opened_engine);
        assert!(!report.timed_out);
        assert!(state::service().is_err(), "后台任务打开的内核用完就关闭");

        let info = init(data_dir.clone()).unwrap();
        assert_eq!(info.account_count, 0);
        assert_eq!(info.data_dir, data_dir);
        assert!(accounts::list_accounts().unwrap().is_empty());

        // 热重启再调一次：复用；换目录：拒绝
        assert_eq!(init(data_dir.clone()).unwrap().account_count, 0);
        let other = dir.path().join("other").display().to_string();
        assert!(init(other).is_err());

        // 界面开着：后台收信复用同一个内核，不关闭它
        let report = run_background_sync(data_dir, 5).unwrap();
        assert!(!report.opened_engine);
        assert!(state::service().is_ok());

        // 单例平时活到进程结束：先关掉它再删临时目录（Windows 上打开着的 mail.db 删不掉，临时目录会残留）
        assert!(state::close_for_tests());
        assert!(state::service().is_err());
        assert!(!state::close_for_tests(), "已经关闭，再调一次什么也不做");
        dir.close().expect("关闭内核后临时数据目录应能删除");
    }
}
