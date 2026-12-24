<p align="center">
  <img src="resources/icon.png" width="104" alt="Mini-Mail 图标">
</p>

<h1 align="center">Mini-Mail</h1>

<p align="center">
  用 Rust 写的轻量原生邮箱客户端：桌面端、安卓手机版，以及可以自己部署的邮件服务器。
</p>

<p align="center">
  <a href="https://github.com/dreamlonglll/mini-mail/releases/latest"><b>下载最新版本</b></a> ·
  <a href="#桌面端功能">桌面端功能</a> ·
  <a href="#安卓手机版">安卓手机版</a> ·
  <a href="#自建邮件服务器">自建邮件服务器</a> ·
  <a href="#安装">安装</a> ·
  <a href="#从源码构建">从源码构建</a>
</p>

<p align="center">
  <a href="docs/media/mini-mail-intro.mp4?raw=true"><img src="docs/media/mini-mail-intro.webp" width="860" alt="Mini-Mail 介绍视频（无声预览）：打开主窗口只用 37 MB 内存，原生渲染 HTML 邮件，拦截远程图片，深色模式，全文搜索，Markdown 写信与发信撤回，会议邀请与日历，验证码一键复制，自建邮件服务器，安卓手机版"></a>
</p>

<p align="center">
  <a href="docs/media/mini-mail-intro.mp4?raw=true">下载有声版介绍视频（64 秒，MP4，约 7 MB）</a>
</p>

