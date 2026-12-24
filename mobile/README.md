# Mini Mail 手机版（Android）

Flutter 3.50 + flutter_rust_bridge 2.13.0。邮件内核（同步引擎、本地库、凭据、IMAP / SMTP、MIME）全部复用 `crates/mail-core`，
界面只调用桥接层，不直接联网。总体设计见 `docs/mail-server-design.md` 第 10 节。

## 目录

| 路径 | 内容 |
|---|---|
| `lib/` | 界面（`ui/`，邮件服务器的配对与管理在 `ui/servers/`）、状态（`state/`，provider）、`MailRepository`（`data/`，界面与 Rust 绑定之间的一层）、`DeviceServices`（`platform/`，WebView、系统浏览器、打开附件、设备型号、剪贴板等原生能力，测试换成假实现） |
| `lib/services/` | 后台收信（WorkManager）、两个 isolate 的协调、新邮件通知（flutter_local_notifications）、本机设置（shared_preferences：收信、撤销发送）、界面一侧的收信协调、发件箱（`outbox.dart`，撤销发送）、检查更新（`app_updater.dart`） |
| `lib/ui/theme.dart`、`widgets.dart`、`motion.dart`、`swipe_actions.dart` | 外观与动效的统一出处：配色、圆角、字重；分组卡片、头像、未读数、空状态；过渡动画的时长、曲线与部件；列表行的左右滑动。新页面从这里取，不各写一套 |
| `lib/ui/compose/` | 写信页、收件人补全、打开写信页的入口（新邮件 / 回复 / 转发 / 草稿）、发件箱的底部提示条 |
| `lib/src/rust/` | flutter_rust_bridge 生成的绑定（不要手改） |
| `lib/main_smoke.dart` | 冒烟入口：打开内核、读账户、预设匹配、TLS 握手（验证 Android 上的 rustls / 网络权限，不登录任何邮箱） |
| `rust/` | 桥接 crate `mini_mail_mobile`（独立 Cargo 工程，path 依赖 `../../crates/mail-core`；`Cargo.lock` 与根目录的锁文件保持同版本，不要随手 `cargo update`） |
| `rust/src/api/` | 暴露给 Dart 的函数与类型；`service.rs` 是门面实现（调用顺序照搬桌面端），同在 `rust/src/` 下的 `servers.rs`（邮件服务器）、`compose.rs`（写信：预填、草稿、准备发送与发出）、`background.rs`（同步一轮、新邮件通知内容）、`update.rs`（检查更新、下载安装包）同样不依赖 flutter_rust_bridge，可单独测试；`relay_tests.rs` 是回环假服务器上的测试 |
| `android/app/src/main/kotlin/com/minimail/app/` | `WebViewMetricsPlugin`：正文 WebView 禁用了 JavaScript，由原生侧读内容高度（阅读页整页展开正文）；`ComposeFilesPlugin`：写信时用系统文件选择器选附件、复制到缓存目录；`UpdateInstallerPlugin`：把下载好的新版安装包交给系统安装器；`MainActivity` 提供设备型号（配对时登记的设备名） |
| `android/app/src/main/res/mipmap-*/` | 启动器图标，与 PC 端同一张图：`ic_launcher.png` 是透明底原图（Android 7.x），`ic_launcher_foreground.png` 是 8.0+ 自适应图标的前景（缩放进 66dp 安全区，背景是白色，见 `mipmap-anydpi-v26/ic_launcher.xml`）。两者都由仓库根目录的 `node scripts/generate-icons.mjs` 从 `resources/icon.png` 生成，CI 会逐字节校验，不要手改 |
| `rust_builder/` | cargokit（取自 mini-todo）：gradle 构建时按 ABI 编译 `rust/`；`run_build_tool.cmd` 已修成会把 Rust 编译失败的退出码带出来 |
| `test/` | widget / 逻辑测试（假 Repository，不需要 Rust 动态库） |

## 常用命令（在 `mobile/` 下）

```bash
flutter analyze
flutter test
flutter_rust_bridge_codegen generate && (cd rust && cargo fmt)   # 改了 rust/src/api/** 之后重新生成绑定（frb 按 2021 风格排版，要再 fmt 一次）
flutter build apk --debug --target-platform android-arm64,android-x64
flutter run -d <设备> -t lib/main_smoke.dart               # 冒烟入口，例如 MuMu 的 127.0.0.1:16416

# rust/ 下
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked
```

