//! 检查更新、下载安装包（Android）：mail-core `update` 的薄封装，与桌面端同一套版本比较、下载与 SHA256 校验。
//!
//! 与邮件内核（`service` / `state`）无关，不需要先打开数据目录。安装包放在 Dart 传来的 `<缓存目录>/updates` 下，
//! 校验通过才落位；安装由 Dart 侧交给系统安装器，签名不符时系统会拒绝。
//!
//! 期望的 SHA256 只取自 GitHub（API 的 `digest` 或 `SHA256SUMS.txt`），拿不到就不给安装。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use mail_core::update::{
    CURRENT_VERSION, DownloadCancelHandle, DownloadProgress, ReleaseInfo, UpdateError,
    UpdateTarget, cached_installer_path, cleanup_stale_updates_in, compare_versions,
    download_and_verify_installer_blocking, download_cancel_pair,
    fetch_latest_release_from_blocking, format_published_at, releases_api_url,
    resolve_include_prerelease, select_asset,
};

use crate::api::models::{UpdateCheck, UpdateProgress, UpdateStageKind};

/// 安装包目录名。清理时会删掉里面的旧版本目录，所以只认这个名字，传错目录时不动手
const UPDATES_DIR_NAME: &str = "updates";
/// 一次取最近几个版本：够挑出最新版就行，少取一些省流量
const RELEASES_PER_PAGE: u32 = 10;

/// 进程级单例：检查到的版本留给下载用
static UPDATER: Updater = Updater::new();

pub(crate) fn updater() -> &'static Updater {
    &UPDATER
}

pub(crate) struct Updater {
    inner: Mutex<Inner>,
}

struct Inner {
    /// 最近一次检查到的最新版
    latest: Option<ReleaseInfo>,
    /// 正在进行的下载的编号，用来区分旧下载
    job: u64,
    cancel: Option<DownloadCancelHandle>,
}

/// `<缓存目录>/updates`，必须是绝对路径且以 `updates` 结尾
pub(crate) fn updates_dir(raw: &str) -> Result<PathBuf, String> {
    let dir = PathBuf::from(raw.trim());
    if !dir.is_absolute() || dir.file_name().is_none_or(|name| name != UPDATES_DIR_NAME) {
        return Err("安装包目录无效".into());
    }
    Ok(dir)
}

/// 删掉不高于当前版本的安装包和没下完的临时文件（刚升级完，旧包没用了）
pub(crate) fn cleanup(dir: &Path) {
    cleanup_stale_updates_in(dir, CURRENT_VERSION);
}

impl Updater {
    const fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                latest: None,
                job: 0,
                cancel: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 查 GitHub 上的最新版。`api_url` 为空时用官方地址（测试构建可以换成本机的假服务器）。
    pub(crate) fn check(
        &self,
        api_url: Option<&str>,
        dir: &Path,
        target: Option<UpdateTarget>,
        current: &str,
    ) -> Result<UpdateCheck, String> {
        let url = match api_url.map(str::trim).filter(|url| !url.is_empty()) {
            Some(url) => url.to_owned(),
            None => releases_api_url(RELEASES_PER_PAGE),
        };
        // 与桌面端一致：没设置过预览版偏好时，装着预览版才提示预览版
        let release =
            fetch_latest_release_from_blocking(&url, resolve_include_prerelease(None, current))?;
        let asset = target.and_then(|target| select_asset(&release, target));
        let downloaded = asset.as_ref().is_some_and(|asset| {
            // 只看大小，真正的校验在点「安装」时由 `download` 做
            cached_installer_path(dir, &release.version, &asset.name)
                .and_then(|path| {
                    std::fs::metadata(path).map_err(|err| UpdateError::Io(err.to_string()))
                })
                .is_ok_and(|meta| meta.is_file() && meta.len() == asset.size)
        });
        let check = UpdateCheck {
            current_version: current.to_owned(),
            latest_version: display_version(&release.version),
            newer: compare_versions(&release.version, current).is_gt(),
            published_at: format_published_at(&release.published_at),
            notes: release_notes(&release.body),
            size: asset.map(|asset| i64::try_from(asset.size).unwrap_or(i64::MAX)),
            downloaded,
        };
        self.lock().latest = Some(release);
        Ok(check)
    }

