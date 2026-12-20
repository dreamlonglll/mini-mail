# 邮件中转服务（mail-server）与手机端设计

> 状态：草案（2026-12-19）。已定：手机端用 Flutter 做 Android 版；手机和桌面都支持「直连」与「经服务器」两种账户混用，且都能同时连接多台 mail-server。

## 1. 背景与目标

国内网络下手机不会一直挂 VPN，直连 Gmail 收不到信。

目标：

1. 新增常驻服务 **mail-server**，部署在能直连 Gmail 的机器上（例如境外 VPS），7×24 收信，对客户端提供接口。
2. 桌面端和手机端的每个账户可以选两种来源，同一个客户端里可以混用：
   - **直连**：客户端自己连 IMAP / SMTP（现有方式；QQ、163 等国内邮箱走这条）；
   - **经服务器**：通过某台 mail-server 收发。
3. 一个客户端可以同时连接多台 mail-server。

第一期不做：

- 多用户：一台 mail-server 只服务一个人；
- 经服务器账户的日历同步、草稿跨设备同步；
- iOS。

## 2. 总体架构

```
                 ┌────────────── 境外 VPS ──────────────┐
   Gmail ◀─IMAP/SMTP─▶ mail-server A（mail-core + HTTP 接口）
                 └──────────────────────────────────────┘
                                  ▲  HTTPS（长轮询 + JSON / RFC822）
             ┌────────────────────┴────────────────────┐
      桌面端 mini-mail                           手机端（Flutter + mobile/rust）
      ├ Gmail：经服务器 A                         ├ Gmail：经服务器 A
      ├ QQ 邮箱：直连 ──IMAP/SMTP──▶ QQ           ├ QQ 邮箱：直连 ──IMAP/SMTP──▶ QQ
      └ 公司邮箱：经服务器 B                       └ 公司邮箱：经服务器 B
```

三个产品共用 `mail-core`：

| 产品 | 位置 | 说明 |
|---|---|---|
| 桌面端 | `crates/mini-mail` | 现有 CPUI 程序 |
| mail-server | `crates/mail-server`（新） | 无界面常驻服务，Linux / Docker |
| 手机端 | `mobile/`（新，Flutter）+ 桥接 crate `mobile/rust`（`mini_mail_mobile`） | Android；Rust 内核经 flutter_rust_bridge 给 Flutter 调用 |

依赖方向：`mini-mail`、`mail-server`、`mini_mail_mobile` → `mail-core`。`mail-core` 仍然不依赖任何界面库和 HTTP 服务框架。

桥接 crate 参照 mini-todo 手机端的做法，是独立的 Cargo 工程（自带 `Cargo.lock`、空 `[workspace]`），不进桌面端工作区，桌面端 CI 不用编 flutter_rust_bridge。

## 3. 关键设计决定

| 主题 | 决定 | 原因 |
|---|---|---|
| 客户端数据流 | 界面只读本地 SQLite；写操作先改本地库再排进 `pending_ops`；网络访问全部在同步引擎里 | 桌面端现状就是这样，经服务器的账户只需在同步引擎里换后端，界面几乎不改 |
| 后端分派 | 直连账户走现有 `account_worker`（IMAP）；经服务器的账户交给所属服务器的 `server_worker` | 每台服务器只占一条长轮询，手机省电、省流量 |
| 邮件标识 | 接口用 IMAP 原生标识：账户 + 文件夹路径 + UIDVALIDITY + UID | 客户端写本地库时与直连同构，`messages` 表结构不改 |
| 正文传输 | 第一期返回原始 RFC822（gzip），客户端用 `mime.rs` 解析 | 解析、Bcc 提取、发件人认证预警、内嵌资源都复用现有代码，直连与经服务器行为一致 |
| 变更通知 | 长轮询 `GET /v1/changes?since=N&wait=55` | 桌面端现有 `http_client.rs` 直接可用；移动网络断续也稳；不引入 WebSocket |
| 变更日志 | 服务器的 `mail.db` 上用 SQLite 触发器记录 `folders` / `messages` 的增删改，seq 单调递增 | 不管哪条代码路径改了数据，都不会漏记 |
| 同一邮箱 | 一台客户端上同一邮箱只能有一个来源（保留 `accounts.email` 的 UNIQUE 约束） | 避免列表和通知重复 |
| 安全 | 必须 HTTPS；配对码换设备令牌，服务器只存令牌哈希；令牌分权限、可吊销 | 服务器上存着邮箱凭据和全部邮件 |
| 账户上服务器 | 在桌面端完成授权，再把账户连同凭据推送或导入到服务器 | 服务器没有浏览器；`Credential::OAuth2` 已带 `client_id` / `client_secret`，换机器也能刷新令牌 |

