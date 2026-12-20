//! 进程级门面单例。App 启动时 Dart 调 `init(数据目录)` 打开一次；Flutter 热重启会再调一次，直接复用。
//!
//! 后台收信（WorkManager）在同一个进程里另起一个 isolate：Rust 动态库只加载一次，两个 isolate 共用这里的单例，
//! 所以同一进程里永远只有一个同步引擎。区别在于谁打开的：
//! - 界面打开的（`open`）一直开着，直到进程结束；
//! - 后台任务在界面不在时自己打开的（`open_for_background`），一轮同步后由它关闭（`close_background`）；
//!   这期间界面启动的话会复用同一个内核并接管，后台任务就不再关闭。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::service::MailService;

struct Slot {
    service: Option<Arc<MailService>>,
    /// 界面打开（或接管）过：后台任务不能关闭它
    ui: bool,
}

/// 已打开的邮件内核。同时串行化打开过程：两个并发的 `init` 不会各开一个同步引擎。
static SLOT: Mutex<Slot> = Mutex::new(Slot {
    service: None,
    ui: false,
});

fn slot() -> std::sync::MutexGuard<'static, Slot> {
    SLOT.lock().unwrap_or_else(|e| e.into_inner())
}

/// 已打开时直接复用（数据目录不能换）；没打开时打开。返回（内核，是否这次打开的）。
fn open_slot(slot: &mut Slot, data_dir: &str) -> Result<(Arc<MailService>, bool), String> {
    let dir = PathBuf::from(data_dir);
    if let Some(service) = slot.service.as_ref() {
        if service.data_dir() != dir {
            return Err(format!(
                "邮件内核已用另一个数据目录打开（{}），不能切换到 {}",
                service.data_dir().display(),
                dir.display()
            ));
        }
        return Ok((Arc::clone(service), false));
    }
    let service = MailService::open(dir)?;
    slot.service = Some(Arc::clone(&service));
    Ok((service, true))
}

/// 界面：指定数据目录并打开（已打开时直接复用，包括后台任务打开的）。数据目录一经指定不能再换。
pub(crate) fn open(data_dir: &str) -> Result<Arc<MailService>, String> {
    let mut slot = slot();
    let (service, _) = open_slot(&mut slot, data_dir)?;
    slot.ui = true;
    Ok(service)
}

/// 后台任务：已打开（界面开着，或界面已退出但进程还在）时复用，返回 `false`；没打开时由它打开，返回 `true`。
pub(crate) fn open_for_background(data_dir: &str) -> Result<(Arc<MailService>, bool), String> {
    open_slot(&mut slot(), data_dir)
}

/// 后台任务结束：界面没有接管时关闭它打开的内核（停掉同步引擎、释放数据目录的引擎锁）。返回是否关闭了。
pub(crate) fn close_background() -> bool {
    let taken = {
        let mut slot = slot();
        if slot.ui {
            return false;
        }
        slot.service.take()
    };
    // 在锁外析构：停引擎最多要等 0.5 秒
    let closed = taken.is_some();
    drop(taken);
    if closed {
        log::info!("后台收信结束，已关闭邮件内核");
    }
    closed
}

/// 测试用：不管是界面还是后台任务打开的，关闭进程里的内核（停掉同步引擎、关闭本地库、释放引擎锁），
/// 返回是否在这里析构完了。
///
/// 单例平时活到进程结束，而 Windows 上打开着的 `mail.db` 删不掉：用到单例的测试（含 `tests/e2e_wsl.rs`）
/// 在删除临时数据目录之前先调它，否则临时目录会留在系统临时目录里。
#[cfg(test)]
pub(crate) fn close_for_tests() -> bool {
    use std::time::{Duration, Instant};

    let taken = {
        let mut slot = slot();
        slot.ui = false;
        slot.service.take()
    };
    let Some(mut service) = taken else {
        return false;
    };
    // 事件转发线程分发事件时会临时升级出一个强引用：等它放手，让内核在这里析构（析构里停引擎最多等 0.5 秒）
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match Arc::try_unwrap(service) {
            Ok(inner) => {
                drop(inner);
                return true;
            }
            Err(shared) if Instant::now() < deadline => {
                service = shared;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return false,
        }
    }
}

/// 已打开的邮件内核；还没打开时报错（Dart 侧必须先 `init`）。
pub(crate) fn service() -> Result<Arc<MailService>, String> {
    slot()
        .service
        .as_ref()
        .map(Arc::clone)
        .ok_or_else(|| "邮件内核尚未初始化".to_owned())
}