不带 `--target-platform` 时 Flutter 还要编 `android-arm`（armv7），cargokit 发现本机没装 `armv7-linux-androideabi`
目标会自动 `rustup target add`。

cargokit 的 Rust 目标目录是 `build/mini_mail_mobile/build/`。杀毒软件（卡巴斯基）可能拦截在这里执行的 build script
（`could not execute process …build-script-build (never executed)`、`os error 5`），需要把这个目录加进排除项。

在命令行直接交叉编译 Rust（不经 gradle）时，先在 PowerShell 里执行仓库根目录的 `. .\scripts\android-env.ps1`
（设置 NDK clang、`llvm-ar` 与链接器，处理 SDK 路径里的空格）。

Windows 上需要：Flutter SDK、Android SDK + NDK（版本 = Flutter 的默认 `ndkVersion`，SDK 路径不要带空格，可以用目录联接）、
Rust 的 Android 目标、`flutter_rust_bridge_codegen 2.13.0`（与 pubspec 里的版本一致）。`android/local.properties` 是本机生成的
（`sdk.dir` / `flutter.sdk`），不提交。

## 阅读页的安全约束（与桌面端一致）

- HTML 正文由 Rust 侧（`rust/src/body_html.rs`）整理成完整文档：第一个元素是 CSP（`default-src 'none'`，远程图片只在
  用户放行或信任发件人且通过 DMARC / DKIM 认证时才加进 `img-src`）、`cid:` 内嵌图片换成 data: URI、链接地址换成序号；
- WebView（`lib/ui/html_body_view.dart`）禁用 JavaScript、拦下全部导航；点链接先经 mail-core `inspect_link` 做反钓鱼检查，
  再弹二次确认（`lib/ui/open_confirm.dart`），确认后才用系统浏览器打开；
- 附件打开前同样二次确认，危险扩展名醒目警告，安装包（`.apk` 等）直接拒绝；由 Rust 把附件写到缓存目录（文件名经
  `sanitize_attachment_filename` 消毒），再经 share_plus（系统分享面板）交给用户选择的应用打开。

## 经邮件服务器的账户

- 配对、服务器列表、服务器上的账户、添加、改名、重新配对、移除都在 `rust/src/servers.rs`，配对失败按 mail-core 的
  `PairingError` 分类给出标题与处理建议（与桌面端 `relay_ui` 一致）；配对、添加、移除、重新配对后都会让同步引擎 `reload_accounts`；
- 发信按账户来源选路（`compose.rs` 的 `SendRoute`）：直连走 SMTP 并排队保存到「已发送」；经服务器走
  `send_outgoing_via_server`（不排 AppendSent，服务器负责），令牌失效或证书变化时把服务器 id 带回界面给出「重新配对」；
- 经服务器账户的远程图片只经服务器的图片代理（`RemoteImageLoader::fetch_via_relay`）下载并内嵌成 data: URI，CSP 仍不放行
  http(s)，WebView 从不直连图床；阅读页分两步取（先正文、再带图片的版本）；
- 扫码配对还没做（`lib/ui/servers/pair_form.dart` 里的 TODO），目前粘贴配对链接或分别填写。

## 滑动操作与删除

- 右滑标为已读 / 未读，左滑删除；草稿不能滑动（在写信页里「丢弃草稿」）；
- 列表左滑和阅读页的删除走同一套（`lib/ui/delete_message.dart`）：先从列表收起（阅读页同时退回列表），4 秒内可以在底部
  提示条撤销，之后才调用 `delete_message`（`lib/services/pending_deletes.dart`，App 级，离开页面仍可撤销）；又删一封、
  App 退到后台时，等着的那封立即删除；等待期间进程被杀掉则不会删；
- 已经在「已删除」里的邮件再删是彻底删除：先弹确认，确认后立即执行，没有撤销。

## 写信

