//! Windows 构建时将应用图标与版本信息嵌入 `mini-mail.exe` 的资源段。
//!
//! 没有这一步时，Windows 资源管理器、任务栏与 NSIS 安装器创建的快捷方式都会显示系统默认白板图标。
//! 两道闸：`cfg(windows)` 判宿主（macOS / Linux 宿主完全不编译 `winresource`），
//! `CARGO_CFG_TARGET_OS` 判目标平台，两者均为 Windows 才嵌入。
//!
//! 另外把 Windows 主程序的主线程栈提到 8 MB。

fn main() {
    // 正文排版沿 DOM 递归，`mail-html` 的嵌套上限按 8 MB 栈定（Linux / macOS 主线程就是这么大），
    // 而 MSVC 链接器默认只给 1 MB。这里只是预留地址空间，用到的部分才占内存。
    let target = |key: &str| std::env::var(key).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") == "windows" && target("CARGO_CFG_TARGET_ENV") == "msvc" {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }

    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // FILEVERSION / PRODUCTVERSION 资源只接受纯数字四段（u16 × 4），
        // 剥离预发布/构建元数据段后再写入数值版本，字符串版本保留完整语义版本。
        let semver = std::env::var("CARGO_PKG_VERSION").unwrap();
        let numeric = semver.split(['-', '+']).next().unwrap();
        let mut parts = numeric.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
        let (major, minor, patch) = (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        );
        let version_u64 = (major << 48) | (minor << 32) | (patch << 16);

        let icon_path = "../../resources/icon.ico";
        println!("cargo:rerun-if-changed={icon_path}");

        let mut res = winresource::WindowsResource::new();
        res.set_icon(icon_path);
        res.set("ProductName", "Mini-Mail");
        res.set("FileDescription", "Mini-Mail");
        res.set("ProductVersion", &semver);
        res.set("FileVersion", &semver);
        res.set_version_info(winresource::VersionInfo::FILEVERSION, version_u64);
        res.set_version_info(winresource::VersionInfo::PRODUCTVERSION, version_u64);
        res.compile()
            .expect("嵌入 Windows exe 资源（图标/版本信息）失败");
    }
}
