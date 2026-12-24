//! 暴露给 Dart 的数据类型：只声明，不实现任何逻辑（由 `crate::convert` 从 mail-core 的模型转换而来）。
//!
//! 约定：
//! - 主键（账户、文件夹、邮件）是本地库的 id（`i64`），不是 IMAP UID；
//! - 时间是 Unix 秒（UTC）；
//! - 带数据的变体在 Dart 侧会变成 freezed 类，这里一律拆成「普通枚举 + 可空字段」的结构体，Dart 不需要 freezed。

/// 账户的收发来源（mail-core `AccountSource`）。经服务器的账户 `imap_host` / `smtp_host` 只是服务器报的展示值。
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
    /// 邮件签名（纯文本，新邮件、回复、转发时加在正文开头）；没有时为空
    pub signature: String,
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
    /// 草稿（IMAP `\Draft` 标记，本机保存的草稿也有）：点开进写信页接着写，而不是阅读页
    pub is_draft: bool,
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
    /// 经服务器收发的账户：远程图片只经服务器的图片代理加载（下载后内嵌成 data: URI），WebView 从不直连图床
    pub remote_via_server: bool,
    /// 放行了远程图片、但这次没有经服务器代理加载（调用时 `load_proxied = false`）：界面先显示正文，
    /// 再带 `load_proxied = true` 取一次已内嵌图片的版本
    pub proxy_pending: bool,
    /// 经服务器代理加载成功的远程图片数
    pub remote_loaded: u32,
    /// 经服务器代理加载失败（或超过数量、大小上限）的远程图片数
    pub remote_failed: u32,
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

// ---------------------------------------------------------------------------
// 写信
// ---------------------------------------------------------------------------

/// 写信页的一个附件。来源二选一：
/// - 用户刚选的文件：`path` 是 App 缓存目录里的副本（绝对路径）；
/// - 本地库里某封邮件的附件：`message_id` + `index`（转发的原邮件，或草稿箱里这封草稿自己的附件）。
///
/// 保存草稿时附件数据写进库，返回的草稿里附件都换成草稿自己的（界面随后可以删掉缓存文件）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeAttachment {
    /// 显示与发出时用的文件名（发出前经 mail-core `sanitize_attachment_filename` 消毒）
    pub filename: String,
    pub mime_type: String,
    /// 字节（用 `i64`：Dart 侧是普通 `int`）
    pub size: i64,
    pub path: Option<String>,
    pub message_id: Option<i64>,
    pub index: Option<u32>,
}

/// 回复 / 转发时保留原排版的引用（原邮件有 HTML 时）。正文里不含它，发出时接在正文后面：
/// HTML 部分是「正文 + 抬头 + 原邮件 HTML」，纯文本部分是「正文 + `plain`」（与桌面端纯文本写信一致）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeQuote {
    /// 引用抬头：回复是「在 …，… 写道：」，转发是「---------- 转发的邮件 ----------」加发件人、日期、主题
    pub header: String,
    /// 纯文本引用（抬头 + 每行以 `> ` 开头的原文）；界面「改为纯文本引用」时把它并进正文
    pub plain: String,
    /// 清洗过的原邮件 HTML 片段（界面不显示，原样传回）
    pub html: String,
    /// 引用里 `cid:` 图片的数据在哪封邮件里：回复 / 转发时是原邮件，草稿箱里的草稿是草稿自己。保存草稿时按它把
    /// 用到的图片存进草稿（界面上不显示），发信时随信带上（界面原样传回）
    pub source_message_id: Option<i64>,
}

/// 写信页编辑的一封邮件：新邮件、回复、转发或草稿箱里的草稿。界面改完整份传回（保存草稿、准备发送）。
/// 收件人、抄送、密送支持中英文逗号、分号分隔，`张三 <a@b.com>` 或裸地址。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeDraft {
    /// 草稿箱里的这封草稿（本地 id）；还没保存过时为空
    pub draft_id: Option<i64>,
    pub account_id: i64,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    /// 纯文本正文（含签名；原邮件没有 HTML 时也含纯文本引用）
    pub body: String,
    pub quote: Option<ComposeQuote>,
    /// 回复的原邮件（本地 id）：发出后把它标为已回复并回写
    pub reply_to_message_id: Option<i64>,
    /// 回复时的 In-Reply-To（原邮件的 Message-ID）与 References 链
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub attachments: Vec<ComposeAttachment>,
    /// 打开时自动加在正文开头的签名段（新邮件、回复、转发）；界面换发件账户时据此替换成新账户的签名。
    /// 草稿箱里读出的草稿为空（不知道正文里哪段是签名）
    pub signature_block: String,
    /// 转发时原邮件里没能带上的附件数（本地没有附件数据，例如超过缓存上限）；界面打开时提示一次
    pub skipped_attachments: u32,
}