- 入口：账户页、文件夹页、邮件列表右下角的「写邮件」；阅读页底部固定的「回复」「全部回复」「转发」；
  点草稿箱里的草稿接着写；正文里的 `mailto:` 链接。打开前先在 Rust 侧准备好草稿（`compose.rs`），页面里没有加载状态；
- 回复 / 全部回复 / 转发与桌面端共用 mail-core 的 `reply` 模块：有 Reply-To 时回复它，全部回复去掉自己、合并抄送，
  主题加 `Re:` / `Fwd:`，带 In-Reply-To / References，发出后原邮件标为已回复；原邮件有 HTML 时保留原排版引用
  （写信页只显示抬头，可以改为纯文本引用），引用里的内嵌图片（`cid:`）随信作为内嵌部分发出，本机没有数据的图片从引用里
  去掉；转发带上原邮件本地有数据的附件；
- 草稿只存本机：停止输入 3 秒后自动保存，App 退到后台时也存一次；返回时这次新写的邮件问「保存为草稿 / 丢弃」，
  草稿箱里点开的直接保存修改。保留排版的引用以注释标记（引用抬头、纯文本引用）存进草稿的 `body_html`，与桌面端同一种写法
  （mail-core `reply::encode_draft_quote`），读回时还原；引用用到的图片也存进草稿（排在普通附件后面，写信页不显示）；
  别的客户端存到服务器上、正文还没下载的草稿先下载再打开；
- 附件：`ComposeFilesPlugin` 用 ACTION_OPEN_DOCUMENT（不需要存储权限），选中的文件复制到 `cacheDir/compose/`，
  单个超过 25 MB 不复制；存进草稿箱后附件数据进本地库、删掉副本，没删掉的副本下次选文件时清理超过一天的；
- 发送：主题为空先提醒；`prepare_send` 检查收件人与发信路线（不联网）并存进草稿箱，通过后关闭写信页交给发件箱
  （`lib/services/outbox.dart`），等撤销时间（设置里关闭 / 5 / 10 / 15 / 30 秒，默认 5 秒）过后 `send_draft` 从草稿箱发出，
  成功后删草稿；撤销回到写信页，失败的留在草稿箱、提示条里可以「重新编辑」；App 退到后台时等着的立即发出；
- 收件人按往来联系人补全（规则与桌面端一致）；账户菜单「发件人与签名」里设置发信名称与纯文本签名，新邮件、回复、
  转发自动带上，换发件账户时换成新账户的签名。

## 后台收信与新邮件通知

- 前台：同步引擎常驻（直连 IDLE、经服务器长轮询），回到前台立即同步一次（30 秒内不重复）；前台不发通知；
- App 在后台、进程还在：同步引擎收到的新邮件转成系统通知；
- WorkManager 周期任务（设置里开关，15 分钟 / 30 分钟 / 1 小时，需联网，实际间隔由系统安排）：界面还在时交给界面同步一轮；
  界面不在时后台 isolate 调 `run_background_sync`——内核没打开就打开、等一轮同步（最多 60 秒）、拿到新邮件、再关闭；
- 同一进程里界面与后台任务共用 Rust 侧同一个内核（`rust/src/state.rs` 的进程级单例），数据目录另有 `engine.lock`，
  防止两个进程各开一个同步引擎（本地库是 SQLite WAL、凭据文件读写时加锁，mail-core 本身不阻止多开）；
- 通知：一个账户一封时标题是发件人、正文是主题，点开打开邮件；多封合并为「收到 N 封新邮件」，点开打开收件箱；
  Android 13+ 有账户时请求一次通知权限，之后在设置页「去开启」。

## 检查更新与安装

- 与桌面端共用 mail-core `update`：查 GitHub Release、按正在运行的 ABI 选 APK、下载、SHA256 校验（期望值只取自 GitHub，
  拿不到就不给安装）、取消。版本号取自根 `Cargo.toml`；装着预览版时才提示预览版；
- 时机：每次启动静默查一次，App 一直没退出时回到前台且距上次超过一天再查（没查成的隔一小时）。失败不打扰用户；
  有新版时账户页顶部提示，可以「忽略」这个版本。手动检查在「设置 → 关于 → 检查更新」；
- 安装包放在 `cacheDir/updates/<tag>/`，校验通过才落位，启动时清理不高于当前版本的。App 退到后台久了会被系统冻结，
  下载可能中断，重新下载即可（不续传）；
