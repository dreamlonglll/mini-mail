//! 邮件内核与界面共用的数据模型。
//!
//! 这些类型是 `mail-core` 对外的契约：界面只读它们，不关心它们来自 SQLite 缓存、
//! IMAP 还是演示数据。

use serde::{Deserialize, Serialize};

/// 本地数据库里账户的主键。
pub type AccountId = i64;
/// 本地数据库里账户分组的主键。
pub type AccountGroupId = i64;
/// 本地数据库里文件夹的主键。
pub type FolderId = i64;
/// 本地数据库里邮件的主键（不是 IMAP UID，也不是 RFC 5322 的 Message-ID）。
pub type MessageId = i64;
/// 本地数据库里邮件中转服务器（mail-server）的主键。
pub type MailServerId = i64;

/// 侧栏邮箱账户分组（仅本地组织与展示，不影响邮件服务器）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountGroup {
    pub id: AccountGroupId,
    /// 分组显示名称（已规整空白与控制字符，非空）。
    pub name: String,
    /// 排序序号，数值越小越靠前；同序号按 id 升序。
    #[serde(default)]
    pub sort_order: i64,
    /// 侧栏中该分组是否处于折叠状态。
    #[serde(default)]
    pub collapsed: bool,
}

/// 连接加密方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Security {
    /// 直接 TLS（IMAPS 993 / SMTPS 465）。
    #[default]
    Tls,
    /// 明文连上后用 STARTTLS 升级（IMAP 143 / SMTP 587）。
    StartTls,
    /// 不加密。只用于本机测试服务器。
    None,
}

/// 一台收信或发信服务器。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub security: Security,
}

/// OAuth2 服务商。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OAuthProvider {
    Google,
    Microsoft,
}

/// 登录方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AuthMethod {
    /// 密码或邮箱服务商发放的授权码（QQ、163 等）。
    #[default]
    Password,
    /// 浏览器授权，凭据是 access/refresh token。
    OAuth2(OAuthProvider),
}

/// 账户的收发来源：客户端自己连 IMAP / SMTP，或经某台邮件中转服务器（mail-server）。
///
/// 同一客户端上同一邮箱只能有一个来源（`accounts.email` 保持 UNIQUE）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AccountSource {
    /// 直连：客户端自己连 IMAP / SMTP（现有方式）。
    #[default]
    Direct,
    /// 经服务器：通过某台 mail-server 收发。账户的 `imap` / `smtp` 只是服务器返回的展示值，不用于连接。
    Relay {
        /// 本地 `mail_servers` 表里的服务器 id。
        server_id: MailServerId,
        /// 该账户在服务器上的账户 id。
        remote_account_id: i64,
    },
}

impl AccountSource {
    /// 是否为直连账户。
    pub fn is_direct(self) -> bool {
        matches!(self, AccountSource::Direct)
    }

    /// 经服务器的账户所属服务器 id；直连账户为 `None`。
    pub fn server_id(self) -> Option<MailServerId> {
        match self {
            AccountSource::Direct => None,
            AccountSource::Relay { server_id, .. } => Some(server_id),
        }
    }
}

/// 一台已配对的邮件中转服务器（mail-server）。设备令牌不在这里，存在加密凭据文件里。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailServer {
    pub id: MailServerId,
    /// 界面上显示的服务器名称。
    pub name: String,
    /// 服务器地址，形如 `https://host:port`（本地唯一）。
    pub base_url: String,
    /// 自签名证书的 SHA-256 指纹；`None` 表示按公共 CA 校验。
    pub tls_pin: Option<String>,
    /// 服务器分配给本设备的 id。
    pub device_id: String,
    /// 服务器安装时生成的随机 id，变化即需要对该服务器的账户全量重同步。
    pub server_epoch: String,
    /// 变更流游标：已处理到的最大变更序号。
    pub change_cursor: i64,
    /// 展示排序序号，数值越小越靠前；同序号按 id 升序。
    pub sort_order: i64,
    /// 添加时间，Unix 秒（UTC）。
    pub created_at: i64,
}