/// 准备发送的结果（`compose::prepare_send`）：检查通过并存进草稿箱时 `draft` 非空，之后用 `compose::send_draft` 发出；
/// 没通过时 `error` 是提示，经服务器的账户要重新配对时 `repair_server_id` 指出服务器（界面给出「重新配对」入口）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepareSendOutcome {
    pub draft: Option<ComposeDraft>,
    pub error: Option<String>,
    pub repair_server_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentInfo {
    /// 生成的 Message-ID（不含尖括号）
    pub message_id_header: String,
    /// 写进本地「已发送」的邮件 id；写入失败时为空（邮件已经发出去了）
    pub local_message_id: Option<i64>,
}

/// 发信结果（`compose::send_draft`）：成功时 `sent` 非空（草稿已删除）；失败时 `error` 是面向用户的提示，草稿留在草稿箱。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendOutcome {
    pub sent: Option<SentInfo>,
    pub error: Option<String>,
    /// 经服务器发信失败且要重新配对（设备令牌缺失、失效或证书变化）：所属服务器的本地 id，界面给出「重新配对」入口
    pub repair_server_id: Option<i64>,
}

// ---------------------------------------------------------------------------
// 邮件服务器（mail-server）
// ---------------------------------------------------------------------------

/// 解析出的配对信息（`servers::parse_pair_link`），界面用它回填「地址、配对码、指纹」三个输入框。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairLinkInfo {
    /// 规范化后的服务器地址（`https://主机[:端口]`）
    pub base_url: String,
    pub code: String,
    /// 自签名证书的指纹（`sha256:` 加 64 位十六进制）；按公共 CA 校验时为空
    pub pin: Option<String>,
}

/// 配对参数：配对链接，或者分别填写的服务器地址 + 配对码 + 可选的证书指纹。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairInput {
    /// `minimail://pair?...` 配对链接；非空时只用它，忽略下面三项
    pub link: Option<String>,
    /// 服务器地址，没写协议时按 `https://` 补全。重新配对时为空表示沿用这台服务器的地址
    pub base_url: String,
    pub code: String,
    /// 证书指纹（`sha256:` 加 64 位十六进制，可用冒号分隔）；为空表示按公共 CA 校验
    pub pin: Option<String>,
}

/// 配对失败的类别（与桌面端 `relay_ui::PairFailureKind` 一致），界面按类别显示标题与处理建议。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairFailureKind {
    /// 填写的内容不对（链接格式、地址、配对码、指纹），还没有发出请求
    Input,
    /// 配对码无效、已使用或已过期
    InvalidCode,
    /// 服务器证书与配对链接里的指纹不一致
    PinMismatch,
    /// 连不上服务器：网络不通、地址或端口不对、超时
    Unreachable,
    /// 服务器证书不受信任（自签名证书却没有给指纹）
    Untrusted,
    /// 服务器拒绝了这次配对（权限或限流）
    Rejected,
    /// 其余错误（接口版本不兼容、本地保存失败、重新配对时地址不一致等）
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairFailure {
    pub kind: PairFailureKind,
    /// 错误卡片的标题，例如「配对码无效」
    pub title: String,
    /// 内核返回的中文错误
    pub message: String,
    /// 处理建议
    pub hint: Option<String>,
}

/// 配对 / 重新配对的结果：成功时 `server` 非空，失败时 `failure` 说明原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairOutcome {
    pub server: Option<MailServerInfo>,
    pub failure: Option<PairFailure>,
}

