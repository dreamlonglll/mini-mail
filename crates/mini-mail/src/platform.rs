//! 少量系统接口：用默认程序打开链接/目录/安全附件、带 Mark-of-the-Web 写附件、开机自启。

use std::path::{Path, PathBuf};

use mail_core::security::inspect_link;

/// 拒绝直接运行的危险可执行扩展名，避免在阅读区误点直接执行恶意脚本或程序。
const BLOCKED_OPEN_EXTS: &[&str] = &[
    "exe", "com", "bat", "cmd", "msi", "msp", "scr", "pif", "vbs", "vbe", "js", "jse", "wsf",
    "wsh", "ps1", "hta", "cpl", "jar", "reg", "lnk", "dll",
];

/// 用系统默认程序打开本地附件文件（拒绝常见可执行后缀）。
pub fn open_file(path: &Path) -> Result<(), String> {
    if !is_safe_to_open_directly(path) {
        return Err(
            "出于安全考虑，不允许直接打开可执行类型的附件，请点击右侧另存为后再检查".into(),
        );
    }
    imp::open_file(path)
}

/// 判断附件路径后缀是否允许在阅读区直接用系统默认程序打开。
pub fn is_safe_to_open_directly(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    !BLOCKED_OPEN_EXTS.contains(&ext.as_str())
}

/// 校验并规范化外部链接（仅放行 `http:`、`https:`、`mailto:`，经 `url::Url` 解析重序列化）。
pub fn validate_open_url(url: &str) -> Result<String, String> {
    inspect_link(url, None).map(|info| info.normalized_url)
}

/// 用系统默认程序打开 `http(s):`、`mailto:` 链接。其他协议一律拒绝，
/// 防止邮件里的 `file:`、`ms-msdt:` 之类链接被当成命令执行。
pub fn open_url(url: &str) -> Result<(), String> {
    let normalized = validate_open_url(url)?;
    imp::open_url(&normalized)
}

/// 调起系统浏览器进行 OAuth2 授权；若设置了 `MINI_MAIL_OAUTH_URL_FILE`（供无头 E2E 测试使用），
/// 则把授权 URL 原子写入该文件而不弹窗干扰用户真实桌面。
pub fn open_oauth_url(url: &str) -> Result<(), String> {
    let normalized = validate_open_url(url)?;
    if let Some(path) = std::env::var_os("MINI_MAIL_OAUTH_URL_FILE")
        && !path.is_empty()
    {
        let target = std::path::PathBuf::from(path);
        let tmp = target.with_extension("tmp");
        std::fs::write(&tmp, normalized.as_bytes())
            .map_err(|e| format!("写入授权链接失败：{e}"))?;
        std::fs::rename(&tmp, &target).map_err(|e| format!("提交授权链接失败：{e}"))?;
        return Ok(());
    }
    imp::open_url(&normalized)
}

/// 本机计算机名，配对邮件服务器时作为设备名登记（Windows 取 `COMPUTERNAME`，其它平台取 `HOSTNAME`）。
pub fn device_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|v| v.to_string_lossy().trim().to_owned())
        .find(|v| !v.is_empty())
        .unwrap_or_else(|| "mini-mail 桌面端".to_owned())
}

/// 在系统文件管理器中打开本地目录（用于存储错误恢复页打开数据目录）。
pub fn open_directory(path: &Path) -> Result<(), String> {
    imp::open_directory(path)
}

/// 在系统文件管理器中定位并选中指定文件（在线更新下载完成后「打开所在文件夹」用）。
pub fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    imp::reveal_in_file_manager(path)
}

/// 启动经 SHA256 校验通过的安装包（Windows 交互式安装向导 / macOS 挂载 dmg / Linux 默认打开）。
/// 不经过附件的黑名单拦截，仅由应用内在线更新器在校验通过后调用。
pub fn open_verified_installer(path: &Path) -> Result<(), String> {
    imp::open_verified_installer(path)
}

/// Windows 上读取 NSIS 安装器写入的正式安装目录（`HKCU\...\Uninstall\Mini-Mail\InstallLocation`）。
/// 非 Windows 平台始终返回 `None`。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn read_windows_install_location() -> Option<std::path::PathBuf> {
    imp::read_windows_install_location()
}

