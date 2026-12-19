//! 服务器的邮件数据 `mail.db`（mail-core 的 [`Store`]）：连接池与首次打开时的初始化。
//!
//! - 同步引擎有自己的连接，这里的连接给 HTTP 接口和后台维护任务用；SQLite 跑在 WAL 模式，
//!   多个连接并发读、串行写，互不阻塞读。
//! - 本进程第一次打开时启用变更日志（[`Store::enable_change_log`]）、服务器事件表，并保证
//!   变更序号从 1 起（[`Store::ensure_change_seq_started`]）。触发器存在库里，同步引擎和
//!   命令行（`accounts import` 等）的连接写库时同样会记日志。
//! - 全部方法都会阻塞，异步代码里经 `spawn_blocking` 调用（见 `AppState::with_mail`）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use mail_core::store::Store;

/// 池里最多留几个空闲连接。
const MAX_IDLE_CONNECTIONS: usize = 4;

/// `mail.db` 连接池。
pub struct MailDb {
    path: PathBuf,
    idle: Mutex<Vec<Store>>,
    initialized: AtomicBool,
    /// 串行化首次初始化，避免两个请求同时重建触发器。
    init_lock: Mutex<()>,
}

impl MailDb {
    pub fn new(path: impl Into<PathBuf>) -> MailDb {
        MailDb {
            path: path.into(),
            idle: Mutex::new(Vec::new()),
            initialized: AtomicBool::new(false),
            init_lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `mail.db` 是否已经存在（还没导入过账户、也没启动过同步引擎时不存在）。
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// 打开（不存在则创建）并启用变更日志。幂等，启动同步引擎前调用一次。
    pub fn init(&self) -> Result<()> {
        let store = self.checkout()?;
        self.checkin(store);
        Ok(())
    }

    /// 用一个连接执行 `f`（会阻塞）。`mail.db` 不存在时创建。
    pub fn with<T>(&self, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
        let mut store = self.checkout()?;
        let result = f(&mut store);
        // 出错的连接也放回：rusqlite 在事务失败时已经回滚，连接本身仍可用。
        self.checkin(store);
        result
    }

    /// 与 [`MailDb::with`] 相同，但 `mail.db` 还不存在时不创建，直接返回 `None`。
    pub fn with_existing<T>(&self, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<Option<T>> {
        if !self.is_initialized() && !self.exists() {
            return Ok(None);
        }
        self.with(f).map(Some)
    }

    /// 清空空闲连接（测试里删库前用，也用于释放文件句柄）。
    pub fn close_idle(&self) {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    fn checkout(&self) -> Result<Store> {
        if let Some(store) = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
        {
            return Ok(store);
        }
        let store = Store::open(&self.path)
            .with_context(|| format!("打开邮件数据库失败：{}", self.path.display()))?;
        if !self.is_initialized() {
            let _guard = self
                .init_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !self.is_initialized() {
                store.enable_change_log().context("启用变更日志失败")?;
                store
                    .enable_server_events()
                    .context("创建服务器事件表失败")?;
                store
                    .ensure_change_seq_started()
                    .context("初始化变更序号失败")?;
                self.initialized.store(true, Ordering::Release);
            }
        }
        Ok(store)
    }

    fn checkin(&self, store: Store) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.len() < MAX_IDLE_CONNECTIONS {
            idle.push(store);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_lazily_and_enables_change_log_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = MailDb::new(dir.path().join("mail.db"));
        assert!(!db.exists());
        assert_eq!(db.with_existing(|s| s.list_accounts()).unwrap(), None);
        assert!(!db.exists(), "with_existing 不应新建 mail.db");

        db.init().unwrap();
        assert!(db.exists());
        let (min_seq, head) = db.with(|s| s.change_log_bounds()).unwrap();
        assert_eq!((min_seq, head), (1, 1), "序号应从 1 起");
        assert_eq!(
            db.with_existing(|s| s.list_accounts()).unwrap(),
            Some(Vec::new())
        );
        // 连接放回池里重复使用。
        for _ in 0..10 {
            db.with(|s| s.change_log_bounds()).unwrap();
        }
        assert!(db.idle.lock().unwrap().len() <= MAX_IDLE_CONNECTIONS);
    }
}
