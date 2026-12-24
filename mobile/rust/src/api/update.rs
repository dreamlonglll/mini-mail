//! 检查更新、下载安装包（实现见 `crate::update`）。不需要先 `init`。
//!
//! 安装不在这里：下载完成后 Dart 侧把 `UpdateProgress::path` 交给系统安装器。

use mail_core::update::{CURRENT_VERSION, current_target};

use crate::api::models::{UpdateCheck, UpdateProgress, UpdateStageKind};
use crate::frb_generated::StreamSink;
use crate::update;

/// 当前版本号，如 `0.5.2`（与 APK 的 versionName 同一个来源：根 `Cargo.toml`）。
pub fn app_version() -> String {
    CURRENT_VERSION.to_owned()
}

/// 查 GitHub 上的最新版（联网，最多等十几秒）。`updates_dir` 是 `<缓存目录>/updates`；
/// `api_url` 只给测试构建换成本机的假服务器，平时为空。
pub fn check_update(updates_dir: String, api_url: Option<String>) -> Result<UpdateCheck, String> {
    let dir = update::updates_dir(&updates_dir)?;
    update::updater().check(api_url.as_deref(), &dir, current_target(), CURRENT_VERSION)
}

/// 下载并校验最近一次检查到的版本。进度经 Stream 报告，最后一条是 `Ready`（带安装包路径）、`Cancelled` 或
/// `Failed`，之后 Stream 结束。可能要几分钟，所以另起线程，不占用 flutter_rust_bridge 的线程池。
pub fn download_update(updates_dir: String, sink: StreamSink<UpdateProgress>) {
    let spawned = std::thread::Builder::new()
        .name("mini-mail-updater".into())
        .spawn({
            let sink = sink.clone();
            move || match update::updates_dir(&updates_dir) {
                Ok(dir) => update::updater().download(&dir, current_target(), |progress| {
                    let _ = sink.add(progress);
                }),
                Err(error) => fail(&sink, error),
            }
        });
    if let Err(err) = spawned {
        fail(&sink, format!("启动下载失败：{err}"));
    }
}

fn fail(sink: &StreamSink<UpdateProgress>, error: String) {
    let _ = sink.add(UpdateProgress {
        kind: UpdateStageKind::Failed,
        received: 0,
        total: 0,
        path: None,
        error: Some(error),
    });
}

/// 取消正在进行的下载；没有在下载时什么也不做。
pub fn cancel_update_download() {
    update::updater().cancel();
}

/// 清理旧安装包：不高于当前版本的，和没下完的临时文件。
pub fn cleanup_updates(updates_dir: String) -> Result<(), String> {
    update::cleanup(&update::updates_dir(&updates_dir)?);
    Ok(())
}