/// 一个邮箱账户的配置。秘密（密码、token）不在这里，存在加密凭据文件里。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    /// 发信时显示的名字。
    pub display_name: String,
    /// 邮箱地址。
    pub email: String,
    /// 登录用户名，多数服务商与邮箱地址相同。
    pub login: String,
    pub imap: ServerConfig,
    pub smtp: ServerConfig,
    pub auth: AuthMethod,
    /// 签名，纯文本。
    #[serde(default)]
    pub signature: String,
    /// 账户备注（仅本地界面展示，不影响发信时的发件人名称）。
    #[serde(default)]
    pub note: String,
    /// 所属侧栏账户分组；`None` 表示未分组。
    #[serde(default)]
    pub group_id: Option<AccountGroupId>,
    /// 侧栏展示排序序号，数值越小越靠前；同序号按 id 升序。
    #[serde(default)]
    pub sort_order: i64,
    /// 收发来源：直连或经某台邮件中转服务器。旧数据与旧导出文件没有该字段时按直连处理。
    #[serde(default)]
    pub source: AccountSource,
}

/// 规整用户输入的账户备注：去除控制字符与换行并收敛多余首尾空白。
pub fn sanitize_account_note(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 规整用户输入的分组名称：去除控制字符与换行并收敛多余首尾空白。
pub fn sanitize_group_name(raw: &str) -> String {
    sanitize_account_note(raw)
}

impl Account {
    /// 返回去除首尾空白后的非空备注。
    pub fn normalized_note(&self) -> Option<&str> {
        let note = self.note.trim();
        (!note.is_empty()).then_some(note)
    }

    /// 账户短名称：优先使用备注，未设置时取邮箱 `@` 前的部分。
    pub fn short_label(&self) -> &str {
        if let Some(note) = self.normalized_note() {
            return note;
        }
        self.email.split('@').next().unwrap_or(&self.email)
    }

    /// 账户头像首字来源：优先备注，其次发件人名称，最后邮箱地址。
    pub fn avatar_name(&self) -> &str {
        if let Some(note) = self.normalized_note() {
            return note;
        }
        let display = self.display_name.trim();
        if !display.is_empty() {
            return display;
        }
        self.email.as_str()
    }

    /// 供下拉选择器使用的完整标识；有备注时把备注放在最前，窄宽度下也能快速区分。
    pub fn selector_label(&self) -> String {
        let display = self.display_name.trim();
        let addr = if display.is_empty() {
            self.email.clone()
        } else {
            format!("{display} <{}>", self.email)
        };
        match self.normalized_note() {
            Some(note) => format!("{note} · {addr}"),
            None => addr,
        }
    }

    /// 供弹窗标题或确认提示使用的账户标识：有备注时展示 `备注（email）`，否则仅展示邮箱地址。
    pub fn title_label(&self) -> String {
        match self.normalized_note() {
            Some(note) => format!("{note}（{}）", self.email),
            None => self.email.clone(),
        }
    }
}

/// 文件夹的用途，来自 IMAP SPECIAL-USE（RFC 6154 / RFC 8457）或按名字猜测。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum FolderRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
    Flagged,
    /// 所有邮件虚拟视图（如 Gmail `[Gmail]/All Mail` / RFC 6154 `\All`）。
    All,
    /// 重要邮件虚拟视图（如 Gmail `[Gmail]/Important` / RFC 8457 `\Important`）。
    Important,
    #[default]
    Other,
}

impl FolderRole {
    /// 侧栏排序用：收件箱在最前，其他自定义文件夹在最后。
    pub fn order(self) -> u8 {
        match self {
            FolderRole::Inbox => 0,
            FolderRole::Flagged => 1,
            FolderRole::Important => 2,
            FolderRole::Drafts => 3,
            FolderRole::Sent => 4,
            FolderRole::Archive => 5,
            FolderRole::All => 6,
            FolderRole::Junk => 7,
            FolderRole::Trash => 8,
            FolderRole::Other => 9,
        }
    }

    /// 特殊文件夹的中文名。服务器上的名字五花八门（`Sent Messages`、`已发送`、
    /// `[Gmail]/Sent Mail`），界面统一显示这个名字。
    pub fn label(self) -> Option<&'static str> {
        Some(match self {
            FolderRole::Inbox => "收件箱",
            FolderRole::Sent => "已发送",
            FolderRole::Drafts => "草稿箱",
            FolderRole::Trash => "已删除",
            FolderRole::Junk => "垃圾邮件",
            FolderRole::Archive => "归档",
            FolderRole::Flagged => "星标邮件",
            FolderRole::All => "所有邮件",
            FolderRole::Important => "重要邮件",
            FolderRole::Other => return None,
        })
    }

    /// 该文件夹的未读数是否应计入左侧账户列表未读角标。
    ///
    /// 仅统计「收件箱」与「自定义文件夹」，排除垃圾/已删除/草稿/已发送/归档以及
    /// 星标/重要/所有邮件等虚拟视图，避免噪音干扰与跨目录重复计数。
    pub fn counts_toward_account_unread(self) -> bool {
        matches!(self, FolderRole::Inbox | FolderRole::Other)
    }

    /// 是否为受保护的系统文件夹（禁止用户重命名或删除）。
    pub fn is_protected_system(self) -> bool {
        matches!(
            self,
            FolderRole::Inbox
                | FolderRole::Sent
                | FolderRole::Drafts
                | FolderRole::Trash
                | FolderRole::Junk
                | FolderRole::All
                | FolderRole::Important
        )
    }
}

