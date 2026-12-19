//! 暴露给 Dart 的数据类型：只声明，不实现任何逻辑（由 `crate::convert` 从 mail-core 的模型转换而来）。
//!
//! 约定：
//! - 主键（账户、文件夹、邮件）是本地库的 id（`i64`），不是 IMAP UID；
//! - 时间是 Unix 秒（UTC）；
//! - 带数据的变体在 Dart 侧会变成 freezed 类，这里一律拆成「普通枚举 + 可空字段」的结构体，Dart 不需要 freezed。

/// 账户的收发来源。
///
/// 本阶段只有直连（客户端自己连 IMAP / SMTP）。经 mail-server 收发的账户由后续任务接入：
/// mail-core 合并 `Account::source` 之后，在 `crate::convert::account_info` 里按来源填这两个字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountSourceKind {
    /// 直连 IMAP / SMTP（QQ、163 等国内邮箱）
    Direct,
    /// 经某台 mail-server 收发
    Relay,
}

/// 同步引擎报告的账户状态（对应 mail-core `AccountSyncState`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStateKind {
    Idle,
    /// 正在连接或同步，`detail` 是进度文字
    Syncing,
    /// 已在收件箱进入 IMAP IDLE 实时监听
    Listening,
    /// 认证失败（密码 / 授权码错误或已失效），引擎已停止自动重试，等用户更新凭据
    AuthFailed,
    /// 连接或同步出错，引擎会按退避自动重试；`detail` 是错误信息
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountStatus {
    pub kind: SyncStateKind,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountInfo {
    pub id: i64,
    pub email: String,
    /// 发信时显示的名字
    pub display_name: String,
    /// 列表里显示的短名称：有备注用备注，否则取邮箱 `@` 前的部分
    pub label: String,
    pub source: AccountSourceKind,
    /// 经服务器的账户所属的 mail-server（本地 id）；直连为空
    pub server_id: Option<i64>,
    pub imap_host: String,
    pub smtp_host: String,
    /// 最近一次收到的同步状态；引擎还没报告过时为 `Idle`
    pub status: AccountStatus,
}

/// 收发信服务器的加密方式（mail-core `Security`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerSecurity {
    /// 直接 TLS（IMAPS 993 / SMTPS 465），界面显示「SSL/TLS」
    Tls,
    /// 明文连上后用 STARTTLS 升级（IMAP 143 / SMTP 587）
    StartTls,
    /// 不加密（只建议用于本机测试服务器）
    None,
}

/// 一台收信或发信服务器（手动设置用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSettings {
    /// 主机名或 IP，不带 `imaps://` 之类的前缀
    pub host: String,
    /// 1–65535；用 `u32` 是为了让超出范围的输入也能传进来、由 Rust 统一校验并给出提示
    pub port: u32,
    pub security: ServerSecurity,
}

/// 手动填写服务器的直连账户。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualAccountRequest {
    pub email: String,
    /// 登录用户名；为空时用邮箱地址（与桌面端向导一致）
    pub login: Option<String>,
    /// 密码 / 授权码，原样保存（自定义邮箱的普通密码可能含空格，不做清理）
    pub secret: String,
    pub display_name: Option<String>,
    pub imap: ServerSettings,
    pub smtp: ServerSettings,
}

/// 按邮箱后缀匹配到的服务商预设（mail-core `preset.rs`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderInfo {
    pub name: String,
    /// 「授权码」「应用专用密码」等
    pub secret_label: String,
    /// 怎样开启 IMAP / SMTP、去哪里申请授权码
    pub secret_hint: String,
    /// 官方申请页（浏览器打开），没有时为空
    pub guide_url: Option<String>,
    pub imap_host: String,
    pub imap_port: u32,
    pub imap_security: ServerSecurity,
    pub smtp_host: String,
    pub smtp_port: u32,
    pub smtp_security: ServerSecurity,
}

/// 连接测试结果（mail-core `ProbeReport`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub imap_ok: bool,
    pub imap_detail: String,
    pub smtp_ok: bool,
    pub smtp_detail: String,
}

/// 添加直连账户的结果：
/// - 测试通过（或跳过测试）并已保存：`account` 非空；
/// - 测试没通过：`account` 为空、`probe` 给出详情，没有保存（界面可以让用户选择「仍然保存」再调一次并跳过测试）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddAccountOutcome {
    pub account: Option<AccountInfo>,
    pub probe: Option<ProbeOutcome>,
}

