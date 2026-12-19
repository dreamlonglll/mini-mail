//! 原始邮件（RFC822）的磁盘缓存：`{data_dir}/raw-cache/{账户 id}/{文件名}.eml`。
//!
//! mail-core 的 `Store` 只存解析后的正文和附件，不存原文，所以 `POST /v1/messages/raw`
//! 需要自己的缓存：命中直接返回，未命中再从 IMAP 拉取并写入。
//!
//! - 文件名由「文件夹路径的哈希 + UIDVALIDITY + UID」组成，路径里的任何字符都不会进文件名；
//! - 总大小有上限，超过时按最近使用时间淘汰（LRU），淘汰到上限的 90%；
//! - 单封超过上限四分之一的邮件不缓存，避免一封大邮件挤掉一大片；
//! - 启动后第一次使用时扫描目录重建索引（以文件修改时间作为初始的使用顺序）；
//! - 写入先写临时文件再改名，进程中途退出不会留下半截文件被当成缓存。
//!
//! 全部方法都会阻塞（读写文件），异步代码里经 `spawn_blocking` 调用。

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use anyhow::{Context, Result};
use mail_core::model::AccountId;

use crate::secret;

/// 淘汰时降到上限的这个比例，避免每写一封都触发一轮淘汰。
const EVICT_TARGET_PERCENT: u64 = 90;

/// 一封缓存邮件的标识。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RawKey {
    pub account: AccountId,
    pub folder: String,
    pub uidvalidity: u32,
    pub uid: u32,
}

impl RawKey {
    fn file_name(&self) -> String {
        let folder_hash = secret::hex(&secret::sha256(self.folder.as_bytes()));
        format!(
            "{}-{}-{}.eml",
            &folder_hash[..16],
            self.uidvalidity,
            self.uid
        )
    }

    fn relative_path(&self) -> PathBuf {
        PathBuf::from(self.account.to_string()).join(self.file_name())
    }
}

struct Entry {
    size: u64,
    /// 最近使用顺序（越大越新）。
    last_used: u64,
}

#[derive(Default)]
struct Index {
    loaded: bool,
    entries: HashMap<PathBuf, Entry>,
    total: u64,
    clock: u64,
}

impl Index {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn insert(&mut self, rel: PathBuf, size: u64) {
        let last_used = self.tick();
        if let Some(old) = self.entries.insert(rel, Entry { size, last_used }) {
            self.total = self.total.saturating_sub(old.size);
        }
        self.total += size;
    }

    fn remove(&mut self, rel: &Path) {
        if let Some(old) = self.entries.remove(rel) {
            self.total = self.total.saturating_sub(old.size);
        }
    }
}

/// 原始邮件磁盘缓存。
pub struct RawCache {
    root: PathBuf,
    max_bytes: u64,
    index: Mutex<Index>,
}

