# mini-mail 开发计划与关键决定

## 目标

用 Rust + [CPUI](https://cpui.io) 做一个轻量、原生的桌面邮箱客户端。

## 已定的关键决定

| 主题 | 决定 | 原因 / 备注 |
|---|---|---|
| 界面框架 | CPUI 0.3（CPU 渲染、即时模式） | 用户指定。不需要 GPU，空闲不重绘 |
| HTML 正文 | Blitz（Stylo + Taffy + Parley）+ `anyrender_vello_cpu` 在 CPU 上渲染成像素，界面用 `Frame::pixels` 贴图 | 2026-12-12 原型验证：中文、渐变、圆角、表格、浮动、`cid:` 图都正确；解析+排版 2–7 ms，一屏渲染 3–5 ms；release 体积约 15 MB |
| 正文后备 | `mail_core::content`（HTML/纯文本 → 富文本块，CPUI `rich_text` 绘制） | Blitz 失败、纯文本邮件、搜索与“复制全文”用 |
| 远程资源 | 默认拦截，界面提示“显示远程图片”，可按发件人记住 | 防跟踪像素、防泄露 IP |
| 协议 | IMAP + SMTP（密码 / 授权码）；Gmail、Outlook 走 OAuth2 | 用户选定。POP3、Exchange 不做 |
| 凭据 | 本地加密文件（AES-256-GCM；Windows 上主密钥用 DPAPI 保护） | 用户选定 |
| 本地缓存 | SQLite（rusqlite bundled） | |
| 运行形态 | 单进程、常驻托盘：`cpui::run_in_background` 启动，收信引擎与窗口无关 | 见下节 |

## 后台收信与提醒

- 收信引擎在 `mail-core`，独立 tokio 线程：每账户对收件箱 IMAP IDLE 推送；不支持 IDLE 的服务器按间隔轮询（默认 5 分钟）；断线指数退避重连，休眠唤醒 / 网络切换后重连。
- 关闭窗口默认最小化到托盘（首次关闭提示一次），设置可改为退出。
- 开机自启：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，参数 `--background`（只出托盘，不弹窗口）。设置开关，默认关。
- 单实例：`cpui-desktop::SingleInstance`，再次启动把已运行实例的窗口带到前台。
- 提醒：`cpui-notify` Toast，“发件人：主题 + 预览”，点击打开主窗口并定位该邮件；批量合并为“收到 N 封新邮件”；首次同步的旧邮件、垃圾箱不提醒；窗口在前台不弹横幅（系统默认）。
- 托盘：`cpui-desktop::Tray`。提示文字显示未读数；菜单：打开、立即收取、暂停提醒（1 小时 / 到明早）、开机自启（勾选）、退出。
- 不拆独立守护进程：单进程已满足需求；`mail-core` 不依赖界面，将来要拆，界线已在。

## 工程结构

```
crates/
  mail-core/   无界面：模型、SQLite 缓存、加密凭据、IMAP/SMTP、MIME、同步引擎、纯文本正文块
  mail-html/   无界面：Blitz 渲染 HTML 正文（HtmlView：排版、按区间渲染像素、链接命中）
  mini-mail/   CPUI 界面（二进制）：窗口、托盘、通知
```

依赖方向：`mini-mail → mail-core, mail-html`；`mail-core`、`mail-html` 互不依赖，都不依赖 cpui。

## 里程碑

| 里程碑 | 内容 |
|---|---|
| M0 ✅ | 骨架：三栏界面（假数据）、Blitz 阅读区、托盘与后台模式、单实例 |
| M1 ✅ | 账户：添加账户向导（QQ / 163 / 126 / Gmail / Outlook / 自定义预设）、加密凭据（AES-256-GCM + DPAPI `vault.bin`）、SQLite 缓存、异步连接测试、全界面动效令牌与减弱动效 |
| M2 ✅ | IMAP 同步：异步 IMAP4rev1 客户端（TLS/STARTTLS、Modified UTF-7、RFC 2971 ID、RFC 6154 SPECIAL-USE）、MIME/RFC 2047/GBK 解析、文件夹同步、增量拉信头（UID + UIDVALIDITY）、按需取正文、标记 / 删除 / 移动回写、IDLE 推送 + 轮询降级、新邮件批量提醒与托盘暂停提醒 |
| M3 ✅ | 阅读：MIME 附件与 `cid:` 内嵌资源存储及 `<meta charset>` 嗅探、Blitz 窄阅读区自动缩小适应宽度、`mail_core::content` HTML→块后备视图与纯文本切换/复制全文、原生附件另存为/全部保存、远程图片异步下载与按发件人信任放行 |
| M4 ✅ | 写信：异步 SMTP 发信（TLS/STARTTLS、AUTH PLAIN/LOGIN、RFC 5322/MIME/RFC 2047 编码）、回复 / 全部回复 / 转发（带原附件与 `In-Reply-To`/`References`）、多附件上传、本地草稿箱保存与恢复、IMAP `APPEND` 保存到已发送与 `\Answered` 回写 |
| M5 ✅ | OAuth2：Gmail、Outlook 浏览器回环端口 + PKCE S256 授权、IMAP/SMTP `XOAUTH2` 认证、到期自动刷新令牌写回加密 Vault，并支持切换应用密码 |
| M6 ✅ | 打磨：SQLite v4 FTS5 本地全文搜索（含 HTML 正文提取与跨文件夹全库检索）、多分页设置弹窗（外观浅/深色实时切换、关闭到托盘/直接退出、开机自启、轮询间隔、动效偏好、远程图片信任发件人管理、账户名称与签名编辑）、扩展快捷键与 Windows Release 打包脚本 |

## 已知问题

- Blitz：`td { display:block !important }` 的响应式写法（营销邮件常见）在窄宽度下那一栏内容消失（M3 的超宽固定模板自动缩小适应宽度已缓解 600px 固定宽表格触发该媒体查询的问题）。

## 开发环境注意

- 卡巴斯基会把 cargo 新编出的 build script（如 `rustversion` 的 `build-script-build.exe`）误报为 `VHO:Trojan.Win32.Sdum.gen` 并拦截；需把 `D:\Git\mini-mail\target\` 加入排除项。

## E2E 测试（隐藏桌面）

所有界面 E2E 都在 `CreateDesktop` 建的隐藏桌面里跑，不碰用户桌面的焦点与鼠标；E2E 实例设 `MINI_MAIL_NO_NOTIFY=1` 关掉系统通知（通知按用户会话投递，会弹到真桌面）。

- 鼠标点击/滚轮不可用：隐藏桌面上真光标不在窗口里，winit 每次处理 `WM_MOUSEMOVE` 都 `TrackMouseEvent`，系统立即投递 `WM_MOUSELEAVE` 把 CPUI 的指针清空，帧开始时指针为空，点击与滚轮都落空。
- 点击改走 UI Automation：CPUI 经 AccessKit 暴露无障碍树，按钮、侧栏项（Link）、带角色的控件支持 Invoke，直接落到 `clicked`，与指针无关。自绘的可点击行要用 `ui.add(Widget).aria_role(..).aria_label(..)` 给角色与名称（邮件列表行即如此）。文本框用 ValuePattern.SetValue 输入。
- 滚动改走键盘：阅读区支持 PageDown / PageUp。投递 `WM_KEYDOWN` 时扩展键（翻页、方向、Home/End 等）必须在 lParam 第 24 位带扩展标志，否则 winit 按扫描码认成小键盘键。
- CPUI 只给进了命中列表的部件记录矩形：`ui.scroll()` 的 `Response::rect()` 恒为空，要量滚动视口得在外面包一层 `children_with_response` 的容器。