/// 文件夹用途（mail-core `FolderRole`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderRoleKind {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
    Flagged,
    All,
    Important,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderInfo {
    pub id: i64,
    pub account_id: i64,
    /// 服务器上的完整路径（已解码），如 `INBOX`、`工作/项目A`
    pub path: String,
    /// 界面显示名：特殊文件夹用统一中文名（「收件箱」「已发送」…），其它取路径最后一段
    pub name: String,
    pub role: FolderRoleKind,
    /// 嵌套深度：`INBOX` 为 0，`工作/项目A` 为 1
    pub depth: u32,
    /// `false` 表示只是层级容器，不能打开
    pub selectable: bool,
    pub unread: u32,
    pub total: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressInfo {
    pub name: Option<String>,
    pub email: String,
}

/// 列表里的一封邮件（信封 + 标记 + 预览，不含正文）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageItem {
    pub id: i64,
    pub account_id: i64,
    pub folder_id: i64,
    pub subject: String,
    pub from: Option<AddressInfo>,
    /// 发信时间，Unix 秒（UTC）
    pub date: i64,
    /// 正文开头的一小段纯文本；正文没下载时为空
    pub preview: String,
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
    pub has_attachments: bool,
}

/// 本地库里的一页邮件，新的在前。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessagePage {
    pub items: Vec<MessageItem>,
    /// 本地库里这一页之后还有邮件；为 `false` 时再往下翻要调 `load_older` 从服务器回填
    pub has_more_local: bool,
}

/// 单封邮件的详情（不含正文）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageDetail {
    pub item: MessageItem,
    pub to: Vec<AddressInfo>,
    pub cc: Vec<AddressInfo>,
    /// 本机发出的邮件记下的密送；大多数邮件为空
    pub bcc: Vec<AddressInfo>,
    pub reply_to: Vec<AddressInfo>,
    /// RFC 5322 Message-ID（不含尖括号）
    pub message_id_header: Option<String>,
    /// RFC822.SIZE，字节
    pub size: u32,
    /// 本地是否已缓存正文
    pub has_body: bool,
    /// 删除时是否彻底删除（已在「已删除」里，或账户没有「已删除」文件夹）；界面据此决定要不要二次确认
    pub delete_is_permanent: bool,
    /// 发件人认证明确失败（疑似冒充）
    pub sender_auth_failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentInfo {
    /// 在这封邮件的附件里的序号
    pub index: u32,
    /// 邮件里声明的原始文件名（可能含路径、Bidi 控制字符，只用于排查，界面显示 `safe_name`）
    pub filename: String,
    /// 消毒后的文件名（mail-core `sanitize_attachment_filename`：去掉路径、Bidi / 零宽控制字符、非法字符）
    pub safe_name: String,
    pub mime_type: String,
    /// 字节（用 `i64`：Dart 侧是普通 `int`，`u64` 会变成 `BigInt`）
    pub size: i64,
    /// 正文里用 `cid:` 引用的内嵌资源（显示在正文里，不列进附件）
    pub inline: bool,
    /// 危险扩展名（可执行程序、脚本、含宏文档等，mail-core `is_dangerous_attachment_ext`）：打开前醒目警告
    pub dangerous: bool,
    /// 安装包类附件（`.apk` 等）：不允许直接打开（相当于桌面端拒绝直接运行 `.exe`）
    pub open_blocked: bool,
}

/// 已下载的正文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyInfo {
    /// 纯文本正文：有 text/plain 用它，只有 HTML 时由 mail-core 的 `content::Document` 转成纯文本
    pub text: String,
    /// 原始 HTML（未清理，不能直接显示）。阅读页用 `reader::get_html_body` 取整理后的文档
    pub html: Option<String>,
    pub attachments: Vec<AttachmentInfo>,
}

