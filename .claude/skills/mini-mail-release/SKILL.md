---
name: mini-mail-release
description: mini-mail 的完整发版流程：确定版本号、发版前在 Windows 和 WSL Linux 上按 CI 跑检查、推送 main 并打 v* tag、盯 GitHub Actions 的 Build & Release 和 CI、流水线失败时排查与重发、发版后重写 release notes 并更新项目记忆。只要用户提到发版、发布新版本、出个新版、打 tag、推送并打 tag、release vX.Y.Z、做安装包上架，或者问发版流水线失败了怎么办、要改 release notes，就使用这个 skill，即使没有明确说「发版」两个字。
---

# mini-mail 发版

推一个 `v*` tag 会触发两个 GitHub Actions：

- **Build & Release**（`.github/workflows/release.yml`）：
  1. `create-release` 用提交列表建一个**草稿** release；
  2. `build-desktop` ×4 在 Windows、macOS arm64、macOS x64、Linux 上编译；
  3. `package-release` ×4 打包并上传安装包；
  4. `build-mail-server` ×2 在 Linux x86_64、aarch64 上编译邮件中转服务并上传压缩包；
  5. `build-android` 编出三个 ABI 的 APK（debug 签名），`sign-android` 用环境 `android-release` 里的正式密钥重新签名、核对证书指纹后上传；
  6. `publish` 等上面全部成功后生成 `SHA256SUMS.txt`，再把草稿转成正式发布。
- **CI**（`.github/workflows/ci.yml`）：Linux 上的完整检查、Windows 检查、cargo audit。

整个流程照下面的步骤走。用户说「发 vX.Y.Z」就是授权一路做到底：改版本号、检查、推送、打 tag、盯流水线、改 release notes。只有破坏性操作要先停下来问用户，包括删 release、删除或挪动已推送的 tag、强推。

## 先知道这几件事

- **PC、mail-server、手机版一起发**：同一个 tag、同一个 Release。手机版只有 Android（APK），iOS 还没有工程。
- **版本号只有一处来源**：根 `Cargo.toml` 的 `[workspace.package] version`。界面里显示的版本、exe 版本资源、更新请求的 User-Agent、IMAP ID 都取自 `CARGO_PKG_VERSION`；mail-server 的 `--version`、APK 的 versionName / versionCode（`mobile/scripts/build_release.py` 读这个文件）也是。APK 的 versionCode 只能往上走，版本号不能改小。应用内更新（`mail_core::update`）拿它和 release 的 tag 比较，所以 tag 必须正好是 `v` 加上这个版本号。对不上的话，用户装了新版还会被提示更新，或者永远收不到更新提示。
- **推 main 不会跑 CI**：CI 只在推 `v*` tag、提 PR、手动触发时运行。所以发版前必须先在本地把 Windows 和 Linux 的检查跑一遍。v0.1.0 第一次发版就是推了 tag 才发现 Linux 上有三处问题，而这三处在 Windows 上一个都看不出来。
- **草稿对外不可见**：release 在全部平台成功之前一直是草稿，应用内更新看不到它。`publish` 只上传 `SHA256SUMS.txt` 并转正，不会改 release notes，所以发版后再改说明是安全的。
- **预发布**：tag 里带 `-`（例如 `v0.2.0-beta.1`）会被自动标成预发布，应用默认不提示预发布版本。这时 `Cargo.toml` 的版本号也要写成 `0.2.0-beta.1`。
- **工具链**：工具链由 `rust-toolchain.toml` 固定版本（当前是 1.98.1），本地、CI 和发布流水线用的是同一个版本。例外是手机版的 Rust 桥接层：cargokit 固定用 `stable` 编译 `mobile/rust`。Flutter 版本（3.50.1）和 NDK 版本写在 `release.yml`、`ci.yml` 的 `FLUTTER_VERSION`、`NDK_VERSION` 里，升级 Flutter 时一起改。
- **APK 签名**：正式密钥库在 `E:/keys/mini-mail-release.jks`（不在仓库里）。CI 用仓库环境 `android-release` 的两个 secret（`ANDROID_KEYSTORE_BASE64`、`ANDROID_KEYSTORE_PASSWORD`），这个环境只放行 tag `v*` 和分支 `main`。证书指纹登记在 `build_release.py` 的 `RELEASE_CERT_SHA256`，签名后逐个核对。细节见 `mobile/README.md`「发版打包与 release 签名」。

