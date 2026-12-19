//! 邮件中转服务 v1 接口的请求与响应结构（只依赖 serde，不引入任何 HTTP 框架）。
//!
//! 服务器（`crates/mail-server`）、桌面端和手机端共用这一份定义，接口约定见
//! `docs/mail-server-design.md` 第 5、6 节：
//!
//! - 邮件统一用 [`MessageLocator`]（账户 + 文件夹路径 + UIDVALIDITY + UID）定位，
//!   接口里不出现客户端本地数据库的 id；`account` 一律是**服务器上**的账户 id；
//! - 出错时返回 [`ErrorBody`]：`{"error": {"code": "...", "message": "..."}}`，`code` 取自 [`error_code`]；
//! - 兼容约定：新增字段一律带 `#[serde(default)]`，各端都忽略不认识的字段；
//!   只有不兼容的改动才升 [`API_VERSION`]。
//!
//! 账户导入包 [`AccountBundle`] 同时给服务器导入账户和桌面端「账号导入导出」使用，
//! 用自己的 `format` 字段标版本，与接口版本无关。

use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::{Zeroize, Zeroizing};

use crate::model::{
    Account, AccountId, Address, AuthMethod, Flags, Folder, FolderId, FolderRole, MessageId,
    MessageSummary, ServerConfig,
};
use crate::vault::Credential;

/// 接口版本号，对应路径前缀 `/v1`。
pub const API_VERSION: u32 = 1;

/// 发信接口的幂等键请求头：网络失败重试时带同一个值，服务器保证只发一次。
pub const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";

/// 原始邮件（`POST /v1/messages/raw` 的响应体）的内容类型。
pub const RFC822_CONTENT_TYPE: &str = "message/rfc822";

/// 服务器接口路径。
pub mod endpoint {
    use crate::model::AccountId;

    /// `POST`：配对码换设备令牌（唯一不需要令牌的接口）。
    pub const PAIR: &str = "/v1/pair";
    /// `GET`：服务器信息。
    pub const INFO: &str = "/v1/info";
    /// `GET`：本设备可见的账户。
    pub const ACCOUNTS: &str = "/v1/accounts";
    /// `GET`：变更流（长轮询）。
    pub const CHANGES: &str = "/v1/changes";
    /// `POST`：下载原始邮件。
    pub const MESSAGES_RAW: &str = "/v1/messages/raw";
    /// `POST`：回填更早的信头。
    pub const FOLDERS_OLDER: &str = "/v1/folders/older";
    /// `POST`：服务器端搜索。
    pub const SEARCH: &str = "/v1/search";
    /// `GET`：远程图片代理。
    pub const PROXY_IMAGE: &str = "/v1/proxy/image";
    /// `POST`：批量写操作。
    pub const OPS: &str = "/v1/ops";
    /// `POST`：发信。
    pub const SEND: &str = "/v1/send";
    /// `POST`：导入账户（管理权限）。
    pub const ADMIN_ACCOUNTS: &str = "/v1/admin/accounts";
    /// `GET`：设备列表（管理权限）。
    pub const ADMIN_DEVICES: &str = "/v1/admin/devices";

    /// `DELETE`：移除账户（管理权限）。
    pub fn admin_account(id: AccountId) -> String {
        format!("{ADMIN_ACCOUNTS}/{id}")
    }

    /// `DELETE`：吊销设备（管理权限）。设备 id 只含小写字母和数字，无需转义。
    pub fn admin_device(id: &str) -> String {
        format!("{ADMIN_DEVICES}/{id}")
    }
}

// ---------------------------------------------------------------------------
// 通用：敏感字符串、权限、错误
// ---------------------------------------------------------------------------

/// 敏感字符串：设备令牌、配对码。
///
/// JSON 里就是普通字符串；`Debug` 只输出打码占位，释放时清零内存。
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret {
        Secret(value.into())
    }

    /// 取出明文。只在真正要用时调用（写请求头、计算哈希、存入 vault），不要写进日志。
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Secret {
        Secret(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Secret {
        Secret(value.to_owned())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// 设备令牌的权限。各权限互不包含：`admin` 不自动带 `read`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// 读取：服务器信息、账户、变更流、原始邮件、回填、搜索、图片代理。
    Read,
    /// 写操作：标记、移动、删除、文件夹管理（`POST /v1/ops`）。
    Write,
    /// 发信（`POST /v1/send`）。
    Send,
    /// 管理：导入 / 移除账户，查看 / 吊销设备。
    Admin,
}

impl Scope {
    pub const ALL: [Scope; 4] = [Scope::Read, Scope::Write, Scope::Send, Scope::Admin];

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Write => "write",
            Scope::Send => "send",
            Scope::Admin => "admin",
        }
    }

    /// 解析逗号分隔的权限列表（如 `read,write,send`）：忽略空项，去重并按固定顺序排列。
    pub fn parse_list(list: &str) -> Result<Vec<Scope>, UnknownScope> {
        let mut scopes = list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Scope::from_str)
            .collect::<Result<Vec<_>, _>>()?;
        scopes.sort();
        scopes.dedup();
        Ok(scopes)
    }

    /// 拼成逗号分隔的列表，是 [`Scope::parse_list`] 的逆操作。
    pub fn join_list(scopes: &[Scope]) -> String {
        scopes
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Scope {
    type Err = UnknownScope;

    fn from_str(s: &str) -> Result<Scope, UnknownScope> {
        let s = s.trim();
        Scope::ALL
            .into_iter()
            .find(|scope| scope.as_str().eq_ignore_ascii_case(s))
            .ok_or_else(|| UnknownScope(s.to_owned()))
    }
}

/// 不认识的权限名。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("未知的权限：{0}（可选 read、write、send、admin）")]
pub struct UnknownScope(pub String);

/// 错误响应体：`{"error": {"code": "...", "message": "..."}}`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

impl ErrorBody {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> ErrorBody {
        ErrorBody {
            error: ErrorDetail {
                code: code.into(),
                message: message.into(),
            },
        }
    }
}

/// 一条错误：机器可读的 `code`（见 [`error_code`]）和给人看的中文 `message`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorDetail {
    pub code: String,
    #[serde(default)]
    pub message: String,
}

/// 错误码。客户端按 `code` 分支，不解析 `message`。
pub mod error_code {
    /// 400：请求格式或参数不对。
    pub const BAD_REQUEST: &str = "bad_request";
    /// 401：没带令牌、令牌无效或已吊销。客户端提示重新配对。
    pub const UNAUTHORIZED: &str = "unauthorized";
    /// 401：配对码无效、已用过或已过期。
    pub const INVALID_PAIRING_CODE: &str = "invalid_pairing_code";
    /// 403：令牌缺少该接口要求的权限，或无权访问该账户。
    pub const FORBIDDEN: &str = "forbidden";
    /// 404：路径、账户、文件夹或邮件不存在。
    pub const NOT_FOUND: &str = "not_found";
    /// 405：路径存在但不支持该方法。
    pub const METHOD_NOT_ALLOWED: &str = "method_not_allowed";
    /// 409：与服务器状态冲突（例如同一个幂等键配了不同的请求）。
    pub const CONFLICT: &str = "conflict";
    /// 409：请求里的 UIDVALIDITY 与服务器当前值不一致，客户端应重新同步该文件夹。
    pub const UIDVALIDITY_CHANGED: &str = "uidvalidity_changed";
    /// 413：请求体过大。
    pub const PAYLOAD_TOO_LARGE: &str = "payload_too_large";
    /// 429：失败次数过多，暂时拒绝。响应带 `Retry-After`。
    pub const RATE_LIMITED: &str = "rate_limited";
    /// 502：服务器连邮箱服务商（IMAP / SMTP）失败。
    pub const UPSTREAM_FAILED: &str = "upstream_failed";
    /// 501：服务器还没实现该接口。
    pub const NOT_IMPLEMENTED: &str = "not_implemented";
    /// 500：服务器内部错误。
    pub const INTERNAL: &str = "internal";
}

// ---------------------------------------------------------------------------
// 配对、服务器信息、设备
// ---------------------------------------------------------------------------

