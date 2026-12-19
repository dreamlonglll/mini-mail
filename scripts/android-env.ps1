# 为当前 PowerShell 会话配置 Rust → Android 交叉编译环境（只改本进程的环境变量，不动系统设置）。
#
# 用法（在仓库根目录，注意前面的点和空格，表示在当前会话里执行）：
#
#   . .\scripts\android-env.ps1                 # 默认 API 24（= Flutter 3.50 的默认 minSdk）
#   . .\scripts\android-env.ps1 -ApiLevel 26
#   . .\scripts\android-env.ps1 -NdkPath E:\SDK\AndroidSdk\ndk\28.2.13676358   # 用不带空格的目录联接
#   cargo build -p mail-core --target aarch64-linux-android --release
#   cargo clippy --manifest-path mobile/rust/Cargo.toml --target aarch64-linux-android --lib -- -D warnings
#
# 为什么需要它：ring 和 rusqlite（bundled SQLite）都带 C 代码，交叉编译时要用 NDK 的 clang；
# Rust 链接 Android 目标也要用 NDK 的 clang 作链接器。gradle 构建 APK 时由 cargokit 自己设置这些变量，用不到本脚本。
#
# 坑：本机 SDK 装在「C:\Program Files (x86)\...」，路径带空格和括号。NDK 的 *-clang.cmd 包装脚本
# 和 cc crate 遇到这种路径都可能出错，所以这里统一换成 8.3 短路径（例如 C:\PROGRA~2\...）。
# 短路径要求所在卷开启了 8.3 文件名，系统盘默认开启；取不到短路径时原样使用并给出警告。

[CmdletBinding()]
param(
    # 与 Flutter 工程 android/app/build.gradle(.kts) 的 minSdk 保持一致
    [int]$ApiLevel = 24,
    # 不传时按 ANDROID_NDK_HOME → ANDROID_NDK_ROOT → $ANDROID_HOME\ndk 下最新版本 的顺序查找
    [string]$NdkPath
)

$ErrorActionPreference = 'Stop'

function Get-ShortPath([string]$Path) {
    # Scripting.FileSystemObject 能直接给出 8.3 短路径；失败时退回原路径
    try {
        $fso = New-Object -ComObject Scripting.FileSystemObject
        if (Test-Path -LiteralPath $Path -PathType Container) {
            return $fso.GetFolder($Path).ShortPath
        }
        return $fso.GetFile($Path).ShortPath
    } catch {
        return $Path
    }
}

if (-not $NdkPath) {
    if ($env:ANDROID_NDK_HOME -and (Test-Path -LiteralPath $env:ANDROID_NDK_HOME)) {
        $NdkPath = $env:ANDROID_NDK_HOME
    } elseif ($env:ANDROID_NDK_ROOT -and (Test-Path -LiteralPath $env:ANDROID_NDK_ROOT)) {
        $NdkPath = $env:ANDROID_NDK_ROOT
    } else {
        $sdk = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { $env:ANDROID_SDK_ROOT }
        if (-not $sdk) { throw '未设置 ANDROID_HOME / ANDROID_SDK_ROOT，找不到 Android SDK' }
        $ndkRoot = Join-Path $sdk 'ndk'
        if (-not (Test-Path -LiteralPath $ndkRoot)) { throw "SDK 下没有 ndk 目录：$ndkRoot" }
        # 按版本号排序取最新（目录名形如 28.2.13676358）
        $latest = Get-ChildItem -LiteralPath $ndkRoot -Directory |
            Sort-Object { try { [version]$_.Name } catch { [version]'0.0' } } |
            Select-Object -Last 1
        if (-not $latest) { throw "$ndkRoot 下没有安装任何 NDK" }
        $NdkPath = $latest.FullName
    }
}

$ndkShort = Get-ShortPath $NdkPath
if ($ndkShort -match '\s') {
    Write-Warning "NDK 路径取不到不含空格的短路径（$ndkShort），C 代码编译或链接可能失败"
}

$bin = Join-Path $ndkShort 'toolchains\llvm\prebuilt\windows-x86_64\bin'
if (-not (Test-Path -LiteralPath (Join-Path $bin 'clang.exe'))) {
    throw "NDK 工具链目录不对：$bin"
}

# Rust 目标三元组 → NDK clang 包装脚本前缀
$targets = @{
    'aarch64-linux-android'   = 'aarch64-linux-android'
    'x86_64-linux-android'    = 'x86_64-linux-android'
    'armv7-linux-androideabi' = 'armv7a-linux-androideabi'
    'i686-linux-android'      = 'i686-linux-android'
}

foreach ($rustTarget in $targets.Keys) {
    $clang = Join-Path $bin ("{0}{1}-clang.cmd" -f $targets[$rustTarget], $ApiLevel)
    $clangxx = Join-Path $bin ("{0}{1}-clang++.cmd" -f $targets[$rustTarget], $ApiLevel)
    if (-not (Test-Path -LiteralPath $clang)) {
        Write-Warning "NDK 不支持 $rustTarget 的 API $ApiLevel（缺少 $clang），已跳过"
        continue
    }
    $under = $rustTarget -replace '-', '_'
    $upper = $under.ToUpperInvariant()
    # cc crate 读取 CC_<target> / CXX_<target> / AR_<target>
    Set-Item -Path "env:CC_$under" -Value $clang
    Set-Item -Path "env:CXX_$under" -Value $clangxx
    Set-Item -Path "env:AR_$under" -Value (Join-Path $bin 'llvm-ar.exe')
    Set-Item -Path "env:RANLIB_$under" -Value (Join-Path $bin 'llvm-ranlib.exe')
    # cargo 读取 CARGO_TARGET_<TARGET>_LINKER
    Set-Item -Path "env:CARGO_TARGET_${upper}_LINKER" -Value $clang
}

# 部分 build script（以及 cargokit）按这两个变量找 NDK
$env:ANDROID_NDK_HOME = $ndkShort
$env:ANDROID_NDK_ROOT = $ndkShort

Write-Host "Android 交叉编译环境已就绪：NDK = $ndkShort，API = $ApiLevel"