## 4. 数据模型

### 4.1 客户端（桌面、手机共用，mail-core schema v14）

新表 `mail_servers`：

```sql
CREATE TABLE mail_servers (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    name          TEXT    NOT NULL,
    base_url      TEXT    NOT NULL UNIQUE,  -- https://host:port
    tls_pin       TEXT,                     -- 自签名证书的 SHA-256 指纹；NULL 表示按公共 CA 校验
    device_id     TEXT    NOT NULL,         -- 服务器分配的设备 id
    server_epoch  TEXT    NOT NULL,         -- 服务器安装时生成的随机 id，变化即全量重同步
    change_cursor INTEGER NOT NULL DEFAULT 0,
    sort_order    INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL
);
```

`accounts` 新增列：

- `source TEXT NOT NULL DEFAULT 'direct'`：`'direct'` 或 `'relay'`；
- `server_id INTEGER REFERENCES mail_servers(id) ON DELETE CASCADE`；
- `remote_account_id INTEGER`：服务器上的账户 id。

经服务器的账户，`imap_*` / `smtp_*` 列只填服务器返回的展示值，不用于连接。

`Account` 模型新增 `source: AccountSource`（`Direct` / `Relay { server_id, remote_account_id }`），serde 默认 `Direct`，旧数据和旧导出文件都兼容。serde 用外部标签：`"Direct"`、`{"Relay": {"server_id": .., "remote_account_id": ..}}`。`MailServerId` 与 `AccountId` 一样是 `i64` 的类型别名。

本地乐观更新产生的占位行（临时 UID 从 `LOCAL_UID_BASE` 起、`uidvalidity` 为 NULL）不进变更日志，也不会下发给客户端，避免与客户端自己的占位 UID 冲突。

vault 新增服务器设备令牌条目，与现有的 CalDAV 密码一样按 id 单独存放。经服务器的账户在客户端 vault 里没有邮箱凭据。

### 4.2 服务器专用

**变更日志**放在服务器的 `mail.db`，由新增的 `Store::enable_change_log()` 按需创建。桌面端和手机端不调用，所以没有这部分开销。

```sql
CREATE TABLE change_log (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id  INTEGER NOT NULL,
    entity      TEXT    NOT NULL,  -- 'folder' | 'message'
    op          TEXT    NOT NULL,  -- 'upsert' | 'delete'
    folder_path TEXT,
    uidvalidity INTEGER,
    uid         INTEGER,
    at          INTEGER NOT NULL
);
```

- 触发器挂在 `folders`、`messages` 的 INSERT / UPDATE / DELETE 上。删除时在触发器里存下定位信息，因为行删掉后就查不到了。
- 保留最近 30 天或最近 N 条。客户端的 `since` 早于保留下限时，接口返回 `reset`。

**服务器自身的数据**放在单独的 `server.db`，与邮件数据分开：

- `devices(id, name, platform, token_hash, scopes, allowed_accounts_json, created_at, last_seen_at, revoked_at)`
- `pairing_codes(code_hash, scopes, allowed_accounts_json, expires_at)`
- `idempotency(key, device_id, response_json, created_at)`：发信与写操作去重，保留 7 天
- `meta(server_epoch, …)`

## 5. 服务器接口（v1）

通用约定：

