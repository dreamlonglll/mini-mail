//! 应用内在线更新运行时服务（对接 `mail_core::update` 与 CPUI 界面）。
//!
//! 职责：
//! - 管理启动静默自检与「设置 → 关于」手动检查；
//! - 管理单任务后台下载状态机（取消旧任务、整数百分比节流唤醒 UI、后台完成/失败事件）；
//! - 探测平台安装模式（Windows 正式装机目录走 `setup.exe /S /LAUNCH` 静默原地升级并重启；
//!   dev / 便携 / 非装机目录强制降级为可见安装向导；macOS 挂载 dmg；Linux 打开包/所在目录）；
//! - 启动后延迟 5 秒清理 `updates/` 中不高于当前版本的旧安装包与残留 `.part-*` 文件。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use cpui::Waker;
use mail_core::update::{
    DownloadCancelHandle, DownloadProgress, ReleaseInfo, UpdateError, cleanup_stale_updates_in,
    compare_versions, current_target, default_updates_dir, download_and_verify_installer_blocking,
    download_cancel_pair, fetch_latest_release_blocking, newer_release_blocking,
    normalize_windows_dir, select_asset,
};

use crate::platform;

/// 启动后延迟清理旧安装包缓存的时间，避开刚完成静默升级时旧 `setup.exe` 尚未释放的文件句柄。
const STARTUP_CLEANUP_DELAY: Duration = Duration::from_secs(5);

/// 校验完成后的安装执行模式。
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMode {
    /// Windows 正式装机版：退出后由 `setup.exe /S /LAUNCH` 静默升级并自动重启新版。
    WindowsSilent,
    /// Windows 开发 / 便携 / 非正式安装目录：打开可见安装向导，绝不静默覆盖正式安装目录。
    WindowsInteractive,
    /// macOS：挂载并打开 `.dmg`。
    OpenInstaller,
    /// Linux：打开安装包或所在文件夹。
    RevealPackage,
}

/// 在线更新当前下载/校验阶段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateStage {
    Idle,
    FetchingChecksum,
    Downloading { received: u64, total: u64 },
    Verifying,
    Ready { path: PathBuf, mode: InstallMode },
    Failed(UpdateError),
}

impl UpdateStage {
    /// 下载进度整数百分比（`0..=100`）。
    pub fn percent(&self) -> u8 {
        match *self {
            Self::Downloading { received, total } if total > 0 => {
                ((received.min(total) * 100) / total) as u8
            }
            Self::Downloading { .. } | Self::FetchingChecksum => 0,
            Self::Verifying | Self::Ready { .. } => 100,
            Self::Idle | Self::Failed(_) => 0,
        }
    }

    /// 是否正在进行后台网络或校验任务。
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::FetchingChecksum | Self::Downloading { .. } | Self::Verifying
        )
    }
}

/// 「设置 → 关于」页手动检查更新的状态。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ManualCheckState {
    #[default]
    Idle,
    Checking,
    Result(ReleaseInfo),
    Error(String),
}

/// 后台推送给主窗口的一次性提示事件（用于弹窗未开时发 Toast）。
#[derive(Clone, Debug)]
pub enum UpdaterEvent {
    Ready(ReleaseInfo),
    Failed(ReleaseInfo, UpdateError),
}

#[derive(Default)]
struct ProgressGate {
    reported: Option<u8>,
}

impl ProgressGate {
    fn check(&mut self, received: u64, total: u64) -> Option<u8> {
        let pct = UpdateStage::Downloading { received, total }.percent();
        if self.reported == Some(pct) {
            return None;
        }
        self.reported = Some(pct);
        Some(pct)
    }
}

struct Inner {
    waker: Option<Waker>,
    template: Option<String>,
    startup_seq: u64,
    startup_release: Option<ReleaseInfo>,
    manual_seq: u64,
    manual_state: ManualCheckState,
    download_job_id: u64,
    download_release: Option<ReleaseInfo>,
    download_stage: UpdateStage,
    download_cancel: Option<DownloadCancelHandle>,
    events: Vec<UpdaterEvent>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            waker: None,
            template: None,
            startup_seq: 0,
            startup_release: None,
            manual_seq: 0,
            manual_state: ManualCheckState::Idle,
            download_job_id: 0,
            download_release: None,
            download_stage: UpdateStage::Idle,
            download_cancel: None,
            events: Vec::new(),
        }
    }
}

