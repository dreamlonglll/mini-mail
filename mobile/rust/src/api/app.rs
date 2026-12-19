//! 启动：日志、打开数据目录、同步事件流。

use std::sync::Arc;

use crate::api::models::MailEvent;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::accounts;

    /// 进程级单例只在这一个测试里打开（其它测试直接用 `MailService`）。
    #[test]
    fn init_opens_data_dir_once() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("mini-mail").display().to_string();

        let info = init(data_dir.clone()).unwrap();
        assert_eq!(info.account_count, 0);
        assert_eq!(info.data_dir, data_dir);
        assert!(accounts::list_accounts().unwrap().is_empty());

        // 热重启再调一次：复用；换目录：拒绝
        assert_eq!(init(data_dir).unwrap().account_count, 0);
        let other = dir.path().join("other").display().to_string();
        assert!(init(other).is_err());
    }
}