- 全部走 HTTPS；除配对外都带 `Authorization: Bearer <设备令牌>`。
- JSON 用 UTF-8；原始邮件用 `message/rfc822`，支持 gzip。
- 邮件定位统一为 `{account, folder, uidvalidity, uid}`，`folder` 是 IMAP 路径原文。
- 错误格式 `{"error": {"code": "...", "message": "..."}}`。返回 401 表示令牌无效或已吊销，客户端提示重新配对。

| 方法与路径 | 权限 | 作用 |
|---|---|---|
| `POST /v1/pair` | 配对码 | `{code, device_name, platform}` → `{device_id, token, server_epoch, server_name}` |
| `GET /v1/info` | read | 服务器名称、版本、epoch、接口版本 |
| `GET /v1/accounts` | read | 该设备可见的账户：id、邮箱、显示名、签名、同步状态 |
| `GET /v1/changes?since=N&wait=55&limit=500` | read | 变更流，见第 6 节 |
| `POST /v1/messages/raw` | read | 下载原始邮件；服务器没缓存时现场从 IMAP 拉取 |
| `POST /v1/folders/older` | read | `{account, folder, before_uid?, limit}`：回填更早的信头；不带 `before_uid` 时取最新的一页 |
| `POST /v1/search` | read | `{account, folder, query}`：服务器端搜索，返回命中的信头 |
| `GET /v1/proxy/image?url=…` | read | 远程图片代理：只允许 http/https 和图片类型，限制大小，拒绝内网地址 |
| `POST /v1/ops` | write | 批量写操作，每条带 `op_id`（幂等）：`set_seen`、`set_flagged`、`set_answered`、`move`、`delete`、`mark_folder_all_seen`、`create_folder`、`rename_folder`、`delete_folder` |
| `POST /v1/send` | send | 带 `Idempotency-Key` 头；请求体 `{account, envelope_from, recipients[], raw}`；服务器走 SMTP 发送，并按服务商规则追加到「已发送」 |
| `POST /v1/admin/accounts` | admin | 导入账户（配置 + 凭据），格式与「账号导入导出」共用 |
| `DELETE /v1/admin/accounts/{id}` | admin | 移除账户 |
| `GET /v1/admin/devices`、`DELETE /v1/admin/devices/{id}` | admin | 设备列表、吊销设备 |

## 6. 同步协议

### 6.1 变更流

```json
{
  "epoch": "8f3c…",
  "next": 1532,
  "reset": false,
  "folders": [
    {"op": "upsert", "account": 1, "path": "INBOX", "role": "inbox", "uidvalidity": 3, "unread": 5, "total": 120}
  ],
  "messages": [
    {"op": "upsert", "account": 1, "folder": "INBOX", "uidvalidity": 3, "uid": 881, "subject": "…", "seen": false},
    {"op": "delete", "account": 1, "folder": "INBOX", "uidvalidity": 3, "uid": 870}
  ],
  "events": [
    {"kind": "operation_failed", "account": 1, "op_id": "…", "message": "…"}
  ]
}
```

- 同一对象的多次变更合并为最新状态。信头快照的字段与 `MessageSummary` 一一对应。
- 有变更就立即返回；没有就挂住，最多 `wait` 秒后返回空列表。
- `epoch` 与本地记录不一致，或 `reset = true` 时，客户端对这台服务器的账户全量重同步：重新拉文件夹列表和各文件夹最近的信头；本地已下载的正文按标识保留。
- 新邮件提醒：变更流里新出现的收件箱未读邮件，由客户端转成 `SyncEvent::NewMail`，与直连账户走同一套提醒逻辑。

### 6.2 首次同步

添加经服务器的账户后，按以下顺序同步：

1. 拉 `/v1/accounts`；
2. 记下当前游标 `next`；
3. 用 `/v1/folders/older` 拉各文件夹最近的信头；
4. 之后只靠变更流。

先记游标再拉快照，这期间发生的变更会重复下发一次，按标识覆盖即可。

### 6.3 写操作

