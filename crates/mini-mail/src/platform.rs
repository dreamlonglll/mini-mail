//! 少量系统接口：用默认程序打开链接/本地附件、开机自启。

use std::path::Path;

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

/// 用系统默认程序打开 `http(s):`、`mailto:` 链接。其他协议一律拒绝，
/// 防止邮件里的 `file:`、`ms-msdt:` 之类链接被当成命令执行。
pub fn open_url(url: &str) -> Result<(), String> {
    let lower = url.trim().to_ascii_lowercase();
    if !(lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:"))
    {
        return Err(format!("不支持打开这种链接：{url}"));
    }
    imp::open_url(url.trim())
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

/// 系统是否偏好减弱动效（Windows“在 Windows 中显示动画”关闭，或设置 `MINI_MAIL_REDUCED_MOTION=1`）。
pub fn prefers_reduced_motion() -> bool {
    if let Some(v) = std::env::var_os("MINI_MAIL_REDUCED_MOTION") {
        let s = v.to_string_lossy();
        if s == "1" || s.eq_ignore_ascii_case("true") {
            return true;
        }
        if s == "0" || s.eq_ignore_ascii_case("false") {
            return false;
        }
    }
    imp::prefers_reduced_motion()
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SW_SHOWNORMAL, SystemParametersInfoW,
    };

    use super::RUN_VALUE;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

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
}

#[cfg(not(windows))]
mod imp {
    pub fn open_url(_url: &str) -> Result<(), String> {
        Err("当前平台暂不支持打开链接".into())
    }

    pub fn open_file(_path: &std::path::Path) -> Result<(), String> {
        Err("当前平台暂不支持直接打开附件".into())
    }

    pub fn autostart_enabled() -> bool {
        false
    }

    pub fn set_autostart(_enabled: bool) -> Result<(), String> {
        Err("当前平台暂不支持开机自启".into())
    }

    pub fn prefers_reduced_motion() -> bool {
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
}
