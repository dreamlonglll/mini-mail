<#
.SYNOPSIS
  在 Windows 上启动 e2e 用的假邮件服务商（内存 IMAP + SMTP，明文，绝不连接任何真实邮箱）。

.DESCRIPTION
  固定参数：
    IMAP 127.0.0.1:1143，SMTP 127.0.0.1:1025（客户端都配「不加密」）
    用户 alice@example.test / bob@example.test / carol@example.test，密码见下方（只用于本机测试）
    每个用户约 30 封示例邮件

  额外参数原样传给 fake-mail-provider，例如：
    .\scripts\e2e\start-fake-provider.ps1 --seed-count 200
    .\scripts\e2e\start-fake-provider.ps1 --seed=false
  可用环境变量 FAKE_IMAP_ADDR / FAKE_SMTP_ADDR 改监听地址；CARGO_TARGET_DIR 未设置时用仓库下的 target。

  启动后 stdout 第一行是 JSON：{"imap":"127.0.0.1:1143","smtp":"127.0.0.1:1025","users":[...]}，
  日志在 stderr；按 Ctrl+C 退出。
#>
$ErrorActionPreference = 'Stop'

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$ImapAddr = if ($env:FAKE_IMAP_ADDR) { $env:FAKE_IMAP_ADDR } else { '127.0.0.1:1143' }
$SmtpAddr = if ($env:FAKE_SMTP_ADDR) { $env:FAKE_SMTP_ADDR } else { '127.0.0.1:1025' }
$AlicePassword = 'alice-e2e-pass'
$BobPassword = 'bob-e2e-pass'
$CarolPassword = 'carol-e2e-pass'

if (-not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = Join-Path $RepoRoot 'target'
}

Push-Location $RepoRoot
try {
    & cargo build -p mail-testkit --bin fake-mail-provider
    if ($LASTEXITCODE -ne 0) {
        throw "构建 fake-mail-provider 失败（退出码 $LASTEXITCODE）"
    }
}
finally {
    Pop-Location
}

$Exe = Join-Path $env:CARGO_TARGET_DIR 'debug\fake-mail-provider.exe'
& $Exe `
    --imap $ImapAddr `
    --smtp $SmtpAddr `
    --user "alice@example.test:$AlicePassword" `
    --user "bob@example.test:$BobPassword" `
    --user "carol@example.test:$CarolPassword" `
    @args
exit $LASTEXITCODE