/// 一个 IMAP 文件夹（邮箱）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub account_id: AccountId,
    /// 服务器上的完整路径（已从 modified UTF-7 解码），如 `INBOX`、`工作/项目A`。
    pub path: String,
    /// 层级分隔符，常见的是 `/` 或 `.`。
    pub delimiter: Option<char>,
    pub role: FolderRole,
    /// 是否能打开（`\Noselect` 的只是层级容器）。
    pub selectable: bool,
    pub unread: u32,
    pub total: u32,
}

impl Folder {
    /// 界面上显示的名字：特殊文件夹用统一中文名，其他取路径的最后一段。
    pub fn display_name(&self) -> &str {
        if let Some(label) = self.role.label() {
            return label;
        }
        match self.delimiter {
            Some(d) => self.path.rsplit(d).next().unwrap_or(&self.path),
            None => &self.path,
        }
    }

    /// 嵌套深度：`INBOX` 为 0，`工作/项目A` 为 1。
    pub fn depth(&self) -> usize {
        match self.delimiter {
            Some(d) if self.role == FolderRole::Other => self.path.matches(d).count(),
            _ => 0,
        }
    }
}

/// 邮件地址。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct Address {
    pub name: Option<String>,
    pub email: String,
}

impl Address {
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Address {
        let name = name.into();
        Address {
            name: (!name.trim().is_empty()).then_some(name),
            email: email.into(),
        }
    }

    /// 列表里显示的短名字：有名字用名字，没有用邮箱 `@` 前的部分。
    pub fn short(&self) -> &str {
        match &self.name {
            Some(name) => name,
            None => self.email.split('@').next().unwrap_or(&self.email),
        }
    }
}

impl std::fmt::Display for Address {
    /// `张三 <zhang@example.com>`，没有名字时只有地址。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{name} <{}>", self.email),
            None => f.write_str(&self.email),
        }
    }
}

/// 邮件标记（IMAP system flags）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct Flags {
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
    pub draft: bool,
}

/// 列表里的一封邮件：信封 + 标记 + 正文预览，不含正文。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSummary {
    pub id: MessageId,
    pub account_id: AccountId,
    pub folder_id: FolderId,
    /// IMAP UID，在 (folder, UIDVALIDITY) 内唯一。
    pub uid: u32,
    /// RFC 5322 Message-ID（不含尖括号），回复时用于 In-Reply-To。
    pub message_id: Option<String>,
    pub subject: String,
    pub from: Option<Address>,
    /// Reply-To 地址列表（非空时回复优先使用）。
    #[serde(default)]
    pub reply_to: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    /// 发信时间，Unix 秒（UTC）。
    pub date: i64,
    /// 正文开头的一小段纯文本，列表预览用；正文没下载时为空。
    pub preview: String,
    pub flags: Flags,
    pub has_attachments: bool,
    /// RFC822.SIZE，字节。
    pub size: u32,
    /// RFC 5322 `In-Reply-To`（不含尖括号），用于会话串关联。
    #[serde(default)]
    pub in_reply_to: Option<String>,
    /// RFC 5322 `References` 原始头，用于会话串与回复链。
    #[serde(default)]
    pub references: Option<String>,
    /// 发件人是否经 `Authentication-Results`（DMARC 或 DKIM 与 From 域名对齐）验证通过。
    #[serde(default)]
    pub sender_auth_aligned: bool,
    /// 最顶层可信接收服务器的 `Authentication-Results` 是否明确报告认证失败（疑似冒充发件人）。
    #[serde(default)]
    pub sender_auth_failed: bool,
}

/// 附件信息。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// 在这封邮件的附件里的序号，下载、保存时用。
    pub index: usize,
    pub filename: String,
    pub mime_type: String,
    pub size: usize,
    /// `cid:` 引用的内嵌图片带 Content-ID。
    pub content_id: Option<String>,
    pub inline: bool,
}