## 1. 确定版本号

- 用户给了版本号就用它。
- 没给版本号：用 `git log <上一个 tag>..HEAD --no-merges --format=%s` 看这一版改了什么，按 semver 建议一个，问用户确认后再继续。项目还在 0.x 阶段：有新功能就升 minor，只有修复就升 patch。
- 确认这个 tag 本地和远端都不存在：`git tag -l vX.Y.Z`、`git ls-remote --tags origin vX.Y.Z`。

## 2. 发版前检查

1. **仓库状态**：
   - 当前在 `main` 上，工作区干净；
   - `git fetch origin --tags` 之后，`git rev-list --left-right --count main...origin/main` 的落后数是 0；
   - `gh auth status` 已登录。

   有未提交的改动时先问用户：是要一起发，还是先收起来。
2. **改版本号**（`Cargo.toml` 已经是目标版本就跳过）：
   - 改根 `Cargo.toml` 的 `version`；
   - 跑一次 `cargo check --workspace`，让 `Cargo.lock` 里工作区包的版本同步；
   - `git grep -n "<旧版本号>" -- ':!Cargo.lock'` 查有没有写死的旧版本。测试里的样例版本号（如 `update.rs` 的 `compare_versions` 用例）不用改；
   - 单独提交 `chore: 发布 vX.Y.Z`，提交信息格式按 git-message-format skill，多行内容用 bash heredoc 传给 git。
3. **Windows 检查**：
   ```
   pwsh -NoProfile -File .claude/skills/mini-mail-release/scripts/ci-windows.ps1
   ```
   依次跑格式检查、图标检查、clippy（`-D warnings`）、测试、对上一个 tag 的空白检查。只要最后一行是「结果: 全部通过」就行。cargo 的 hard linking 警告是本机文件系统的提示，可以忽略。
4. **Linux 检查**（在 WSL 里，和 CI 的 Linux 任务一致，最后再跑一次发布流水线的 release 构建）：
   ```
   wsl.exe -d Ubuntu-24.04 -- bash /mnt/d/Git/mini-mail/.claude/skills/mini-mail-release/scripts/ci-linux.sh --release-build
   ```
   首次构建约 3~5 分钟，可以用后台任务跑。这一步也编译了 mail-server 的 Linux release 版本。
5. **手机端检查**（在 `mobile/` 下）：`flutter analyze`、`flutter test`。改过手机端的构建配置、`build_release.py` 或工作流时，
   再在本机跑一次 `python mobile/scripts/build_release.py --out <临时目录>`（三个 ABI，debug 签名），确认能编出来。
6. **改过 `release.yml`、`ci.yml` 或打包脚本时**：先推 main，再 `gh workflow run ci.yml --ref main`，等 `mail-server`
   （x86_64、aarch64）和 `android` 两个作业通过再打 tag。这两个作业和发版用的是同一套脚本和步骤。
   - WSL 不可用时：先推 main，再 `gh workflow run ci.yml --ref main`，等这次 CI 通过再打 tag。
   - macOS 本地没法验证，只能靠发布流水线；macOS 失败就按第 4 步处理。
7. 任何一步失败都要修好、提交，再从头跑一遍检查，全部通过才往下走。修复属于发版的一部分，修完可以直接提交。

## 3. 推送并打 tag

```bash
git push origin main
git tag -a vX.Y.Z -F - <<'EOF'
vX.Y.Z：<一句话概括这一版>
- <面向用户的要点 1>
- <面向用户的要点 2>
EOF
git push origin vX.Y.Z
```

用附注 tag（`-a`），这样发版说明和时间会和 tag 一起保存下来；`release.yml` 生成 changelog 时，用 `git describe` 找到上一个 tag 作为起点。

## 4. 盯流水线

