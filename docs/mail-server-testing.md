# 邮件中转服务：测试与部署指南

> 2026-12-20 整理。代码在分支 `feat/mail-server`（worktree `D:\Git\mini-mail-worktrees\mail-server`），**没有合并进 main，也没有 push**。设计见 [mail-server-design.md](mail-server-design.md)。

## 0. 现状一览

| 部分 | 位置 | 状态 |
|---|---|---|
| 中转服务 mail-server | `crates/mail-server`、`deploy/` | 完成；Windows、WSL 测试全过；Docker 未验证（本机没有 Docker） |
| 内核：经服务器账户、多服务器 | `crates/mail-core`（`relay/`、`sync/server_worker.rs` 等） | 完成；与真实服务器的全链路集成测试通过 |
| 桌面端界面 | `crates/mini-mail`（`wizard/relay.rs`、`relay_ui.rs`、`app/relay_glue.rs`） | 完成；隐藏桌面 e2e 10 个场景通过 |
| 手机端（Android / Flutter） | `mobile/`（桥接 crate `mobile/rust`） | 完成；桥接层对接真实服务器的 e2e 通过；**APK 被杀毒软件拦截，没编出来，也没上过真机** |
| 假邮件服务商 | `crates/mail-testkit`、`scripts/e2e/` | 只用于测试，内存 IMAP + SMTP |

e2e 报告与 41 张截图：`D:\Git\mini-mail\.scratch\e2e-relay-2026-12-20\`（`e2e-report.md`、`shots\`）。

> ⚠️ 新版本把数据库升到 **schema v14**。装机版 v0.3.1 遇到 v14 的数据库会报「本地数据库版本高于当前程序支持的版本」而打不开。**测试时请一律用单独的数据目录**（下面的命令都设置了 `MINI_MAIL_DATA_DIR`），不要用新版本直接打开日常使用的数据。

## 1. 本机快速体验（WSL 当服务器，不碰真实邮箱）

### 1.1 起服务（WSL）

```bash
cd /mnt/d/Git/mini-mail-worktrees/mail-server
bash scripts/e2e/wsl-up.sh          # 每次都会清空 ~/mini-mail-e2e 重建
```

启动后会有以下服务：

- **假邮件服务商**：IMAP `127.0.0.1:1143`，SMTP `127.0.0.1:1025`。
  - 用户 alice、bob、carol、dave（`@example.test`），密码是 `<名>-e2e-pass`。
  - 每人 31 封示例邮件，收件箱另有 60 封更早的历史邮件。
- **mail-server A**：`https://127.0.0.1:8443`，上面是 alice、bob。
- **mail-server B**：`https://127.0.0.1:8444`，上面是 carol。

最后一行输出 JSON，其中 `pair_a` / `pair_b` 给桌面端用，`pair_a_mobile` / `pair_b_mobile` 给手机端用。配对码一次性有效，2 小时过期；完整内容也存在 `~/mini-mail-e2e/summary.json`。

### 1.2 桌面端（Windows PowerShell）

```powershell
cd D:\Git\mini-mail-worktrees\mail-server
$env:CARGO_TARGET_DIR = 'D:/Git/mini-mail/target/wt-integration'
cargo build -p mini-mail
$env:MINI_MAIL_DATA_DIR = "$env:LOCALAPPDATA\mini-mail-relay-test"   # 独立数据目录，和装机版互不影响
D:\Git\mini-mail\target\wt-integration\debug\mini-mail.exe
```

设置了 `MINI_MAIL_DATA_DIR` 的实例，单实例锁与装机版是分开的，两个可以同时开着。

操作步骤：

1. **服务器 A**：添加账户 → 连接邮件服务器 → 粘贴 `pair_a` → 开始配对 → 勾选 alice、bob → 添加所选账户。
2. **服务器 B**：设置 → 账户与签名 → 连接邮件服务器… → 粘贴 `pair_b` → 添加 carol。
3. **直连混用**：添加账户 → 自定义邮箱 → IMAP `127.0.0.1:1143`、SMTP `127.0.0.1:1025`，都选「无加密」→ 账号 `dave@example.test`，密码 `dave-e2e-pass`。

### 1.3 制造各种情况（WSL）

```bash
# 投递新邮件 / 查看假服务商上的邮件和标记
python3 scripts/e2e/mailbox.py send --to alice@example.test --subject "测试一下"
python3 scripts/e2e/mailbox.py list --user alice@example.test --password alice-e2e-pass --folder INBOX

# 服务器停机 / 恢复（沿用原数据目录）
bash scripts/e2e/wsl-down.sh server-b
bash scripts/e2e/wsl-restart.sh server-b

# 吊销设备 → 客户端出现「重新配对」；再生成新配对码
B=~/target-e2e/debug
$B/mail-server devices list   --data-dir ~/mini-mail-e2e/server-a
$B/mail-server devices revoke --data-dir ~/mini-mail-e2e/server-a <设备 id>
$B/mail-server pair --data-dir ~/mini-mail-e2e/server-a --name 我的电脑 --scopes read,write,send,admin

# 全部停止
bash scripts/e2e/wsl-down.sh
```

## 2. 部署到境外 VPS（真实 Gmail）

完整说明在 [deploy/README.md](../deploy/README.md)，包括 systemd、Docker、自签名与反向代理两种 TLS 方式、防火墙。要点如下。

