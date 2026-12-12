<#
.SYNOPSIS
    构建 mini-mail Windows x64 Release 产物并打包便携 ZIP（若检测到 NSIS 则同步生成安装包）。
.EXAMPLE
    pwsh -File scripts/package-windows.ps1
    pwsh -File scripts/package-windows.ps1 -Offline
#>
[CmdletBinding()]
param(
    [switch]$Offline,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root

try {
    $cargoToml = Get-Content -Raw -Path (Join-Path $root 'Cargo.toml')
    $versionMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
    $version = if ($versionMatch.Success) { $versionMatch.Groups[1].Value } else { '0.1.0' }
    Write-Host "==> mini-mail v$version Windows x64 打包"

    if (-not $SkipBuild) {
        $vcvars = @(
            'C:\Program Files\Microsoft Visual Studio\18\Professional\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files\Microsoft Visual Studio\2022\Professional\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat'
        ) | Where-Object { Test-Path $_ } | Select-Object -First 1

        $cargoArgs = 'build --release -p mini-mail'
        if ($Offline) { $cargoArgs += ' --offline' }

        if ($vcvars) {
            Write-Host "==> 加载 MSVC 环境并编译 Release..."
            cmd /c "`"$vcvars`" > nul && cargo $cargoArgs"
        } else {
            Write-Host "==> 编译 Release..."
            & cargo ($cargoArgs -split ' ')
        }
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release 失败（退出码 $LASTEXITCODE）"
        }
    }

    $exePath = Join-Path $root 'target\release\mini-mail.exe'
    if (-not (Test-Path $exePath)) {
        throw "未找到编译产物：$exePath"
    }

    $distDir = Join-Path $root 'dist'
    $stageDir = Join-Path $distDir "mini-mail-$version-windows-x64"
    $zipPath = Join-Path $distDir "mini-mail-$version-windows-x64.zip"
    $shaPath = Join-Path $distDir "mini-mail-$version-windows-x64.sha256.txt"

    if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
    if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

    Copy-Item $exePath (Join-Path $stageDir 'mini-mail.exe')
    if (Test-Path (Join-Path $root 'docs\plan.md')) {
        Copy-Item (Join-Path $root 'docs\plan.md') (Join-Path $stageDir 'README-plan.md')
    }

    Compress-Archive -Path (Join-Path $stageDir '*') -DestinationPath $zipPath -CompressionLevel Optimal

    $exeInfo = Get-Item $exePath
    $zipInfo = Get-Item $zipPath
    $exeHash = (Get-FileHash -Algorithm SHA256 -Path $exePath).Hash.ToLowerInvariant()
    $zipHash = (Get-FileHash -Algorithm SHA256 -Path $zipPath).Hash.ToLowerInvariant()
    @(
        "$exeHash  mini-mail.exe"
        "$zipHash  $($zipInfo.Name)"
    ) | Set-Content -Encoding UTF8 -Path $shaPath

    Write-Host ("==> Release exe : {0:N2} MB ({1})" -f ($exeInfo.Length / 1MB), $exePath)
    Write-Host ("==> Portable zip: {0:N2} MB ({1})" -f ($zipInfo.Length / 1MB), $zipPath)
    Write-Host "==> SHA256      : $shaPath"

    $makensis = Get-Command makensis -ErrorAction SilentlyContinue
    $nsiPath = Join-Path $PSScriptRoot 'windows-installer.nsi'
    if ($makensis -and (Test-Path $nsiPath)) {
        $installerOut = Join-Path $distDir "mini-mail-$version-windows-x64-setup.exe"
        Write-Host "==> 检测到 NSIS，生成安装包：$installerOut"
        & $makensis.Source "/DAPP_VERSION=$version" "/DEXE_PATH=$exePath" "/DOUT_FILE=$installerOut" $nsiPath
        if ($LASTEXITCODE -ne 0) {
            throw "makensis 打包失败（退出码 $LASTEXITCODE）"
        }
        $instInfo = Get-Item $installerOut
        Write-Host ("==> Installer   : {0:N2} MB ({1})" -f ($instInfo.Length / 1MB), $installerOut)
    } else {
        Write-Host "==> 未检测到 makensis，跳过 NSIS 安装包生成（便携 ZIP 已就绪）"
    }
} finally {
    Pop-Location
}