/// 进程内在线更新服务句柄（由 `MailApp` 持有，跨后台线程共享状态）。
#[derive(Clone, Default)]
pub struct UpdaterService {
    inner: Arc<Mutex<Inner>>,
}

impl UpdaterService {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(inner: &Inner) {
        if let Some(waker) = &inner.waker {
            waker.wake();
        }
    }

    /// 绑定 CPUI 唤醒器，后台检查与下载状态变化时立即触发重绘。
    pub fn set_waker(&self, waker: Waker) {
        self.lock().waker = Some(waker);
    }

    /// 同步设置中的自定义镜像模板；模板变化时自动清除过期的下载失败状态。
    pub fn set_download_template(&self, template: Option<String>) {
        let next = template
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let mut inner = self.lock();
        if inner.template != next {
            inner.template = next;
            if matches!(inner.download_stage, UpdateStage::Failed(_)) {
                inner.download_stage = UpdateStage::Idle;
            }
            Self::wake(&inner);
        }
    }

    /// 启动后延迟 5 秒清理 `updates/` 中不高于当前版本的旧安装包缓存。
    pub fn schedule_startup_cleanup(&self) {
        let _ = std::thread::Builder::new()
            .name("mini-mail-update-gc".into())
            .spawn(|| {
                std::thread::sleep(STARTUP_CLEANUP_DELAY);
                let root = default_updates_dir();
                cleanup_stale_updates_in(&root, env!("CARGO_PKG_VERSION"));
            });
    }

    /// 启动静默版本自检：严格比当前版本新才写入 `startup_release`，任何失败均静默忽略。
    pub fn check_startup(&self, include_prerelease: bool) {
        let seq = {
            let mut inner = self.lock();
            inner.startup_seq = inner.startup_seq.wrapping_add(1);
            inner.startup_seq
        };
        let this = self.clone();
        let _ = std::thread::Builder::new()
            .name("mini-mail-update-check".into())
            .spawn(move || {
                let found = newer_release_blocking(env!("CARGO_PKG_VERSION"), include_prerelease);
                let mut inner = this.lock();
                if inner.startup_seq == seq {
                    inner.startup_release = found;
                    Self::wake(&inner);
                }
            });
    }

    /// 「设置 → 关于」手动检查更新。
    pub fn check_manual(&self, include_prerelease: bool) {
        let seq = {
            let mut inner = self.lock();
            inner.manual_seq = inner.manual_seq.wrapping_add(1);
            inner.manual_state = ManualCheckState::Checking;
            Self::wake(&inner);
            inner.manual_seq
        };
        let this = self.clone();
        let _ = std::thread::Builder::new()
            .name("mini-mail-update-manual".into())
            .spawn(move || {
                let result = fetch_latest_release_blocking(include_prerelease);
                let mut inner = this.lock();
                if inner.manual_seq != seq {
                    return;
                }
                match result {
                    Ok(release) => {
                        if compare_versions(&release.version, env!("CARGO_PKG_VERSION")).is_gt() {
                            inner.startup_release = Some(release.clone());
                        }
                        inner.manual_state = ManualCheckState::Result(release);
                    }
                    Err(err) => {
                        inner.manual_state = ManualCheckState::Error(err);
                    }
                }
                Self::wake(&inner);
            });
    }

    /// 获取最近一次启动/手动自检发现的更新版本。
    pub fn startup_release(&self) -> Option<ReleaseInfo> {
        self.lock().startup_release.clone()
    }

    /// 获取手动检查更新的当前状态。
    pub fn manual_state(&self) -> ManualCheckState {
        self.lock().manual_state.clone()
    }