/// `POST /v1/pair` 请求。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    /// 一次性配对码（`XXXX-XXXX`，大小写与连字符不敏感）。
    pub code: Secret,
    /// 客户端自报的设备名。服务器优先使用 `mail-server pair --name` 指定的名字。
    #[serde(default)]
    pub device_name: String,
    /// 客户端平台：`windows`、`macos`、`linux`、`android` 等。
    #[serde(default)]
    pub platform: String,
}

/// `POST /v1/pair` 响应。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairResponse {
    /// 服务器分配的设备 id（小写字母和数字）。
    pub device_id: String,
    /// 设备令牌：之后每个请求都带 `Authorization: Bearer <token>`。服务器只保存它的哈希。
    pub token: Secret,
    /// 服务器安装时生成的随机 id，变化即全量重同步。
    pub server_epoch: String,
    pub server_name: String,
    /// 这台设备获得的权限。
    #[serde(default)]
    pub scopes: Vec<Scope>,
    /// 这台设备可见的账户；`None` 表示全部账户。
    #[serde(default)]
    pub allowed_accounts: Option<Vec<AccountId>>,
    #[serde(default = "default_api_version")]
    pub api_version: u32,
}

fn default_api_version() -> u32 {
    API_VERSION
}

/// `GET /v1/info` 响应。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub server_name: String,
    /// mail-server 程序版本，如 `0.3.1`。
    pub server_version: String,
    pub server_epoch: String,
    pub api_version: u32,
    /// 发起请求的设备 id。
    #[serde(default)]
    pub device_id: String,
    /// 发起请求的设备拥有的权限，客户端据此决定显示哪些功能。
    #[serde(default)]
    pub scopes: Vec<Scope>,
    /// 发起请求的设备可见的账户；`None` 表示全部账户。
    #[serde(default)]
    pub allowed_accounts: Option<Vec<AccountId>>,
}

/// 一台已配对的设备（`GET /v1/admin/devices`、`mail-server devices list`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub platform: String,
    pub scopes: Vec<Scope>,
    /// 可见的账户；`None` 表示全部账户。
    #[serde(default)]
    pub allowed_accounts: Option<Vec<AccountId>>,
    /// Unix 秒（UTC）。
    pub created_at: i64,
    #[serde(default)]
    pub last_seen_at: Option<i64>,
    /// 吊销时间；有值即令牌已失效。
    #[serde(default)]
    pub revoked_at: Option<i64>,
}

impl DeviceInfo {
    pub fn has_scope(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }

    /// 能否访问服务器上的某个账户。
    pub fn can_access_account(&self, account: AccountId) -> bool {
        self.allowed_accounts
            .as_ref()
            .is_none_or(|ids| ids.contains(&account))
    }
}

/// `GET /v1/admin/devices` 响应。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeviceList {
    pub devices: Vec<DeviceInfo>,
}

// ---------------------------------------------------------------------------
// 账户
// ---------------------------------------------------------------------------

/// 服务器上某个账户的同步状态（对应 `sync::AccountSyncState`）。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AccountSyncStatus {
    #[default]
    Idle,
    Syncing {
        #[serde(default)]
        message: String,
    },
    /// 收件箱已进入 IDLE 实时监听。
    Listening,
    /// 服务器上的邮箱授权失效，需要在桌面端重新授权后重新推送账户。
    AuthFailed {
        #[serde(default)]
        message: String,
    },
    Error {
        #[serde(default)]
        message: String,
    },
}

/// 一个经服务器收发的账户（`GET /v1/accounts`）。
///
/// `imap` / `smtp` / `login` 只用于客户端展示，客户端不会拿它们去直连。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// 服务器上的账户 id（客户端存为 `remote_account_id`）。
    pub id: AccountId,
    pub email: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub signature: String,
    #[serde(default)]
    pub login: String,
    pub imap: ServerConfig,
    pub smtp: ServerConfig,
    #[serde(default)]
    pub auth: AuthMethod,
    #[serde(default)]
    pub sync: AccountSyncStatus,
}

impl AccountInfo {
    /// 由服务器本地库里的账户生成（不含任何凭据）。
    pub fn from_account(account: &Account, sync: AccountSyncStatus) -> AccountInfo {
        AccountInfo {
            id: account.id,
            email: account.email.clone(),
            display_name: account.display_name.clone(),
            signature: account.signature.clone(),
            login: account.login.clone(),
            imap: account.imap.clone(),
            smtp: account.smtp.clone(),
            auth: account.auth,
            sync,
        }
    }
}

/// `GET /v1/accounts` 响应。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AccountList {
    pub accounts: Vec<AccountInfo>,
}

/// `POST /v1/admin/accounts` 响应：导入包里每个账户一条，顺序与导入包一致。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AccountImportResponse {
    pub imported: Vec<ImportedAccount>,
}

/// 导入结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedAccount {
    pub account: AccountInfo,
    /// 服务器上已有同一邮箱，本次更新了它的配置和凭据。
    #[serde(default)]
    pub replaced: bool,
}

// ---------------------------------------------------------------------------
// 变更流
// ---------------------------------------------------------------------------

/// 长轮询最多挂住的秒数（反向代理的读超时通常是 60 秒）。
pub const MAX_CHANGES_WAIT_SECS: u32 = 60;
/// 每批变更的默认条数上限。
pub const DEFAULT_CHANGES_LIMIT: u32 = 500;
/// 每批变更的最大条数上限。
pub const MAX_CHANGES_LIMIT: u32 = 2000;

/// `GET /v1/changes?since=N&wait=55&limit=500` 的查询参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesQuery {
    /// 上一批的 `next`；首次同步传 0。
    #[serde(default)]
    pub since: i64,
    /// 没有变更时最多挂住的秒数；0 表示立即返回。
    #[serde(default)]
    pub wait: u32,
    #[serde(default = "default_changes_limit")]
    pub limit: u32,
}

fn default_changes_limit() -> u32 {
    DEFAULT_CHANGES_LIMIT
}

impl Default for ChangesQuery {
    fn default() -> ChangesQuery {
        ChangesQuery {
            since: 0,
            wait: 0,
            limit: DEFAULT_CHANGES_LIMIT,
        }
    }
}

impl ChangesQuery {
    /// 截到 [`MAX_CHANGES_WAIT_SECS`] 以内的等待秒数。
    pub fn effective_wait(&self) -> u32 {
        self.wait.min(MAX_CHANGES_WAIT_SECS)
    }

    /// 截到 `1..=MAX_CHANGES_LIMIT` 的条数上限。
    pub fn effective_limit(&self) -> u32 {
        self.limit.clamp(1, MAX_CHANGES_LIMIT)
    }
}

/// `GET /v1/changes` 响应：一批变更（设计文档 6.1）。
///
/// - 同一对象的多次变更已合并为最新状态；
/// - `reset = true`（或 `epoch` 与本地记录不一致）时，客户端对这台服务器的账户全量重同步。
///   此时 `folders` 带全部可见文件夹的完整快照，`next` 是当前日志头，客户端从这里继续；
/// - `has_more = true` 表示还有变更没装下（超过 `limit`），客户端应立即用 `next` 再拉一次。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeBatch {
    pub epoch: String,
    /// 下一次请求的 `since`。
    pub next: i64,
    #[serde(default)]
    pub reset: bool,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub folders: Vec<FolderChange>,
    #[serde(default)]
    pub messages: Vec<MessageChange>,
    #[serde(default)]
    pub events: Vec<ServerEvent>,
}

impl ChangeBatch {
    /// 没有任何变更的一批（长轮询超时时返回）。
    pub fn empty(epoch: impl Into<String>, next: i64) -> ChangeBatch {
        ChangeBatch {
            epoch: epoch.into(),
            next,
            reset: false,
            has_more: false,
            folders: Vec::new(),
            messages: Vec::new(),
            events: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.reset && self.folders.is_empty() && self.messages.is_empty() && self.events.is_empty()
    }
}

/// 文件夹变更，按 `op` 区分。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FolderChange {
    Upsert(FolderSnapshot),
    Delete(FolderLocator),
}

/// 定位一个文件夹：账户 + IMAP 路径原文。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FolderLocator {
    pub account: AccountId,
    pub path: String,
}