/// 保存来自邮件的附件文件，并在 Windows 上附加 Mark-of-the-Web（`:Zone.Identifier`, `ZoneId=3`），
/// 提示系统与 Defender 该文件来自互联网。
pub fn write_file_with_motw(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)?;
    imp::attach_motw(path);
    Ok(())
}

/// 规避 `cpui 0.3.0` 在 Windows `GetSaveFileNameW` 返回路径时的缓冲区残留缺陷：
///
/// `cpui` 会把初始 `file_name` 预填进 `lpstrFile` 缓冲区，但 `GetSaveFileNameW`（无
/// `OFN_ALLOWMULTISELECT`）返回时只写入 `<最终路径>\0` 单个终止符，不清理后续字节。
/// 当用户重命名为更短的名字且最终完整路径的 UTF-16 长度比初始 `file_name` 至少短 2 个码元时，
/// 缓冲区会残留 `<最终路径>\0<原文件名尾巴>\0\0`；`cpui` 的 `selected(&buffer)` 会按多选协议
/// 拼接成 `<最终路径>\<原文件名尾巴>`，导致写入时报「系统找不到指定的路径」(os error 3)。
pub fn normalize_save_dialog_path(chosen: &Path, initial_file_name: &str) -> PathBuf {
    imp::normalize_save_dialog_path(chosen, initial_file_name)
}

/// 判断本地路径的扩展名是否属于写信正文支持的内嵌图片格式。
pub fn is_supported_inline_image_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp")
    )
}

/// 读取系统剪贴板中的本地图片文件路径（Windows `CF_HDROP`：在文件资源管理器或微信/QQ 中
/// 复制图片文件时，剪贴板可能只带文件路径而不带位图）。仅返回存在且受支持的图片文件。
#[cfg_attr(test, allow(dead_code))]
pub fn clipboard_image_files() -> Vec<PathBuf> {
    imp::clipboard_image_files()
        .into_iter()
        .filter(|path| path.is_file() && is_supported_inline_image_path(path))
        .collect()
}

/// 开机自启的注册表值名。
#[cfg(windows)]
const RUN_VALUE: &str = "mini-mail";

/// 是否已设为开机自启。
pub fn autostart_enabled() -> bool {
    imp::autostart_enabled()
}

/// 开启或关闭开机自启。开启时以 `--background` 启动：只出托盘图标，不弹窗口。
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    imp::set_autostart(enabled)
}

/// 生成 Linux XDG 自启 `.desktop` 文件内容。
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
pub(crate) fn render_linux_desktop_entry(exe: &Path) -> String {
    let escaped = exe
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "[Desktop Entry]\nType=Application\nName=Mini-Mail\nComment=Lightweight desktop email client\nExec=\"{escaped}\" --background\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    )
}

/// 生成 macOS LaunchAgent `.plist` 文件内容。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn render_macos_launch_agent_plist(exe: &Path) -> String {
    let escaped = exe
        .to_string_lossy()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>com.mini-mail.app</string>\n  <key>ProgramArguments</key>\n  <array>\n    <string>{escaped}</string>\n    <string>--background</string>\n  </array>\n  <key>RunAtLoad</key>\n  <true/>\n</dict>\n</plist>\n"
    )
}