    /// 查询某版本当前的下载/就绪状态；若追踪的是其它版本则返回 `Idle`。
    pub fn stage_for(&self, version: &str) -> UpdateStage {
        let inner = self.lock();
        match inner.download_release.as_ref() {
            Some(rel) if compare_versions(&rel.version, version).is_eq() => {
                inner.download_stage.clone()
            }
            _ => UpdateStage::Idle,
        }
    }

    /// 获取当前活跃（或最近一次操作）的下载版本与阶段。
    pub fn active_release(&self) -> Option<(ReleaseInfo, UpdateStage)> {
        let inner = self.lock();
        let rel = inner.download_release.clone()?;
        Some((rel, inner.download_stage.clone()))
    }

    /// 取出待展示的后台完成/失败提示事件。
    pub fn take_events(&self) -> Vec<UpdaterEvent> {
        std::mem::take(&mut self.lock().events)
    }

    /// 开始后台下载并校验指定 release 对应当前平台的安装包。
    pub fn start_download(&self, release: ReleaseInfo) {
        let Some(target) = current_target() else {
            self.set_failed(release, UpdateError::UnsupportedPlatform);
            return;
        };
        let Some(asset) = select_asset(&release, target) else {
            self.set_failed(release, UpdateError::AssetMissing);
            return;
        };

        let (job_id, cancel_token, template) = {
            let mut inner = self.lock();
            if let Some(current) = inner.download_release.as_ref()
                && compare_versions(&current.version, &release.version).is_eq()
            {
                if inner.download_stage.is_busy() {
                    return;
                }
                if let UpdateStage::Ready { path, .. } = &inner.download_stage
                    && path.is_file()
                {
                    return;
                }
            }
            if let Some(mut prev_cancel) = inner.download_cancel.take() {
                prev_cancel.cancel();
            }
            inner.download_job_id = inner.download_job_id.wrapping_add(1);
            let job_id = inner.download_job_id;
            let (cancel_handle, cancel_token) = download_cancel_pair();
            inner.download_release = Some(release.clone());
            inner.download_stage = if asset.sha256.is_some() {
                UpdateStage::Downloading {
                    received: 0,
                    total: asset.size,
                }
            } else {
                UpdateStage::FetchingChecksum
            };
            inner.download_cancel = Some(cancel_handle);
            let template = inner.template.clone();
            Self::wake(&inner);
            (job_id, cancel_token, template)
        };

        let this = self.clone();
        let spawned = std::thread::Builder::new()
            .name("mini-mail-updater".into())
            .spawn(move || {
                let updates_root = default_updates_dir();
                let mut gate = ProgressGate::default();
                let outcome = download_and_verify_installer_blocking(
                    &updates_root,
                    &release,
                    &asset,
                    template.as_deref(),
                    cancel_token,
                    |progress| match progress {
                        DownloadProgress::FetchingChecksum => {
                            this.update_stage(job_id, UpdateStage::FetchingChecksum);
                        }
                        DownloadProgress::Downloading { received, total } => {
                            if gate.check(received, total).is_some() {
                                this.update_stage(
                                    job_id,
                                    UpdateStage::Downloading { received, total },
                                );
                            }
                        }
                        DownloadProgress::Verifying => {
                            this.update_stage(job_id, UpdateStage::Verifying);
                        }
                    },
                );
                match outcome {
                    Ok(Some(path)) => {
                        let mode = detect_install_mode();
                        this.finish_job(job_id, release, Ok((path, mode)));
                    }
                    Ok(None) => {
                        // 已取消：保持 Idle
                    }
                    Err(err) => {
                        this.finish_job(job_id, release, Err(err));
                    }
                }
            });

        if let Err(err) = spawned {
            self.finish_job(
                job_id,
                release_fallback(self),
                Err(UpdateError::Network(format!("启动更新线程失败：{err}"))),
            );
        }
    }

    /// 取消正在进行的更新下载，状态回到 `Idle`。
    pub fn cancel_download(&self) {
        let mut inner = self.lock();
        if !inner.download_stage.is_busy() {
            return;
        }
        inner.download_job_id = inner.download_job_id.wrapping_add(1);
        if let Some(mut cancel) = inner.download_cancel.take() {
            cancel.cancel();
        }
        inner.download_stage = UpdateStage::Idle;
        Self::wake(&inner);
    }