- 找到 run：`gh run list --branch vX.Y.Z --json databaseId,workflowName,status,conclusion`
- 用 PowerShell 后台任务等待结果（`run_in_background`），完成后会收到通知：
  ```
  gh run watch <Build & Release 的 id> --exit-status --interval 60
  ```
  CI 的 run 结束后用 `gh run view <id>` 查看结果。不要用 Monitor + `jq` 轮询：本机 Git Bash 里没有 `jq`，脚本会无声失败，一条通知都发不出来。
- 告诉用户流水线已经在跑、大概要多久：Windows 约 12 分钟，macOS x64 约 16 分钟；Android 要编三个 ABI 的 Rust 和 Gradle，可能是最慢的一项。

## 5. 流水线失败时

**先找到第一个失败的任务**：`gh run view <id>`。
- 如果 `package-release` 报 `Artifact not found`，一般是同平台的 `build-desktop` 先失败了，连带它也失败，应该看 build 的日志。
- 取日志：`gh run view <id> --job <job-id> --log-failed`。日志带 ANSI 颜色码（流水线设置了 `CARGO_TERM_COLOR=always`），先用 `-replace "`e\[[0-9;]*m", ''` 去掉，再搜以 `error` 开头的行。

**判断失败原因**：
- **代码问题**（编译、clippy、测试失败）：
  - Linux 的问题用 `ci-linux.sh` 在本地复现，修好提交，推送到 main；
  - macOS 的问题只能读日志分析，修完靠下一次流水线验证。
- **偶发的基础设施问题**（下载超时、runner 排队、`hdiutil` 偶发失败、Gradle 被 Maven Central 限流 429 等）：用 `gh run rerun <id> --failed` 重跑失败的任务，tag 不用动。
- **`sign-android` 报没有配置 Secrets 或证书不是正式证书**：检查环境 `android-release` 的两个 secret 和放行规则，配好后 `gh run rerun <id> --failed`。

**代码修好之后怎么重发**：
- **release 还是草稿（从没正式发布过）**：先问用户。同意后按顺序执行：
  1. `gh release delete vX.Y.Z --yes` 删掉草稿；
  2. `git push origin --delete vX.Y.Z` 删掉远端 tag；
  3. `git tag -d vX.Y.Z` 删掉本地 tag；
  4. 在修复后的提交上重打同名 tag 并推送。

  草稿对外不可见，所以挪 tag 不会影响任何人。
- **已经正式发布**：不要挪 tag，因为用户可能已经下载，应用内更新也可能已经看到这个版本。升一个 patch 版本，重新走一遍流程。
- **已经发布、代码没问题、只缺个别平台的产物**：补建那几个平台即可，`SHA256SUMS.txt` 会重算，发布状态不变。
  ```
  gh workflow run release.yml -f tag=vX.Y.Z -f platforms=<windows|macos-arm64|macos-x64|linux|mail-server|android>
  ```

## 6. 发版之后

1. **确认已发布**：`gh release view vX.Y.Z --json isDraft,isPrerelease,url,assets`，`isDraft` 应为 false，并且 12 个文件齐全：
   - 桌面端：`_x64-setup.exe`、`_x64-pdb.zip`、`_aarch64.dmg`、`_x64.dmg`、`_amd64.deb`、`_amd64.tar.gz`；
   - mail-server：`mail-server_X.Y.Z_linux-x86_64.tar.gz`、`mail-server_X.Y.Z_linux-aarch64.tar.gz`；
   - Android：`_android-arm64-v8a.apk`、`_android-armeabi-v7a.apk`、`_android-x86_64.apk`；
   - `SHA256SUMS.txt`。
2. **重写 release notes**（用户的长期要求，每次发版都要做）。流水线自动生成的说明不能直接用：
   - 它是用 `git log --pretty="- %s"` 列出的提交；本仓库的提交信息在标题和列表之间没有空行，`%s` 会把整条提交压成一行长句；
   - 里面还混着 E2E、clippy、快照测试、常量名这些内部细节。

   按下面的模板重写，写到 `.scratch/release-notes-vX.Y.Z.md`，用 `gh release edit vX.Y.Z --notes-file <文件>` 更新。只改说明，不动 tag、标题和产物。
3. **更新 ai-memory**：在项目概览页（`concepts/mini-mail-overview.md`）的「进度」一节追加这次的版本、提交、run id，以及遇到的问题和修复。
4. **向用户汇报**：release 地址、各平台文件、这次遇到的问题，以及新的 release notes 全文，请用户过目。

## release notes 写法

用中文、从用户的角度写。用户关心的是「能做什么新的事、什么体验变好了、什么问题不会再出现」，不关心实现细节：

- 把同一功能的多次提交合并成一条，每条一句话；
- 纯内部的改动不写：测试、CI、重构、只影响开发环境的调整、E2E 工具；
- 首个版本没有可以对比的上一版，就按功能模块介绍整体能力；
- 某个分组没有内容就整组删掉；
- 平台、安装方式有变化时，加「平台与安装」分组；有已知问题时，加「已知问题」分组。

```markdown
## 新功能
- <一句话，用户能感知的变化>

## 改进
- <...>

## 问题修复
- <...>

## 下载

| 平台 | 文件 |
|---|---|
| Windows（64 位） | `Mini-Mail_X.Y.Z_x64-setup.exe` |
| macOS（Apple 芯片） | `Mini-Mail_X.Y.Z_aarch64.dmg` |
| macOS（Intel） | `Mini-Mail_X.Y.Z_x64.dmg` |
| Linux（Debian / Ubuntu） | `Mini-Mail_X.Y.Z_amd64.deb` |
| Linux（其他发行版） | `Mini-Mail_X.Y.Z_amd64.tar.gz` |
| Android（绝大多数手机） | `Mini-Mail_X.Y.Z_android-arm64-v8a.apk` |
| Android（较老的 32 位手机） | `Mini-Mail_X.Y.Z_android-armeabi-v7a.apk` |
| Android（模拟器） | `Mini-Mail_X.Y.Z_android-x86_64.apk` |
| 邮件中转服务（Linux x86_64） | `mail-server_X.Y.Z_linux-x86_64.tar.gz` |
| 邮件中转服务（Linux ARM） | `mail-server_X.Y.Z_linux-aarch64.tar.gz` |

`Mini-Mail_X.Y.Z_x64-pdb.zip` 是 Windows 调试符号，普通用户不需要下载；`SHA256SUMS.txt` 可以用来校验下载的文件是否完整。
mail-server 的部署方法见压缩包里的 README.md（即仓库的 `deploy/README.md`）。
```

## 踩过的坑

- **Linux 上 fontconfig 编译失败**：cpui-render 通过 `fontconfig/dlopen` 把 `yeslogic-fontconfig-sys/dlopen` 合并打开了，fontique 也必须打开自己的 `fontconfig-dlopen`，否则 Linux 编译时找不到 `Fc*` 符号。这个设置在 `crates/mini-mail/Cargo.toml` 里针对 Linux 目标的依赖段，升级 cpui 或 parley 后要确认它还在、版本还匹配。
- **只在 Windows 上用到的函数**：在 Linux 上会报 dead_code，CI 的 clippy 带 `-D warnings` 会直接失败。给它加 `#[cfg(any(windows, test))]`。
- **依赖字体的像素测试**：各平台的字体和行高不一样，取样点要避开文字。
- **经 `wsl.exe` 传命令行**：部分 `$VAR` 会被展开成空值，所以 Linux 检查一律用 `ci-linux.sh` 脚本文件来跑。在 Git Bash 里执行时还要先 `export MSYS_NO_PATHCONV=1`，否则 `/mnt/d/...` 会被改写成 Windows 路径，脚本根本没跑（管道后面的 `tail` 照样返回 0，容易误以为通过）。
- **Android 构建被 Maven Central 限流（HTTP 429）**：v0.4.0 首次发版时 `build-android` 因此失败（`build_release.py` 重试 3 次仍是 429），`gh run rerun <id> --failed` 后一次通过，签名与转正跟着重跑。如果以后经常遇到，可以照 mini-todo 给 Gradle 加只读依赖缓存。
- **cargokit 是原样取自上游的代码**：`.gitattributes` 对 `mobile/rust_builder/cargokit/**` 关了空白检查，同步上游时不要去改它的文件。
