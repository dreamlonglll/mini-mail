//! 进程级门面单例。App 启动时 Dart 调 `init(数据目录)` 打开一次；Flutter 热重启会再调一次，直接复用。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::service::MailService;

/// 已打开的邮件内核。同时串行化打开过程：两个并发的 `init` 不会各开一个同步引擎。
static SERVICE: Mutex<Option<Arc<MailService>>> = Mutex::new(None);

/// 指定数据目录并打开（已打开时直接复用）。数据目录一经指定不能再换。
pub(crate) fn open(data_dir: &str) -> Result<Arc<MailService>, String> {
    let dir = PathBuf::from(data_dir);
    let mut guard = SERVICE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(service) = guard.as_ref() {
        if service.data_dir() != dir {
            return Err(format!(
                "邮件内核已用另一个数据目录打开（{}），不能切换到 {}",
                service.data_dir().display(),
                dir.display()
            ));
        }
        return Ok(Arc::clone(service));
    }
    let service = MailService::open(dir)?;
    *guard = Some(Arc::clone(&service));
    Ok(service)
}

/// 已打开的邮件内核；还没打开时报错（Dart 侧必须先 `init`）。
pub(crate) fn service() -> Result<Arc<MailService>, String> {
    SERVICE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(Arc::clone)
        .ok_or_else(|| "邮件内核尚未初始化".to_owned())
}