/// 附件的完整二进制内容（含 `cid:` 内嵌资源），用于落盘缓存、内嵌展示与另存为。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentData {
    pub index: usize,
    pub filename: String,
    pub mime_type: String,
    pub content_id: Option<String>,
    pub inline: bool,
    pub data: Vec<u8>,
}

/// 解析后的正文。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MessageBody {
    pub text: Option<String>,
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
}

/// 写信正文格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ComposeFormat {
    /// 纯文本写信。
    Plain,
    /// Markdown 富文本写信（发信时编译为带内联样式的 `multipart/alternative` HTML + 纯文本）。
    #[default]
    Markdown,
}

/// 持久化到本地草稿箱的草稿。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedDraft {
    /// 已保存到草稿箱的邮件 id；新建草稿为 `None`。
    pub message_id: Option<MessageId>,
    pub account_id: AccountId,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    /// 可选的 HTML 引用正文（回复/转发保留原邮件格式时保存）。
    pub body_html: Option<String>,
    /// 写信格式（纯文本或 Markdown），重开草稿时无损还原编辑态。
    pub compose_format: ComposeFormat,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    /// 若是回复邮件，记录原邮件 id（发送成功后标为 `\Answered`）。
    pub reply_to_message: Option<MessageId>,
    pub attachments: Vec<AttachmentData>,
}

/// 应用界面外观主题。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

/// 界面动效偏好。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MotionPreference {
    System,
    #[default]
    Standard,
    Reduced,
}

/// 本地 MCP 服务配置（默认关闭，仅监听本机回环并按账户粒度授权，绝不静默发信）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpSettings {
    /// 是否启用本地 MCP 服务（默认关闭）。
    pub enabled: bool,
    /// 本机 Streamable HTTP 监听端口（固定绑定 `127.0.0.1`）。
    pub port: u16,
    /// 本机 HTTP 鉴权 Bearer Token（CSPRNG 64 位十六进制随机串）。
    pub auth_token: String,
    /// 授权给 MCP 访问的账户 ID 列表；未授权账户彻底不可见。
    pub allowed_account_ids: Vec<AccountId>,
    /// 是否允许 MCP 修改已读/星标状态（独立开关，默认关闭）。
    pub allow_modify_flags: bool,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 19725,
            auth_token: String::new(),
            allowed_account_ids: Vec::new(),
            allow_modify_flags: false,
        }
    }
}

/// 持久化在本地 SQLite 的应用设置。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// 关闭主窗口时最小化到系统托盘；关闭则直接退出进程。
    pub close_to_tray: bool,
    /// 不支持 IMAP IDLE 时的轮询间隔（分钟）。
    pub poll_interval_mins: u32,
    /// 界面外观主题（跟随系统 / 浅色 / 深色）。
    pub theme: ThemeMode,
    /// 动效偏好（跟随系统 / 标准动效 / 减弱动效，默认标准）。
    pub motion: MotionPreference,
    /// 是否启用新邮件系统通知。
    pub notifications_enabled: bool,
    /// 是否使用自定义右下角桌面通知弹窗（开启后替代系统默认通知，含验证码时提供一键复制）。
    pub custom_notifications: bool,
    /// 一键复制验证码后是否自动将该邮件标为已读。
    pub mark_read_on_copy_otp: bool,
    /// 阅读区是否默认以纯文本安全视图打开邮件。
    pub default_plain_text: bool,
    /// 新建邮件默认使用的写信正文格式（Markdown / 纯文本）。
    #[serde(default)]
    pub default_compose_format: ComposeFormat,
    /// 邮件列表是否使用紧凑行高（隐藏预览行）。
    #[serde(default)]
    pub compact_list: bool,
    /// 邮件列表与阅读区是否启用按主题会话串聚合视图。
    #[serde(default)]
    pub thread_view: bool,
    /// 最左侧导航侧栏是否折叠为紧凑图标栏。
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// 是否接收预览版更新（`None` 表示跟随当前运行版本：正式版默认关、预览版默认开）。
    #[serde(default)]
    pub include_prerelease_updates: Option<bool>,
    /// 用户选择「忽略此版本」后记录的版本号（仅忽略这一版，更新的版本照常提醒）。
    #[serde(default)]
    pub ignored_update_version: Option<String>,
    /// 点击发送后延迟投递的撤销缓冲秒数（0 表示关闭，直接发送；默认 5 秒）。
    #[serde(default = "default_undo_send_secs")]
    pub undo_send_secs: u32,
    /// 可选的本地 MCP 服务设置（默认关闭）。
    #[serde(default)]
    pub mcp: McpSettings,
    /// 可选的自定义更新包镜像地址模板（支持 `{tag}` 与 `{asset}`；为空时直连 GitHub）。
    /// 安全红线：期望的 SHA256 绝不经过自定义镜像，始终直连官方 GitHub 获取。
    #[serde(default)]
    pub update_download_url: Option<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            close_to_tray: true,
            poll_interval_mins: 5,
            theme: ThemeMode::System,
            motion: MotionPreference::Standard,
            notifications_enabled: true,
            custom_notifications: true,
            mark_read_on_copy_otp: false,
            default_plain_text: false,
            default_compose_format: ComposeFormat::Markdown,
            compact_list: false,
            thread_view: false,
            sidebar_collapsed: false,
            include_prerelease_updates: None,
            ignored_update_version: None,
            undo_send_secs: default_undo_send_secs(),
            mcp: McpSettings::default(),
            update_download_url: None,
        }
    }
}

