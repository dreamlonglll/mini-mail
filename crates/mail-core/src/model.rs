//! 邮件内核与界面共用的数据模型。
//!
//! 这些类型是 `mail-core` 对外的契约：界面只读它们，不关心它们来自 SQLite 缓存、
//! IMAP 还是演示数据。

use serde::{Deserialize, Serialize};

/// 本地数据库里账户的主键。
pub type AccountId = i64;
/// 本地数据库里文件夹的主键。
pub type FolderId = i64;
/// 本地数据库里邮件的主键（不是 IMAP UID，也不是 RFC 5322 的 Message-ID）。
pub type MessageId = i64;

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
}

/// 文件夹的用途，来自 IMAP SPECIAL-USE（RFC 6154）或按名字猜测。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum FolderRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
    Flagged,
    #[default]
    Other,
}

impl FolderRole {
    /// 侧栏排序用：收件箱在最前，其他自定义文件夹在最后。
    pub fn order(self) -> u8 {
        match self {
            FolderRole::Inbox => 0,
            FolderRole::Flagged => 1,
            FolderRole::Drafts => 2,
            FolderRole::Sent => 3,
            FolderRole::Archive => 4,
            FolderRole::Junk => 5,
            FolderRole::Trash => 6,
            FolderRole::Other => 7,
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
            FolderRole::Other => return None,
        })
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
    #[default]
    System,
    Standard,
    Reduced,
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
    /// 动效偏好（跟随系统 / 标准动效 / 减弱动效）。
    pub motion: MotionPreference,
    /// 是否启用新邮件系统通知。
    pub notifications_enabled: bool,
    /// 阅读区是否默认以纯文本安全视图打开邮件。
    pub default_plain_text: bool,
    /// 邮件列表是否使用紧凑行高（隐藏预览行）。
    #[serde(default)]
    pub compact_list: bool,
    /// 是否接收预览版更新（`None` 表示跟随当前运行版本：正式版默认关、预览版默认开）。
    #[serde(default)]
    pub include_prerelease_updates: Option<bool>,
    /// 用户选择「忽略此版本」后记录的版本号（仅忽略这一版，更新的版本照常提醒）。
    #[serde(default)]
    pub ignored_update_version: Option<String>,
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
            motion: MotionPreference::System,
            notifications_enabled: true,
            default_plain_text: false,
            compact_list: false,
            include_prerelease_updates: None,
            ignored_update_version: None,
            update_download_url: None,
        }
    }
}