/// 交给 WebView 的 HTML 正文（`reader::get_html_body`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlBody {
    /// 完整的 HTML 文档：第一个元素是 CSP（禁止脚本、框架、插件、表单提交；远程图片按 `remote_allowed` 放行），
    /// `cid:` 内嵌图片已换成 data: URI，链接地址已换成 `link_prefix` + `links` 的下标
    pub html: String,
    /// 正文里点链接时 WebView 导航到的地址前缀，后面跟 `links` 的下标
    pub link_prefix: String,
    pub links: Vec<BodyLink>,
    /// 正文引用的远程图片数（`<img>`、背景图、CSS `url()`）
    pub remote_images: u32,
    /// 这次是否放行了远程图片：本封邮件用户选了「显示远程图片」，或发件人在信任列表里且本封通过 DMARC / DKIM 对齐认证
    pub remote_allowed: bool,
    /// 发件人地址；没有发件人时为空
    pub sender_email: Option<String>,
    /// 发件人在远程图片信任列表里（与桌面端共用 `trusted_senders`）
    pub sender_trusted: bool,
    /// 发件人在信任列表里，但这封邮件没有通过 DMARC / DKIM 对齐认证，所以没有自动放行（防 From 伪造）
    pub sender_trusted_unverified: bool,
    /// 因超过大小上限没有显示的 `cid:` 内嵌图片数
    pub inline_omitted: u32,
}

/// 正文里的一个链接：真实地址与链接文字（反钓鱼比对用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyLink {
    pub href: String,
    /// 链接文字（已压缩空白）；图片链接等没有文字时为空
    pub text: Option<String>,
}

/// 打开链接前的检查结果（mail-core `security::inspect_link`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkCheck {
    /// 解析并重新序列化后的完整地址，确认框显示、确认后打开的都是它
    pub url: String,
    /// `http` / `https` 链接的真实主机名（小写 / Punycode）；`mailto:` 为空
    pub host: Option<String>,
    pub is_mailto: bool,
    /// `mailto:` 的收件人（不含 `?subject=` 等参数）
    pub mailto_address: Option<String>,
    /// 钓鱼风险说明（链接文字与真实域名不一致、地址带用户名段、国际化编码域名）；没有明显风险时为空
    pub warning: Option<String>,
}

/// 写到缓存目录里的附件（`attachments::export_attachment`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportedAttachment {
    /// 文件的完整路径
    pub path: String,
    pub safe_name: String,
    pub mime_type: String,
    pub size: i64,
    pub dangerous: bool,
}

/// 打开一封邮件（桌面端 `select_message`）的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedMessage {
    pub detail: MessageDetail,
    /// 本地已缓存的正文；为空时看 `body_requested`
    pub body: Option<BodyInfo>,
    /// 已向同步引擎请求下载正文，结果经事件流的 `BodyReady` / `BodyFailed` 通知
    pub body_requested: bool,
}

/// 写信内容（纯文本）。收件人支持中英文逗号、分号分隔，`张三 <a@b.com>` 或裸地址。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendRequest {
    pub account_id: i64,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentInfo {
    /// 生成的 Message-ID（不含尖括号）
    pub message_id_header: String,
    /// 写进本地「已发送」的邮件 id；写入失败时为空（邮件已经发出去了）
    pub local_message_id: Option<i64>,
}

/// 同步事件的种类（对应 mail-core `SyncEvent`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailEventKind {
    /// 账户状态变化：`account_id`、`status`
    AccountState,
    /// 账户的文件夹列表或计数变了：`account_id`
    FoldersUpdated,
    /// 文件夹里的邮件变了：`account_id`、`folder_id`
    MessagesUpdated,
    /// 收件箱增量同步到新的未读邮件：`account_id`、`folder_id`、`message_ids`
    NewMail,
    /// 正文下载完成：`message_id`
    BodyReady,
    /// 正文下载失败：`message_id`、`error`
    BodyFailed,
    /// 某条写操作被服务器拒绝，本地已回滚：`account_id`、`folder_id`（可空）、`error`
    OperationFailed,
    /// 历史邮件回填完成：`account_id`、`folder_id`、`added`、`has_more`
    OlderLoaded,
}

/// 推给 Dart 的同步事件。各种类用到的字段见 [`MailEventKind`]，没用到的为空 / 0 / false。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailEvent {
    pub kind: MailEventKind,
    pub account_id: Option<i64>,
    pub folder_id: Option<i64>,
    pub message_id: Option<i64>,
    pub message_ids: Vec<i64>,
    pub status: Option<AccountStatus>,
    pub error: Option<String>,
    pub added: u32,
    pub has_more: bool,
}