/// 环境变量 `MINI_MAIL_REDUCED_MOTION` 的强制值：`1` 减弱、`0` 不减弱；未设置或无法识别时为 `None`。
pub fn reduced_motion_override() -> Option<bool> {
    let v = std::env::var_os("MINI_MAIL_REDUCED_MOTION")?;
    let s = v.to_string_lossy();
    if s == "1" || s.eq_ignore_ascii_case("true") {
        Some(true)
    } else if s == "0" || s.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// 系统是否偏好减弱动效（Windows“在 Windows 中显示动画”关闭）。
pub fn prefers_reduced_motion() -> bool {
    imp::prefers_reduced_motion()
}

/// 前台是否有其他应用处于全屏状态（全屏视频、浏览器 F11、游戏、演示文稿放映等）。
/// 新邮件到达时若为 `true` 则不弹提醒，避免打扰；mini-mail 自己的窗口不计入。
/// 目前只在 Windows 上检测，其他平台始终返回 `false`。
pub fn foreground_fullscreen() -> bool {
    imp::foreground_fullscreen()
}

/// 铺满整块显示器的系统外壳界面（桌面、Alt+Tab / 任务视图），不算“应用全屏”。
#[cfg_attr(not(windows), allow(dead_code))]
fn is_shell_surface_class(class: &str) -> bool {
    matches!(
        class,
        "Progman" | "WorkerW" | "XamlExplorerHostIslandWindow" | "MultitaskingViewFrame"
    )
}

/// 窗口客户区（屏幕坐标 `[left, top, right, bottom]`）是否完整覆盖所在显示器。
/// 用客户区而非整窗判断：任务栏自动隐藏时，普通最大化窗口的外框也会铺满显示器，但标题栏占掉了客户区顶部。
#[cfg_attr(not(windows), allow(dead_code))]
fn client_covers_monitor(client: [i32; 4], monitor: [i32; 4]) -> bool {
    let [cl, ct, cr, cb] = client;
    let [ml, mt, mr, mb] = monitor;
    mr > ml && mb > mt && cl <= ml && ct <= mt && cr >= mr && cb >= mb
}

#[cfg(windows)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::{
        DragQueryFileW, HDROP, QUERY_USER_NOTIFICATION_STATE, QUNS_PRESENTATION_MODE,
        QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState, ShellExecuteW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetClientRect, GetDesktopWindow, GetForegroundWindow, GetShellWindow,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, SPI_GETCLIENTAREAANIMATION,
        SW_SHOWNORMAL, SystemParametersInfoW,
    };

    use super::RUN_VALUE;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const UNINST_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Mini-Mail";
    const LEGACY_UNINST_KEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\mini-mail";

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text).encode_wide().chain(Some(0)).collect()
    }

    pub fn open_url(url: &str) -> Result<(), String> {
        shell_open(url, "无法打开链接")
    }

    pub fn open_file(path: &std::path::Path) -> Result<(), String> {
        shell_open(&path.to_string_lossy(), "无法打开附件")
    }

    fn shell_open(target: &str, err_prefix: &str) -> Result<(), String> {
        let verb = wide("open");
        let file = wide(target);
        // ShellExecuteW 成功时返回大于 32 的值。
        let result = unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        if result as isize > 32 {
            Ok(())
        } else {
            Err(format!("{err_prefix}（错误 {}）", result as isize))
        }
    }

    pub fn open_directory(path: &Path) -> Result<(), String> {
        let verb = wide("open");
        let file = wide(&path.to_string_lossy());
        let result = unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        if result as isize > 32 {
            Ok(())
        } else {
            Err(format!("无法打开目录（错误 {}）", result as isize))
        }
    }

    pub fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
        // explorer.exe 的 `/select,<path>` 要求用原始参数拼写避免额外引号破坏解析。
        use std::os::windows::process::CommandExt as _;
        let mut arg = OsString::from("/select,");
        arg.push(path.as_os_str());
        Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .or_else(|_| Command::new("explorer.exe").arg(arg).spawn())
            .map(|_| ())
            .map_err(|err| format!("无法在资源管理器中定位文件：{err}"))
    }

    pub fn open_verified_installer(path: &Path) -> Result<(), String> {
        Command::new(path)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("启动安装程序失败：{err}"))
    }

    pub fn read_windows_install_location() -> Option<PathBuf> {
        read_reg_sz_hkcu(UNINST_KEY, "InstallLocation")
            .or_else(|| read_reg_sz_hkcu(LEGACY_UNINST_KEY, "InstallLocation"))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    fn read_reg_sz_hkcu(subkey: &str, value_name: &str) -> Option<String> {
        let path = wide(subkey);
        let mut key: HKEY = null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut key,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let name = wide(value_name);
        let mut value_type: u32 = 0;
        let mut bytes: u32 = 0;
        let q1 = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                null(),
                &mut value_type,
                null_mut(),
                &mut bytes,
            )
        };
        if q1 != ERROR_SUCCESS || value_type != REG_SZ || bytes < 2 {
            unsafe { RegCloseKey(key) };
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        let q2 = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                null(),
                &mut value_type,
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        unsafe { RegCloseKey(key) };
        if q2 != ERROR_SUCCESS {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let os = OsString::from_wide(&buf[..len]);
        Some(os.to_string_lossy().into_owned())
    }

    /// 写入 NTFS 备用数据流 `<path>:Zone.Identifier`（ZoneId=3 = Internet）。
    /// FAT32/exFAT 等不支持 ADS 的文件系统会返回错误，仅记日志不阻断文件保存。
    pub fn attach_motw(path: &std::path::Path) {
        let mut ads = path.as_os_str().to_os_string();
        ads.push(":Zone.Identifier");
        let ads_path = std::path::PathBuf::from(ads);
        if let Err(err) = std::fs::write(&ads_path, "[ZoneTransfer]\r\nZoneId=3\r\n") {
            log::debug!("写入附件 Zone.Identifier 失败（可能非 NTFS 卷）：{err}");
        }
    }

    /// 与 `cpui 0.3.0` Windows `GetSaveFileNameW` 对话框一致的 `lpstrFile` 缓冲区上限（UTF-16 码元数）。
    const CPUI_FILE_DIALOG_BUFFER: usize = 32 * 1024;

    pub fn normalize_save_dialog_path(chosen: &Path, initial_file_name: &str) -> PathBuf {
        let Some(parent) = chosen.parent() else {
            return chosen.to_path_buf();
        };
        let Some(tail) = chosen.file_name() else {
            return chosen.to_path_buf();
        };
        // 正常保存对话框启用了 OFN_PATHMUSTEXIST，合法结果的 parent 必为已存在的目录。
        // 仅当 parent 不是目录且其上级目录存在时，才可能是 cpui 将真实文件路径误当目录拼上了残留尾巴。
        if parent.is_dir() || !parent.parent().is_some_and(Path::is_dir) {
            return chosen.to_path_buf();
        }
        let initial_wide: Vec<u16> = initial_file_name
            .encode_utf16()
            .take(CPUI_FILE_DIALOG_BUFFER - 1)
            .collect();
        let parent_len = parent.as_os_str().encode_wide().count();
        let Some(expected_tail) = parent_len
            .checked_add(1)
            .and_then(|start| initial_wide.get(start..))
        else {
            return chosen.to_path_buf();
        };
        if expected_tail.is_empty() {
            return chosen.to_path_buf();
        }
        let actual_tail: Vec<u16> = tail.encode_wide().collect();
        if actual_tail == expected_tail {
            parent.to_path_buf()
        } else {
            chosen.to_path_buf()
        }
    }

    pub fn clipboard_image_files() -> Vec<PathBuf> {
        // CF_HDROP：文件资源管理器或微信/QQ 复制本地图片文件时写入剪贴板的文件列表格式。
        const CF_HDROP: u32 = 15;
        const OPEN_ATTEMPTS: u32 = 5;
        const MAX_FILES: u32 = 32;

        let mut opened = false;
        for attempt in 0..OPEN_ATTEMPTS {
            // SAFETY: 不绑定窗口句柄打开剪贴板；打开成功后在函数退出前必定成对 CloseClipboard。
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                opened = true;
                break;
            }
            if attempt + 1 < OPEN_ATTEMPTS {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        if !opened {
            return Vec::new();
        }

        let mut paths = Vec::new();
        // SAFETY: 剪贴板已打开；GetClipboardData 返回的句柄归系统剪贴板所有，只读不释放。
        let handle = unsafe { GetClipboardData(CF_HDROP) };
        if !handle.is_null() {
            let hdrop = handle as HDROP;
            // SAFETY: hdrop 是剪贴板持有的有效 CF_HDROP 句柄；先查数量，再按每个路径长度分配缓冲区读取。
            let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) }.min(MAX_FILES);
            for idx in 0..count {
                let len = unsafe { DragQueryFileW(hdrop, idx, null_mut(), 0) };
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize + 1];
                let written =
                    unsafe { DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), buf.len() as u32) };
                if written > 0 {
                    paths.push(PathBuf::from(OsString::from_wide(&buf[..written as usize])));
                }
            }
        }
        // SAFETY: 与前面成功的 OpenClipboard 成对关闭。
        unsafe { CloseClipboard() };
        paths
    }

    fn open_run_key(access: u32) -> Result<HKEY, String> {
        let path = wide(RUN_KEY);
        let mut key: HKEY = null_mut();
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &mut key) };
        if status == ERROR_SUCCESS {
            Ok(key)
        } else {
            Err(format!("无法打开注册表启动项（错误 {status}）"))
        }
    }

    pub fn autostart_enabled() -> bool {
        let Ok(key) = open_run_key(KEY_QUERY_VALUE) else {
            return false;
        };
        let name = wide(RUN_VALUE);
        let status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        unsafe { RegCloseKey(key) };
        status == ERROR_SUCCESS
    }

    pub fn set_autostart(enabled: bool) -> Result<(), String> {
        let key = open_run_key(KEY_SET_VALUE)?;
        let name = wide(RUN_VALUE);
        let status = if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let command = format!("\"{}\" --background", exe.display());
            let data = wide(&command);
            unsafe {
                RegSetValueExW(
                    key,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr().cast(),
                    (data.len() * 2) as u32,
                )
            }
        } else {
            unsafe { RegDeleteValueW(key, name.as_ptr()) }
        };
        unsafe { RegCloseKey(key) };
        if status == ERROR_SUCCESS || (!enabled && status == 2) {
            Ok(())
        } else {
            Err(format!("无法修改开机自启（错误 {status}）"))
        }
    }

    pub fn prefers_reduced_motion() -> bool {
        let mut enabled: i32 = 1;
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut enabled as *mut i32).cast(),
                0,
            )
        };
        ok != 0 && enabled == 0
    }

    pub fn foreground_fullscreen() -> bool {
        // D3D 独占全屏与“演示模式”由系统直接报告。QUNS_BUSY 在桌面获得焦点等场景会误报，
        // 所以普通全屏（浏览器 F11、全屏播放器、无边框游戏）改为下面自己检查前台窗口。
        let mut state: QUERY_USER_NOTIFICATION_STATE = 0;
        if unsafe { SHQueryUserNotificationState(&mut state) } >= 0
            && matches!(state, QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
        {
            return true;
        }

        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_null()
            || hwnd == unsafe { GetShellWindow() }
            || hwnd == unsafe { GetDesktopWindow() }
            || unsafe { IsWindowVisible(hwnd) } == 0
            || unsafe { IsIconic(hwnd) } != 0
        {
            return false;
        }
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid == std::process::id() {
            return false;
        }
        let mut class = [0u16; 128];
        let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
        if len > 0
            && super::is_shell_surface_class(&String::from_utf16_lossy(&class[..len as usize]))
        {
            return false;
        }

        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
        if monitor.is_null() {
            return false;
        }
        const EMPTY: RECT = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: EMPTY,
            rcWork: EMPTY,
            dwFlags: 0,
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return false;
        }

        let mut client = EMPTY;
        if unsafe { GetClientRect(hwnd, &mut client) } == 0 {
            return false;
        }
        let mut top_left = POINT {
            x: client.left,
            y: client.top,
        };
        let mut bottom_right = POINT {
            x: client.right,
            y: client.bottom,
        };
        if unsafe { ClientToScreen(hwnd, &mut top_left) } == 0
            || unsafe { ClientToScreen(hwnd, &mut bottom_right) } == 0
        {
            return false;
        }
        let m = info.rcMonitor;
        super::client_covers_monitor(
            [top_left.x, top_left.y, bottom_right.x, bottom_right.y],
            [m.left, m.top, m.right, m.bottom],
        )
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[cfg(target_os = "macos")]
    fn open_cmd(target: impl AsRef<std::ffi::OsStr>, err_prefix: &str) -> Result<(), String> {
        Command::new("open")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("{err_prefix}：{err}"))
    }

    #[cfg(not(target_os = "macos"))]
    fn open_cmd(target: impl AsRef<std::ffi::OsStr>, err_prefix: &str) -> Result<(), String> {
        Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("{err_prefix}：{err}"))
    }

    pub fn open_url(url: &str) -> Result<(), String> {
        open_cmd(url, "无法打开链接")
    }

    pub fn open_file(path: &Path) -> Result<(), String> {
        open_cmd(path, "无法打开附件")
    }

    pub fn open_directory(path: &Path) -> Result<(), String> {
        open_cmd(path, "无法打开目录")
    }

    pub fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            Command::new("open")
                .arg("-R")
                .arg(path)
                .spawn()
                .map(|_| ())
                .map_err(|err| format!("无法在访达中定位文件：{err}"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let dir = path.parent().unwrap_or(path);
            open_directory(dir)
        }
    }

    pub fn open_verified_installer(path: &Path) -> Result<(), String> {
        open_cmd(path, "无法打开安装包")
    }

    pub fn read_windows_install_location() -> Option<PathBuf> {
        None
    }

    pub fn attach_motw(_path: &Path) {}

    pub fn normalize_save_dialog_path(chosen: &Path, _initial_file_name: &str) -> PathBuf {
        chosen.to_path_buf()
    }

    pub fn clipboard_image_files() -> Vec<PathBuf> {
        Vec::new()
    }

    #[cfg(target_os = "macos")]
    fn autostart_file_path() -> Option<PathBuf> {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map(|h| {
                h.join("Library")
                    .join("LaunchAgents")
                    .join("com.mini-mail.app.plist")
            })
    }

    #[cfg(not(target_os = "macos"))]
    fn autostart_file_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })?;
        Some(base.join("autostart").join("mini-mail.desktop"))
    }

    pub fn autostart_enabled() -> bool {
        autostart_file_path().is_some_and(|p| p.is_file())
    }

    pub fn set_autostart(enabled: bool) -> Result<(), String> {
        let path =
            autostart_file_path().ok_or_else(|| "无法定位当前用户自启配置目录".to_owned())?;
        if enabled {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建自启配置目录失败：{e}"))?;
            }
            let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败：{e}"))?;
            #[cfg(target_os = "macos")]
            let body = super::render_macos_launch_agent_plist(&exe);
            #[cfg(not(target_os = "macos"))]
            let body = super::render_linux_desktop_entry(&exe);
            std::fs::write(&path, body).map_err(|e| format!("写入开机自启配置失败：{e}"))
        } else {
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(format!("移除开机自启配置失败：{err}")),
            }
        }
    }

    pub fn prefers_reduced_motion() -> bool {
        false
    }

    pub fn foreground_fullscreen() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_file_blocks_executable_extensions() {
        assert!(is_safe_to_open_directly(Path::new("report.pdf")));
        assert!(is_safe_to_open_directly(Path::new("photo.PNG")));
        assert!(!is_safe_to_open_directly(Path::new("invoice.exe")));
        assert!(!is_safe_to_open_directly(Path::new("script.PS1")));
        assert!(!is_safe_to_open_directly(Path::new("run.bat")));
    }

    #[test]
    fn inline_image_path_filter_matches_supported_formats_case_insensitively() {
        for ok in [
            "shot.png",
            "photo.JPG",
            "pic.jpeg",
            "anim.Gif",
            "banner.webp",
        ] {
            assert!(
                is_supported_inline_image_path(Path::new(ok)),
                "{ok} 应识别为支持的内嵌图片格式"
            );
        }
        for bad in ["doc.pdf", "note.txt", "archive.zip", "no_ext", "icon.svg"] {
            assert!(
                !is_supported_inline_image_path(Path::new(bad)),
                "{bad} 不应视为正文内嵌图片"
            );
        }
    }

    #[test]
    fn open_url_whitelist_allows_http_https_mailto_and_blocks_others() {
        assert_eq!(
            validate_open_url("https://example.com/a?x=1").as_deref(),
            Ok("https://example.com/a?x=1")
        );
        assert_eq!(
            validate_open_url("http://example.com").as_deref(),
            Ok("http://example.com/")
        );
        assert_eq!(
            validate_open_url("mailto:alice@example.com").as_deref(),
            Ok("mailto:alice@example.com")
        );
        for dangerous in [
            "file:///C:/Windows/System32/cmd.exe",
            "ms-msdt:/id PCWDiagnostic",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "cmd://calc",
            "\\\\evil.example\\share\\payload.exe",
        ] {
            assert!(
                validate_open_url(dangerous).is_err(),
                "{dangerous} 必须被 open_url 白名单拦截"
            );
        }
    }

    #[test]
    fn write_file_with_motw_writes_content_and_zone_identifier_on_windows() {
        let dir = std::env::temp_dir().join(format!("mini-mail-motw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.txt");
        write_file_with_motw(&file, b"hello attachment").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"hello attachment");
        #[cfg(windows)]
        {
            let mut ads = file.as_os_str().to_os_string();
            ads.push(":Zone.Identifier");
            if let Ok(zone) = std::fs::read_to_string(std::path::PathBuf::from(ads)) {
                assert!(
                    zone.contains("ZoneId=3"),
                    "Zone.Identifier 内容异常：{zone}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autostart_descriptors_quote_and_escape_executable_paths() {
        let linux = render_linux_desktop_entry(Path::new("/opt/Mini \"Mail\"/mini-mail"));
        assert!(linux.contains("Type=Application"));
        assert!(linux.contains(r#"Exec="/opt/Mini \"Mail\"/mini-mail" --background"#));
        assert!(linux.contains("X-GNOME-Autostart-enabled=true"));

        let mac = render_macos_launch_agent_plist(Path::new(
            "/Applications/Mini&Mail.app/Contents/MacOS/mini-mail",
        ));
        assert!(mac.contains("<string>com.mini-mail.app</string>"));
        assert!(
            mac.contains(
                "<string>/Applications/Mini&amp;Mail.app/Contents/MacOS/mini-mail</string>"
            )
        );
        assert!(mac.contains("<string>--background</string>"));
        assert!(mac.contains("<key>RunAtLoad</key>"));
    }

    #[test]
    fn client_covers_monitor_detects_fullscreen_but_not_maximized_windows() {
        let primary = [0, 0, 1920, 1080];
        // 全屏：客户区与显示器完全重合，或略超出（外框挤出屏幕的老式全屏）。
        assert!(client_covers_monitor([0, 0, 1920, 1080], primary));
        assert!(client_covers_monitor([-8, -8, 1928, 1088], primary));
        // 副屏（负坐标）上的全屏窗口。
        let left = [-2560, 0, 0, 1440];
        assert!(client_covers_monitor([-2560, 0, 0, 1440], left));
        // 普通最大化：底部让出任务栏；任务栏自动隐藏时顶部仍有标题栏。
        assert!(!client_covers_monitor([0, 0, 1920, 1032], primary));
        assert!(!client_covers_monitor([0, 31, 1920, 1080], primary));
        // Chromium 系在自动隐藏任务栏一侧留出 1px。
        assert!(!client_covers_monitor([0, 0, 1920, 1079], primary));
        // 退化的显示器矩形不算覆盖。
        assert!(!client_covers_monitor([0, 0, 100, 100], [0, 0, 0, 0]));
    }

    #[test]
    fn shell_surfaces_are_not_treated_as_fullscreen_apps() {
        for class in [
            "Progman",
            "WorkerW",
            "XamlExplorerHostIslandWindow",
            "MultitaskingViewFrame",
        ] {
            assert!(is_shell_surface_class(class), "{class} 应视为系统外壳");
        }
        for class in [
            "Chrome_WidgetWin_1",
            "ApplicationFrameWindow",
            "UnityWndClass",
        ] {
            assert!(!is_shell_surface_class(class), "{class} 是普通应用窗口");
        }
    }

    #[cfg(windows)]
    #[test]
    fn normalize_save_dialog_path_recovers_cpui_getsavefilename_leftover_tail() {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        // 严格复刻 cpui 0.3.0 Windows `file()` + `selected(&buffer)` 行为：
        // 1. 先把 initial_file_name 写入 32K UTF-16 缓冲区；
        // 2. GetSaveFileNameW（单选）写入最终路径 + 单个 '\0'，不清零后续残留；
        // 3. cpui::selected(&buffer) 按多选 '\0' 拆分并 directory.join(name)。
        fn simulate_cpui_save_dialog(initial_name: &str, chosen_path: &Path) -> PathBuf {
            let mut buffer = vec![0u16; 32 * 1024];
            let init: Vec<u16> = initial_name.encode_utf16().take(buffer.len() - 1).collect();
            buffer[..init.len()].copy_from_slice(&init);

            let out: Vec<u16> = chosen_path.as_os_str().encode_wide().collect();
            buffer[..out.len()].copy_from_slice(&out);
            buffer[out.len()] = 0;

            let parts: Vec<PathBuf> = buffer
                .split(|&c| c == 0)
                .take_while(|part| !part.is_empty())
                .map(|part| PathBuf::from(OsString::from_wide(part)))
                .collect();
            match parts.split_first() {
                Some((dir, names)) if !names.is_empty() => dir.join(&names[0]),
                _ => parts.into_iter().next().unwrap(),
            }
        }

        let dir = std::env::temp_dir().join(format!("mm-save-norm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. 长中文文件名重命名为短名（触发残留尾巴拼接）：应还原为真实目标路径。
        let target = dir.join("1.pdf");
        let target_len = target.as_os_str().encode_wide().count();
        let long_chinese = format!(
            "{}上海某某科技电子普通发票.pdf",
            "0".repeat(target_len.saturating_sub(2))
        );
        let corrupted = simulate_cpui_save_dialog(&long_chinese, &target);
        assert_ne!(
            corrupted, target,
            "前置条件：模拟路径必须已触发 cpui 尾巴拼接"
        );
        assert_eq!(
            normalize_save_dialog_path(&corrupted, &long_chinese),
            target
        );

        // 2. 精确边界：chosen 长度 == initial_name 长度 - 2（仅残留最后 1 个 UTF-16 码元）。
        let boundary_target = dir.join("a.pdf");
        let b_len = boundary_target.as_os_str().encode_wide().count();
        let boundary_init = format!("{}Z", "x".repeat(b_len + 1));
        let boundary_corrupted = simulate_cpui_save_dialog(&boundary_init, &boundary_target);
        assert_eq!(boundary_corrupted, boundary_target.join("Z"));
        assert_eq!(
            normalize_save_dialog_path(&boundary_corrupted, &boundary_init),
            boundary_target
        );

        // 3. 覆盖已存在的同名普通文件（parent 是普通文件而非目录）：仍应正确还原。
        let existing_file = dir.join("old.pdf");
        std::fs::write(&existing_file, b"old").unwrap();
        let existing_len = existing_file.as_os_str().encode_wide().count();
        let existing_init = format!("{}tail.pdf", "k".repeat(existing_len + 2));
        let existing_corrupted = simulate_cpui_save_dialog(&existing_init, &existing_file);
        assert_eq!(
            normalize_save_dialog_path(&existing_corrupted, &existing_init),
            existing_file
        );

        // 4. Emoji 代理对恰好被 '\0' 拦腰截断（残留尾巴首码元为未配对低代理）：按 UTF-16 码元仍能精确还原。
        let emoji_target = dir.join("e.pdf");
        let e_len = emoji_target.as_os_str().encode_wide().count();
        let emoji_init = format!("{}😀tail.pdf", "m".repeat(e_len));
        let emoji_corrupted = simulate_cpui_save_dialog(&emoji_init, &emoji_target);
        assert_ne!(emoji_corrupted, emoji_target);
        assert_eq!(
            normalize_save_dialog_path(&emoji_corrupted, &emoji_init),
            emoji_target
        );

        // 5. 真实子目录巧合：用户真正在已存在的子目录下保存了恰好等于尾巴的文件名，不得误伤。
        let real_subdir = dir.join("sub");
        std::fs::create_dir_all(&real_subdir).unwrap();
        let sub_len = real_subdir.as_os_str().encode_wide().count();
        let coincidental_init = format!("{}pdf", "p".repeat(sub_len + 1));
        let genuine_file = real_subdir.join("pdf");
        assert_eq!(
            normalize_save_dialog_path(&genuine_file, &coincidental_init),
            genuine_file
        );

        // 6. 未触发 bug 的正常路径（含不重命名 / 重命名为更长路径）：原样透传。
        let normal_target = dir.join(&long_chinese);
        let normal_out = simulate_cpui_save_dialog(&long_chinese, &normal_target);
        assert_eq!(normal_out, normal_target);
        assert_eq!(
            normalize_save_dialog_path(&normal_out, &long_chinese),
            normal_target
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