/// 文件夹快照，字段与 [`Folder`] 对应（不含本地 id），另带 UIDVALIDITY。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSnapshot {
    pub account: AccountId,
    /// IMAP 路径原文（已从 modified UTF-7 解码）。
    pub path: String,
    #[serde(default)]
    pub delimiter: Option<char>,
    /// 线上用小写蛇形（`inbox`、`sent`……）；不认识的取值按 [`FolderRole::Other`] 处理。
    #[serde(default, with = "folder_role_serde")]
    pub role: FolderRole,
    #[serde(default = "default_true")]
    pub selectable: bool,
    #[serde(default)]
    pub uidvalidity: Option<u32>,
    #[serde(default)]
    pub unread: u32,
    #[serde(default)]
    pub total: u32,
}

fn default_true() -> bool {
    true
}

impl FolderSnapshot {
    /// 由服务器本地库里的文件夹生成快照。
    pub fn from_folder(folder: &Folder, uidvalidity: Option<u32>) -> FolderSnapshot {
        let Folder {
            id: _,
            account_id,
            path,
            delimiter,
            role,
            selectable,
            unread,
            total,
        } = folder;
        FolderSnapshot {
            account: *account_id,
            path: path.clone(),
            delimiter: *delimiter,
            role: *role,
            selectable: *selectable,
            uidvalidity,
            unread: *unread,
            total: *total,
        }
    }

    /// 转成客户端本地的文件夹；`id`、`account_id` 用客户端本地库的值。
    pub fn to_folder(&self, id: FolderId, account_id: AccountId) -> Folder {
        Folder {
            id,
            account_id,
            path: self.path.clone(),
            delimiter: self.delimiter,
            role: self.role,
            selectable: self.selectable,
            unread: self.unread,
            total: self.total,
        }
    }

    pub fn locator(&self) -> FolderLocator {
        FolderLocator {
            account: self.account,
            path: self.path.clone(),
        }
    }
}

/// 邮件变更，按 `op` 区分。
///
/// 一批变更里绝大多数是 `Upsert`，给它装箱只会让每条都多一次堆分配，所以不装箱。
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MessageChange {
    Upsert(MessageSnapshot),
    Delete(MessageLocator),
}

/// 定位一封邮件：账户 + 文件夹路径 + UIDVALIDITY + UID。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MessageLocator {
    pub account: AccountId,
    /// IMAP 路径原文。
    pub folder: String,
    pub uidvalidity: u32,
    pub uid: u32,
}

/// 信头快照，字段与 [`MessageSummary`] 一一对应：本地 id 换成 [`MessageLocator`] 的四个字段，
/// `flags` 展开成 `seen` / `flagged` / `answered` / `draft` 四个字段。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSnapshot {
    pub account: AccountId,
    pub folder: String,
    pub uidvalidity: u32,
    pub uid: u32,
    /// RFC 5322 Message-ID（不含尖括号）。
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub from: Option<Address>,
    #[serde(default)]
    pub reply_to: Vec<Address>,
    #[serde(default)]
    pub to: Vec<Address>,
    #[serde(default)]
    pub cc: Vec<Address>,
    /// 发信时间，Unix 秒（UTC）。
    #[serde(default)]
    pub date: i64,
    /// 正文开头的纯文本预览；服务器还没下载正文时为空。
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub seen: bool,
    #[serde(default)]
    pub flagged: bool,
    #[serde(default)]
    pub answered: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub has_attachments: bool,
    /// RFC822.SIZE，字节。
    #[serde(default)]
    pub size: u32,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Option<String>,
    #[serde(default)]
    pub sender_auth_aligned: bool,
    #[serde(default)]
    pub sender_auth_failed: bool,
}

impl MessageSnapshot {
    /// 由服务器本地库里的信头生成快照；`folder` 是它所在文件夹的 IMAP 路径。
    pub fn from_summary(summary: &MessageSummary, folder: &str, uidvalidity: u32) -> Self {
        // 解构全部字段：MessageSummary 加字段时这里编译不过，提醒同步更新快照。
        let MessageSummary {
            id: _,
            account_id,
            folder_id: _,
            uid,
            message_id,
            subject,
            from,
            reply_to,
            to,
            cc,
            date,
            preview,
            flags,
            has_attachments,
            size,
            in_reply_to,
            references,
            sender_auth_aligned,
            sender_auth_failed,
        } = summary;
        MessageSnapshot {
            account: *account_id,
            folder: folder.to_owned(),
            uidvalidity,
            uid: *uid,
            message_id: message_id.clone(),
            subject: subject.clone(),
            from: from.clone(),
            reply_to: reply_to.clone(),
            to: to.clone(),
            cc: cc.clone(),
            date: *date,
            preview: preview.clone(),
            seen: flags.seen,
            flagged: flags.flagged,
            answered: flags.answered,
            draft: flags.draft,
            has_attachments: *has_attachments,
            size: *size,
            in_reply_to: in_reply_to.clone(),
            references: references.clone(),
            sender_auth_aligned: *sender_auth_aligned,
            sender_auth_failed: *sender_auth_failed,
        }
    }

    /// 转成客户端本地的信头；三个 id 用客户端本地库的值。
    pub fn to_summary(
        &self,
        id: MessageId,
        account_id: AccountId,
        folder_id: FolderId,
    ) -> MessageSummary {
        MessageSummary {
            id,
            account_id,
            folder_id,
            uid: self.uid,
            message_id: self.message_id.clone(),
            subject: self.subject.clone(),
            from: self.from.clone(),
            reply_to: self.reply_to.clone(),
            to: self.to.clone(),
            cc: self.cc.clone(),
            date: self.date,
            preview: self.preview.clone(),
            flags: self.flags(),
            has_attachments: self.has_attachments,
            size: self.size,
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            sender_auth_aligned: self.sender_auth_aligned,
            sender_auth_failed: self.sender_auth_failed,
        }
    }

    pub fn locator(&self) -> MessageLocator {
        MessageLocator {
            account: self.account,
            folder: self.folder.clone(),
            uidvalidity: self.uidvalidity,
            uid: self.uid,
        }
    }

    pub fn flags(&self) -> Flags {
        Flags {
            seen: self.seen,
            flagged: self.flagged,
            answered: self.answered,
            draft: self.draft,
        }
    }
}

/// 变更流里的事件，按 `kind` 区分。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServerEvent {
    /// 服务器回写 IMAP 失败，已回滚；正确状态随同一批变更下发。客户端沿用 `OperationFailed` 提示。
    OperationFailed {
        account: AccountId,
        /// 对应 [`OpItem::op_id`]；服务器自身发起的操作没有。
        #[serde(default)]
        op_id: Option<String>,
        #[serde(default)]
        folder: Option<String>,
        message: String,
    },
    /// 服务器上某个账户的同步状态变了（例如授权失效）。
    AccountState {
        account: AccountId,
        state: AccountSyncStatus,
    },
    /// 新版本服务器发来的、当前客户端不认识的事件，忽略即可。
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// 读接口：原始邮件、回填、搜索、图片代理
// ---------------------------------------------------------------------------

/// `POST /v1/messages/raw` 请求，请求体就是一个 [`MessageLocator`]。
///
/// 响应体是原始 RFC822（`message/rfc822`，支持 gzip）。服务器没缓存时现场从 IMAP 拉取。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawMessageRequest {
    #[serde(flatten)]
    pub message: MessageLocator,
}

/// 回填每页的默认封数。
pub const DEFAULT_OLDER_LIMIT: u32 = 50;
/// 回填每页的最大封数。
pub const MAX_OLDER_LIMIT: u32 = 500;

/// `POST /v1/folders/older` 请求：回填更早的信头。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OlderRequest {
    pub account: AccountId,
    pub folder: String,
    /// 只取 UID 小于它的邮件；不带时取最新的一页。
    #[serde(default)]
    pub before_uid: Option<u32>,
    /// `before_uid` 所属的 UIDVALIDITY；与服务器当前值不一致时返回 `uidvalidity_changed`。
    #[serde(default)]
    pub uidvalidity: Option<u32>,
    #[serde(default = "default_older_limit")]
    pub limit: u32,
}

fn default_older_limit() -> u32 {
    DEFAULT_OLDER_LIMIT
}