    /// 读取指定版本已就绪的安装包路径与安装模式。
    pub fn ready_info(&self, version: &str) -> Option<(ReleaseInfo, PathBuf, InstallMode)> {
        let inner = self.lock();
        match (inner.download_release.as_ref(), &inner.download_stage) {
            (Some(release), UpdateStage::Ready { path, mode })
                if compare_versions(&release.version, version).is_eq() =>
            {
                Some((release.clone(), path.clone(), *mode))
            }
            _ => None,
        }
    }

    /// 在文件管理器中定位已下载的安装包。
    pub fn reveal_downloaded(&self, version: &str) -> Result<(), String> {
        let Some((release, path, _)) = self.ready_info(version) else {
            return Ok(());
        };
        if let Err(err) = platform::reveal_in_file_manager(&path) {
            self.set_failed(release, UpdateError::Launch(err.clone()));
            return Err(err);
        }
        Ok(())
    }

    /// 标记某个版本因启动失败转入 `Failed` 状态。
    pub fn mark_launch_failed(&self, release: ReleaseInfo, reason: String) {
        self.set_failed(release, UpdateError::Launch(reason));
    }

    fn set_failed(&self, release: ReleaseInfo, error: UpdateError) {
        let mut inner = self.lock();
        inner.download_job_id = inner.download_job_id.wrapping_add(1);
        inner.download_cancel = None;
        inner.download_release = Some(release);
        inner.download_stage = UpdateStage::Failed(error);
        Self::wake(&inner);
    }

    fn update_stage(&self, job_id: u64, stage: UpdateStage) {
        let mut inner = self.lock();
        if inner.download_job_id != job_id {
            return;
        }
        inner.download_stage = stage;
        Self::wake(&inner);
    }

    fn finish_job(
        &self,
        job_id: u64,
        release: ReleaseInfo,
        result: Result<(PathBuf, InstallMode), UpdateError>,
    ) {
        let mut inner = self.lock();
        if inner.download_job_id != job_id {
            return;
        }
        inner.download_cancel = None;
        match result {
            Ok((path, mode)) => {
                inner.download_stage = UpdateStage::Ready { path, mode };
                inner.events.push(UpdaterEvent::Ready(release));
            }
            Err(error) => {
                log::warn!("[updater] 下载或校验失败：{error:?}");
                inner.download_stage = UpdateStage::Failed(error.clone());
                inner.events.push(UpdaterEvent::Failed(release, error));
            }
        }
        Self::wake(&inner);
    }
}

fn release_fallback(service: &UpdaterService) -> ReleaseInfo {
    service
        .lock()
        .download_release
        .clone()
        .unwrap_or(ReleaseInfo {
            version: String::new(),
            url: String::new(),
            published_at: String::new(),
            prerelease: false,
            body: String::new(),
            assets: Vec::new(),
        })
}

/// Windows 正式装机版静默原地升级并重启（`setup.exe /S /LAUNCH`）。
pub fn spawn_windows_silent_installer(path: &Path) -> Result<(), String> {
    Command::new(path)
        .args(["/S", "/LAUNCH"])
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// 探测本机当前的安装模式。
pub fn detect_install_mode() -> InstallMode {
    #[cfg(target_os = "windows")]
    {
        let has_override =
            std::env::var_os("MINI_MAIL_DATA_DIR").is_some_and(|value| !value.is_empty());
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let reg_dir = platform::read_windows_install_location();
        classify_windows_install_mode(has_override, exe_dir.as_deref(), reg_dir.as_deref())
    }
    #[cfg(target_os = "macos")]
    {
        InstallMode::OpenInstaller
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        InstallMode::RevealPackage
    }
}

/// 判断 Windows 当前运行实例应走静默原地升级还是可见安装向导。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn classify_windows_install_mode(
    has_data_dir_override: bool,
    current_exe_dir: Option<&Path>,
    installed_dir: Option<&Path>,
) -> InstallMode {
    if has_data_dir_override {
        return InstallMode::WindowsInteractive;
    }
    match (current_exe_dir, installed_dir) {
        (Some(cur), Some(inst)) => {
            let cur_norm = normalize_windows_dir(cur);
            let inst_norm = normalize_windows_dir(inst);
            if !cur_norm.is_empty() && cur_norm == inst_norm {
                InstallMode::WindowsSilent
            } else {
                InstallMode::WindowsInteractive
            }
        }
        _ => InstallMode::WindowsInteractive,
    }
}

