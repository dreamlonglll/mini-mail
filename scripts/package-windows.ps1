<#
.SYNOPSIS
    本地构建 mini-mail Windows x64 Release 产物，并按与 GitHub Actions release.yml 一致的命名
    生成 NSIS 安装包（Mini-Mail_<ver>_x64-setup.exe）、调试符号包（Mini-Mail_<ver>_x64-pdb.zip）
    以及便携 ZIP。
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
    $versionNum = ($version -split '[-+]')[0] + '.0'
    Write-Host "==> Mini-Mail v$version Windows x64 打包"

    if (-not $SkipBuild) {
        $vcvars = @(
            'C:\Program Files\Microsoft Visual Studio\18\Professional\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files\Microsoft Visual Studio\2022\Professional\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat'
        ) | Where-Object { Test-Path $_ } | Select-Object -First 1

        $cargoArgs = 'build --locked --release -p mini-mail'
        if ($Offline) { $cargoArgs += ' --offline' }

        if ($vcvars) {
            Write-Host '==> 加载 MSVC 环境并编译 Release...'
            cmd /c "`"$vcvars`" > nul && cargo $cargoArgs"
        } else {
            Write-Host '==> 编译 Release...'
            & cargo ($cargoArgs -split ' ')
        }
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release 失败（退出码 $LASTEXITCODE）"
        }
    }

    $releaseDir = Join-Path $root 'target\release'
    $exePath = Join-Path $releaseDir 'mini-mail.exe'
    $pdbPath = Join-Path $releaseDir 'mini_mail.pdb'
    $icoPath = Join-Path $root 'resources\icon.ico'
    if (-not (Test-Path $exePath)) {
        throw "未找到编译产物：$exePath"
    }
    if (-not (Test-Path $icoPath)) {
        Write-Host '==> 缺少 resources\icon.ico，自动运行 scripts\generate-icons.mjs...'
        & node (Join-Path $root 'scripts\generate-icons.mjs')
        if ($LASTEXITCODE -ne 0) {
            throw "生成图标失败（退出码 $LASTEXITCODE）"
        }
    }

    $distDir = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force -Path $distDir | Out-Null

    $stageDir = Join-Path $distDir "Mini-Mail_${version}_x64-portable"
    $zipPath = Join-Path $distDir "Mini-Mail_${version}_x64-portable.zip"
    if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
    if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
    Copy-Item $exePath (Join-Path $stageDir 'mini-mail.exe')
    Compress-Archive -Path (Join-Path $stageDir '*') -DestinationPath $zipPath -CompressionLevel Optimal
    Remove-Item -Recurse -Force $stageDir

    $assets = @($zipPath)

    if (Test-Path $pdbPath) {
        $pdbZip = Join-Path $distDir "Mini-Mail_${version}_x64-pdb.zip"
        if (Test-Path $pdbZip) { Remove-Item -Force $pdbZip }
        Compress-Archive -Path $pdbPath -DestinationPath $pdbZip -CompressionLevel Optimal
        $assets += $pdbZip
        $pdbInfo = Get-Item $pdbZip
        Write-Host ("==> Debug PDB   : {0:N2} MB ({1})" -f ($pdbInfo.Length / 1MB), $pdbZip)
    }

    function Resolve-MakeNsis {
        $cmd = Get-Command makensis -ErrorAction SilentlyContinue
        if ($cmd) { return $cmd.Source }
        foreach ($p in @(
            'C:\Program Files (x86)\NSIS\makensis.exe',
            'C:\Program Files\NSIS\makensis.exe',
            'C:\ProgramData\chocolatey\bin\makensis.exe'
        )) {
            if (Test-Path $p) { return $p }
        }
        return $null
    }

    $mk = Resolve-MakeNsis
    $nsiPath = Join-Path $PSScriptRoot 'windows-installer.nsi'
    if ($mk -and (Test-Path $nsiPath)) {
        $installerOut = Join-Path $distDir "Mini-Mail_${version}_x64-setup.exe"
        Write-Host "==> 检测到 makensis ($mk)，生成安装包：$installerOut"
        & $mk /INPUTCHARSET UTF8 "/DVERSION=$version" "/DVERSION_NUM=$versionNum" `
            "/DSOURCE_DIR=$releaseDir" "/DICON_FILE=$icoPath" "/DOUT_FILE=$installerOut" `
            $nsiPath
        if ($LASTEXITCODE -ne 0) {
            throw "makensis 打包失败（退出码 $LASTEXITCODE）"
        }
        $assets += $installerOut
        $instInfo = Get-Item $installerOut
        Write-Host ("==> Installer   : {0:N2} MB ({1})" -f ($instInfo.Length / 1MB), $installerOut)
    } else {
        Write-Host '==> 未检测到 makensis，跳过 NSIS 安装包生成（便携 ZIP 已就绪）'
    }

    $shaPath = Join-Path $distDir 'SHA256SUMS.txt'
    $sumLines = foreach ($f in $assets) {
        $item = Get-Item $f
        $hash = (Get-FileHash -Algorithm SHA256 -Path $f).Hash.ToLowerInvariant()
        "$hash  $($item.Name)"
    }
    $sumLines | Set-Content -Encoding UTF8 -Path $shaPath

    $exeInfo = Get-Item $exePath
    $zipInfo = Get-Item $zipPath
    Write-Host ("==> Release exe : {0:N2} MB ({1})" -f ($exeInfo.Length / 1MB), $exePath)
    Write-Host ("==> Portable zip: {0:N2} MB ({1})" -f ($zipInfo.Length / 1MB), $zipPath)
    Write-Host "==> SHA256SUMS  : $shaPath"
} finally {
    Pop-Location
}