/// `POST /v1/folders/older` 响应：按 UID 从大到小排列。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OlderResponse {
    /// 文件夹当前的 UIDVALIDITY。
    pub uidvalidity: u32,
    pub messages: Vec<MessageSnapshot>,
    /// 更早处还有邮件。
    #[serde(default)]
    pub has_more: bool,
}

/// `POST /v1/search` 请求：服务器端搜索。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRequest {
    pub account: AccountId,
    pub folder: String,
    pub query: String,
    /// 最多返回多少封；不带时由服务器决定。
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `POST /v1/search` 响应：命中的信头，按日期从新到旧。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SearchResponse {
    pub messages: Vec<MessageSnapshot>,
    /// 命中数超过上限，只返回了一部分。
    #[serde(default)]
    pub truncated: bool,
}

/// `GET /v1/proxy/image?url=…` 的查询参数。响应体是图片本身。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageProxyQuery {
    /// 只允许 http / https，服务器拒绝内网地址。
    pub url: String,
}

// ---------------------------------------------------------------------------
// 写接口：批量操作、发信
// ---------------------------------------------------------------------------

/// 单次 `POST /v1/ops` 最多带的操作条数。
pub const MAX_OPS_PER_REQUEST: usize = 200;

/// 拼出操作 id：设备 id + 客户端 `pending_ops` 的行 id，重试时不变，服务器据此去重。
pub fn make_op_id(device_id: &str, pending_op_id: i64) -> String {
    format!("{device_id}:{pending_op_id}")
}

/// `POST /v1/ops` 请求。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OpsRequest {
    pub ops: Vec<OpItem>,
}

/// 一条写操作。JSON 形如 `{"op_id": "d1:42", "kind": "set_seen", "message": {...}, "seen": true}`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpItem {
    /// 幂等 id，见 [`make_op_id`]。
    pub op_id: String,
    #[serde(flatten)]
    pub op: Op,
}

/// 写操作的内容，按 `kind` 区分。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Op {
    SetSeen {
        message: MessageLocator,
        seen: bool,
    },
    SetFlagged {
        message: MessageLocator,
        flagged: bool,
    },
    SetAnswered {
        message: MessageLocator,
        answered: bool,
    },
    /// 移动到同一账户的另一个文件夹；新 UID 随变更流下发。
    Move {
        message: MessageLocator,
        to_folder: String,
    },
    /// 删除（规则与直连一致：不在「已删除」里就移过去，否则彻底删除）。
    Delete {
        message: MessageLocator,
    },
    MarkFolderAllSeen {
        account: AccountId,
        folder: String,
    },
    CreateFolder {
        account: AccountId,
        path: String,
    },
    RenameFolder {
        account: AccountId,
        old_path: String,
        new_path: String,
    },
    DeleteFolder {
        account: AccountId,
        path: String,
    },
}

impl Op {
    /// 操作所属的账户。
    pub fn account(&self) -> AccountId {
        match self {
            Op::SetSeen { message, .. }
            | Op::SetFlagged { message, .. }
            | Op::SetAnswered { message, .. }
            | Op::Move { message, .. }
            | Op::Delete { message } => message.account,
            Op::MarkFolderAllSeen { account, .. }
            | Op::CreateFolder { account, .. }
            | Op::RenameFolder { account, .. }
            | Op::DeleteFolder { account, .. } => *account,
        }
    }

    /// 线上的 `kind` 取值。
    pub fn kind(&self) -> &'static str {
        match self {
            Op::SetSeen { .. } => "set_seen",
            Op::SetFlagged { .. } => "set_flagged",
            Op::SetAnswered { .. } => "set_answered",
            Op::Move { .. } => "move",
            Op::Delete { .. } => "delete",
            Op::MarkFolderAllSeen { .. } => "mark_folder_all_seen",
            Op::CreateFolder { .. } => "create_folder",
            Op::RenameFolder { .. } => "rename_folder",
            Op::DeleteFolder { .. } => "delete_folder",
        }
    }
}

/// `POST /v1/ops` 响应：逐条结果，顺序与请求一致。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OpsResponse {
    pub results: Vec<OpResult>,
}

/// 一条写操作的结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpResult {
    pub op_id: String,
    pub status: OpStatus,
    /// `rejected` 时的原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorDetail>,
}

/// 写操作的受理状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpStatus {
    /// 已改服务器本地库并排进回写队列。之后 IMAP 回写失败时，通过变更流的
    /// `operation_failed` 事件和正确状态通知客户端。
    Accepted,
    /// 同一个 `op_id` 之前已受理过，本次没有重复执行。客户端按成功处理。
    Duplicate,
    /// 拒绝执行（账户或文件夹不存在、无权访问、UIDVALIDITY 已变等），客户端应回滚本地乐观修改。
    Rejected,
}

/// `POST /v1/send` 请求，须带 [`IDEMPOTENCY_KEY_HEADER`] 请求头。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendRequest {
    pub account: AccountId,
    /// SMTP `MAIL FROM`。
    pub envelope_from: String,
    /// SMTP `RCPT TO`（含密送）。
    pub recipients: Vec<String>,
    /// `build_mime_message` 生成的完整 MIME，JSON 里是标准 Base64。
    #[serde(with = "base64_bytes")]
    pub raw: Vec<u8>,
}

impl fmt::Debug for SendRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendRequest")
            .field("account", &self.account)
            .field("envelope_from", &self.envelope_from)
            .field("recipients", &self.recipients)
            .field("raw_len", &self.raw.len())
            .finish()
    }
}

/// `POST /v1/send` 响应。「已发送」由服务器按服务商规则追加，客户端不再排 `AppendSent`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendResponse {
    /// SMTP 投递完成时间，Unix 秒（UTC）。
    pub sent_at: i64,
    /// 同一个幂等键之前已发送过，本次返回的是当时的结果。
    #[serde(default)]
    pub duplicate: bool,
}

// ---------------------------------------------------------------------------
// 配对链接
// ---------------------------------------------------------------------------

/// 配对链接的前缀：`minimail://pair?url=…&code=…&pin=sha256:…`。
pub const PAIRING_LINK_PREFIX: &str = "minimail://pair";
/// TLS 证书指纹的前缀。指纹是证书 DER 的 SHA-256，小写十六进制。
pub const TLS_PIN_PREFIX: &str = "sha256:";

/// 配对链接，`mail-server pair` 输出，桌面端粘贴或手机扫码读入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingLink {
    /// 服务器地址，如 `https://1.2.3.4:8443`。
    pub url: String,
    pub code: Secret,
    /// 自签名证书的指纹（`sha256:<hex>`）；`None` 表示按公共 CA 校验。
    pub pin: Option<String>,
}

