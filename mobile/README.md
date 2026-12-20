# Mini Mail 手机版（Android）

Flutter 3.50 + flutter_rust_bridge 2.13.0。邮件内核（同步引擎、本地库、凭据、IMAP / SMTP、MIME）全部复用 `crates/mail-core`，
界面只调用桥接层，不直接联网。总体设计见 `docs/mail-server-design.md` 第 10 节。

## 目录

| 路径 | 内容 |
|---|---|
| `lib/` | 界面（`ui/`，邮件服务器的配对与管理在 `ui/servers/`）、状态（`state/`，provider）、`MailRepository`（`data/`，界面与 Rust 绑定之间的一层）、`DeviceServices`（`platform/`，WebView、系统浏览器、打开附件、设备型号、剪贴板等原生能力，测试换成假实现） |
| `lib/services/` | 后台收信（WorkManager）、两个 isolate 的协调、新邮件通知（flutter_local_notifications）、收信设置（shared_preferences）、界面一侧的收信协调 |
| `lib/src/rust/` | flutter_rust_bridge 生成的绑定（不要手改） |
| `lib/main_smoke.dart` | 冒烟入口：打开内核、读账户、预设匹配、TLS 握手（验证 Android 上的 rustls / 网络权限，不登录任何邮箱） |
| `rust/` | 桥接 crate `mini_mail_mobile`（独立 Cargo 工程，path 依赖 `../../crates/mail-core`；`Cargo.lock` 与根目录的锁文件保持同版本，不要随手 `cargo update`） |
| `rust/src/api/` | 暴露给 Dart 的函数与类型；`service.rs` 是门面实现（调用顺序照搬桌面端），同在 `rust/src/` 下的 `servers.rs`（邮件服务器）、`background.rs`（同步一轮、新邮件通知内容）同样不依赖 flutter_rust_bridge，可单独测试；`relay_tests.rs` 是回环假服务器上的测试 |
| `android/app/src/main/kotlin/com/minimail/app/` | `WebViewMetricsPlugin`：正文 WebView 禁用了 JavaScript，由原生侧读内容高度（阅读页整页展开正文）；`MainActivity` 提供设备型号（配对时登记的设备名） |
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
- 发信按账户来源选路（`service.rs` 的 `SendRoute`）：直连走 SMTP 并排队保存到「已发送」；经服务器走
  `send_outgoing_via_server`（不排 AppendSent，服务器负责），令牌失效或证书变化时把服务器 id 带回界面给出「重新配对」；
- 经服务器账户的远程图片只经服务器的图片代理（`RemoteImageLoader::fetch_via_relay`）下载并内嵌成 data: URI，CSP 仍不放行
  http(s)，WebView 从不直连图床；阅读页分两步取（先正文、再带图片的版本）；
- 扫码配对还没做（`lib/ui/servers/pair_form.dart` 里的 TODO），目前粘贴配对链接或分别填写。

## 后台收信与新邮件通知

- 前台：同步引擎常驻（直连 IDLE、经服务器长轮询），回到前台立即同步一次（30 秒内不重复）；前台不发通知；
- App 在后台、进程还在：同步引擎收到的新邮件转成系统通知；
- WorkManager 周期任务（设置里开关，15 分钟 / 30 分钟 / 1 小时，需联网，实际间隔由系统安排）：界面还在时交给界面同步一轮；
  界面不在时后台 isolate 调 `run_background_sync`——内核没打开就打开、等一轮同步（最多 60 秒）、拿到新邮件、再关闭；
- 同一进程里界面与后台任务共用 Rust 侧同一个内核（`rust/src/state.rs` 的进程级单例），数据目录另有 `engine.lock`，
  防止两个进程各开一个同步引擎（本地库是 SQLite WAL、凭据文件读写时加锁，mail-core 本身不阻止多开）；
- 通知：一个账户一封时标题是发件人、正文是主题，点开打开邮件；多封合并为「收到 N 封新邮件」，点开打开收件箱；
  Android 13+ 有账户时请求一次通知权限，之后在设置页「去开启」。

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