- 客户端照旧：改本地库，排进 `pending_ops`，由 `server_worker` 批量提交到 `POST /v1/ops`。`op_id` 由设备 id 和 `pending_ops` 的行 id 组成，重试不会重复执行。
- 服务器收到后改自己的本地库，排进自己的 `pending_ops`，再由服务器的同步引擎回写 IMAP。
- IMAP 回写失败时，服务器回滚，并通过变更流带回正确状态和 `operation_failed` 事件；客户端沿用现有的 `OperationFailed` 提示。
- 移动邮件后，目标文件夹的 UID 会变。客户端本地的乐观占位行，与服务器下发的真实行对齐，复用直连模式现有的占位行升级逻辑。

### 6.4 发信

- 客户端用 `build_mime_message` 生成 MIME，与直连一致。撤回发送（Undo Send）的延迟仍在本地。
- 到点后调用 `POST /v1/send`。网络失败时用同一个 `Idempotency-Key` 重试，服务器保证只发一次。
- 「已发送」由服务器追加（复用 `provider_auto_saves_sent` 的判断），客户端不再排 `AppendSent`。
- 本机发信记录的密送（`record_sent_message`）照旧写在客户端。

## 7. TLS 与配对

两种部署方式都支持：

1. **有域名**：用 Caddy 或 Nginx 反向代理并自动申请证书，客户端按公共 CA 正常校验。
2. **只有 IP**：mail-server 首次启动时生成自签名证书，客户端固定证书指纹。需要在 `tls.rs` 里新增指纹校验器。

配对流程：

1. 在服务器上执行：

   ```
   mail-server pair --name 我的手机 --scopes read,write,send [--accounts 1,2]
   ```

   命令输出一次性配对码（12 位 Crockford Base32，显示为 `XXXX-XXXX-XXXX`，默认 10 分钟有效）和配对链接 `minimail://pair?url=https://1.2.3.4:8443&code=XXXX-XXXX-XXXX&pin=sha256:…`，同时在终端打印二维码。
2. 手机扫码，或在桌面端粘贴链接。客户端调用 `POST /v1/pair` 拿到设备令牌，存入 vault。
3. 配对码和令牌校验失败都要限流；服务器只保存令牌的哈希。

## 8. mail-server（`crates/mail-server`）

- **组成**：mail-core 的 `SyncEngine`（直连模式，跑服务器上的账户）、HTTP 接口层、管理命令。
- **HTTP 层**：用成熟框架（建议 axum），不扩展 `mcp.rs` 的手写 HTTP，那套只为本机回环设计。
- **同步深度**：首次同步的深度可配置；服务器常驻，可以比桌面端默认的 100 封更多。新邮件到达后预取正文，手机打开就能读。
- **管理命令**：`serve`、`pair`、`devices list|revoke`、`accounts import|list|remove`。
- **数据目录**：`/var/lib/mail-server/{mail.db, server.db, vault.bin, vault.key}`。Linux 下 vault 走现有的 `0600` 密钥文件模式。
- **部署**：单个二进制加 systemd 服务单元，另外提供 Docker 镜像。

## 9. 桌面端改造（`crates/mini-mail`）

| 位置 | 改动 |
|---|---|
| `mail-core/src/sync.rs` | `coordinator` 读取账户与服务器列表：直连账户照旧起 `account_worker`；每台服务器起一个 `server_worker`，负责长轮询、写入本地库、回写 `pending_ops`、按需下载正文、回填、搜索、文件夹管理。`AccountCmd` 按账户来源转发 |
| `mail-core` 新增服务器客户端模块 | 基于 `http_client.rs`（已支持代理和 TLS），加上证书指纹校验 |
| `mini-mail/src/compose.rs` | 两处 `send_mail_blocking_with_auth` 按账户来源分支，经服务器的账户改走 `/v1/send` |
| `mini-mail/src/wizard.rs` | 添加账户时新增「连接邮件服务器」：粘贴配对链接 → 选择要添加的账户 |
| `mini-mail/src/settings.rs` | 账户页新增服务器列表：增删、改名、重新配对；把已有直连账户推送到服务器（admin 权限） |
| `mini-mail/src/reauth.rs` | 经服务器账户的令牌失效时，提示重新配对，不走 OAuth |
| `mini-mail/src/body.rs` | 经服务器账户的远程图片改走 `/v1/proxy/image` |
| 日历、MCP | 不改。日历引擎是独立的；MCP 只读本地库 |

