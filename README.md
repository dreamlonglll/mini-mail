# Mini-Mail

用 Rust + [CPUI](https://cpui.io) 编写的轻量原生桌面邮箱客户端。界面和 HTML 正文都在 CPU 上渲染，不依赖 GPU，也不嵌 WebView。

- 不用 Electron，也不用 WebView：界面用即时模式的 CPUI 绘制，HTML 邮件正文由 [Blitz](https://github.com/DioxusLabs/blitz)（Stylo + Taffy + Parley）排版，再用 `vello_cpu` 光栅化。发布包约 15 MB。
- 常驻托盘：关掉窗口后仍在后台收信，用系统通知提醒新邮件。
- 凭据加密保存在本地，不上传任何服务器。

[下载最新版本](https://github.com/dreamlonglll/mini-mail/releases/latest)

## 功能

**账户**

- 添加账户向导内置 QQ 邮箱、网易 163 / 126、Gmail、Outlook 预设，输入邮箱地址后自动识别服务商；其他邮箱可手动填写 IMAP / SMTP 服务器。
- 通用 IMAP / SMTP，用密码或授权码登录，支持 TLS 与 STARTTLS。
- Gmail 与 Outlook / Microsoft 365 支持浏览器 OAuth2 登录（回环端口 + PKCE S256，IMAP / SMTP 走 `XOAUTH2`），令牌到期自动刷新；也可以改用应用专用密码。
- 多账户，支持邮箱分组与拖拽排序；点击侧栏账户即可切换，收件箱 / 草稿箱 / 已发送 / 垃圾邮件 / 已删除与自定义文件夹树都只展示当前选中账户的内容，需要跨账户查找时用「全库」搜索；每个账户可单独设置发件人名称、备注、签名，并可随时在设置中修改登录用户名与 IMAP / SMTP 服务器参数。

**收信与阅读**

- 异步 IMAP4rev1 客户端：服务器支持 IDLE 时实时推送，不支持时按设定间隔轮询；断线后自动重连。
- 增量同步（UID + UIDVALIDITY），正文按需拉取，本地用 SQLite 缓存。标记、删除、移动操作先在本地生效，再回写服务器。
- 解析 MIME、RFC 2047、GBK 等中文编码，支持 RFC 6154 SPECIAL-USE 文件夹角色；文件夹按树形结构显示，支持新建文件夹 / 子文件夹、一键创建「归档」夹、重命名与删除自定义文件夹（同步执行 IMAP `CREATE` / `RENAME` / `DELETE`）。
- 列表支持多选批量操作（Ctrl / Shift 连选、批量已读/未读、星标、归档、移动、删除）、一键「全部标为已读」、拖拽邮件至侧栏文件夹，以及可持久化的会话聚合视图（阅读区同步展示同会话往来卡片）。
- HTML 正文分块按需渲染，支持鼠标拖拽划词选中并复制（`Ctrl + C`）、正文内查找高亮定位（`Ctrl + Shift + H`，同时支持纯文本模式）；遇到超宽固定宽度模板会自动缩小以适应阅读区，也可切换为纯文本视图。
- 深色模式下按邮件内容决定正文配色：邮件自带深色样式时直接采用，背景图或深色背景保持原样，其余邮件自动转换为深色。阅读时可一键切回原样显示。
- 默认拦截远程图片，防止跟踪像素和 IP 泄露；可以单次放行，也可以信任某个发件人。
- 点击正文链接或附件时先弹出确认，完整展示链接地址（突出真实域名，可复制）或附件的文件名与路径，确认后才打开；疑似钓鱼的链接和高风险附件会额外警告，可执行类附件禁止直接打开。除本项目 GitHub 页面、OAuth 授权页与预设服务商的官方授权码申请页这类程序内置地址外，跳转外部浏览器都需要确认。
- 附件支持单个另存为和全部保存，`cid:` 内嵌图片正常显示。

**写信**

- 支持 Markdown 富文本写信与纯文本模式切换：内置格式化工具栏（加粗/斜体/删除线/标题/代码/引用/列表/链接/表格/插图）、`Ctrl + V` 直接粘贴剪贴板截图为 `cid:` 内嵌图、以及基于 Blitz 的「编辑 / 分栏 / 预览」实时渲染；发信自动编译为带内联样式的 `multipart/alternative` + `multipart/related` 高兼容邮件。
- 支持发信撤回缓冲（默认 5 秒，可在设置中选择关闭或 5/10/15/30 秒），倒计时期间可随时撤销并无损回到写信窗口继续修改；应用退出前自动将未到期邮件转存草稿防丢信。
- 支持回复、全部回复、转发（带原附件以及 `In-Reply-To` / `References`），默认清洗并保留原邮件 HTML 排版格式以 `multipart/alternative` 发送，并可随时一键切换为纯文本引用编辑；可添加多个附件。
- 草稿保存在本地，可以随时恢复（保留 Markdown / 纯文本格式与内嵌图）；发出的邮件通过 IMAP `APPEND` 保存到「已发送」。

**搜索**

- 基于 SQLite FTS5 的本地全文搜索，覆盖主题、发件人、收件人 / 抄送、已缓存正文（含 HTML 正文）与附件文件名，支持在当前文件夹或全部文件夹中搜索；同时支持在当前文件夹发起 IMAP 服务端搜索，拉回未缓存的历史邮件。
- 支持结构化搜索语法（`"精确短语"`、`-排除词`、`from:`、`to:`、`cc:`、`subject:`、`body:`、`filename:`、`has:attachment`、`is:unread` / `is:read` / `is:flagged` / `is:draft` / `is:answered`、`after:` / `before:` 及 `7d` / `30d` / `today` 等相对日期），也可点击搜索框右侧的筛选图标在轻量表单中可视化配置，并与条件胶囊双向同步。
- 搜索结果按字段精准高亮关键词，并在命中正文、附件名或收件人时显示对应的命中片段。

**日历与会议**

- 邮件内 `.ics` / `text/calendar`（RFC 5545 / RFC 6047 iMIP）自动解析：阅读区展示结构化会议邀请卡片，支持本地时区换算（含 Windows / IANA / `VTIMEZONE`）、重复规则中文解读、主流会议链接识别（腾讯会议 / 飞书 / 钉钉 / Zoom / Teams / Meet）、本地日程冲突预警，以及一键「接受 / 暂定 / 拒绝」（回发标准 iMIP `METHOD:REPLY` 邮件并同步写入本地日历）与「仅加入日历」。
- 完整独立日历工作区（`Ctrl + 1` / `Ctrl + 2` 在邮件与日历间切换）：内置迷你月历、多日历本显隐与颜色管理、月 / 周 / 日 / 日程四视图、重叠日程自动分列、当前时间指示线、侧滑详情抽屉、新建 / 编辑日程（含发送 iMIP 会议邀请）、`.ics` 导入导出，以及阅读区一键「转为日程」。
- 支持本地日历、只读网络订阅（`webcal://` / `https://` ICS，支持 ETag 条件刷新）、双向 CalDAV 同步（内置 QQ 邮箱、网易 163 / 126、iCloud、Fastmail 与自定义服务器预设，支持 `.well-known/caldav` 自动发现与增量同步），以及 Google Calendar API v3 与 Outlook / Microsoft Graph 日历增量双向同步。
- 后台常驻准点日程提醒：复用右下角自定义桌面通知卡片与系统通知，支持一键「查看日程 / 稍后 5 分钟 / 加入会议」。

**系统集成**

- 托盘常驻、单实例运行、任务栏 / Dock 未读徽标、系统通知与右下角自定义通知卡片（中英文验证码本地识别与一键复制、准点日程提醒与稍后提醒）。
- 可选本地 MCP 服务（默认关闭，可在「设置 → MCP 服务」开启）：仅监听 `127.0.0.1` 回环并带 Bearer Token 鉴权（同时提供 `--mcp` stdio 入口），按账户粒度授权给 Claude Code / Cursor / Antigravity 等本地 AI 助手检索、阅读、整理与起草本地草稿，并支持查询与创建日历日程，绝不暴露凭据或静默发信。
- 开机自启（支持 Windows 注册表、macOS LaunchAgents、Linux XDG Autostart，开启后以 `--background` 参数只启动托盘）。
- 应用内在线更新：从 GitHub Releases 检查新版本，可选择是否接收预览版，可配置下载镜像。下载完成后必须通过 SHA256 校验才会安装，拿不到官方校验值时拒绝安装。
- 浅色 / 深色 / 跟随系统主题，标准 / 紧凑两种列表密度，可减弱动效，正文可缩放。

## 快捷键

| 操作 | 快捷键 |
|---|---|
| 切换邮件 / 日历工作区 | `Ctrl + 1` / `Ctrl + 2` |
| 写邮件 / 新建日程 | `Ctrl + N` |
| 收取新邮件 / 同步日历 | `F5` |
| 日历：回到今天 / 上一周期 / 下一周期 | `T` / `←` / `→` |
| 日历：切换月 / 周 / 日 / 日程视图 | `1` / `2` / `3` / `4` |
| 搜索 | `Ctrl + F` |
| 正文内查找 | `Ctrl + Shift + H` |
| 复制 HTML 正文选中文本 | `Ctrl + C` |
| 回复 | `Ctrl + R` |
| 全部回复 | `Ctrl + Shift + R` |
| 转发 | `Ctrl + Shift + F` |
| 归档 | `Ctrl + E` |
| 加星标 / 取消星标 | `Ctrl + Shift + S` |
| 切换已读 / 未读 | `Ctrl + U` |
| 删除（首次移入已删除，再次彻底删除） | `Delete` |
| 撤销最近一次移动、删除或撤回缓冲中的发信 | `Ctrl + Z` |
| 上一封 / 下一封 | `Alt + ↑` / `Alt + ↓` |
| 正文翻页 | `PageUp` / `PageDown` |
| 切换 HTML / 纯文本视图 | `Ctrl + L` |
| 正文放大 / 缩小 / 重置 | `Ctrl + =` / `Ctrl + -` / `Ctrl + 0`（也可用 `Ctrl + 滚轮`） |
| 打开设置 | `Ctrl + ,` |
| 写信窗口：Markdown 加粗 / 斜体 / 插链接 | `Ctrl + B` / `Ctrl + I` / `Ctrl + K` |
| 写信窗口：粘贴剪贴板截图为内嵌图（Markdown） | `Ctrl + V` |
| 写信窗口：发送 / 保存草稿 / 关闭 | `Ctrl + Enter` / `Ctrl + S` / `Esc` |

macOS 上 `Ctrl` 对应 `Cmd`。

## 安装

从 [Releases](https://github.com/dreamlonglll/mini-mail/releases) 下载对应平台的安装包：

| 平台 | 文件 |
|---|---|
| Windows x64 | `Mini-Mail_<版本>_x64-setup.exe`（用户级安装，无需管理员权限） |
| macOS Apple Silicon | `Mini-Mail_<版本>_aarch64.dmg` |
| macOS Intel | `Mini-Mail_<版本>_x64.dmg` |
| Linux x64 | `Mini-Mail_<版本>_amd64.deb` 或 `Mini-Mail_<版本>_amd64.tar.gz` |

每个版本都附带 `SHA256SUMS.txt`，可用来校验下载的文件。

### 添加邮箱的注意事项

- **QQ / 163 / 126**：先在邮箱网页端的设置里开启 IMAP / SMTP 服务，再把生成的**授权码**填进向导，不要填登录密码（向导与更新凭据弹窗内置了前往对应网页版的引导入口）。
- **Gmail / Outlook（OAuth2 / 应用专用密码）**：使用 OAuth2 时需提供你自己在 Google Cloud / Microsoft Entra 注册的桌面应用 Client ID，可以直接在向导里填写，也可以用环境变量预设（见下文）。如果切换为应用专用密码，向导会引导前往官方安全页申请，粘贴 16 位密码时会自动忽略空格。

## 数据与隐私

所有数据都保存在本机的数据目录里：

| 平台 | 默认位置 |
|---|---|
| Windows | `%APPDATA%\mini-mail` |
| macOS | `~/Library/Application Support/mini-mail` |
| Linux | `~/.local/share/mini-mail` |

目录中包括 SQLite 邮件缓存、加密凭据文件 `vault.bin` 和日志目录 `logs/`。

- `vault.bin` 用 AES-256-GCM 加密账户密码和 OAuth2 令牌，每次写入都会重新生成主密钥和 nonce。在 Windows 上，主密钥由 DPAPI 绑定到当前用户；在 macOS / Linux 上，主密钥存放在同目录下权限为 `0600` 的 `vault.key` 中。
- 日志按大小滚动，单个文件上限 2 MB，最多保留 3 个。

## 命令行参数与环境变量

| 参数 | 作用 |
|---|---|
| `--background` | 只显示托盘图标，不打开窗口（开机自启使用） |
| `--demo` | 用内存中的演示邮箱启动，不读写本地数据库和凭据，也不受单实例限制 |
| `--mcp` | 以本地 MCP stdio 服务器模式运行（受设置中的 MCP 开关与账户授权约束，不启动界面） |
| `--quit` | 让正在运行的实例退出（安装器升级或卸载时使用） |

| 环境变量 | 作用 |
|---|---|
| `MINI_MAIL_DATA_DIR` | 覆盖默认数据目录 |
| `MINI_MAIL_GOOGLE_CLIENT_ID` / `MINI_MAIL_GOOGLE_CLIENT_SECRET` | 预设 Gmail OAuth2 客户端 |
| `MINI_MAIL_MICROSOFT_CLIENT_ID` / `MINI_MAIL_MICROSOFT_CLIENT_SECRET` | 预设 Outlook OAuth2 客户端 |
| `MINI_MAIL_NO_NOTIFY=1` | 关闭系统通知 |
| `MINI_MAIL_NO_UPDATE_CHECK=1` | 关闭启动时的更新检查 |
| `MINI_MAIL_REDUCED_MOTION` | `1` 强制减弱动效，`0` 强制关闭减弱；不设置时按「设置」里的动效偏好（默认标准） |
| `RUST_LOG` | 日志级别，默认 `info` |
| `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY` | 检查更新和下载更新包时使用的代理（Windows 上还会读取系统代理） |

## 从源码构建

工具链由 `rust-toolchain.toml` 固定为 Rust 1.98.1，rustup 会自动安装。

```bash
git clone https://github.com/dreamlonglll/mini-mail.git
cd mini-mail

# 开发版，用演示数据直接体验界面
cargo run -p mini-mail -- --demo

# Release 版
cargo build --release -p mini-mail
```

Linux 构建依赖（与 CI 一致）：

```bash
sudo apt-get install -y build-essential pkg-config \
  libfontconfig1-dev libwayland-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libx11-dev libxcb1-dev
```

Windows 下可以用下面的脚本打出与 CI 同名的安装包、调试符号包和便携 ZIP。没有安装 NSIS（`makensis`）时会跳过安装包，只生成另外两个：

```powershell
pwsh -File scripts/package-windows.ps1
```

## 开发

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings   # 要求零警告
cargo test --workspace

# 离屏界面快照：不打开窗口，PNG 输出到 target/ui-snapshots/
cargo test -p mini-mail ui_snapshots -- --ignored
```

`crates/mail-html` 带有一个把 HTML 邮件渲染成 PNG 的示例，用于调试正文排版（设置 `MAIL_HTML_DARK=1` 可按深色模式渲染）：

```bash
# 参数：输出目录 排版宽度 缩放倍数 HTML 文件...
cargo run -p mail-html --example render_png -- .scratch/out 720 1.5 mail.html
```

### 项目结构

```
crates/
  mail-core/   邮件与日历内核（无界面）：模型、SQLite 缓存与 FTS5 搜索、加密凭据、
               IMAP / SMTP、MIME、OAuth2、同步引擎、日历（ICS / RRULE / CalDAV / Google / Graph）、在线更新
  mail-html/   HTML 正文渲染（无界面）：用 Blitz 排版，按区间渲染像素，
               支持链接命中与深色适配
  mini-mail/   CPUI 桌面程序：窗口、托盘、通知、写信、日历界面、设置
scripts/       图标生成、Windows 打包脚本与 NSIS 安装脚本
docs/plan.md   开发计划、关键决定与已知问题
```

依赖方向：`mini-mail → mail-core, mail-html`。`mail-core` 和 `mail-html` 互不依赖，也都不依赖 CPUI。

### CI 与发版

- `.github/workflows/ci.yml`：在 PR、推送 `v*` tag 和手动触发时运行，检查格式、clippy 和测试。
- `.github/workflows/release.yml`：推送 `v*` tag 后，先为 Windows、macOS（arm64 / x64）和 Linux 构建安装包，全部上传成功后生成 `SHA256SUMS.txt`，再把草稿 release 转为正式发布。tag 中含 `-` 时（如 `v0.2.0-beta.1`）标记为预览版。
- 发版时先修改根目录 `Cargo.toml` 中的 `workspace.package.version`，再推送同名 tag。

## 已知问题

- Blitz 仍处于 beta 阶段。部分营销邮件使用 `td { display:block !important }` 这类响应式写法，在阅读区较窄时可能有一栏内容不显示。

## 许可证

本项目使用 [MIT 许可证](LICENSE)。