1. **构建**：在 WSL 里执行 `cargo build --release -p mail-server`，产物在 `target/release/mail-server`。WSL 是 Ubuntu 24.04（glibc 2.39），VPS 上的发行版太旧时可能跑不起来，可以改为在 VPS 上直接构建。
2. **启动**：
   - 有域名的话交给 Caddy 反代：`--plain-http --listen 127.0.0.1:8443`。
   - 只有 IP 的话用自签名：`--listen 0.0.0.0:8443 --public-url https://<IP>:8443`。
   - 两种方式下，防火墙都只放行这一个端口。
3. **把 Gmail 放上服务器**。服务器没有浏览器，所以 OAuth 授权在桌面端完成：
   1. 在桌面端先用现有方式添加 Gmail（浏览器授权）。
   2. 服务器上生成带 admin 权限的配对码：`mail-server pair --name 我的电脑 --scopes read,write,send,admin --public-url https://<IP>:8443`。
   3. 桌面端「连接邮件服务器」完成配对。
   4. 设置 → 账户与签名 →「推送直连账户到 <服务器>」，勾选 Gmail。凭据里带着 OAuth 的 client_id 和 client_secret，服务器能自己刷新令牌。
   5. 同一台设备上，同一个邮箱只能有一个来源。如果想让桌面端也改走服务器，先在桌面端删掉直连的 Gmail，再「从 <服务器> 添加账户」。
   - 不用 OAuth 也可以：Gmail 开启两步验证后生成应用专用密码，写进账户导入包，用 `mail-server accounts import <文件>` 导入。导入包的格式见 `scripts/e2e/wsl-up.sh` 里的 `account_json`。
4. **手机**：在服务器上为手机单独生成配对码，例如 `--scopes read,write,send`，不给 admin。手机丢了就在服务器上 `devices revoke`。

## 3. 手机端

### 3.1 先解决杀毒软件拦截

cargokit 在 `mobile\build\` 下编译出的 build script 会被卡巴斯基拦截，报拒绝访问（os error 5）。处理方法：

1. 在卡巴斯基里把 `D:\Git\mini-mail-worktrees\` 和 `D:\Git\mini-mail\mobile\build\` 加进排除项。
2. 删掉残留目录：`D:\Git\mini-mail-worktrees\mail-server\mobile\build\mini_mail_mobile\build\debug\build\rustversion-*`。

另外，你之前运行的 `flutter doctor --android-licenses` 中断后，可能还留着一个等待输入的 java（sdkmanager）进程。子代理没有动它，需要的话请自行结束。

### 3.2 编译与安装

```powershell
cd D:\Git\mini-mail-worktrees\mail-server\mobile
flutter build apk --debug --target-platform android-arm64     # 真机；MuMu 模拟器用 android-x64
adb install -r build\app\outputs\flutter-apk\app-debug.apk
```

### 3.3 连哪台服务器

- WSL 里的测试服务器只监听 `127.0.0.1`，手机连不上。
- 想用手机连本机测试服务器，需要：
  1. 把 `wsl-up.sh` 里的 `--listen` 改成 `0.0.0.0:<端口>`；
  2. `--public-url` 改成电脑的局域网 IP；
  3. 在 Windows 防火墙放行这两个端口。
- 也可以直接连部署好的 VPS。
- 手机端的入口：添加账户 →「邮件服务器」→ 粘贴配对链接，也可以「从剪贴板读取」。扫码配对还没做。
- 设置里可以打开「后台收信」，间隔可选 15 分钟、30 分钟或 1 小时。

### 3.4 不装 APK 也能验证（桥接层对接真实服务器）

```powershell
cd D:\Git\mini-mail-worktrees\mail-server\mobile\rust
$env:MINI_MAIL_E2E_SUMMARY = '\\wsl.localhost\Ubuntu-24.04\home\long\mini-mail-e2e\summary.json'
cargo test --locked --test e2e_wsl -- --ignored
```

## 4. 已知限制与后续可做

- 手机端没上过真机：WebView 测高、WorkManager 实际间隔、国产 ROM 的后台限制都待验证。扫码配对没做。
- 服务器重建后，如果重新导入的账户 id 和原来不同，客户端会一直显示「服务器上已没有这个账户」，需要在客户端移除后重新添加。
- 吊销设备后，正在挂着的长轮询要等这一轮结束（最长约 1 分钟）才会提示令牌失效。
- 原始邮件下载没有用 gzip。
- 还没做：经服务器账户的日历、草稿跨设备同步、厂商推送（第 4 期）。
- Docker 镜像没有实测。

## 5. 自动化测试一览

| 范围 | 命令 | 结果（2026-12-20） |
|---|---|---|
| Rust 全工作区 | `cargo test --workspace` | mail-core 223 + 8 + 9；mail-server 56 + 15 + 4 + 8 + 2；mail-testkit 19 + 7；mail-html 22；桌面端 135（12 ignored） |
| 全链路集成 | `cargo test -p mail-server --test client_server` | 4 个场景：两台服务器 + 直连 + 假服务商，覆盖停机、重建、吊销、游标过期 |
| 手机端桥接层 | `mobile/rust` 下 `cargo test --locked` | 49 个 |
| Flutter | `mobile/` 下 `flutter analyze && flutter test` | 无问题；31 个 |
| 格式与静态检查 | `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