## 10. 手机端（Android，Flutter）

- **mobile/rust**（桥接 crate `mini_mail_mobile`）：在 mail-core 上包一层给 Flutter 用的接口，用 flutter_rust_bridge 生成 Dart 绑定（`lib/src/rust/`），由 cargokit（`mobile/rust_builder/`）在 Gradle 构建时按 ABI 编译。对外提供：
  - 打开数据目录；
  - 账户与服务器管理、配对；
  - 文件夹与邮件分页、正文与附件；
  - 写操作入队、发信、搜索；
  - 同步事件流。
- **mobile/**（Flutter 工程）：只负责界面，所有数据和网络都经过桥接 crate。界面与绑定之间隔一层 `MailRepository`，`flutter test` 用假实现，不需要 Rust 动态库。
- **同步引擎**：直连账户（QQ、163 等）和经服务器的账户共用同一个同步引擎，行为与桌面端一致。
- **正文显示**：用 WebView 显示 HTML，禁用 JS、默认拦截远程图片、外链打开前二次确认，与桌面端约束一致。`mail-html`（Blitz）只用于桌面端。
- **凭据**：第一期 vault 用应用私有目录里的密钥文件；之后改用 Android Keystore 保护主密钥。
- **后台收信**：
  - App 在前台时，同步引擎常驻：直连账户 IDLE，经服务器的账户长轮询；
  - App 在后台时，用 WorkManager 定期唤醒收一次（系统允许的最短周期是 15 分钟），有新邮件就发本地通知；
  - 可选「实时模式」：前台服务常驻，通知栏有常驻图标，代价是耗电；
  - 以后：服务器接入厂商推送，经服务器的账户可以真正实时。

## 11. 分期计划

| 阶段 | 内容 | 完成标准 |
|---|---|---|
| P0 内核准备 | `Account` 来源字段、schema v14、vault 服务器令牌、可选变更日志、同步引擎按来源分派（直连逻辑原样保留）、TLS 指纹校验；验证 mail-core 能编译到 `aarch64-linux-android` | 现有测试全绿，桌面端行为不变 |
| P1 mail-server 只读 | 配对、设备管理、账户导入、变更流、原始邮件、回填、搜索、图片代理、Docker | 集成测试走通 |
| P2 桌面端经服务器（读写） | 「连接邮件服务器」向导、多服务器管理、`server_worker`、`/v1/ops`、`/v1/send`、把已有账户推送到服务器 | 桌面端同时挂 1 个直连账户和 2 台服务器上的账户，收发、标记、移动、删除都正常 |
| P3 手机端 MVP | 桥接 crate + Flutter：账户（直连 + 多服务器）、列表、阅读、写信、发信、搜索、前台同步 + WorkManager | Android 真机上 QQ 直连和 Gmail 经服务器同时可用 |
| P4 增强 | 实时模式 / 厂商推送、大附件懒加载、草稿跨设备、经服务器账户的日历 | — |

服务器的写接口（`/v1/ops`、`/v1/send`）和 P2 一起做：桌面端是第一个客户端，用来验证接口设计。

## 12. 风险与待验证

- **Android 编译**：ring、rusqlite（bundled SQLite）都含 C 代码，需要 NDK 交叉编译。这是 P0 的第一件事。
- **Android 后台限制**：新版 Android 对前台服务的类型和运行时长都有限制，「实时模式」要在真机上验证。
- **服务器安全**：服务器上存着邮箱凭据和全部邮件。必须 HTTPS；只开放一个端口并配合防火墙；接口限流；令牌可以随时吊销。
- **流量**：第一期正文按整封 RFC822 下载，带大附件的邮件在手机流量下偏重，P4 做附件懒加载。
- **变更日志膨胀**：按时间和条数裁剪，游标过期时走 `reset` 全量重同步。
- **与「账号导入导出」的关系**：服务器导入账户和桌面端导出共用同一份格式，两边要一起定。