    /// 下载并校验最近一次检查到的版本（阻塞到结束），进度经 `emit` 报告；最后一条一定是
    /// `Ready` / `Cancelled` / `Failed` 之一。本地已有校验通过的安装包时直接 `Ready`。
    pub(crate) fn download(
        &self,
        dir: &Path,
        target: Option<UpdateTarget>,
        mut emit: impl FnMut(UpdateProgress),
    ) {
        let outcome = self.run_download(dir, target, &mut emit);
        emit(match outcome {
            Ok(Some(path)) => UpdateProgress {
                path: Some(path.display().to_string()),
                ..stage(UpdateStageKind::Ready)
            },
            Ok(None) => stage(UpdateStageKind::Cancelled),
            Err(err) => {
                log::warn!("[update] 下载或校验安装包失败：{err:?}");
                UpdateProgress {
                    error: Some(err.describe()),
                    ..stage(UpdateStageKind::Failed)
                }
            }
        });
    }

    fn run_download(
        &self,
        dir: &Path,
        target: Option<UpdateTarget>,
        emit: &mut impl FnMut(UpdateProgress),
    ) -> Result<Option<PathBuf>, UpdateError> {
        let target = target.ok_or(UpdateError::UnsupportedPlatform)?;
        let (release, job, token) = {
            let mut inner = self.lock();
            let release = inner.latest.clone().ok_or(UpdateError::AssetMissing)?;
            let (handle, token) = download_cancel_pair();
            // 同一时间只下一个：上一次还没结束就先取消它
            if let Some(mut previous) = inner.cancel.replace(handle) {
                previous.cancel();
            }
            inner.job = inner.job.wrapping_add(1);
            (release, inner.job, token)
        };
        let result = match select_asset(&release, target) {
            None => Err(UpdateError::AssetMissing),
            Some(asset) => {
                let mut reported = None;
                download_and_verify_installer_blocking(
                    dir,
                    &release,
                    &asset,
                    None,
                    token,
                    |progress| match progress {
                        DownloadProgress::FetchingChecksum => {
                            emit(stage(UpdateStageKind::Preparing));
                        }
                        DownloadProgress::Downloading { received, total } => {
                            // 每 64 KB 回调一次：百分比变了才报给界面
                            let percent = received.min(total) * 100 / total.max(1);
                            if reported != Some(percent) {
                                reported = Some(percent);
                                emit(UpdateProgress {
                                    received: i64::try_from(received).unwrap_or(i64::MAX),
                                    total: i64::try_from(total).unwrap_or(i64::MAX),
                                    ..stage(UpdateStageKind::Downloading)
                                });
                            }
                        }
                        DownloadProgress::Verifying => emit(stage(UpdateStageKind::Verifying)),
                    },
                )
            }
        };
        let mut inner = self.lock();
        if inner.job == job {
            inner.cancel = None;
        }
        result
    }

    /// 取消正在进行的下载；没有在下载时什么也不做
    pub(crate) fn cancel(&self) {
        if let Some(mut cancel) = self.lock().cancel.take() {
            cancel.cancel();
        }
    }
}

fn stage(kind: UpdateStageKind) -> UpdateProgress {
    UpdateProgress {
        kind,
        received: 0,
        total: 0,
        path: None,
        error: None,
    }
}

/// tag `v0.6.0` → 界面上的 `0.6.0`
fn display_version(tag: &str) -> String {
    tag.trim().trim_start_matches(['v', 'V']).to_owned()
}