/// 配对链接格式不对。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("配对链接无效：{0}")]
pub struct PairingLinkError(pub &'static str);

impl PairingLink {
    /// 生成链接文本（参数做 URL 编码）。
    pub fn to_uri(&self) -> String {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("url", &self.url);
        query.append_pair("code", self.code.expose());
        if let Some(pin) = &self.pin {
            query.append_pair("pin", pin);
        }
        format!("{PAIRING_LINK_PREFIX}?{}", query.finish())
    }

    /// 解析链接文本；参数编码与否都接受。
    pub fn parse(link: &str) -> Result<PairingLink, PairingLinkError> {
        let parsed = url::Url::parse(link.trim()).map_err(|_| PairingLinkError("不是链接"))?;
        if !parsed.scheme().eq_ignore_ascii_case("minimail") || parsed.host_str() != Some("pair") {
            return Err(PairingLinkError("不是 minimail://pair 链接"));
        }
        let mut url = None;
        let mut code = None;
        let mut pin = None;
        for (key, value) in parsed.query_pairs() {
            match key.as_ref() {
                "url" => url = Some(value.trim().to_owned()),
                "code" => code = Some(Secret::new(value.trim())),
                "pin" => pin = Some(value.trim().to_owned()),
                _ => {}
            }
        }
        let url = url
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
            .ok_or(PairingLinkError("缺少服务器地址或地址不是 http(s)"))?;
        let code = code
            .filter(|c| !c.is_empty())
            .ok_or(PairingLinkError("缺少配对码"))?;
        let pin = match pin.filter(|p| !p.is_empty()) {
            Some(p) => Some(
                parse_tls_pin(&p)
                    .map(|digest| format_tls_pin(&digest))
                    .ok_or(PairingLinkError("证书指纹格式不对"))?,
            ),
            None => None,
        };
        Ok(PairingLink { url, code, pin })
    }
}

/// 把证书 DER 的 SHA-256 摘要格式化为 `sha256:<小写十六进制>`。
pub fn format_tls_pin(sha256_digest: &[u8]) -> String {
    let mut out = String::with_capacity(TLS_PIN_PREFIX.len() + sha256_digest.len() * 2);
    out.push_str(TLS_PIN_PREFIX);
    for byte in sha256_digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 解析 `sha256:<hex>` 指纹（十六进制大小写均可，可带 `:` 分隔），得到 32 字节摘要。
pub fn parse_tls_pin(pin: &str) -> Option<[u8; 32]> {
    let pin = pin.trim();
    let prefix = pin.get(..TLS_PIN_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(TLS_PIN_PREFIX) {
        return None;
    }
    let hex: Vec<u8> = pin[TLS_PIN_PREFIX.len()..]
        .bytes()
        .filter(|b| *b != b':')
        .collect();
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let (pairs, _) = hex.as_chunks::<2>();
    for (slot, pair) in out.iter_mut().zip(pairs) {
        let text = std::str::from_utf8(pair).ok()?;
        *slot = u8::from_str_radix(text, 16).ok()?;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 账户导入包
// ---------------------------------------------------------------------------

/// 当前账户导入包格式。
pub const ACCOUNT_BUNDLE_FORMAT: &str = "mini-mail.account/v1";
const ACCOUNT_BUNDLE_FORMAT_FAMILY: &str = "mini-mail.account/";

/// 账户导入包：一个或多个账户的配置，可选带凭据。
///
/// 服务器导入账户（`POST /v1/admin/accounts`）和桌面端「账号导入导出」共用这一格式。
///
/// - `format` 标识格式与版本；兼容的新增字段一律带 `#[serde(default)]` 且不改 `format`，
///   读入时忽略不认识的字段；只有不兼容的改动才升到 `v2`；
/// - 凭据沿用 `vault::Credential` 的 serde 表示，可以不带（只导出配置，导入后再输入密码或重新授权）；
/// - 导入包含明文凭据：`Debug` 输出会打码，序列化结果用 [`Zeroizing`] 包着，用完即清零。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountBundle {
    /// 固定为 [`ACCOUNT_BUNDLE_FORMAT`]。
    pub format: String,
    /// 导出时间，Unix 秒（UTC）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported_at: Option<i64>,
    /// 生成导入包的程序，如 `mini-mail 0.3.1`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator: Option<String>,
    pub accounts: Vec<BundledAccount>,
}

/// 导入包里的一个账户：只含与本机无关的配置（不含本地 id、分组、排序）和凭据。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundledAccount {
    pub display_name: String,
    pub email: String,
    pub login: String,
    pub imap: ServerConfig,
    pub smtp: ServerConfig,
    #[serde(default)]
    pub auth: AuthMethod,
    #[serde(default)]
    pub signature: String,
    #[serde(default)]
    pub note: String,
    /// 账户凭据；不带时导入方需要另行输入密码或重新授权。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<Credential>,
}

/// 导入包读不进来的原因。为免泄露凭据，错误信息里不带原文片段。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BundleError {
    #[error("这不是 mini-mail 账户导入包")]
    NotABundle,
    #[error("账户导入包版本（{0}）比当前程序新，请升级后再导入")]
    UnsupportedFormat(String),
    #[error("账户导入包格式错误：{0}")]
    Malformed(String),
    #[error("账户导入包内容不完整：{0}")]
    Invalid(String),
}

impl AccountBundle {
    /// 用当前格式打包。
    pub fn new(accounts: Vec<BundledAccount>) -> AccountBundle {
        AccountBundle {
            format: ACCOUNT_BUNDLE_FORMAT.to_owned(),
            exported_at: None,
            generator: None,
            accounts,
        }
    }

    /// 序列化为带缩进的 JSON；返回值离开作用域时清零。
    pub fn to_json(&self) -> serde_json::Result<Zeroizing<String>> {
        serde_json::to_string_pretty(self).map(Zeroizing::new)
    }

    /// 读入导入包：先认格式版本，再解析并检查内容。
    pub fn from_json(json: &str) -> Result<AccountBundle, BundleError> {
        #[derive(Deserialize)]
        struct FormatProbe {
            #[serde(default)]
            format: Option<String>,
        }

        let probe: FormatProbe = serde_json::from_str(json).map_err(malformed)?;
        match probe.format.as_deref() {
            Some(ACCOUNT_BUNDLE_FORMAT) => {}
            Some(other) if other.starts_with(ACCOUNT_BUNDLE_FORMAT_FAMILY) => {
                return Err(BundleError::UnsupportedFormat(other.to_owned()));
            }
            _ => return Err(BundleError::NotABundle),
        }
        let bundle: AccountBundle = serde_json::from_str(json).map_err(malformed)?;
        bundle.validate()?;
        Ok(bundle)
    }

    /// 检查内容：至少一个账户；邮箱、服务器地址、端口齐全；凭据类型与登录方式一致。
    pub fn validate(&self) -> Result<(), BundleError> {
        if self.format != ACCOUNT_BUNDLE_FORMAT {
            return Err(BundleError::UnsupportedFormat(self.format.clone()));
        }
        if self.accounts.is_empty() {
            return Err(BundleError::Invalid("没有账户".into()));
        }
        for account in &self.accounts {
            account.validate()?;
        }
        Ok(())
    }
}

impl BundledAccount {
    /// 由本地账户生成；`credential` 为 `None` 时只导出配置。
    pub fn from_account(account: &Account, credential: Option<Credential>) -> BundledAccount {
        BundledAccount {
            display_name: account.display_name.clone(),
            email: account.email.clone(),
            login: account.login.clone(),
            imap: account.imap.clone(),
            smtp: account.smtp.clone(),
            auth: account.auth,
            signature: account.signature.clone(),
            note: account.note.clone(),
            credential,
        }
    }

    fn validate(&self) -> Result<(), BundleError> {
        let email = self.email.trim();
        if email.is_empty() || !email.contains('@') {
            return Err(BundleError::Invalid(format!("邮箱地址无效：{email}")));
        }
        for (label, server) in [("收信", &self.imap), ("发信", &self.smtp)] {
            if server.host.trim().is_empty() || server.port == 0 {
                return Err(BundleError::Invalid(format!(
                    "{email} 的{label}服务器地址或端口为空"
                )));
            }
        }
        let consistent = match (&self.auth, &self.credential) {
            (_, None) => true,
            (AuthMethod::Password, Some(Credential::Password { .. })) => true,
            (AuthMethod::OAuth2(expected), Some(Credential::OAuth2 { provider, .. })) => {
                expected == provider
            }
            _ => false,
        };
        if !consistent {
            return Err(BundleError::Invalid(format!(
                "{email} 的凭据类型与登录方式不一致"
            )));
        }
        Ok(())
    }
}

impl fmt::Debug for BundledAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BundledAccount")
            .field("display_name", &self.display_name)
            .field("email", &self.email)
            .field("login", &self.login)
            .field("imap", &self.imap)
            .field("smtp", &self.smtp)
            .field("auth", &self.auth)
            .field("signature", &self.signature)
            .field("note", &self.note)
            .field(
                "credential",
                &self.credential.as_ref().map(RedactedCredential),
            )
            .finish()
    }
}

/// 只输出凭据类型的 `Debug` 包装：`vault::Credential` 派生的 `Debug` 会带出明文。
struct RedactedCredential<'a>(&'a Credential);

impl fmt::Debug for RedactedCredential<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Credential::OAuth2 {
            provider,
            expires_at,
            ..
        } = self.0
        {
            return f
                .debug_struct("OAuth2")
                .field("provider", provider)
                .field("expires_at", expires_at)
                .finish_non_exhaustive();
        }
        if matches!(self.0, Credential::Password { .. }) {
            return f.debug_struct("Password").finish_non_exhaustive();
        }
        f.write_str("Credential { .. }")
    }
}

