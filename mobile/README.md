# Mini Mail 手机版（Android）

Flutter 3.50 + flutter_rust_bridge 2.13.0。邮件内核（同步引擎、本地库、凭据、IMAP / SMTP、MIME）全部复用 `crates/mail-core`，
界面只调用桥接层，不直接联网。总体设计见 `docs/mail-server-design.md` 第 10 节。

## 目录

| 路径 | 内容 |
|---|---|
| `lib/` | 界面（`ui/`）、状态（`state/`，provider）、`MailRepository`（`data/`，界面与 Rust 绑定之间的一层）、`DeviceServices`（`platform/`，WebView、系统浏览器、打开附件等原生能力，测试换成假实现） |
| `lib/src/rust/` | flutter_rust_bridge 生成的绑定（不要手改） |
| `lib/main_smoke.dart` | 冒烟入口：打开内核、读账户、预设匹配、TLS 握手（验证 Android 上的 rustls / 网络权限，不登录任何邮箱） |
| `rust/` | 桥接 crate `mini_mail_mobile`（独立 Cargo 工程，path 依赖 `../../crates/mail-core`；`Cargo.lock` 与根目录的锁文件保持同版本，不要随手 `cargo update`） |
| `rust/src/api/` | 暴露给 Dart 的函数与类型；`service.rs` 是门面实现（调用顺序照搬桌面端），不依赖 flutter_rust_bridge，可单独测试 |
| `android/app/src/main/kotlin/com/minimail/app/` | `WebViewMetricsPlugin`：正文 WebView 禁用了 JavaScript，由原生侧读内容高度（阅读页整页展开正文） |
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

## release 签名

`android/app/build.gradle.kts` 读 `android/key.properties`（不提交，模板 `android/key.properties.example`）：有就用正式密钥签 release，
没有就退回 debug 签名并在构建输出里警告（只能自测，不能对外发布）。