/// 一台已配对的邮件服务器的汇总状态（与桌面端设置页的服务器列表一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerHealthKind {
    /// 名下还没有账户
    NoAccounts,
    /// 至少一个账户在长轮询（实时接收）
    Connected,
    Syncing,
    /// 都空闲或还没开始同步
    Idle,
    /// 设备令牌失效、证书变化或本机没有令牌：要重新配对
    NeedsRepair,
    /// 连接或同步出错
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailServerInfo {
    pub id: i64,
    pub name: String,
    pub base_url: String,
    /// 固定的证书指纹；按公共 CA 校验时为空
    pub tls_pin: Option<String>,
    /// 名下账户数
    pub account_count: u32,
    /// 名下账户的邮箱
    pub account_emails: Vec<String>,
    pub health: ServerHealthKind,
    /// 汇总状态的说明文字（「已连接」「需要重新配对」…）
    pub health_label: String,
    /// 要重新配对或出错时的详情
    pub health_detail: Option<String>,
    /// 添加时间，Unix 秒（UTC）
    pub created_at: i64,
}

/// 服务器上的一个账户在本机的状态（mail-core `RemoteAccountState`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteAccountStateKind {
    /// 还没添加，可以添加
    NotAdded,
    /// 已经经这台服务器添加到本机
    Added,
    /// 本机已有同一邮箱的直连账户（同一邮箱只能有一个来源）
    DirectExists,
    /// 本机已有同一邮箱、经另一台服务器收发的账户
    OtherServer,
}

/// 服务器上本设备可见的一个账户（`servers::list_remote_accounts`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAccountItem {
    /// 服务器上的账户 id（添加时传回）
    pub remote_id: i64,
    pub email: String,
    pub display_name: String,
    pub state: RemoteAccountStateKind,
    /// 能否勾选添加
    pub can_add: bool,
    /// 不能勾选（或已添加）的原因
    pub note: Option<String>,
    /// 本机对应的账户（已添加、同邮箱的直连账户或经别的服务器的账户）
    pub local_account_id: Option<i64>,
    /// 服务器上这个邮箱的同步问题（授权失效、出错）；正常时为空
    pub remote_problem: Option<String>,
}

// ---------------------------------------------------------------------------
// 新邮件通知、后台收信
// ---------------------------------------------------------------------------

/// 通知里的一封新邮件（`mailbox::new_mail_notices`、后台收信的结果）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMailNotice {
    pub message_id: i64,
    pub account_id: i64,
    /// 账户的短名称（`AccountInfo::label`）
    pub account_label: String,
    pub folder_id: i64,
    /// 发件人显示名；没有时为空，界面改用邮箱
    pub from_name: Option<String>,
    pub from_email: Option<String>,
    pub subject: String,
    /// 发信时间，Unix 秒（UTC）
    pub date: i64,
}

/// 一轮同步的结果（后台收信，或界面替后台任务做的那一轮）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncRoundReport {
    /// 这一轮收到的新邮件（收件箱里仍未读的），按账户、时间排序
    pub new_mail: Vec<NewMailNotice>,
    /// 到了时限还没同步完
    pub timed_out: bool,
    /// 参与同步的账户数（0 表示还没有账户，什么也没做）
    pub account_count: u32,
    /// 这一轮是否打开了邮件内核（界面不在、由后台任务自己打开；结束时已关闭）
    pub opened_engine: bool,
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

/// 检查更新的结果（`update::check_update`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCheck {
    /// 正在运行的版本，如 `0.5.2`
    pub current_version: String,
    /// GitHub 上的最新版，如 `0.6.0`
    pub latest_version: String,
    /// 最新版比正在运行的新
    pub newer: bool,
    /// 发布日期，如 `2026/12/24`
    pub published_at: String,
    /// 更新说明：`## ` 开头是小标题，`- ` 开头是列表项，其余是段落；不含「下载」一节
    pub notes: String,
    /// 适合这台手机的安装包大小；为空表示这个版本没有适合的安装包
    pub size: Option<i64>,
    /// 安装包已经下载过（安装前仍会再校验一次）
    pub downloaded: bool,
}

/// 下载安装包的阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateStageKind {
    /// 正在取官方校验值
    Preparing,
    /// 正在下载：`received`、`total`
    Downloading,
    /// 正在校验
    Verifying,
    /// 校验通过，可以安装：`path`
    Ready,
    /// 已取消
    Cancelled,
    /// 失败：`error`
    Failed,
}

/// 下载安装包的进度。各阶段用到的字段见 [`UpdateStageKind`]，没用到的为 0 / 空。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateProgress {
    pub kind: UpdateStageKind,
    /// 已下载的字节数
    pub received: i64,
    /// 安装包的字节数
    pub total: i64,
    /// 校验通过的安装包（绝对路径）
    pub path: Option<String>,
    pub error: Option<String>,
}