fn malformed(err: serde_json::Error) -> BundleError {
    // serde_json 的错误文本可能引用字段值（比如类型不对的令牌），只保留位置和类别。
    BundleError::Malformed(format!(
        "第 {} 行第 {} 列（{:?}）",
        err.line(),
        err.column(),
        err.classify()
    ))
}

// ---------------------------------------------------------------------------
// serde 辅助
// ---------------------------------------------------------------------------

/// [`FolderRole`] 的线上表示：小写蛇形；不认识的取值读成 `Other`，新版服务器加角色不影响旧客户端。
mod folder_role_serde {
    use super::*;

    pub fn serialize<S: Serializer>(role: &FolderRole, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match role {
            FolderRole::Inbox => "inbox",
            FolderRole::Sent => "sent",
            FolderRole::Drafts => "drafts",
            FolderRole::Trash => "trash",
            FolderRole::Junk => "junk",
            FolderRole::Archive => "archive",
            FolderRole::Flagged => "flagged",
            FolderRole::All => "all",
            FolderRole::Important => "important",
            FolderRole::Other => "other",
        })
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<FolderRole, D::Error> {
        let name = String::deserialize(deserializer)?;
        Ok(match name.as_str() {
            "inbox" => FolderRole::Inbox,
            "sent" => FolderRole::Sent,
            "drafts" => FolderRole::Drafts,
            "trash" => FolderRole::Trash,
            "junk" => FolderRole::Junk,
            "archive" => FolderRole::Archive,
            "flagged" => FolderRole::Flagged,
            "all" => FolderRole::All,
            "important" => FolderRole::Important,
            _ => FolderRole::Other,
        })
    }
}