/// 就绪状态下的主操作按钮文案。
pub fn ready_action_label(mode: InstallMode) -> &'static str {
    match mode {
        InstallMode::WindowsSilent => "重启并更新",
        InstallMode::WindowsInteractive => "运行安装程序",
        InstallMode::OpenInstaller | InstallMode::RevealPackage => "打开安装包",
    }
}

/// 就绪状态下的说明文案。
pub fn ready_hint(mode: InstallMode) -> &'static str {
    match mode {
        InstallMode::WindowsSilent => {
            "安装包已下载并通过 SHA256 校验，点击「重启并更新」将自动完成升级并重新打开。"
        }
        InstallMode::WindowsInteractive => {
            "安装包已下载并通过 SHA256 校验（当前为便携或开发实例，将打开安装向导由你确认路径）。"
        }
        InstallMode::OpenInstaller => {
            "DMG 安装镜像已通过 SHA256 校验，点击「打开安装包」后将 Mini-Mail 拖入应用程序即可。"
        }
        InstallMode::RevealPackage => {
            "安装包已通过 SHA256 校验，可点击打开或前往所在文件夹进行安装/替换。"
        }
    }
}

/// 切换「接收预览版更新」开关后是否应立即按新频道重新检查。
pub fn should_recheck_on_prerelease_toggle(next: bool, state: &ManualCheckState) -> bool {
    next || !matches!(state, ManualCheckState::Idle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_install_mode_only_uses_silent_for_installed_dir() {
        assert_eq!(
            classify_windows_install_mode(
                false,
                Some(Path::new(r"\\?\C:\Users\Alice\AppData\Local\Mini-Mail")),
                Some(Path::new(r"c:\users\alice\appdata\local\mini-mail\")),
            ),
            InstallMode::WindowsSilent
        );
        assert_eq!(
            classify_windows_install_mode(
                true,
                Some(Path::new(r"C:\Users\Alice\AppData\Local\Mini-Mail")),
                Some(Path::new(r"C:\Users\Alice\AppData\Local\Mini-Mail")),
            ),
            InstallMode::WindowsInteractive
        );
        assert_eq!(
            classify_windows_install_mode(
                false,
                Some(Path::new(r"D:\Git\mini-mail\target\debug")),
                Some(Path::new(r"C:\Users\Alice\AppData\Local\Mini-Mail")),
            ),
            InstallMode::WindowsInteractive
        );
        assert_eq!(
            classify_windows_install_mode(false, Some(Path::new(r"D:\Portable\Mini-Mail")), None,),
            InstallMode::WindowsInteractive
        );
    }

    #[test]
    fn ready_labels_cover_all_modes() {
        for mode in [
            InstallMode::WindowsSilent,
            InstallMode::WindowsInteractive,
            InstallMode::OpenInstaller,
            InstallMode::RevealPackage,
        ] {
            assert!(!ready_action_label(mode).is_empty());
            assert!(!ready_hint(mode).is_empty());
        }
    }

    #[test]
    fn prerelease_toggle_recheck_logic() {
        assert!(should_recheck_on_prerelease_toggle(
            true,
            &ManualCheckState::Idle
        ));
        assert!(!should_recheck_on_prerelease_toggle(
            false,
            &ManualCheckState::Idle
        ));
        assert!(should_recheck_on_prerelease_toggle(
            false,
            &ManualCheckState::Checking
        ));
        assert!(should_recheck_on_prerelease_toggle(
            false,
            &ManualCheckState::Error("net".into())
        ));
    }
}