- **原生界面，不套浏览器**：桌面端不用 Electron，也不嵌 WebView。界面用即时模式的 [CPUI](https://cpui.io) 绘制，HTML 正文由 [Blitz](https://github.com/DioxusLabs/blitz)（Stylo + Taffy + Parley）排版，再用 `vello_cpu` 光栅化，全部在 CPU 上完成，不依赖 GPU。
- **占用低**：主窗口打开时内存约 37 MB，阅读 HTML 邮件时约 53–61 MB，静置时 CPU 占用为 0[^bench]。Windows 安装包约 10 MB。
- **常驻托盘**：关掉窗口后仍在后台收信，新邮件用系统通知提醒，邮件里的验证码可以一键复制。
- **数据在自己手里**：邮件缓存在本机，凭据加密保存；没有遥测，也不用注册 Mini-Mail 账号。

[^bench]: 用 v0.5.4 官方 Linux x64 发布包测得：`--demo` 演示数据，1240×780 窗口，数值是进程的常驻内存（RSS）；静置 10 秒内消耗的 CPU 时间为 0。换系统、缩放比例或邮件内容后会有差异。

| 组成 | 平台 | 用途 |
|---|---|---|
| 桌面端 | Windows x64、macOS（Apple Silicon / Intel）、Linux x64 | 收发邮件、搜索、日历与会议，功能最全 |
| 安卓手机版 | Android 7.0 及以上 | 收发邮件、新邮件通知，与桌面端共用同一套邮件内核 |
| 邮件服务器 `mail-server`（可选） | Linux x86_64 / aarch64 | 部署在自己的机器上 7×24 收信，桌面端和手机经 HTTPS 连接它 |

## 界面

<table>
  <tr>
    <td width="50%"><img src="docs/media/reading.webp" alt="浅色主题：三栏主窗口，阅读一封带图片的 HTML 邮件，远程图片已拦截"></td>
    <td width="50%"><img src="docs/media/reading-dark.webp" alt="深色主题：普通 HTML 邮件的正文自动转换为深色"></td>
  </tr>
  <tr>
    <td align="center">阅读 HTML 邮件，远程图片默认拦截</td>
    <td align="center">深色模式，正文一起变深</td>
  </tr>
  <tr>
    <td><img src="docs/media/compose.webp" alt="写信窗口：左侧编辑 Markdown，右侧实时预览排版"></td>
    <td><img src="docs/media/calendar.webp" alt="日历周视图，右侧抽屉显示会议详情"></td>
  </tr>
  <tr>
    <td align="center">用 Markdown 写信，右侧实时预览</td>
    <td align="center">日历周视图与日程详情</td>
  </tr>
</table>

视频和截图里的邮件、联系人都是演示数据。

## 桌面端功能

### 账户

- 添加账户向导内置 QQ 邮箱、网易 163 / 126、Gmail、Outlook 预设，输入邮箱地址后自动识别服务商；其他邮箱可手动填写 IMAP / SMTP 服务器，支持 TLS 与 STARTTLS。
- 用密码或授权码登录；Gmail 与 Outlook / Microsoft 365 还支持浏览器 OAuth2 登录（回环端口 + PKCE S256，IMAP / SMTP 走 `XOAUTH2`），令牌到期自动刷新，也可以改用应用专用密码。
- 多账户，支持邮箱分组与拖拽排序。点击侧栏账户即可切换，收件箱、草稿箱、已发送、垃圾邮件、已删除与自定义文件夹树只展示当前账户的内容；需要跨账户查找时用「全库搜索」。
- 每个账户可单独设置发件人名称、备注、签名，并可随时在设置中修改登录用户名与 IMAP / SMTP 服务器参数。
- 可以接入[自建邮件服务器](#自建邮件服务器)上的账户，与直连账户混用。

### 收信与阅读

- 异步 IMAP4rev1 客户端：服务器支持 IDLE 时实时推送，不支持时按设定间隔轮询；断线后自动重连。
- 增量同步（UID + UIDVALIDITY），正文按需拉取，本地用 SQLite 缓存；列表底部可以继续加载更早的邮件。标记、删除、移动先在本地生效，再回写服务器，移动和删除后 5 秒内可以撤销。
- 文件夹按树形结构显示，识别 RFC 6154 SPECIAL-USE 角色；支持新建文件夹 / 子文件夹、一键创建「归档」夹、重命名与删除自定义文件夹（同步执行 IMAP `CREATE` / `RENAME` / `DELETE`）。
- 列表可按全部 / 未读 / 星标 / 有附件快速筛选，支持多选批量操作（Ctrl / Shift 连选，批量已读 / 未读、星标、归档、移动、删除）、一键「全部标为已读」、拖拽邮件到侧栏文件夹，以及可持久化的会话聚合视图（阅读区同步展示同会话往来卡片）。
- 解析 MIME、RFC 2047、GBK 等中文编码。HTML 正文分块按需渲染，支持拖拽划词复制与正文内查找高亮（同时支持纯文本模式）；遇到超宽的固定宽度模板会自动缩小以适应阅读区，也可切换为纯文本视图。
- 深色模式下按邮件内容决定正文配色：邮件自带深色样式时直接采用，背景图或深色背景保持原样，其余邮件自动转换为深色。阅读时可一键切回原样显示。
- 附件支持单个另存为和全部保存，`cid:` 内嵌图片正常显示。

阅读时的安全保护：

- 默认拦截远程图片，防止跟踪像素和 IP 泄露；可以单次放行，也可以信任某个发件人（只对通过 DMARC / DKIM 认证的邮件自动放行）。
- 发件人没有通过 DMARC / DKIM 认证时，在正文上方提示冒充风险。
- 点击正文链接或附件时先弹出确认，完整展示链接地址（突出真实域名，可复制）或附件的文件名与路径，确认后才打开；疑似钓鱼的链接和高风险附件会额外警告，可执行类附件禁止直接打开。除本项目 GitHub 页面、OAuth 授权页与预设服务商的官方授权码申请页这类程序内置地址外，跳转外部浏览器都需要确认。

### 写信

- Markdown 富文本与纯文本两种模式：格式化工具栏（加粗 / 斜体 / 删除线 / 标题 / 代码 / 引用 / 列表 / 链接 / 表格 / 插图）、直接粘贴剪贴板截图为 `cid:` 内嵌图，以及基于 Blitz 的「编辑 / 分栏 / 预览」实时渲染。发信时自动编译为带内联样式的 `multipart/alternative` + `multipart/related` 邮件，兼容常见客户端。
- 发信后有撤回缓冲（默认 5 秒，可选关闭或 5 / 10 / 15 / 30 秒），倒计时期间可随时撤销并回到写信窗口继续修改；退出应用前会把未到期的邮件转存为草稿，防止丢信。
- 回复、全部回复、转发（带原附件以及 `In-Reply-To` / `References`），默认清洗并保留原邮件的 HTML 排版，也可以一键切换为纯文本引用。
- 收件人按往来联系人自动补全；附件可以一次拖入多个，单个不超过 25 MB。
- 草稿保存在本地，停止输入 3 秒后自动保存，恢复时保留 Markdown / 纯文本格式与内嵌图；发出的邮件通过 IMAP `APPEND` 保存到「已发送」，也可以「复制到写信」再发一封。

### 搜索

- 基于 SQLite FTS5 的本地全文搜索，覆盖主题、发件人、收件人 / 抄送、已缓存正文（含 HTML 正文）与附件文件名，可在当前文件夹或全部文件夹中搜索；还可以在当前文件夹发起 IMAP 服务端搜索，拉回未缓存的历史邮件。
- 支持结构化搜索语法，也可以点击搜索框右侧的筛选图标在表单中配置，与条件胶囊双向同步：

  | 语法 | 作用 |
  |---|---|
  | `"精确短语"`、`-排除词` | 精确匹配 / 排除 |
  | `from:` `to:` `cc:` `subject:` `body:` `filename:` | 限定字段 |
  | `has:attachment` | 有附件 |
  | `is:unread` `is:read` `is:flagged` `is:draft` `is:answered` | 按状态 |
  | `after:` `before:` | 按日期，可以写 `7d`、`30d`、`today` 等相对日期 |

- 搜索结果按字段高亮关键词，并在命中正文、附件名或收件人时显示对应的命中片段。

### 日历与会议

- 自动解析邮件内的 `.ics` / `text/calendar`（RFC 5545 / RFC 6047 iMIP），在阅读区展示会议邀请卡片：本地时区换算（含 Windows / IANA / `VTIMEZONE`）、重复规则中文解读、会议链接识别（腾讯会议 / 飞书 / 钉钉 / Zoom / Teams / Meet）和本地日程冲突预警。
- 一键「接受 / 暂定 / 拒绝」，回发标准 iMIP `METHOD:REPLY` 邮件并写入本地日历；也可以「仅加入日历」，或把普通邮件「转为日程」。
- 独立的日历工作区：迷你月历、多日历本显隐与颜色管理、月 / 周 / 日 / 日程四视图、重叠日程自动分列、当前时间指示线、详情抽屉、新建 / 编辑日程（可发送 iMIP 会议邀请）和 `.ics` 导入导出。
- 支持本地日历、只读网络订阅（`webcal://` / `https://` ICS，支持 ETag 条件刷新）、CalDAV 双向同步（内置 QQ 邮箱、网易 163 / 126、iCloud、Fastmail 与自定义服务器预设，支持 `.well-known/caldav` 自动发现与增量同步），以及 Google Calendar 与 Outlook / Microsoft Graph 日历的增量双向同步。
- 后台准点提醒，可以一键「查看日程 / 稍后 5 分钟 / 加入会议」。

### 通知与系统集成

- 托盘常驻、单实例运行、任务栏 / Dock 未读徽标；托盘菜单可以立即收取、暂停提醒 1 小时、开关开机自启。
- 系统通知或右下角的自定义通知卡片：中英文验证码在本地识别，一键复制，复制后可自动标为已读。在 Windows 上，其他应用全屏时不弹提醒。
- 开机自启（Windows 注册表、macOS LaunchAgents、Linux XDG Autostart），开启后以 `--background` 参数只启动托盘。
- 应用内在线更新：从 GitHub Releases 检查新版本，可选择是否接收预览版，可配置下载镜像。下载完成后必须通过 SHA256 校验才会安装，校验值始终从 GitHub 获取，拿不到时拒绝安装。
- 浅色 / 深色 / 跟随系统主题，标准 / 紧凑两种列表密度，可减弱动效，正文可缩放，侧栏可折叠。

### 接入本地 AI 助手（MCP）

可选的本地 MCP 服务，默认关闭，在「设置 → MCP 服务」开启。Claude Code、Cursor、Antigravity 等本地 AI 助手可以通过它检索、阅读和整理邮件，起草本地草稿，查询与创建日历日程。

- 只监听 `127.0.0.1` 并要求 Bearer Token，同时提供 `--mcp` stdio 入口。
- 按账户粒度授权；标记已读、加星标这类改动需要单独允许。
- 不暴露凭据，也没有发信工具：助手只能存草稿，由你自己确认后发送。

## 安卓手机版

界面用 Flutter 编写，同步引擎、本地库、凭据加密、IMAP / SMTP 与 MIME 解析和桌面端共用 `mail-core`。

<p>
  <img src="docs/media/phone-list.webp" width="240" alt="安卓手机版：按日期分组的收件箱">&nbsp;&nbsp;
  <img src="docs/media/phone-read.webp" width="240" alt="安卓手机版：阅读 HTML 邮件，远程图片已拦截">
</p>

- 直连账户与自建邮件服务器上的账户都支持，可以混用；直连的收件箱用 IDLE 实时收信。
- 邮件列表按日期分组；右滑标为已读 / 未读，左滑删除，4 秒内可以撤销。
- 写信、回复、全部回复、转发、草稿、附件（单个不超过 25 MB）、收件人补全、发信名称与签名；发出后默认 5 秒内可以撤销（可选关闭或 5 / 10 / 15 / 30 秒）。
- HTML 正文在禁用 JavaScript 的 WebView 里显示，默认拦截远程图片；打开链接和附件前先确认，安装包类附件直接拒绝。
- 后台每 15 分钟、30 分钟或 1 小时收信一次（实际间隔由系统安排），新邮件用系统通知提醒。
- 应用内检查更新，安装包通过 SHA256 校验后才交给系统安装器。
- 跟随系统的浅色 / 深色模式。

手机版还没有搜索和日历；连接邮件服务器时要粘贴配对链接或手动填写，暂不支持扫码。目前没有 iOS 版。

## 自建邮件服务器

`mail-server` 是可选的。如果你的电脑或手机不能稳定直连邮箱服务商（例如 Gmail），可以把它部署在能直连的机器上：它用与桌面端相同的同步引擎 7×24 收信，再经 HTTPS 把邮件同步给你的设备，标记、移动、删除和发信也由它代为执行。

- **设备上不存邮箱密码**：经服务器收发的账户，桌面端和手机只保存这台设备的令牌。
- **一次性配对**：在服务器上生成配对码和配对链接（默认 10 分钟内有效，只能用一次），到客户端粘贴即可。每台设备可以单独限定权限和能看到的账户，随时可以吊销。
- **证书灵活**：只有 IP 时用自签名证书，客户端记住证书指纹；有域名时可以放在 Caddy / Nginx 后面，或直接使用自己的证书。
- **隐藏设备 IP**：邮件里的远程图片由服务器代取。
- 一台服务器服务一个人；客户端可以同时使用直连账户和多台服务器上的账户。

在 systemd 的 Linux 上部署（需要 glibc 2.34 及以上，如 Ubuntu 22.04、Debian 12）：

```bash
# 1. 从 Releases 下载并安装，ARM 服务器换成 linux-aarch64
tar -xzf mail-server_<版本>_linux-x86_64.tar.gz
cd mail-server_<版本>_linux-x86_64
sudo install -m 0755 mail-server /usr/local/bin/mail-server

# 2. 创建专用用户并安装服务，把 --public-url 改成 https://<服务器 IP>:8443
sudo useradd --system --home-dir /var/lib/mail-server --shell /usr/sbin/nologin mail-server
sudo install -m 0644 mail-server.service /etc/systemd/system/mail-server.service
sudo systemctl edit --full mail-server
sudo systemctl enable --now mail-server
sudo ufw allow 8443/tcp

# 3. 给一台设备生成配对链接
sudo -u mail-server mail-server pair --name 我的电脑 --scopes read,write,send,admin
```

然后在桌面端选择「添加账户 → 连接邮件服务器」，粘贴配对链接。服务器上还没有邮箱时，可以在「设置 → 账户与签名 → 邮件服务器」里用「推送直连账户…」把本机已经登录的邮箱推送过去（需要 `admin` 权限）；推送会把这个邮箱的凭据一起交给你的服务器。

反向代理、Docker、备份与安全说明见 [deploy/README.md](deploy/README.md)。目前经服务器的账户不同步日历，草稿也不跨设备同步。

## 快捷键

| 操作 | 快捷键 |
|---|---|
| 切换邮件 / 日历工作区 | `Ctrl + 1` / `Ctrl + 2` |
| 写邮件 / 新建日程 | `Ctrl + N` |
| 收取新邮件 / 同步日历 | `F5` |
| 折叠 / 展开侧栏 | `Ctrl + \` |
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
| 上一封 / 下一封 | `Alt + ↑` / `Alt + ↓`，或 `↑` / `↓` |
| 列表第一封 / 最后一封 | `Home` / `End` |
| 正文翻页 | `PageUp` / `PageDown` |
| 切换 HTML / 纯文本视图 | `Ctrl + L` |
| 正文放大 / 缩小 / 重置 | `Ctrl + =` / `Ctrl + -` / `Ctrl + 0`（也可用 `Ctrl + 滚轮`） |
| 打开设置 | `Ctrl + ,` |
| 写信窗口：Markdown 加粗 / 斜体 / 插链接 | `Ctrl + B` / `Ctrl + I` / `Ctrl + K` |
| 写信窗口：粘贴剪贴板截图为内嵌图（Markdown） | `Ctrl + V` |
| 写信窗口：发送 / 保存草稿 / 关闭 | `Ctrl + Enter` / `Ctrl + S` / `Esc` |

macOS 上 `Ctrl` 对应 `Cmd`。

## 安装

从 [Releases](https://github.com/dreamlonglll/mini-mail/releases) 下载对应平台的文件：

| 平台 | 文件 |
|---|---|
| Windows x64 | `Mini-Mail_<版本>_x64-setup.exe`（用户级安装，无需管理员权限） |
| macOS Apple Silicon | `Mini-Mail_<版本>_aarch64.dmg` |
| macOS Intel | `Mini-Mail_<版本>_x64.dmg` |
| Linux x64 | `Mini-Mail_<版本>_amd64.deb` 或 `Mini-Mail_<版本>_amd64.tar.gz` |
| Android（绝大多数手机） | `Mini-Mail_<版本>_android-arm64-v8a.apk` |
| Android（老旧 32 位设备 / x86_64 模拟器） | `Mini-Mail_<版本>_android-armeabi-v7a.apk` / `Mini-Mail_<版本>_android-x86_64.apk` |
| 邮件服务器 | `mail-server_<版本>_linux-x86_64.tar.gz` 或 `mail-server_<版本>_linux-aarch64.tar.gz` |

每个版本都附带 `SHA256SUMS.txt`，可用来校验下载的文件。Windows 与 macOS 安装包目前没有代码签名和公证，首次打开时可能被系统拦截，需要手动允许。

想先看看界面，不必配置邮箱：带 `--demo` 参数启动会使用内存里的演示邮箱，不读写本地数据库和凭据。

### 添加邮箱的注意事项

- **QQ / 163 / 126**：先在邮箱网页端的设置里开启 IMAP / SMTP 服务，再把生成的**授权码**填进向导，不要填登录密码（向导与更新凭据弹窗内置了前往对应网页版的引导入口）。
- **Gmail / Outlook（OAuth2 / 应用专用密码）**：使用 OAuth2 时需提供你自己在 Google Cloud / Microsoft Entra 注册的桌面应用 Client ID，可以直接在向导里填写，也可以用环境变量预设（见下文）。如果切换为应用专用密码，向导会引导前往官方安全页申请，粘贴 16 位密码时会自动忽略空格。

## 数据与隐私

桌面端的数据都保存在本机的数据目录里：

| 平台 | 默认位置 |
|---|---|
| Windows | `%APPDATA%\mini-mail` |
| macOS | `~/Library/Application Support/mini-mail` |
| Linux | `~/.local/share/mini-mail` |

目录中包括 SQLite 邮件缓存、加密凭据文件 `vault.bin` 和日志目录 `logs/`。

- `vault.bin` 用 AES-256-GCM 加密账户密码和 OAuth2 令牌，每次写入都会重新生成主密钥和 nonce。在 Windows 上，主密钥由 DPAPI 绑定到当前用户；在 macOS / Linux 上，主密钥存放在同目录下权限为 `0600` 的 `vault.key` 中。
- 应用只连接你配置的邮箱、日历和邮件服务器，以及用于检查更新的 GitHub；没有遥测。凭据只有在你主动把账户推送到自己的 `mail-server` 时才会离开本机。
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

`mail-server` 的命令和参数见 `mail-server --help` 与 [deploy/README.md](deploy/README.md)。

## 从源码构建

工具链由 `rust-toolchain.toml` 固定为 Rust 1.98.1，rustup 会自动安装。

```bash
git clone https://github.com/dreamlonglll/mini-mail.git
cd mini-mail

# 开发版，用演示数据直接体验界面
cargo run -p mini-mail -- --demo

# Release 版
cargo build --release -p mini-mail

# 邮件服务器
cargo build --release -p mail-server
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

安卓手机版需要 Flutter 3.50、Android SDK + NDK 和 Rust 的 Android 目标，环境准备与打包说明见 [mobile/README.md](mobile/README.md)：

```bash
cd mobile
flutter build apk --debug --target-platform android-arm64,android-x64
```

## 开发

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings   # 要求零警告
cargo test --workspace

# 离屏界面快照：不打开窗口，PNG 输出到 target/ui-snapshots/
cargo test -p mini-mail ui_snapshots -- --ignored
```

手机版在 `mobile/` 下单独检查：

```bash
flutter analyze && flutter test
cd rust && cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked
```

`crates/mail-html` 带有一个把 HTML 邮件渲染成 PNG 的示例，用于调试正文排版（设置 `MAIL_HTML_DARK=1` 可按深色模式渲染）：

```bash
# 参数：输出目录 排版宽度 缩放倍数 HTML 文件...
cargo run -p mail-html --example render_png -- .scratch/out 720 1.5 mail.html
```

### 项目结构

```
crates/
  mail-core/     邮件与日历内核（无界面）：模型、SQLite 缓存与 FTS5 搜索、加密凭据、
                 IMAP / SMTP、MIME、OAuth2、同步引擎、日历（ICS / RRULE / CalDAV / Google / Graph）、
                 邮件服务器的客户端、在线更新
  mail-html/     HTML 正文渲染（无界面）：用 Blitz 排版，按区间渲染像素，
                 支持链接命中与深色适配
  mini-mail/     CPUI 桌面程序：窗口、托盘、通知、写信、日历界面、设置
  mail-server/   邮件服务器：常驻收信，经 HTTPS 给桌面端和手机端提供接口
  mail-testkit/  测试用的本地假 IMAP / SMTP 服务商
mobile/          安卓手机版（Flutter）；mobile/rust 是调用 mail-core 的桥接 crate（独立 Cargo 工程）
deploy/          mail-server 的部署说明、systemd 服务单元与 Dockerfile
scripts/         图标生成、Windows 与 mail-server 打包脚本；e2e/ 是端到端测试环境脚本
docs/            plan.md：开发计划、关键决定与已知问题
                 mail-server-design.md / mail-server-testing.md：邮件服务器与手机端的设计和测试
                 media/：本页用到的介绍视频和截图
```

依赖方向：`mini-mail`、`mail-server`、`mobile/rust` → `mail-core`，`mail-html` 只给 `mini-mail` 用。`mail-core` 和 `mail-html` 互不依赖，也都不依赖任何界面库。

### CI 与发版

- `.github/workflows/ci.yml`：在 PR、推送 `v*` tag 和手动触发时运行，在 Linux 与 Windows 上检查格式、clippy 和测试，并做依赖漏洞审计；PR 和手动触发时还会打包 `mail-server` 与安卓 APK。
- `.github/workflows/release.yml`：推送 `v*` tag 后，构建 Windows、macOS（arm64 / x64）、Linux 安装包，以及 `mail-server`（x86_64 / aarch64）和签名后的 APK。全部上传成功后生成 `SHA256SUMS.txt`，再把草稿 release 转为正式发布。tag 中含 `-` 时（如 `v0.2.0-beta.1`）标记为预览版。
- 桌面端、`mail-server` 和手机版共用一个版本号。发版时先修改根目录 `Cargo.toml` 中的 `workspace.package.version`，再推送同名 tag。

## 已知问题

- Blitz 仍处于 beta 阶段。部分营销邮件使用 `td { display:block !important }` 这类响应式写法，在阅读区较窄时可能有一栏内容不显示。

## 许可证

本项目使用 [MIT 许可证](LICENSE)。