/// 二进制字段在 JSON 里用标准 Base64 字符串表示。
mod base64_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD
            .decode(text.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    use super::*;
    use crate::model::{OAuthProvider, Security};

    /// 序列化再读回，必须与原值相等；返回 JSON 便于检查线上形状。
    fn roundtrip<T>(value: &T) -> Value
    where
        T: Serialize + DeserializeOwned + PartialEq + fmt::Debug,
    {
        let text = serde_json::to_string(value).unwrap();
        let back: T = serde_json::from_str(&text).unwrap();
        assert_eq!(&back, value, "往返后不一致：{text}");
        serde_json::from_str(&text).unwrap()
    }

    fn server(host: &str, port: u16) -> ServerConfig {
        ServerConfig {
            host: host.into(),
            port,
            security: Security::Tls,
        }
    }

    fn locator(uid: u32) -> MessageLocator {
        MessageLocator {
            account: 1,
            folder: "INBOX".into(),
            uidvalidity: 3,
            uid,
        }
    }

    fn sample_summary() -> MessageSummary {
        MessageSummary {
            id: 77,
            account_id: 1,
            folder_id: 5,
            uid: 881,
            message_id: Some("abc@example.com".into()),
            subject: "周报".into(),
            from: Some(Address::new("张三", "zhang@example.com")),
            reply_to: vec![Address::new("", "reply@example.com")],
            to: vec![Address::new("李四", "li@example.com")],
            cc: vec![Address::new("", "cc@example.com")],
            date: 1_766_000_000,
            preview: "本周进展……".into(),
            flags: Flags {
                seen: false,
                flagged: true,
                answered: true,
                draft: false,
            },
            has_attachments: true,
            size: 20_480,
            in_reply_to: Some("prev@example.com".into()),
            references: Some("<root@example.com> <prev@example.com>".into()),
            sender_auth_aligned: true,
            sender_auth_failed: false,
        }
    }

    fn sample_account_info() -> AccountInfo {
        AccountInfo {
            id: 1,
            email: "me@gmail.com".into(),
            display_name: "我".into(),
            signature: "-- \n我".into(),
            login: "me@gmail.com".into(),
            imap: server("imap.gmail.com", 993),
            smtp: server("smtp.gmail.com", 465),
            auth: AuthMethod::OAuth2(OAuthProvider::Google),
            sync: AccountSyncStatus::AuthFailed {
                message: "授权已失效".into(),
            },
        }
    }

    #[test]
    fn scope_parses_lists_and_uses_snake_case() {
        assert_eq!(
            Scope::parse_list(" send,READ , read,,admin").unwrap(),
            vec![Scope::Read, Scope::Send, Scope::Admin]
        );
        assert_eq!(
            Scope::parse_list("read,root"),
            Err(UnknownScope("root".into()))
        );
        assert_eq!(Scope::join_list(&[Scope::Read, Scope::Write]), "read,write");
        assert_eq!(
            roundtrip(&Scope::ALL.to_vec()),
            json!(["read", "write", "send", "admin"])
        );
    }

    #[test]
    fn error_body_has_documented_shape() {
        let body = ErrorBody::new(error_code::UNAUTHORIZED, "令牌无效");
        assert_eq!(
            roundtrip(&body),
            json!({"error": {"code": "unauthorized", "message": "令牌无效"}})
        );
    }

    #[test]
    fn pair_messages_roundtrip_and_hide_secrets_in_debug() {
        let req = PairRequest {
            code: Secret::new("ABCD-EFGH"),
            device_name: "我的手机".into(),
            platform: "android".into(),
        };
        assert_eq!(roundtrip(&req)["code"], "ABCD-EFGH");
        assert!(!format!("{req:?}").contains("ABCD"));

        let resp = PairResponse {
            device_id: "k3m9x2p4qa7d".into(),
            token: Secret::new("tok-secret-value"),
            server_epoch: "8f3c".into(),
            server_name: "vps".into(),
            scopes: vec![Scope::Read, Scope::Send],
            allowed_accounts: Some(vec![1, 2]),
            api_version: API_VERSION,
        };
        assert_eq!(roundtrip(&resp)["token"], "tok-secret-value");
        assert!(!format!("{resp:?}").contains("tok-secret-value"));

        // 文档里的最小形状也能读入。
        let minimal: PairResponse = serde_json::from_value(json!({
            "device_id": "d1", "token": "t", "server_epoch": "e", "server_name": "n"
        }))
        .unwrap();
        assert_eq!(minimal.api_version, API_VERSION);
        assert_eq!(minimal.allowed_accounts, None);
    }

    #[test]
    fn info_accounts_and_devices_roundtrip() {
        roundtrip(&Info {
            server_name: "vps".into(),
            server_version: "0.3.1".into(),
            server_epoch: "8f3c".into(),
            api_version: API_VERSION,
            device_id: "d1".into(),
            scopes: vec![Scope::Read],
            allowed_accounts: None,
        });

        let list = AccountList {
            accounts: vec![sample_account_info()],
        };
        let value = roundtrip(&list);
        assert_eq!(value["accounts"][0]["sync"]["kind"], "auth_failed");
        assert_eq!(roundtrip(&AccountSyncStatus::Idle), json!({"kind": "idle"}));

        roundtrip(&AccountImportResponse {
            imported: vec![ImportedAccount {
                account: sample_account_info(),
                replaced: true,
            }],
        });

        roundtrip(&DeviceList {
            devices: vec![DeviceInfo {
                id: "d1".into(),
                name: "我的手机".into(),
                platform: "android".into(),
                scopes: vec![Scope::Read, Scope::Write],
                allowed_accounts: Some(vec![1]),
                created_at: 1_766_000_000,
                last_seen_at: Some(1_766_000_100),
                revoked_at: None,
            }],
        });
    }

    #[test]
    fn change_batch_roundtrips_every_variant() {
        let folder = Folder {
            id: 9,
            account_id: 1,
            path: "工作/项目A".into(),
            delimiter: Some('/'),
            role: FolderRole::Other,
            selectable: true,
            unread: 2,
            total: 10,
        };
        let batch = ChangeBatch {
            epoch: "8f3c".into(),
            next: 1532,
            reset: false,
            has_more: true,
            folders: vec![
                FolderChange::Upsert(FolderSnapshot::from_folder(&folder, Some(7))),
                FolderChange::Delete(FolderLocator {
                    account: 1,
                    path: "旧文件夹".into(),
                }),
            ],
            messages: vec![
                MessageChange::Upsert(MessageSnapshot::from_summary(&sample_summary(), "INBOX", 3)),
                MessageChange::Delete(locator(870)),
            ],
            events: vec![
                ServerEvent::OperationFailed {
                    account: 1,
                    op_id: Some("d1:42".into()),
                    folder: Some("INBOX".into()),
                    message: "服务器拒绝".into(),
                },
                ServerEvent::AccountState {
                    account: 1,
                    state: AccountSyncStatus::Listening,
                },
            ],
        };
        let value = roundtrip(&batch);
        assert_eq!(value["folders"][0]["op"], "upsert");
        assert_eq!(value["folders"][0]["role"], "other");
        assert_eq!(value["folders"][0]["delimiter"], "/");
        assert_eq!(value["messages"][0]["op"], "upsert");
        assert_eq!(value["messages"][0]["flagged"], true);
        assert_eq!(value["messages"][1]["op"], "delete");
        assert_eq!(value["events"][0]["kind"], "operation_failed");
        assert!(!batch.is_empty());
        assert!(ChangeBatch::empty("e", 5).is_empty());
    }

    /// 与设计文档 6.1 的示例逐字一致。
    #[test]
    fn change_batch_reads_design_doc_sample() {
        let sample = r#"{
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
        }"#;
        let batch: ChangeBatch = serde_json::from_str(sample).unwrap();
        assert_eq!(batch.epoch, "8f3c…");
        assert_eq!(batch.next, 1532);
        assert!(!batch.reset && !batch.has_more);

        let [FolderChange::Upsert(inbox)] = batch.folders.as_slice() else {
            panic!("文件夹变更不对：{:?}", batch.folders);
        };
        assert_eq!(inbox.role, FolderRole::Inbox);
        assert_eq!(inbox.uidvalidity, Some(3));
        assert_eq!((inbox.unread, inbox.total), (5, 120));
        assert!(inbox.selectable);

        let [MessageChange::Upsert(msg), MessageChange::Delete(gone)] = batch.messages.as_slice()
        else {
            panic!("邮件变更不对：{:?}", batch.messages);
        };
        assert_eq!(msg.locator(), locator(881));
        assert_eq!(msg.subject, "…");
        assert!(!msg.seen);
        assert_eq!(*gone, locator(870));

        assert_eq!(
            batch.events,
            vec![ServerEvent::OperationFailed {
                account: 1,
                op_id: Some("…".into()),
                folder: None,
                message: "…".into(),
            }]
        );
    }

    #[test]
    fn unknown_event_kind_and_folder_role_degrade_gracefully() {
        let event: ServerEvent =
            serde_json::from_value(json!({"kind": "push_registered", "x": 1})).unwrap();
        assert_eq!(event, ServerEvent::Unknown);

        let folder: FolderSnapshot =
            serde_json::from_value(json!({"account": 1, "path": "X", "role": "scheduled"}))
                .unwrap();
        assert_eq!(folder.role, FolderRole::Other);
    }

    #[test]
    fn message_snapshot_maps_summary_field_by_field() {
        let summary = sample_summary();
        let snap = MessageSnapshot::from_summary(&summary, "INBOX", 3);
        assert_eq!(snap.locator(), locator(881));
        assert_eq!(snap.flags(), summary.flags);
        assert_eq!(snap.to_summary(77, 1, 5), summary);
        roundtrip(&snap);

        let folder = FolderSnapshot {
            account: 1,
            path: "INBOX".into(),
            delimiter: Some('/'),
            role: FolderRole::Inbox,
            selectable: true,
            uidvalidity: Some(3),
            unread: 1,
            total: 2,
        };
        let local = folder.to_folder(12, 4);
        assert_eq!((local.id, local.account_id), (12, 4));
        let mut back = FolderSnapshot::from_folder(&local, Some(3));
        back.account = 1;
        assert_eq!(back, folder);
    }

    #[test]
    fn read_requests_roundtrip() {
        let raw = RawMessageRequest {
            message: locator(881),
        };
        // 请求体就是邮件定位的四个字段。
        assert_eq!(
            roundtrip(&raw),
            json!({"account": 1, "folder": "INBOX", "uidvalidity": 3, "uid": 881})
        );

        roundtrip(&OlderRequest {
            account: 1,
            folder: "INBOX".into(),
            before_uid: Some(100),
            uidvalidity: Some(3),
            limit: 50,
        });
        let older: OlderRequest =
            serde_json::from_value(json!({"account": 1, "folder": "INBOX"})).unwrap();
        assert_eq!((older.before_uid, older.limit), (None, DEFAULT_OLDER_LIMIT));

        let snap = MessageSnapshot::from_summary(&sample_summary(), "INBOX", 3);
        roundtrip(&OlderResponse {
            uidvalidity: 3,
            messages: vec![snap.clone()],
            has_more: true,
        });
        roundtrip(&SearchRequest {
            account: 1,
            folder: "INBOX".into(),
            query: "发票".into(),
            limit: Some(20),
        });
        roundtrip(&SearchResponse {
            messages: vec![snap],
            truncated: false,
        });
        roundtrip(&ImageProxyQuery {
            url: "https://example.com/a.png".into(),
        });

        let query = ChangesQuery {
            since: 10,
            wait: 600,
            limit: 0,
        };
        roundtrip(&query);
        assert_eq!(query.effective_wait(), MAX_CHANGES_WAIT_SECS);
        assert_eq!(query.effective_limit(), 1);
        let defaulted: ChangesQuery = serde_json::from_value(json!({})).unwrap();
        assert_eq!(defaulted, ChangesQuery::default());
    }

    #[test]
    fn ops_roundtrip_with_flat_kind_tag() {
        let ops = vec![
            Op::SetSeen {
                message: locator(1),
                seen: true,
            },
            Op::SetFlagged {
                message: locator(2),
                flagged: false,
            },
            Op::SetAnswered {
                message: locator(3),
                answered: true,
            },
            Op::Move {
                message: locator(4),
                to_folder: "Archive".into(),
            },
            Op::Delete {
                message: locator(5),
            },
            Op::MarkFolderAllSeen {
                account: 1,
                folder: "INBOX".into(),
            },
            Op::CreateFolder {
                account: 1,
                path: "新建".into(),
            },
            Op::RenameFolder {
                account: 1,
                old_path: "新建".into(),
                new_path: "改名".into(),
            },
            Op::DeleteFolder {
                account: 1,
                path: "改名".into(),
            },
        ];
        let request = OpsRequest {
            ops: ops
                .iter()
                .enumerate()
                .map(|(i, op)| OpItem {
                    op_id: make_op_id("d1", i as i64 + 1),
                    op: op.clone(),
                })
                .collect(),
        };
        let value = roundtrip(&request);
        for (item, op) in value["ops"].as_array().unwrap().iter().zip(&ops) {
            assert_eq!(item["kind"], op.kind());
            assert_eq!(op.account(), 1);
        }
        assert_eq!(
            value["ops"][0],
            json!({
                "op_id": "d1:1",
                "kind": "set_seen",
                "message": {"account": 1, "folder": "INBOX", "uidvalidity": 3, "uid": 1},
                "seen": true
            })
        );

        let response = OpsResponse {
            results: vec![
                OpResult {
                    op_id: "d1:1".into(),
                    status: OpStatus::Accepted,
                    error: None,
                },
                OpResult {
                    op_id: "d1:2".into(),
                    status: OpStatus::Rejected,
                    error: Some(ErrorDetail {
                        code: error_code::UIDVALIDITY_CHANGED.into(),
                        message: "文件夹已重建".into(),
                    }),
                },
            ],
        };
        let value = roundtrip(&response);
        assert_eq!(
            value["results"][0],
            json!({"op_id": "d1:1", "status": "accepted"})
        );
    }

    #[test]
    fn send_request_uses_base64_and_short_debug() {
        let req = SendRequest {
            account: 1,
            envelope_from: "me@gmail.com".into(),
            recipients: vec!["a@example.com".into(), "bcc@example.com".into()],
            raw: b"Subject: hi\r\n\r\nbody".to_vec(),
        };
        let value = roundtrip(&req);
        assert_eq!(value["raw"], STANDARD.encode(b"Subject: hi\r\n\r\nbody"));
        assert!(format!("{req:?}").contains("raw_len"));

        roundtrip(&SendResponse {
            sent_at: 1_766_000_000,
            duplicate: true,
        });
    }

    fn sample_bundle() -> AccountBundle {
        // 经 JSON 构造 Account：模型以后加带 serde 默认值的字段（如账户来源）时测试不用跟着改。
        let gmail: Account = serde_json::from_value(json!({
            "id": 3,
            "display_name": "我",
            "email": "me@gmail.com",
            "login": "me@gmail.com",
            "imap": server("imap.gmail.com", 993),
            "smtp": server("smtp.gmail.com", 465),
            "auth": AuthMethod::OAuth2(OAuthProvider::Google),
            "signature": "签名",
            "note": "主号",
            "group_id": 2,
            "sort_order": 1
        }))
        .unwrap();
        let mut qq = gmail.clone();
        qq.id = 4;
        qq.email = "me@qq.com".into();
        qq.login = "me@qq.com".into();
        qq.imap = server("imap.qq.com", 993);
        qq.smtp = server("smtp.qq.com", 465);
        qq.auth = AuthMethod::Password;
        let mut bundle = AccountBundle::new(vec![
            BundledAccount::from_account(
                &gmail,
                Some(Credential::OAuth2 {
                    provider: OAuthProvider::Google,
                    client_id: "cid".into(),
                    client_secret: Some("client-secret-xyz".into()),
                    access_token: "ya29.access-xyz".into(),
                    refresh_token: "1//refresh-xyz".into(),
                    expires_at: Some(1_800_000_000),
                    graph_access_token: None,
                    graph_expires_at: None,
                }),
            ),
            BundledAccount::from_account(
                &qq,
                Some(Credential::Password {
                    secret: "qq-auth-code-xyz".into(),
                }),
            ),
        ]);
        bundle.exported_at = Some(1_766_000_000);
        bundle.generator = Some("mini-mail 0.3.1".into());
        bundle
    }

    #[test]
    fn account_bundle_roundtrips_with_vault_credential_shape() {
        let bundle = sample_bundle();
        let value = roundtrip(&bundle);
        assert_eq!(value["format"], ACCOUNT_BUNDLE_FORMAT);
        // 凭据沿用 vault::Credential 的 serde 表示。
        assert_eq!(
            value["accounts"][1]["credential"],
            serde_json::to_value(Credential::Password {
                secret: "qq-auth-code-xyz".into()
            })
            .unwrap()
        );
        assert_eq!(value["accounts"][0]["auth"], json!({"OAuth2": "Google"}));
        // 本地专属字段（id、分组、排序）不进导入包。
        assert!(value["accounts"][0].get("group_id").is_none());

        let json = bundle.to_json().unwrap();
        assert_eq!(AccountBundle::from_json(&json).unwrap(), bundle);

        // 只导出配置、不带凭据也是合法的导入包。
        let mut no_secret = bundle.clone();
        no_secret.accounts[0].credential = None;
        let json = no_secret.to_json().unwrap();
        assert!(!json.contains("credential\": null"));
        assert_eq!(AccountBundle::from_json(&json).unwrap(), no_secret);
    }

    #[test]
    fn account_bundle_debug_never_prints_secrets() {
        let text = format!("{:?}", sample_bundle());
        for secret in [
            "client-secret-xyz",
            "ya29.access-xyz",
            "1//refresh-xyz",
            "qq-auth-code-xyz",
        ] {
            assert!(!text.contains(secret), "Debug 泄露了 {secret}：{text}");
        }
        assert!(text.contains("me@gmail.com"));
        assert!(text.contains("Google"));
    }

    #[test]
    fn account_bundle_rejects_unknown_formats_and_bad_content() {
        assert_eq!(
            AccountBundle::from_json(r#"{"format": "mini-mail.account/v2", "accounts": []}"#),
            Err(BundleError::UnsupportedFormat(
                "mini-mail.account/v2".into()
            ))
        );
        assert_eq!(
            AccountBundle::from_json(r#"{"accounts": []}"#),
            Err(BundleError::NotABundle)
        );
        assert!(matches!(
            AccountBundle::from_json("[1, 2]"),
            Err(BundleError::Malformed(_))
        ));
        assert!(matches!(
            AccountBundle::from_json(r#"{"format": "mini-mail.account/v1", "accounts": []}"#),
            Err(BundleError::Invalid(_))
        ));

        let mut mismatched = sample_bundle();
        mismatched.accounts[1].auth = AuthMethod::OAuth2(OAuthProvider::Microsoft);
        let json = mismatched.to_json().unwrap();
        assert!(matches!(
            AccountBundle::from_json(&json),
            Err(BundleError::Invalid(_))
        ));

        // 类型错误的报错里不能带出凭据原文。
        let leaked = r#"{"format": "mini-mail.account/v1", "accounts": [{"display_name": "", "email": "a@b.c",
            "login": "a", "imap": {"host": "h", "port": 993, "security": "Tls"},
            "smtp": {"host": "h", "port": 465, "security": "Tls"},
            "credential": {"Password": {"secret": 12345678}}}]}"#;
        let err = AccountBundle::from_json(leaked).unwrap_err();
        assert!(!err.to_string().contains("12345678"), "{err}");
    }

    #[test]
    fn pairing_link_roundtrips_and_reads_unencoded_form() {
        let pin = format_tls_pin(&[0xab; 32]);
        let link = PairingLink {
            url: "https://1.2.3.4:8443".into(),
            code: Secret::new("ABCD-EFGH"),
            pin: Some(pin.clone()),
        };
        let text = link.to_uri();
        assert!(
            text.starts_with("minimail://pair?url=https%3A%2F%2F1.2.3.4%3A8443&code=ABCD-EFGH")
        );
        assert_eq!(PairingLink::parse(&text).unwrap(), link);

        // 设计文档里的未编码写法、大写指纹也能读。
        let upper = format!("sha256:{}", "AB".repeat(32));
        let manual = format!("minimail://pair?url=https://1.2.3.4:8443&code=ABCD-EFGH&pin={upper}");
        assert_eq!(PairingLink::parse(&manual).unwrap(), link);

        let no_pin = PairingLink {
            url: "https://mail.example.com".into(),
            code: Secret::new("WXYZ-2345"),
            pin: None,
        };
        assert_eq!(PairingLink::parse(&no_pin.to_uri()).unwrap(), no_pin);

        assert!(PairingLink::parse("https://example.com/?code=x").is_err());
        assert!(PairingLink::parse("minimail://pair?url=ftp://x&code=x").is_err());
        assert!(PairingLink::parse("minimail://pair?url=https://x&code=x&pin=sha256:12").is_err());
        assert_eq!(parse_tls_pin(&pin), Some([0xab; 32]));
        assert_eq!(parse_tls_pin("md5:ab"), None);
    }

    #[test]
    fn endpoint_helpers_build_paths() {
        assert_eq!(endpoint::admin_account(7), "/v1/admin/accounts/7");
        assert_eq!(endpoint::admin_device("k3m9"), "/v1/admin/devices/k3m9");
    }

    #[test]
    fn device_permissions_and_account_info_helpers() {
        let mut device = DeviceInfo {
            id: "d1".into(),
            name: "手机".into(),
            platform: String::new(),
            scopes: vec![Scope::Read],
            allowed_accounts: None,
            created_at: 0,
            last_seen_at: None,
            revoked_at: None,
        };
        assert!(device.has_scope(Scope::Read));
        assert!(!device.has_scope(Scope::Admin));
        assert!(device.can_access_account(42));
        device.allowed_accounts = Some(vec![1, 3]);
        assert!(device.can_access_account(3));
        assert!(!device.can_access_account(2));
        device.allowed_accounts = Some(Vec::new());
        assert!(!device.can_access_account(1));

        let account: Account = serde_json::from_value(json!({
            "id": 9,
            "display_name": "我",
            "email": "me@gmail.com",
            "login": "login@gmail.com",
            "imap": server("imap.gmail.com", 993),
            "smtp": server("smtp.gmail.com", 465),
            "auth": AuthMethod::OAuth2(OAuthProvider::Google),
            "signature": "签名"
        }))
        .unwrap();
        let info = AccountInfo::from_account(&account, AccountSyncStatus::Listening);
        assert_eq!(info.id, 9);
        assert_eq!(info.login, "login@gmail.com");
        assert_eq!(info.imap, account.imap);
        assert_eq!(info.sync, AccountSyncStatus::Listening);
        roundtrip(&info);
    }
}
