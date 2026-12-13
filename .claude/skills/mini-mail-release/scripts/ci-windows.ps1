# 发版前在 Windows 上按 CI 的检查跑一遍（对应 .github/workflows/ci.yml 的格式、图标、clippy、测试、空白检查）。
#
# 用法：pwsh -NoProfile -File .claude/skills/mini-mail-release/scripts/ci-windows.ps1
#
# 每一步的完整输出写到 .scratch/release-ci/<步骤>.log（.scratch 已被 gitignore），失败时打印末尾 40 行并以 1 退出。
# cargo 的 "hard linking files in the incremental compilation cache failed" 警告是本机文件系统的提示，与代码无关。
$ErrorActionPreference = 'Continue'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..\..')).Path
Set-Location $repo
$logDir = Join-Path $repo '.scratch\release-ci'
New-Item -ItemType Directory -Force $logDir | Out-Null

# 空白检查的基点：上一个 v* tag；还没有 tag 时跳过。
$base = git describe --tags --abbrev=0 --match 'v*' 2>$null

$steps = [ordered]@{
    fmt    = { cargo fmt --all -- --check }
    icons  = { node scripts/generate-icons.mjs --check }
    clippy = { cargo clippy --locked --no-deps --workspace --all-targets -- -D warnings }
    test   = { cargo test --locked --workspace }
}
if ($base) { $steps['whitespace'] = { git diff --check $base HEAD } }

Write-Output "仓库: $repo"
Write-Output "工具链: $(rustc --version)"
foreach ($name in $steps.Keys) {
    Write-Output "== $name"
    $log = Join-Path $logDir "$name.log"
    & $steps[$name] *> $log
    if ($LASTEXITCODE -ne 0) {
        Write-Output "   失败，日志在 $log，末尾 40 行："
        Get-Content $log -Tail 40 | ForEach-Object { "   | $_" }
        Write-Output "结果: 失败（$name）"
        exit 1
    }
    Write-Output '   通过'
}
Write-Output '结果: 全部通过'