fn default_undo_send_secs() -> u32 {
    5
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account_with_note(display_name: &str, email: &str, note: &str) -> Account {
        let server = ServerConfig {
            host: "mail.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        Account {
            id: 1,
            display_name: display_name.into(),
            email: email.into(),
            login: email.into(),
            imap: server.clone(),
            smtp: server,
            auth: AuthMethod::Password,
            signature: String::new(),
            note: note.into(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        }
    }

    #[test]
    fn account_source_defaults_to_direct_for_legacy_json() {
        // 旧版本导出的账户 JSON 没有 `source` 字段，应按直连处理。
        let legacy = r#"{
            "id": 7,
            "display_name": "老用户",
            "email": "old@ex.com",
            "login": "old@ex.com",
            "imap": {"host": "imap.ex.com", "port": 993, "security": "Tls"},
            "smtp": {"host": "smtp.ex.com", "port": 465, "security": "Tls"},
            "auth": "Password"
        }"#;
        let account: Account = serde_json::from_str(legacy).unwrap();
        assert_eq!(account.source, AccountSource::Direct);
        assert!(account.source.is_direct());
        assert_eq!(account.source.server_id(), None);

        // 经服务器的账户序列化往返不丢来源信息。
        let mut relay = account_with_note("李雷", "lilei@gmail.com", "");
        relay.source = AccountSource::Relay {
            server_id: 3,
            remote_account_id: 42,
        };
        let json = serde_json::to_string(&relay).unwrap();
        let back: Account = serde_json::from_str(&json).unwrap();
        assert_eq!(back, relay);
        assert!(!back.source.is_direct());
        assert_eq!(back.source.server_id(), Some(3));
    }

    #[test]
    fn sanitize_group_name_strips_controls_and_collapses_whitespace() {
        assert_eq!(sanitize_group_name("  工作\t项目\r\n组  "), "工作 项目 组");
        assert_eq!(sanitize_group_name("  \n\t "), "");
    }

    #[test]
    fn sanitize_account_note_strips_controls_and_collapses_whitespace() {
        assert_eq!(
            sanitize_account_note("  工作\t邮箱\r\n主号  "),
            "工作 邮箱 主号"
        );
        assert_eq!(sanitize_account_note("   \n\t  "), "");
        assert_eq!(sanitize_account_note("公司\x00邮箱"), "公司 邮箱");
    }

    #[test]
    fn account_labels_reflect_note_when_present() {
        let plain = account_with_note("李雷", "lilei@qq.com", "");
        assert_eq!(plain.normalized_note(), None);
        assert_eq!(plain.short_label(), "lilei");
        assert_eq!(plain.avatar_name(), "李雷");
        assert_eq!(plain.selector_label(), "李雷 <lilei@qq.com>");
        assert_eq!(plain.title_label(), "lilei@qq.com");

        let noted = account_with_note("李雷", "lilei@qq.com", " 工作邮箱 ");
        assert_eq!(noted.normalized_note(), Some("工作邮箱"));
        assert_eq!(noted.short_label(), "工作邮箱");
        assert_eq!(noted.avatar_name(), "工作邮箱");
        assert_eq!(noted.selector_label(), "工作邮箱 · 李雷 <lilei@qq.com>");
        assert_eq!(noted.title_label(), "工作邮箱（lilei@qq.com）");

        let empty_display = account_with_note("", "ops@example.com", "告警");
        assert_eq!(empty_display.selector_label(), "告警 · ops@example.com");
    }
}