/// 整理更新说明：去掉「下载」一节（各平台的文件表，手机上用不到）、图片、表格与行内标记，
/// 留下标题行（`## `）、列表行（`- `）与普通段落，由界面排版。
fn release_notes(body: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut skipping = false;
    for raw in body.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let line = raw.trim();
        if line.starts_with('#') {
            let title = line.trim_start_matches('#').trim();
            skipping = title == "下载";
            if !skipping && !title.is_empty() {
                lines.push(format!("## {}", plain(title)));
            }
            continue;
        }
        if skipping || line.starts_with('|') || line.starts_with("![") {
            continue;
        }
        if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            lines.push(format!("- {}", plain(item)));
        } else if !line.is_empty() {
            lines.push(plain(line));
        }
    }
    lines.join("\n")
}

fn plain(text: &str) -> String {
    text.replace("**", "").replace('`', "").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    const TARGET: Option<UpdateTarget> = Some(UpdateTarget::AndroidArm64);
    const APK_NAME: &str = "Mini-Mail_9.0.0_android-arm64-v8a.apk";

    /// 回环上的假 GitHub：`/releases` 返回一个版本，`/apk` 返回安装包，`/slow` 发一半就停住
    struct FakeGithub {
        addr: SocketAddr,
    }

    impl FakeGithub {
        fn start(apk: &'static [u8], sums: String, apk_path: &'static str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let releases = format!(
                r###"[{{"tag_name":"v9.0.0","html_url":"http://{addr}/r","published_at":"2026-12-24T02:57:47Z",
                "draft":false,"prerelease":false,
                "body":"这一版修复问题。\r\n\r\n## 问题修复\r\n- 修复 **崩溃**\r\n\r\n## 下载\r\n\r\n| 平台 | 文件 |\r\n|---|---|\r\n\r\n说明",
                "assets":[
                 {{"name":"{APK_NAME}","size":{},"browser_download_url":"http://{addr}{apk_path}"}},
                 {{"name":"SHA256SUMS.txt","size":{},"browser_download_url":"http://{addr}/sums"}}]}}]"###,
                apk.len(),
                sums.len(),
            );
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    let (releases, sums) = (releases.clone(), sums.clone());
                    thread::spawn(move || serve(stream, &releases, &sums, apk));
                }
            });
            Self { addr }
        }

        fn api(&self) -> String {
            format!("http://{}/releases", self.addr)
        }
    }

    fn serve(mut stream: TcpStream, releases: &str, sums: &str, apk: &[u8]) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let mut header = String::new();
        while reader.read_line(&mut header).unwrap() > 2 {
            header.clear();
        }
        let path = request.split(' ').nth(1).unwrap_or_default();
        let body: &[u8] = match path {
            "/releases" => releases.as_bytes(),
            "/sums" => sums.as_bytes(),
            _ => apk,
        };
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        stream.write_all(head.as_bytes()).unwrap();
        if path == "/slow" {
            stream.write_all(&body[..body.len() / 2]).unwrap();
            thread::sleep(Duration::from_secs(20));
            return;
        }
        let _ = stream.write_all(body);
    }

    fn sha256_hex(data: &[u8]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        std::fs::write(&path, data).unwrap();
        mail_core::update::sha256_file(&path).unwrap().0
    }

    fn collect(updater: &Updater, dir: &Path) -> Vec<UpdateProgress> {
        let mut events = Vec::new();
        updater.download(dir, TARGET, |event| events.push(event));
        events
    }

    #[test]
    fn checks_downloads_and_reuses_verified_apk() {
        const APK: &[u8] = b"fake apk payload";
        let server = FakeGithub::start(APK, format!("{}  {APK_NAME}\n", sha256_hex(APK)), "/apk");
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("updates");
        let updater = Updater::new();

        assert_eq!(
            collect(&updater, &dir).last().unwrap().kind,
            UpdateStageKind::Failed,
            "还没检查过，不知道下载什么"
        );

        let check = updater
            .check(Some(&server.api()), &dir, TARGET, "0.5.2")
            .unwrap();
        assert!(check.newer);
        assert_eq!(check.latest_version, "9.0.0");
        assert_eq!(check.published_at, "2026/12/24");
        assert_eq!(check.size, Some(APK.len() as i64));
        assert_eq!(check.notes, "这一版修复问题。\n## 问题修复\n- 修复 崩溃");
        assert!(!check.downloaded);

        let events = collect(&updater, &dir);
        let kinds: Vec<_> = events.iter().map(|event| event.kind).collect();
        assert_eq!(kinds.first(), Some(&UpdateStageKind::Preparing));
        assert!(kinds.contains(&UpdateStageKind::Downloading));
        assert!(kinds.contains(&UpdateStageKind::Verifying));
        let ready = events.last().unwrap();
        assert_eq!(ready.kind, UpdateStageKind::Ready);
        let path = PathBuf::from(ready.path.as_deref().unwrap());
        assert_eq!(path, dir.join("v9.0.0").join(APK_NAME));
        assert_eq!(std::fs::read(&path).unwrap(), APK);

        // 再检查一次：认出已经下载好；再「下载」直接校验通过，不重新下载
        let again = updater
            .check(Some(&server.api()), &dir, TARGET, "0.5.2")
            .unwrap();
        assert!(again.downloaded);
        let kinds: Vec<_> = collect(&updater, &dir).iter().map(|e| e.kind).collect();
        assert!(!kinds.contains(&UpdateStageKind::Downloading));
        assert_eq!(kinds.last(), Some(&UpdateStageKind::Ready));

        // 已经是这个版本：不算新版；这个 ABI 没有安装包：大小为空
        let same = updater
            .check(Some(&server.api()), &dir, None, "9.0.0")
            .unwrap();
        assert!(!same.newer);
        assert_eq!(same.size, None);
    }

    #[test]
    fn rejects_apk_with_wrong_checksum() {
        let server = FakeGithub::start(
            b"tampered apk",
            format!("{}  {APK_NAME}\n", sha256_hex(b"original apk")),
            "/apk",
        );
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("updates");
        let updater = Updater::new();
        updater
            .check(Some(&server.api()), &dir, TARGET, "0.5.2")
            .unwrap();
        let events = collect(&updater, &dir);
        let last = events.last().unwrap();
        assert_eq!(last.kind, UpdateStageKind::Failed);
        assert!(last.error.as_deref().unwrap().contains("校验"));
        assert!(last.path.is_none());
        assert!(!dir.join("v9.0.0").join(APK_NAME).exists());
    }

    #[test]
    fn cancel_stops_a_stuck_download() {
        const APK: &[u8] = b"0123456789";
        let server = FakeGithub::start(APK, format!("{}  {APK_NAME}\n", sha256_hex(APK)), "/slow");
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("updates");
        let updater = Arc::new(Updater::new());
        updater
            .check(Some(&server.api()), &dir, TARGET, "0.5.2")
            .unwrap();
        let canceller = Arc::clone(&updater);
        let mut kinds = Vec::new();
        updater.download(&dir, TARGET, |event| {
            // 收到一半的数据后取消
            if event.kind == UpdateStageKind::Downloading && event.received > 0 {
                canceller.cancel();
            }
            kinds.push(event.kind);
        });
        assert_eq!(kinds.last(), Some(&UpdateStageKind::Cancelled));
        assert!(!dir.join("v9.0.0").join(APK_NAME).exists());
        updater.cancel();
    }

    #[test]
    fn updates_dir_must_be_the_dedicated_folder() {
        let root = tempfile::tempdir().unwrap();
        let ok = root.path().join("updates");
        assert_eq!(updates_dir(&ok.display().to_string()).unwrap(), ok);
        assert!(updates_dir(&root.path().display().to_string()).is_err());
        assert!(updates_dir("updates").is_err());
        assert!(updates_dir("").is_err());
    }
}