- 安装：`UpdateInstallerPlugin` 只接受 `cacheDir/updates` 下的 `.apk`，经只开放这个目录的 `UpdateFileProvider` 交给系统安装器
  （`REQUEST_INSTALL_PACKAGES`）。没允许过「安装未知应用」时由系统安装器提示并带去设置；签名不同的包系统会拒绝，
  所以 debug 签名的测试包不能用它升级到正式版；
- 邮件附件里的安装包仍然一律拒绝打开，与这里无关；
- 测试：构建时加 `--dart-define=MINI_MAIL_UPDATE_API=http://127.0.0.1:<端口>/releases` 可以把检查指到本机的假服务器
  （模拟器上配合 `adb reverse`），`scripts/build_release.py` 不传，正式包里总是官方地址。

## 发版打包与 release 签名

手机版与 PC、mail-server 同一个版本号（根 `Cargo.toml` 的 `[workspace.package] version`），随同一个 `v<版本>` tag 发布
（`.github/workflows/release.yml` 的 `build-android` → `sign-android`）。`pubspec.yaml` 里的 `0.0.0+1` 只给开发构建用。

- 打包一律用 `scripts/build_release.py`（仓库根目录执行）：按 ABI 分包，输出 `dist/Mini-Mail_<版本>_android-<abi>.apk`
  （arm64-v8a 给绝大多数真机，armeabi-v7a 给老设备，x86_64 只给模拟器）。versionName = 版本号，
  versionCode = 主 × 10000 + 次 × 100 + 修订，分包后 Flutter 再加 ABI 号 × 1000。**版本号只能往上走**，改小了新包装不上去
- `android/app/build.gradle.kts` 读 `android/key.properties`（不提交，模板 `android/key.properties.example`）：有就用正式密钥签 release，
  没有就退回 debug 签名并在构建输出里警告（只能自测，不能对外发布）。本机出正式包：`python mobile/scripts/build_release.py --require-release-key`
- 正式密钥库在维护者本机（`E:/keys/mini-mail-release.jks`，不在仓库里），别名 `mini-mail`，PKCS12（密钥口令 = 密钥库口令）。
  证书 SHA-256 指纹（登记在 `scripts/build_release.py` 的 `RELEASE_CERT_SHA256`，签名后逐个核对，也可以用 `apksigner verify --print-certs <apk>` 自己核对）：
  `62:BC:9C:62:0E:50:90:7C:08:55:38:27:98:32:CB:56:17:F2:F5:74:99:37:F3:57:AB:D9:D8:A5:08:7A:8D:C9`。
  **密钥库与口令丢了，已安装的用户就无法再升级**，务必多处备份
- 同一包名换签名的包装不上去（只能卸载重装、丢本机数据）：从 debug 签名的测试包换成正式包时要先卸载
- CI：`build-android` 不碰任何 Secrets（构建期会执行几百个依赖的构建脚本），打出 debug 签名的包；`sign-android` 在另一台 runner 上
  只跑 `build_release.py --sign-only`（apksigner 重新签名 + 核对证书指纹）再上传到 Release。密钥放在仓库的**环境** `android-release` 里：
  Settings → Environments → `android-release`，"Deployment branches and tags" 选 Selected branches and tags，只放行 tag `v*` 与分支
  `main`（手动补建用），别的分支上的工作流拿不到正式密钥。环境里添加两个 Environment secret：
  - `ANDROID_KEYSTORE_BASE64`：密钥库文件的 base64（单行）。Windows PowerShell：
    `[Convert]::ToBase64String([IO.File]::ReadAllBytes('E:\keys\mini-mail-release.jks')) | Set-Clipboard`
  - `ANDROID_KEYSTORE_PASSWORD`：密钥库口令（= 密钥口令）

  没配或配错时 `sign-android` 失败、release 停在 draft：配好后在该次运行上 Re-run failed jobs。
  已发布的版本缺 APK 时用 workflow_dispatch 补建（`tag=v<版本>`，`platforms=android`）
- iOS 还没有工程（用了 Android 专用的 WebView 测高插件、Hybrid Composition 等），暂不出 IPA