impl RawCache {
    /// `max_bytes` 为 0 时不缓存（读写都直接跳过）。
    pub fn new(root: impl Into<PathBuf>, max_bytes: u64) -> RawCache {
        RawCache {
            root: root.into(),
            max_bytes,
            index: Mutex::new(Index::default()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// 当前缓存的总字节数。
    pub fn total_bytes(&self) -> u64 {
        let mut index = self.lock();
        self.ensure_loaded(&mut index);
        index.total
    }

    /// 读缓存；命中时刷新使用顺序。
    pub fn get(&self, key: &RawKey) -> Option<Vec<u8>> {
        if self.max_bytes == 0 {
            return None;
        }
        let rel = key.relative_path();
        let mut index = self.lock();
        self.ensure_loaded(&mut index);
        if !index.entries.contains_key(&rel) {
            return None;
        }
        match fs::read(self.root.join(&rel)) {
            Ok(bytes) => {
                let now = index.tick();
                if let Some(entry) = index.entries.get_mut(&rel) {
                    entry.last_used = now;
                }
                Some(bytes)
            }
            Err(err) => {
                if err.kind() != ErrorKind::NotFound {
                    log::warn!("读取原始邮件缓存失败：{err}");
                }
                index.remove(&rel);
                None
            }
        }
    }

    /// 写缓存。太大的邮件、缓存关闭时直接跳过；写失败只记日志。
    pub fn put(&self, key: &RawKey, bytes: &[u8]) {
        if self.max_bytes == 0 || bytes.is_empty() || bytes.len() as u64 > self.max_bytes / 4 {
            return;
        }
        let rel = key.relative_path();
        let mut index = self.lock();
        self.ensure_loaded(&mut index);
        if let Err(err) = self.write_file(&rel, bytes) {
            log::warn!("写入原始邮件缓存失败：{err:#}");
            return;
        }
        index.insert(rel, bytes.len() as u64);
        self.evict(&mut index);
    }

    /// 删掉某个账户的全部缓存（移除账户时）。
    pub fn remove_account(&self, account: AccountId) {
        let mut index = self.lock();
        let prefix = PathBuf::from(account.to_string());
        let doomed: Vec<PathBuf> = index
            .entries
            .keys()
            .filter(|rel| rel.starts_with(&prefix))
            .cloned()
            .collect();
        for rel in doomed {
            index.remove(&rel);
        }
        let dir = self.root.join(&prefix);
        if let Err(err) = fs::remove_dir_all(&dir)
            && err.kind() != ErrorKind::NotFound
        {
            log::warn!("删除账户 {account} 的原始邮件缓存失败：{err}");
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_file(&self, rel: &Path, bytes: &[u8]) -> Result<()> {
        let path = self.root.join(rel);
        let dir = path.parent().context("缓存路径缺少上级目录")?;
        crate::paths::create_private_dir(dir)?;
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, bytes).with_context(|| format!("写入 {} 失败", tmp.display()))?;
        if let Err(err) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("改名为 {} 失败", path.display()));
        }
        Ok(())
    }

    /// 超过上限时按最近使用顺序从旧到新删除，直到降到上限的 90%。
    fn evict(&self, index: &mut Index) {
        if index.total <= self.max_bytes {
            return;
        }
        let target = self.max_bytes / 100 * EVICT_TARGET_PERCENT;
        let mut order: Vec<(u64, PathBuf)> = index
            .entries
            .iter()
            .map(|(rel, entry)| (entry.last_used, rel.clone()))
            .collect();
        order.sort_unstable_by_key(|(last_used, _)| *last_used);
        for (_, rel) in order {
            if index.total <= target {
                break;
            }
            if let Err(err) = fs::remove_file(self.root.join(&rel))
                && err.kind() != ErrorKind::NotFound
            {
                log::warn!("淘汰原始邮件缓存失败：{err}");
                continue;
            }
            index.remove(&rel);
        }
    }

    /// 第一次使用时扫描目录，重建索引；顺手清掉上次中途退出留下的临时文件。
    fn ensure_loaded(&self, index: &mut Index) {
        if index.loaded {
            return;
        }
        index.loaded = true;
        let mut found: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
        let Ok(accounts) = fs::read_dir(&self.root) else {
            return;
        };
        for account_dir in accounts.flatten() {
            let Ok(files) = fs::read_dir(account_dir.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let Ok(meta) = file.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                match path.extension().and_then(|ext| ext.to_str()) {
                    Some("eml") => {}
                    Some("tmp") => {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    _ => continue,
                }
                let Ok(rel) = path.strip_prefix(&self.root) else {
                    continue;
                };
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                found.push((modified, rel.to_path_buf(), meta.len()));
            }
        }
        found.sort_by_key(|(modified, _, _)| *modified);
        for (_, rel, size) in found {
            index.insert(rel, size);
        }
        self.evict(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(uid: u32) -> RawKey {
        RawKey {
            account: 1,
            folder: "INBOX/项目 \"A\"".into(),
            uidvalidity: 7,
            uid,
        }
    }

    #[test]
    fn caches_and_evicts_least_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        // 上限 400 字节：单封最多 100 字节。
        let cache = RawCache::new(dir.path(), 400);
        assert_eq!(cache.get(&key(1)), None);

        for uid in 1..=4 {
            cache.put(&key(uid), &[b'a' + uid as u8; 100]);
        }
        assert_eq!(cache.total_bytes(), 400);
        // 读一下 1 号，使它变成最近使用。
        assert_eq!(cache.get(&key(1)).unwrap(), vec![b'b'; 100]);
        // 再写一封：超过上限，淘汰到 360 字节以下，最旧的 2 号先走。
        cache.put(&key(5), &[b'z'; 100]);
        assert!(cache.total_bytes() <= 360);
        assert_eq!(cache.get(&key(2)), None);
        assert!(cache.get(&key(1)).is_some());
        assert!(cache.get(&key(5)).is_some());

        // 太大的不缓存。
        cache.put(&key(9), &[0; 101]);
        assert_eq!(cache.get(&key(9)), None);
    }

    #[test]
    fn rebuilds_index_from_disk_and_removes_account() {
        let dir = tempfile::tempdir().unwrap();
        {
            let cache = RawCache::new(dir.path(), 1000);
            cache.put(&key(1), b"From: a\r\n\r\nhi");
            cache.put(
                &RawKey {
                    account: 2,
                    ..key(1)
                },
                b"other",
            );
        }
        // 留一个半截的临时文件，重建索引时应清掉。
        fs::write(dir.path().join("1").join("leftover.tmp"), b"x").unwrap();

        let cache = RawCache::new(dir.path(), 1000);
        assert_eq!(cache.get(&key(1)).unwrap(), b"From: a\r\n\r\nhi");
        assert!(!dir.path().join("1").join("leftover.tmp").exists());
        assert_eq!(cache.total_bytes(), 13 + 5);

        cache.remove_account(1);
        assert_eq!(cache.get(&key(1)), None);
        assert!(!dir.path().join("1").exists());
        assert_eq!(cache.total_bytes(), 5);

        // 关闭缓存时什么都不做。
        let off = RawCache::new(dir.path(), 0);
        off.put(&key(3), b"x");
        assert_eq!(off.get(&key(3)), None);
    }
}
