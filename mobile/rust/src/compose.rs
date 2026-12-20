//! 写信：新邮件、回复、全部回复、转发、草稿（保存、读取、删除）、发送前检查与发出、往来联系人（收件人补全）。
//!
//! 流程照搬桌面端（`crates/mini-mail/src/compose.rs`、`app/compose_glue.rs`）；回复 / 转发预填的收件人、主题与引用规则在
//! mail-core 的 `reply` 模块，两端共用：
//! - 写信页编辑一份 [`ComposeDraft`]：正文是纯文本（含签名）。原邮件有 HTML 时，回复 / 转发保留原排版引用
//!   （[`ComposeQuote`]），发出时拼成 `multipart/alternative`，与桌面端纯文本写信模式一致；
//! - **点发送先存进草稿箱，再从草稿箱发出**（[`MailService::prepare_send`] → [`MailService::send_draft`]）：撤销发送的
//!   那几秒里、发信途中 App 被系统杀掉，邮件都还在草稿箱。发出后删掉草稿；失败时草稿留着，界面可以「重新编辑」；
//! - 附件来源二选一：用户选的文件（App 缓存目录里的副本），或本地库里某封邮件的附件（转发的原邮件、草稿自己）。
//!   保存草稿时附件数据写进库，之后都是草稿自己的附件；附件没变时只更新文字（`Store::save_draft_keep_attachments`），
//!   自动保存不必每次都把附件重写一遍；
//! - 草稿里保留排版的引用：`body_html` 存清洗过的原邮件 HTML，前面加一段 HTML 注释记下引用抬头与纯文本引用
//!   （mail-core `reply::encode_draft_quote`，与桌面端同一种写法）。不认识注释的旧版本读草稿时清洗会去掉它，不受影响；
//! - 引用里的 `cid:` 图片（mail-core `reply::quote_inline_images` 挑选）：保存草稿时从原邮件复制进草稿，排在普通附件
//!   后面、带着原来的 Content-ID（写信页的附件列表不显示），发信时作为内嵌部分随信发出；改成纯文本引用后不再保存、
//!   不再发出。本机没有数据的图片从引用里去掉；
//! - 草稿只存在本机（与桌面端一致，不上传到服务器的「草稿箱」）。
//!
//! 发信按账户来源选路（[`SendRoute`]）：直连 `send_mail_blocking_with_auth` → `record_sent_message` → `queue_append_sent`；
//! 经服务器 `RelaySendTarget::resolve` → `send_outgoing_via_server_blocking` → `record_sent_message`（**不**排
//! `AppendSent`，服务器发信时已按服务商规则追加到「已发送」）；回复的原邮件 `queue_set_answered`；最后 `flush_pending_ops`。

use std::path::Path;
use std::time::Duration;

use chrono::{Datelike, Local, TimeZone};
use mail_core::model::{
    Account, AccountId, AccountSource, Address, AttachmentData, ComposeFormat, FolderId,
    FolderRole, MailServerId, MessageBody, MessageId, MessageSummary, SavedDraft,
};
use mail_core::relay::send::{RelaySendError, RelaySendTarget, send_outgoing_via_server_blocking};
use mail_core::reply::{self, QuotedDraft};
use mail_core::security::sanitize_attachment_filename;
use mail_core::smtp::{
    OutgoingAttachment, OutgoingMessage, SentReceipt, SmtpAuth, build_reply_html, guess_mime_type,
    parse_recipient_input, sanitize_quoted_html, send_mail_blocking_with_auth,
};
use mail_core::store::Store;
use mail_core::vault::Credential;

use crate::api::models::{
    AddressInfo, ComposeAttachment, ComposeDraft, ComposeQuote, PrepareSendOutcome, SendOutcome,
    SentInfo,
};
use crate::body_html::mentions_cid;
use crate::convert;
use crate::service::{MailService, text};

/// 用户选的单个附件上限：25 MiB（与桌面端 `compose.rs` 的 `MAX_ATTACHMENT_BYTES` 一致，匹配主流邮箱服务商的 SMTP 限制）。
/// Dart 侧选文件时按同一个数先拦下（`lib/ui/compose/attachments.dart` 的 `kMaxAttachmentBytes`）。
pub(crate) const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
/// SMTP 发信超时（与桌面端 `compose.rs` 的 `SEND_TIMEOUT` 一致）。
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// 发信失败：提示文字，以及要重新配对的服务器。
pub(crate) struct SendFailure {
    message: String,
    repair_server_id: Option<MailServerId>,
}

impl From<String> for SendFailure {
    fn from(message: String) -> Self {
        SendFailure {
            message,
            repair_server_id: None,
        }
    }
}

impl From<&str> for SendFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

/// 一封信按账户来源走哪条路发出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendRoute {
    /// 直连：用本机凭据连 SMTP，发出后排 `AppendSent` 保存到服务器的「已发送」
    Smtp,
    /// 经服务器：`POST /v1/send`，服务器负责追加到「已发送」
    Relay { server_id: MailServerId },
}

impl SendRoute {
    pub(crate) fn of(account: &Account) -> SendRoute {
        match account.source {
            AccountSource::Direct => SendRoute::Smtp,
            AccountSource::Relay { server_id, .. } => SendRoute::Relay { server_id },
        }
    }
}

/// 本地时区的完整时间 `2026年12月20日 周日 14:32`，用在引用抬头里（与桌面端 `mini-mail/src/format.rs::full_date` 同一写法）。
fn full_date(ts: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
    let Some(date) = Local.timestamp_opt(ts, 0).single() else {
        return String::new();
    };
    format!(
        "{}年{}月{}日 {} {}",
        date.year(),
        date.month(),
        date.day(),
        WEEKDAYS[date.weekday().num_days_from_monday() as usize],
        date.format("%H:%M"),
    )
}

/// 签名段：空一行后是签名；没有签名时为空（与桌面端新建、回复、转发时一致）。
fn signature_block(signature: &str) -> String {
    let signature = signature.trim();
    if signature.is_empty() {
        String::new()
    } else {
        format!("\n\n{signature}")
    }
}

fn empty_draft(account_id: AccountId) -> ComposeDraft {
    ComposeDraft {
        draft_id: None,
        account_id,
        to: String::new(),
        cc: String::new(),
        bcc: String::new(),
        subject: String::new(),
        body: String::new(),
        quote: None,
        reply_to_message_id: None,
        in_reply_to: None,
        references: None,
        attachments: Vec::new(),
        signature_block: String::new(),
        skipped_attachments: 0,
    }
}

/// 回复 / 转发的预填内容 → 写信草稿：原邮件有 HTML 时保留原排版引用（正文只放签名），否则把纯文本引用接在签名后面
/// （与桌面端 `compose_glue.rs::apply_quote` 一致）。
fn quoted_draft(account: &Account, quoted: QuotedDraft) -> ComposeDraft {
    let block = signature_block(&account.signature);
    let (body, quote) = match quoted.quoted_html {
        Some(html) => (
            block.clone(),
            Some(ComposeQuote {
                header: quoted.quote_header,
                plain: quoted.quoted_plain,
                html,
                source_message_id: None,
            }),
        ),
        None => (format!("{block}\n\n{}", quoted.quoted_plain), None),
    };
    ComposeDraft {
        to: quoted.to.join(", "),
        cc: quoted.cc.join(", "),
        subject: quoted.subject,
        body,
        quote,
        in_reply_to: quoted.in_reply_to,
        references: quoted.references,
        signature_block: block,
        ..empty_draft(account.id)
    }
}

/// 草稿里保留排版的引用 → `body_html`：清洗过的原邮件 HTML，前面一段注释记下抬头与纯文本引用（与桌面端同一种写法）。
fn encode_quote(quote: &ComposeQuote) -> String {
    reply::encode_draft_quote(&quote.header, &quote.plain, &quote.html)
}

/// [`encode_quote`] 的反向。没有这段注释时（别的客户端、旧版本桌面端存的草稿）返回 `None`。
fn decode_quote(body_html: &str) -> Option<ComposeQuote> {
    let quote = reply::decode_draft_quote(body_html)?;
    Some(ComposeQuote {
        header: quote.header,
        plain: quote.plain,
        html: sanitize_quoted_html(&quote.html),
        source_message_id: None,
    })
}

/// 草稿箱里的一封草稿拆开后的样子。
struct SplitDraft {
    /// 写信草稿：附件是草稿自己的（界面上的附件列表）
    draft: ComposeDraft,
    /// 普通附件的数据，顺序同 `draft.attachments`
    attachments: Vec<AttachmentData>,
    /// 带 Content-ID 的内嵌资源（引用用到的图片），界面上不显示
    inline: Vec<AttachmentData>,
}

/// 草稿箱里的草稿 → 写信草稿与附件数据。写信页只编辑纯文本：`cid:` 内嵌资源不进附件列表，单独放着，
/// 保留排版的引用发信时从里面挑用到的图片。
fn split_saved(saved: SavedDraft) -> SplitDraft {
    let draft_id = saved.message_id;
    let quote = saved
        .body_html
        .as_deref()
        .and_then(decode_quote)
        .map(|q| ComposeQuote {
            source_message_id: draft_id,
            ..q
        });
    let mut body = saved.body;
    if quote.is_none() && body.trim().is_empty() {
        // 别的客户端存的、只有 HTML 的草稿：取 HTML 里的文字接着写
        if let Some(html) = saved.body_html.filter(|h| !h.trim().is_empty()) {
            body = convert::plain_text(&MessageBody {
                text: None,
                html: Some(html),
                attachments: Vec::new(),
            });
        }
    }
    let (inline, data): (Vec<AttachmentData>, Vec<AttachmentData>) = saved
        .attachments
        .into_iter()
        .partition(|a| a.content_id.is_some());
    let attachments = data
        .iter()
        .map(|a| ComposeAttachment {
            filename: sanitize_attachment_filename(&a.filename),
            mime_type: a.mime_type.clone(),
            size: i64::try_from(a.data.len()).unwrap_or(i64::MAX),
            path: None,
            message_id: draft_id,
            index: u32::try_from(a.index).ok(),
        })
        .collect();
    let draft = ComposeDraft {
        draft_id,
        account_id: saved.account_id,
        to: saved.to,
        cc: saved.cc,
        bcc: saved.bcc,
        subject: saved.subject,
        body,
        quote,
        reply_to_message_id: saved.reply_to_message,
        in_reply_to: saved.in_reply_to,
        references: saved.references,
        attachments,
        signature_block: String::new(),
        skipped_attachments: 0,
    };
    SplitDraft {
        draft,
        attachments: data,
        inline,
    }
}

/// 写信草稿 → 存草稿用的 [`SavedDraft`]（不含附件，由调用方填）。写信页只有纯文本格式。
fn saved_draft(draft: &ComposeDraft) -> SavedDraft {
    SavedDraft {
        message_id: draft.draft_id,
        account_id: draft.account_id,
        to: draft.to.clone(),
        cc: draft.cc.clone(),
        bcc: draft.bcc.clone(),
        subject: draft.subject.clone(),
        body: draft.body.clone(),
        body_html: draft
            .quote
            .as_ref()
            .filter(|q| !q.html.trim().is_empty())
            .map(encode_quote),
        compose_format: ComposeFormat::Plain,
        in_reply_to: draft.in_reply_to.clone(),
        references: draft.references.clone(),
        reply_to_message: draft.reply_to_message_id,
        attachments: Vec::new(),
    }
}

/// 解析好的收件人、抄送、密送。
struct Recipients {
    to: Vec<Address>,
    cc: Vec<Address>,
    bcc: Vec<Address>,
}

/// 收件人、抄送、密送（与桌面端 `build_outgoing` 的提示一致），至少要有一位。
fn recipients(draft: &ComposeDraft) -> Result<Recipients, String> {
    let to = parse_recipient_input(&draft.to).map_err(|e| format!("收件人格式有误：{e}"))?;
    let cc = parse_recipient_input(&draft.cc).map_err(|e| format!("抄送格式有误：{e}"))?;
    let bcc = parse_recipient_input(&draft.bcc).map_err(|e| format!("密送格式有误：{e}"))?;
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err("请至少填写一位收件人".into());
    }
    Ok(Recipients { to, cc, bcc })
}

/// 写信草稿 → 待发邮件（桌面端 `ComposeState::build_outgoing` 的纯文本分支）：保留排版的引用拼成 HTML 正文，
/// 纯文本部分是正文后面接上纯文本引用。`inline` 是草稿里存的内嵌资源：引用用到的图片按原 Content-ID 作为内嵌部分
/// 发出，取不到的图片从引用里去掉；没有保留排版的引用时一张都不带。
fn build_outgoing(
    account: &Account,
    draft: &ComposeDraft,
    attachments: Vec<AttachmentData>,
    inline: Vec<AttachmentData>,
) -> Result<OutgoingMessage, String> {
    let Recipients { to, cc, bcc } = recipients(draft)?;
    let body = &draft.body;
    let (body_text, body_html, images) =
        match draft.quote.as_ref().filter(|q| !q.html.trim().is_empty()) {
            Some(quote) => {
                let (quote_html, images) =
                    reply::quote_inline_images(&quote.html, inline, |a| a.content_id.as_deref());
                let plain = if quote.plain.trim().is_empty() || body.contains(quote.plain.trim()) {
                    body.clone()
                } else if body.trim().is_empty() {
                    quote.plain.clone()
                } else {
                    format!("{}\n\n{}", body.trim_end(), quote.plain)
                };
                (
                    plain,
                    Some(build_reply_html(body, &quote.header, &quote_html)),
                    images,
                )
            }
            None => (body.clone(), None, Vec::new()),
        };
    Ok(OutgoingMessage {
        from: Address::new(&account.display_name, &account.email),
        to,
        cc,
        bcc,
        subject: draft.subject.trim().to_owned(),
        body_text,
        body_html,
        in_reply_to: draft.in_reply_to.clone(),
        references: draft.references.clone(),
        attachments: attachments
            .into_iter()
            .map(|a| OutgoingAttachment {
                filename: a.filename,
                mime_type: a.mime_type,
                data: a.data,
                content_id: None,
            })
            .chain(images.into_iter().map(|a| OutgoingAttachment {
                filename: a.filename,
                mime_type: a.mime_type,
                data: a.data,
                content_id: a.content_id,
            }))
            .collect(),
        calendar_part: None,
    })
}

/// 附件在提示里显示的名字。
fn shown_name(att: &ComposeAttachment) -> String {
    sanitize_attachment_filename(&att.filename)
}

/// 发出的附件类型：按扩展名猜（与桌面端添加附件一致）；猜不出时用文件选择器报的类型（只认 `类型/子类型` 的写法）。
fn outgoing_mime(filename: &str, declared: &str) -> String {
    let guessed = guess_mime_type(filename);
    if guessed != "application/octet-stream" {
        return guessed.to_owned();
    }
    let declared = declared.trim();
    let valid = declared.split_once('/').is_some_and(|(kind, sub)| {
        let token = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "!#$&-^_.+".contains(c))
        };
        token(kind) && token(sub)
    });
    if valid {
        declared.to_ascii_lowercase()
    } else {
        guessed.to_owned()
    }
}

/// 读用户选的文件（不持数据库锁）：必须是绝对路径的普通文件，不超过 [`MAX_ATTACHMENT_BYTES`]。
fn read_file(att: &ComposeAttachment, path: &str) -> Result<AttachmentData, String> {
    let shown = shown_name(att);
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(format!("附件「{shown}」的文件路径无效，请移除后重新添加"));
    }
    let too_large = || format!("附件「{shown}」超过 25 MB，邮件服务商通常不接收这么大的附件");
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("读取附件「{shown}」失败（{e}），请移除后重新添加"))?;
    if !meta.is_file() {
        return Err(format!("附件「{shown}」不是文件，请移除后重新添加"));
    }
    if meta.len() > MAX_ATTACHMENT_BYTES {
        return Err(too_large());
    }
    let data = std::fs::read(path)
        .map_err(|e| format!("读取附件「{shown}」失败（{e}），请移除后重新添加"))?;
    if data.len() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(too_large());
    }
    Ok(AttachmentData {
        index: 0,
        mime_type: outgoing_mime(&shown, &att.mime_type),
        filename: shown,
        content_id: None,
        inline: false,
        data,
    })
}

/// 先读出所有文件来源的附件（不持数据库锁）；库里的附件留到持锁时读。
fn read_files(list: &[ComposeAttachment]) -> Result<Vec<Option<AttachmentData>>, String> {
    list.iter()
        .map(|att| match att.path.as_deref() {
            Some(path) => read_file(att, path).map(Some),
            None => Ok(None),
        })
        .collect()
}

/// 补上库里的附件（转发的原邮件、草稿自己），按界面上的顺序排好序号。
fn load_attachments(
    store: &Store,
    list: &[ComposeAttachment],
    files: Vec<Option<AttachmentData>>,
) -> Result<Vec<AttachmentData>, String> {
    let mut out = Vec::with_capacity(list.len());
    for (i, (att, file)) in list.iter().zip(files).enumerate() {
        let mut data = match (file, att.message_id, att.index) {
            (Some(file), _, _) => file,
            (None, Some(message_id), Some(index)) => {
                let row = store
                    .attachment_data(message_id, index as usize)
                    .map_err(|e| format!("读取附件「{}」失败：{e:#}", shown_name(att)))?
                    .ok_or_else(|| {
                        format!(
                            "附件「{}」的数据已不在本机（原邮件可能已删除），请移除后重新添加",
                            shown_name(att)
                        )
                    })?;
                let filename = sanitize_attachment_filename(&row.filename);
                AttachmentData {
                    index: 0,
                    mime_type: if row.mime_type.trim().is_empty() {
                        guess_mime_type(&filename).to_owned()
                    } else {
                        row.mime_type
                    },
                    filename,
                    content_id: None,
                    inline: false,
                    data: row.data,
                }
            }
            _ => return Err(format!("附件「{}」的来源无效", shown_name(att))),
        };
        data.index = i;
        out.push(data);
    }
    Ok(out)
}

/// 本机存有数据的一个内嵌资源（只是位置，不含数据）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct InlineRef {
    message_id: MessageId,
    index: usize,
    content_id: String,
}

/// 一封邮件里带 Content-ID、本机存有数据的资源（读正文里的附件清单，不读数据）。
fn inline_refs(store: &Store, message_id: MessageId) -> Result<Vec<InlineRef>, String> {
    let metas = store
        .body(message_id)
        .map_err(text)?
        .map(|b| b.attachments)
        .unwrap_or_default();
    if metas.iter().all(|m| m.content_id.is_none()) {
        return Ok(Vec::new());
    }
    let stored = store.stored_attachment_indexes(message_id).map_err(text)?;
    Ok(metas
        .into_iter()
        .filter_map(|m| {
            let content_id = m.content_id?;
            stored.contains(&m.index).then_some(InlineRef {
                message_id,
                index: m.index,
                content_id,
            })
        })
        .collect())
}

/// 保留排版的引用用到的内嵌图片（保存草稿时一起存下）：先找草稿自己存下的，再找引用的来源邮件（回复 / 转发的原邮件）；
/// 只含本机有数据的，同一个 Content-ID 只取一张。没有保留排版的引用时为空。
fn quote_image_refs(store: &Store, draft: &ComposeDraft) -> Result<Vec<InlineRef>, String> {
    let Some(quote) = draft.quote.as_ref().filter(|q| mentions_cid(&q.html)) else {
        return Ok(Vec::new());
    };
    let mut sources = Vec::with_capacity(2);
    sources.extend(draft.draft_id);
    if let Some(id) = quote.source_message_id
        && !sources.contains(&id)
    {
        sources.push(id);
    }
    let mut refs = Vec::new();
    for id in sources {
        refs.extend(inline_refs(store, id)?);
    }
    Ok(reply::quote_inline_images(&quote.html, refs, |r| Some(r.content_id.as_str())).1)
}

/// 读出要随草稿存下的引用图片，序号接在普通附件后面（`start` 起）。数据已经不在的跳过：发信时引用里会去掉这张图。
fn load_quote_images(
    store: &Store,
    images: &[InlineRef],
    start: usize,
) -> Result<Vec<AttachmentData>, String> {
    let mut out = Vec::with_capacity(images.len());
    for image in images {
        let Some(row) = store
            .attachment_data(image.message_id, image.index)
            .map_err(|e| format!("读取引用里的图片失败：{e:#}"))?
        else {
            continue;
        };
        out.push(AttachmentData {
            index: start + out.len(),
            filename: sanitize_attachment_filename(&row.filename),
            mime_type: row.mime_type,
            content_id: Some(image.content_id.clone()),
            inline: true,
            data: row.data,
        });
    }
    Ok(out)
}

/// 界面传回的附件就是草稿里已存的那些、顺序也没变，引用用到的图片也正好是草稿里存着的那几张：保存时只更新文字，
/// 不重写附件。草稿里先存普通附件（界面上的顺序），后面是引用的图片。
fn attachments_unchanged(store: &Store, draft: &ComposeDraft) -> Result<bool, String> {
    let Some(id) = draft.draft_id else {
        return Ok(false);
    };
    let same_refs = draft.attachments.iter().enumerate().all(|(i, a)| {
        a.path.is_none() && a.message_id == Some(id) && a.index == u32::try_from(i).ok()
    });
    if !same_refs {
        return Ok(false);
    }
    let Some(msg) = store.message(id).map_err(text)? else {
        return Ok(false);
    };
    if msg.account_id != draft.account_id || !is_drafts_folder(store, msg.folder_id)? {
        return Ok(false);
    }
    let regular = draft.attachments.len();
    let images = quote_image_refs(store, draft)?;
    let stored = store.stored_attachment_indexes(id).map_err(text)?;
    if stored.len() != regular + images.len()
        || !stored[..regular].iter().enumerate().all(|(i, &s)| s == i)
    {
        return Ok(false);
    }
    let mut own: Vec<usize> = images
        .iter()
        .filter(|r| r.message_id == id)
        .map(|r| r.index)
        .collect();
    own.sort_unstable();
    Ok(own.len() == images.len() && own == stored[regular..])
}

fn is_drafts_folder(store: &Store, folder_id: FolderId) -> Result<bool, String> {
    Ok(store
        .folder(folder_id)
        .map_err(text)?
        .is_some_and(|f| f.role == FolderRole::Drafts))
}

impl MailService {
    fn compose_account(&self, account_id: AccountId) -> Result<Account, String> {
        self.store()
            .account(account_id)
            .map_err(text)?
            .ok_or_else(|| "请先选择有效的发件账户".to_owned())
    }

    /// 新邮件：发件账户的签名放在正文开头（空一行后是签名，光标停在最前面）。
    pub(crate) fn new_draft(&self, account_id: AccountId) -> Result<ComposeDraft, String> {
        let account = self.compose_account(account_id)?;
        let block = signature_block(&account.signature);
        Ok(ComposeDraft {
            body: block.clone(),
            signature_block: block,
            ..empty_draft(account.id)
        })
    }

    /// 原邮件、它所属的账户（回复、转发默认用这个账户发出）、纯文本正文（没下载正文时用预览）、HTML 正文。
    fn quote_source(
        &self,
        message_id: MessageId,
    ) -> Result<(MessageSummary, Account, String, Option<String>), String> {
        let store = self.store();
        let msg = store
            .message(message_id)
            .map_err(text)?
            .ok_or_else(|| "这封邮件已不存在".to_owned())?;
        let account = store
            .account(msg.account_id)
            .map_err(text)?
            .ok_or_else(|| "这封邮件所属的账户已不存在".to_owned())?;
        let body = store.body(message_id).map_err(text)?;
        let plain = body
            .as_ref()
            .map(convert::plain_text)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| msg.preview.clone());
        let html = body.and_then(|b| b.html).filter(|h| !h.trim().is_empty());
        Ok((msg, account, plain, html))
    }

    /// 回复 / 全部回复（`all`）：收件人、主题、引用见 mail-core `reply`；发出后原邮件标为已回复。
    pub(crate) fn reply_draft(
        &self,
        message_id: MessageId,
        all: bool,
    ) -> Result<ComposeDraft, String> {
        let (msg, account, plain, html) = self.quote_source(message_id)?;
        let quoted = reply::reply(
            &msg,
            &plain,
            html.as_deref(),
            &account.email,
            all,
            &full_date(msg.date),
        );
        let mut draft = ComposeDraft {
            reply_to_message_id: Some(msg.id),
            ..quoted_draft(&account, quoted)
        };
        self.bind_quote_images(&mut draft, msg.id)?;
        Ok(draft)
    }

    /// 保留排版的引用里的 `cid:` 图片：记下数据在原邮件 `source` 里（保存草稿时复制进草稿）；本机没有数据的图片
    /// 从引用里去掉，免得发出去是裂图。
    fn bind_quote_images(&self, draft: &mut ComposeDraft, source: MessageId) -> Result<(), String> {
        let Some(quote) = draft.quote.as_mut() else {
            return Ok(());
        };
        quote.source_message_id = Some(source);
        if mentions_cid(&quote.html) {
            let refs = inline_refs(&self.store(), source)?;
            quote.html =
                reply::quote_inline_images(&quote.html, refs, |r| Some(r.content_id.as_str())).0;
        }
        Ok(())
    }

    /// 转发：带上原邮件的普通附件（不含正文里的内嵌图片）；本地没有数据的附件不带，个数记在 `skipped_attachments`。
    pub(crate) fn forward_draft(&self, message_id: MessageId) -> Result<ComposeDraft, String> {
        let (msg, account, plain, html) = self.quote_source(message_id)?;
        let quoted = reply::forward(&msg, &plain, html.as_deref(), &full_date(msg.date));
        let mut draft = quoted_draft(&account, quoted);
        self.bind_quote_images(&mut draft, msg.id)?;
        let store = self.store();
        let metas = store
            .body(msg.id)
            .map_err(text)?
            .map(|b| b.attachments)
            .unwrap_or_default();
        let stored = store.stored_attachment_indexes(msg.id).map_err(text)?;
        for meta in metas.iter().filter(|a| !a.inline || a.content_id.is_none()) {
            if stored.contains(&meta.index) {
                draft.attachments.push(ComposeAttachment {
                    filename: sanitize_attachment_filename(&meta.filename),
                    mime_type: meta.mime_type.clone(),
                    size: i64::try_from(meta.size).unwrap_or(i64::MAX),
                    path: None,
                    message_id: Some(msg.id),
                    index: u32::try_from(meta.index).ok(),
                });
            } else {
                draft.skipped_attachments += 1;
            }
        }
        Ok(draft)
    }

    /// 草稿箱里的一封草稿（接着写）。
    ///
    /// 别的客户端存到服务器上的草稿，正文可能还没下载到本机：这时先请求下载、报错让界面稍后再开，
    /// 不打开一封空白的草稿（接着写、发出去会丢掉原来的正文）。本机存的草稿总带着正文。
    pub(crate) fn load_draft(&self, draft_id: MessageId) -> Result<ComposeDraft, String> {
        let (saved, has_body) = {
            let store = self.store();
            let saved = store
                .load_draft(draft_id)
                .map_err(text)?
                .ok_or_else(|| "这封草稿已不存在（可能已经发出或删除）".to_owned())?;
            (saved, store.body(draft_id).map_err(text)?.is_some())
        };
        if !has_body {
            self.fetch_body(draft_id)?;
            return Err("这封草稿的正文还没下载到本机，正在下载，请稍后再打开".into());
        }
        Ok(split_saved(saved).draft)
    }

    /// 存进草稿箱（新建或更新），返回保存后的草稿：有了 `draft_id`，附件都换成草稿自己的，引用的图片也存进了草稿。
    ///
    /// 附件没变时只更新文字；换了发件账户时草稿搬到新账户的草稿箱。草稿箱的列表与计数随即刷新。
    pub(crate) fn save_draft(&self, draft: &ComposeDraft) -> Result<ComposeDraft, String> {
        // 用户选的文件先在锁外读完
        let files = read_files(&draft.attachments)?;
        let mut store = self.store();
        if store.account(draft.account_id).map_err(text)?.is_none() {
            return Err("请先选择有效的发件账户".into());
        }
        let previous = draft
            .draft_id
            .and_then(|id| store.message(id).ok().flatten())
            .map(|m| (m.account_id, m.folder_id));
        let mut saved = saved_draft(draft);
        let kept = if attachments_unchanged(&store, draft)? {
            match store.save_draft_keep_attachments(&saved) {
                Ok(id) => Some(id),
                Err(err) => {
                    log::warn!("只更新草稿文字失败，改为整份保存：{err:#}");
                    None
                }
            }
        } else {
            None
        };
        let (id, attachments) = match kept {
            Some(id) => (id, draft.attachments.clone()),
            None => {
                // 普通附件在前（界面上的顺序），引用的图片接在后面；数据都在保存（可能删掉旧草稿）之前读出来
                let mut list = load_attachments(&store, &draft.attachments, files)?;
                let images = quote_image_refs(&store, draft)?;
                list.extend(load_quote_images(&store, &images, list.len())?);
                saved.attachments = list;
                let id = store
                    .save_draft(&saved)
                    .map_err(|e| format!("保存草稿失败：{e:#}"))?;
                let attachments = saved
                    .attachments
                    .iter()
                    .filter(|a| a.content_id.is_none())
                    .map(|a| ComposeAttachment {
                        filename: a.filename.clone(),
                        mime_type: a.mime_type.clone(),
                        size: i64::try_from(a.data.len()).unwrap_or(i64::MAX),
                        path: None,
                        message_id: Some(id),
                        index: u32::try_from(a.index).ok(),
                    })
                    .collect();
                (id, attachments)
            }
        };
        let folder = store.message(id).map_err(text)?.map(|m| m.folder_id);
        drop(store);
        if let Some(folder) = folder {
            self.notify_local_change(draft.account_id, &[folder]);
        }
        if let Some((account_id, folder_id)) = previous
            && (account_id, Some(folder_id)) != (draft.account_id, folder)
        {
            // 换了发件账户：旧账户草稿箱里的那封已删掉
            self.notify_local_change(account_id, &[folder_id]);
        }
        Ok(ComposeDraft {
            draft_id: Some(id),
            attachments,
            // 引用的图片现在存在草稿自己里
            quote: draft.quote.clone().map(|q| ComposeQuote {
                source_message_id: Some(id),
                ..q
            }),
            ..draft.clone()
        })
    }

    /// 删除草稿箱里的一封草稿（「丢弃」）。只删本机的这封；已经不在了不算错。
    pub(crate) fn delete_draft(&self, draft_id: MessageId) -> Result<(), String> {
        let (account_id, folder_id) = {
            let mut store = self.store();
            let Some(msg) = store.message(draft_id).map_err(text)? else {
                return Ok(());
            };
            if !msg.flags.draft && !is_drafts_folder(&store, msg.folder_id)? {
                return Err("只能删除草稿箱里的草稿".into());
            }
            store
                .delete_draft(draft_id)
                .map_err(|e| format!("删除草稿失败：{e:#}"))?;
            (msg.account_id, msg.folder_id)
        };
        self.notify_local_change(account_id, &[folder_id]);
        Ok(())
    }

    /// 准备发送：检查收件人与发信路线（不联网），再存进草稿箱。通过后由 [`Self::send_draft`] 发出
    /// （界面先给几秒撤销的机会）；没通过时什么也不存。
    pub(crate) fn prepare_send(&self, draft: &ComposeDraft) -> PrepareSendOutcome {
        match self.try_prepare_send(draft) {
            Ok(saved) => PrepareSendOutcome {
                draft: Some(saved),
                error: None,
                repair_server_id: None,
            },
            Err(failure) => PrepareSendOutcome {
                draft: None,
                error: Some(failure.message),
                repair_server_id: failure.repair_server_id,
            },
        }
    }

    fn try_prepare_send(&self, draft: &ComposeDraft) -> Result<ComposeDraft, SendFailure> {
        let account = self.compose_account(draft.account_id)?;
        recipients(draft)?;
        // 与桌面端撤回发送一样：先确认取得到发信路线（缺凭据、缺设备令牌时当场提示），再进撤销等待
        match SendRoute::of(&account) {
            SendRoute::Smtp => {
                self.smtp_secret(&account)?;
            }
            SendRoute::Relay { server_id } => {
                self.relay_target(&account, server_id)?;
            }
        }
        Ok(self.save_draft(draft)?)
    }

    /// 发出草稿箱里的一封草稿，阻塞到发送完成（由 flutter_rust_bridge 的线程池执行）。成功后删掉草稿、写入本地
    /// 「已发送」；失败时草稿留着。经服务器发信要重新配对时结果带上服务器。
    pub(crate) fn send_draft(&self, draft_id: MessageId) -> SendOutcome {
        match self.try_send_draft(draft_id) {
            Ok(sent) => SendOutcome {
                sent: Some(sent),
                error: None,
                repair_server_id: None,
            },
            Err(failure) => SendOutcome {
                sent: None,
                error: Some(failure.message),
                repair_server_id: failure.repair_server_id,
            },
        }
    }

    fn try_send_draft(&self, draft_id: MessageId) -> Result<SentInfo, SendFailure> {
        let (
            account,
            SplitDraft {
                draft,
                attachments,
                inline,
            },
            original,
        ) = {
            let store = self.store();
            let saved = store.load_draft(draft_id).map_err(text)?.ok_or(
                "这封邮件已不在草稿箱里（可能已经发出或删除），请到「已发送」或「草稿箱」里确认",
            )?;
            let account = store
                .account(saved.account_id)
                .map_err(text)?
                .ok_or("请先选择有效的发件账户")?;
            let original = match saved.reply_to_message {
                Some(id) => store.message(id).map_err(text)?,
                None => None,
            };
            (account, split_saved(saved), original)
        };
        let outgoing = build_outgoing(&account, &draft, attachments, inline)?;
        let route = SendRoute::of(&account);
        let receipt = match route {
            SendRoute::Smtp => self.send_via_smtp(&account, &outgoing)?,
            SendRoute::Relay { server_id } => {
                self.send_via_relay(&account, server_id, &outgoing)?
            }
        };
        Ok(self.finish_sent(
            &account,
            route,
            &outgoing,
            receipt,
            original.as_ref(),
            draft_id,
        ))
    }

    /// 直连账户的密码 / 授权码。每次发信前重新读取凭据文件（与桌面端一致，拿到同步引擎可能刚刷新过的内容）。
    fn smtp_secret(&self, account: &Account) -> Result<String, SendFailure> {
        match self.open_vault()?.get(account.id) {
            Some(Credential::Password { secret }) => Ok(secret.clone()),
            // 手机端只能添加密码 / 授权码账户；OAuth2（含令牌刷新）留给后续任务
            Some(Credential::OAuth2 { .. }) => {
                Err("该账户使用浏览器授权登录，手机端暂不支持用它发信".into())
            }
            None => Err("未找到该账户的发信凭据，请重新添加账户".into()),
        }
    }

    fn send_via_smtp(
        &self,
        account: &Account,
        outgoing: &OutgoingMessage,
    ) -> Result<SentReceipt, SendFailure> {
        let secret = self.smtp_secret(account)?;
        Ok(send_mail_blocking_with_auth(
            &account.smtp,
            &account.login,
            SmtpAuth::Password(&secret),
            outgoing,
            SEND_TIMEOUT,
        )
        .map_err(text)?)
    }

    /// 经服务器的发信目标（服务器、令牌、服务器上的账户 id），持锁取出。令牌缺失、失效或证书变化时指出要重新配对的服务器。
    fn relay_target(
        &self,
        account: &Account,
        server_id: MailServerId,
    ) -> Result<RelaySendTarget, SendFailure> {
        let store = self.store();
        let vault = self.open_vault()?;
        RelaySendTarget::resolve(&store, &vault, account).map_err(|e| relay_failure(e, server_id))
    }

    /// 经服务器：取出发信目标后放锁再发（网络失败时用同一个幂等键重试，服务器保证只发一次）。
    fn send_via_relay(
        &self,
        account: &Account,
        server_id: MailServerId,
        outgoing: &OutgoingMessage,
    ) -> Result<SentReceipt, SendFailure> {
        let target = self.relay_target(account, server_id)?;
        send_outgoing_via_server_blocking(&target, outgoing)
            .map_err(|e| relay_failure(e, server_id))
    }

    /// 发出后（桌面端 `finish_sent_mail`）：先写本地「已发送」让用户立即可见（记下密送），删掉草稿；直连再把 IMAP APPEND
    /// 持久化进 pending_ops（经服务器的不排，服务器已追加）；回复的原邮件标为已回复并回写。最后让界面重读受影响的文件夹。
    fn finish_sent(
        &self,
        account: &Account,
        route: SendRoute,
        outgoing: &OutgoingMessage,
        receipt: SentReceipt,
        original: Option<&MessageSummary>,
        draft_id: MessageId,
    ) -> SentInfo {
        let mut store = self.store();
        let draft_folder = store.message(draft_id).ok().flatten().map(|m| m.folder_id);
        let local_message_id =
            match store.record_sent_message(account.id, outgoing, &receipt.message_id) {
                Ok(id) => Some(id),
                Err(err) => {
                    log::warn!("写入本地已发送失败：{err:#}");
                    None
                }
            };
        let sent_folder = local_message_id
            .and_then(|id| store.message(id).ok().flatten())
            .map(|m| m.folder_id);
        if let Err(err) = store.delete_draft(draft_id) {
            log::warn!("邮件已发出，删除草稿失败：{err:#}");
        }
        let mut flush = Vec::new();
        if route == SendRoute::Smtp {
            match store.queue_append_sent(
                account.id,
                local_message_id,
                Some(&receipt.message_id),
                &receipt.raw_rfc5322,
            ) {
                Ok(_) => flush.push(account.id),
                Err(err) => log::error!("持久化已发送 APPEND 任务失败：{err:#}"),
            }
        }
        if let Some(original) = original {
            match store.queue_set_answered(original.id, true) {
                Ok(true) => flush.push(original.account_id),
                Ok(false) => {}
                Err(err) => log::warn!("标记原邮件已回复失败：{err:#}"),
            }
        }
        drop(store);
        flush.sort_unstable();
        flush.dedup();
        {
            let engine = self.engine();
            for account_id in flush {
                engine.flush_pending_ops(account_id);
            }
        }
        let folders: Vec<FolderId> = [sent_folder, draft_folder].into_iter().flatten().collect();
        self.notify_local_change(account.id, &folders);
        if let Some(original) = original.filter(|m| !m.flags.answered) {
            self.notify_local_change(original.account_id, &[original.folder_id]);
        }
        SentInfo {
            message_id_header: receipt.message_id,
            local_message_id,
        }
    }

    /// 往来联系人（写信时补全收件人）：按邮箱去重，有名字的优先，最近往来的在前（mail-core `known_contacts`）。
    pub(crate) fn known_contacts(&self, limit: u32) -> Result<Vec<AddressInfo>, String> {
        let list = self
            .store()
            .known_contacts(limit.clamp(1, 1000) as usize)
            .map_err(text)?;
        Ok(convert::addresses(&list))
    }
}

fn relay_failure(err: RelaySendError, server_id: MailServerId) -> SendFailure {
    SendFailure {
        repair_server_id: err.needs_repair().then_some(server_id),
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Receiver;

    use mail_core::model::{Attachment, Flags};
    use mail_core::smtp::build_mime_message;
    use mail_core::vault::Credential;

    use super::*;
    use crate::api::models::{MailEvent, MailEventKind};
    use crate::service::tests::{channel_sink, local_account, seed_messages};

    fn summary(account_id: AccountId, folder_id: FolderId, uid: u32) -> MessageSummary {
        MessageSummary {
            id: 0,
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("orig-{uid}@example.com")),
            subject: "季度汇报".into(),
            from: Some(Address::new("王芳", "wang@example.com")),
            reply_to: Vec::new(),
            to: vec![
                Address::new("", "seed@example.com"),
                Address::new("同事", "peer@example.com"),
            ],
            cc: vec![Address::new("", "boss@example.com")],
            date: 1_765_700_000,
            preview: "预览".into(),
            flags: Flags::default(),
            has_attachments: true,
            size: 2048,
            in_reply_to: None,
            references: Some("<root@example.com>".into()),
            sender_auth_aligned: true,
            sender_auth_failed: false,
        }
    }

    /// 收件箱里放一封带 HTML 正文、一个普通附件、一张内嵌图片，以及一个本地没有数据的大附件的邮件。
    fn seed_original(
        service: &MailService,
        account_id: AccountId,
        folder_id: FolderId,
    ) -> MessageId {
        let mut store = service.store();
        let id = store
            .upsert_message(&summary(account_id, folder_id, 300), Some(7))
            .unwrap();
        let meta = |index: usize, name: &str, size: usize, cid: Option<&str>| Attachment {
            index,
            filename: name.into(),
            mime_type: "application/octet-stream".into(),
            size,
            content_id: cid.map(str::to_owned),
            inline: cid.is_some(),
        };
        store
            .save_body(
                id,
                &MessageBody {
                    text: Some("Q4 营收\n增长 20%".into()),
                    html: Some("<p>Q4 营收</p><img src=\"cid:logo@x\"><script>x()</script>".into()),
                    attachments: vec![
                        meta(0, "报表.xlsx", 5, None),
                        meta(1, "logo.png", 3, Some("logo@x")),
                        meta(2, "录像.mp4", 999_999_999, None),
                    ],
                },
            )
            .unwrap();
        let data = |index: usize, name: &str, bytes: &[u8], cid: Option<&str>| AttachmentData {
            index,
            filename: name.into(),
            mime_type: "application/octet-stream".into(),
            content_id: cid.map(str::to_owned),
            inline: cid.is_some(),
            data: bytes.to_vec(),
        };
        store
            .save_attachments(
                id,
                &[
                    data(0, "报表.xlsx", b"SHEET", None),
                    data(1, "logo.png", b"PNG", Some("logo@x")),
                ],
            )
            .unwrap();
        id
    }

    fn service_with_account() -> (
        tempfile::TempDir,
        std::sync::Arc<MailService>,
        Account,
        FolderId,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let service = MailService::open(dir.path().join("data")).unwrap();
        let (account, inbox, ..) = seed_messages(&service, 0);
        (dir, service, account, inbox)
    }

    fn drafts_folder(service: &MailService, account_id: AccountId) -> FolderId {
        service
            .store()
            .folders_of(account_id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Drafts)
            .unwrap()
            .id
    }

    fn picked_file(dir: &Path, name: &str, bytes: &[u8]) -> ComposeAttachment {
        let path = dir.join(format!("picked-{name}"));
        std::fs::write(&path, bytes).unwrap();
        ComposeAttachment {
            filename: name.into(),
            mime_type: "application/x-unknown".into(),
            size: bytes.len() as i64,
            path: Some(path.display().to_string()),
            message_id: None,
            index: None,
        }
    }

    #[test]
    fn new_draft_starts_with_signature_block() {
        let (_dir, service, account, _) = service_with_account();
        let plain = service.new_draft(account.id).unwrap();
        assert_eq!(plain.body, "");
        assert_eq!(plain.signature_block, "");

        let info = service
            .update_account_profile(account.id, "  李雷 ", "-- \n李雷\n")
            .unwrap();
        assert_eq!(info.display_name, "李雷");
        assert_eq!(info.signature, "-- \n李雷\n");
        let draft = service.new_draft(account.id).unwrap();
        assert_eq!(draft.body, "\n\n-- \n李雷");
        assert_eq!(draft.signature_block, draft.body);
        assert_eq!(draft.account_id, account.id);
        assert!(service.new_draft(999_999).is_err());
        assert!(service.update_account_profile(999_999, "x", "").is_err());
    }

    #[test]
    fn reply_and_forward_prefill_like_desktop() {
        let (_dir, service, account, inbox) = service_with_account();
        service
            .update_account_profile(account.id, "我", "签名")
            .unwrap();
        let original = seed_original(&service, account.id, inbox);

        // 回复：原邮件有 HTML，保留原排版引用；正文只有签名
        let reply = service.reply_draft(original, false).unwrap();
        assert_eq!(reply.to, "wang@example.com");
        assert_eq!(reply.cc, "");
        assert_eq!(reply.subject, "Re: 季度汇报");
        assert_eq!(reply.body, "\n\n签名");
        assert_eq!(reply.signature_block, "\n\n签名");
        assert_eq!(reply.reply_to_message_id, Some(original));
        assert_eq!(reply.in_reply_to.as_deref(), Some("orig-300@example.com"));
        assert_eq!(
            reply.references.as_deref(),
            Some("<root@example.com> <orig-300@example.com>")
        );
        let quote = reply.quote.as_ref().unwrap();
        assert!(
            quote.header.starts_with("在 2025年12月14日"),
            "{}",
            quote.header
        );
        assert!(quote.header.ends_with("王芳 <wang@example.com> 写道："));
        assert!(quote.plain.ends_with("> Q4 营收\n> 增长 20%\n"));
        assert!(!quote.html.contains("<script"));
        assert!(reply.attachments.is_empty(), "回复不带附件");

        // 全部回复：不抄送自己（seed@example.com）
        let all = service.reply_draft(original, true).unwrap();
        assert_eq!(all.cc, "peer@example.com, boss@example.com");

        // 转发：带普通附件（不带内嵌图片），本地没有数据的大附件记个数
        let fwd = service.forward_draft(original).unwrap();
        assert_eq!(fwd.to, "");
        assert_eq!(fwd.subject, "Fwd: 季度汇报");
        assert_eq!(fwd.reply_to_message_id, None);
        assert!(fwd.quote.as_ref().unwrap().header.contains("转发的邮件"));
        assert_eq!(fwd.attachments.len(), 1);
        assert_eq!(fwd.attachments[0].filename, "报表.xlsx");
        assert_eq!(fwd.attachments[0].message_id, Some(original));
        assert_eq!(fwd.attachments[0].index, Some(0));
        assert_eq!(fwd.skipped_attachments, 1);

        // 原邮件只有纯文本：引用接在签名后面，没有保留排版的引用
        let mut plain = summary(account.id, inbox, 301);
        plain.reply_to = vec![Address::new("客服", "support@example.com")];
        let plain_id = service.store().upsert_message(&plain, Some(7)).unwrap();
        service
            .store()
            .save_body(
                plain_id,
                &MessageBody {
                    text: Some("你好".into()),
                    html: None,
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        let reply = service.reply_draft(plain_id, false).unwrap();
        assert_eq!(reply.to, "support@example.com", "有 Reply-To 时回复它");
        assert!(reply.quote.is_none());
        assert!(reply.body.starts_with("\n\n签名\n\n在 "));
        assert!(reply.body.ends_with("写道：\n> 你好\n"));
        // 还没下载正文：用预览文字引用
        let mut bare = summary(account.id, inbox, 302);
        bare.preview = "只有预览".into();
        let bare_id = service.store().upsert_message(&bare, Some(7)).unwrap();
        assert!(
            service
                .reply_draft(bare_id, false)
                .unwrap()
                .body
                .ends_with("> 只有预览\n")
        );
        assert!(service.reply_draft(999_999, false).is_err());
    }

    #[test]
    fn server_draft_without_body_is_not_opened_blank() {
        let (_dir, service, account, _) = service_with_account();
        // 别的客户端存到服务器上的草稿：同步来了头信息，正文还没下载
        let drafts = drafts_folder(&service, account.id);
        let mut remote = summary(account.id, drafts, 500);
        remote.subject = "网页版写了一半".into();
        remote.flags.draft = true;
        let id = service.store().upsert_message(&remote, Some(9)).unwrap();
        let err = service.load_draft(id).unwrap_err();
        assert!(err.contains("正文还没下载"), "{err}");

        // 正文下载好以后就能接着写
        service
            .store()
            .save_body(
                id,
                &MessageBody {
                    text: Some("写了一半的正文".into()),
                    html: None,
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        let draft = service.load_draft(id).unwrap();
        assert_eq!(draft.body, "写了一半的正文");
        assert_eq!(draft.subject, "网页版写了一半");
        assert_eq!(draft.draft_id, Some(id));
    }

    #[test]
    fn drafts_round_trip_with_quote_and_attachments() {
        let (dir, service, account, inbox) = service_with_account();
        let original = seed_original(&service, account.id, inbox);
        let (sink, rx) = channel_sink();
        service.set_event_sink(sink);
        let drafts = drafts_folder(&service, account.id);

        // 转发 + 再选一个文件：第一次保存把附件数据写进库，返回的附件都换成草稿自己的
        let mut draft = service.forward_draft(original).unwrap();
        draft.to = "a@example.com".into();
        draft.body = "请看附件".into();
        draft
            .attachments
            .push(picked_file(dir.path(), "说明.txt", b"hello"));
        let saved = service.save_draft(&draft).unwrap();
        let id = saved.draft_id.unwrap();
        assert_eq!(saved.attachments.len(), 2);
        for (i, att) in saved.attachments.iter().enumerate() {
            assert_eq!(att.path, None);
            assert_eq!(att.message_id, Some(id));
            assert_eq!(att.index, Some(i as u32));
        }
        assert_eq!(saved.attachments[1].filename, "说明.txt");
        assert_eq!(saved.attachments[1].mime_type, "text/plain");
        assert_eq!(saved.attachments[1].size, 5);
        assert_drafts_refreshed(&rx, account.id, drafts);
        // 引用里的内嵌图片存进了草稿（排在普通附件后面），界面上的附件列表里没有它
        let quote = saved.quote.as_ref().unwrap();
        assert_eq!(quote.source_message_id, Some(id));
        assert_eq!(
            draft.quote.as_ref().unwrap().source_message_id,
            Some(original)
        );
        let logo = service.store().attachment_data(id, 2).unwrap().unwrap();
        assert_eq!(logo.content_id.as_deref(), Some("logo@x"));
        assert_eq!(logo.data, b"PNG");

        // 读回来：引用（抬头、纯文本、HTML）原样还原
        let loaded = service.load_draft(id).unwrap();
        assert_eq!(loaded.quote, saved.quote);
        assert_eq!(loaded.body, "请看附件");
        assert_eq!(loaded.to, "a@example.com");
        assert_eq!(loaded.attachments, saved.attachments);
        assert_eq!(loaded.signature_block, "");
        assert!(service.load_draft(original).unwrap().quote.is_none());

        // 附件没变：只更新文字
        let store = service.store();
        assert!(attachments_unchanged(&store, &saved).unwrap());
        drop(store);
        let mut edited = saved.clone();
        edited.subject = "改过的主题".into();
        let again = service.save_draft(&edited).unwrap();
        assert_eq!(again.draft_id, Some(id));
        assert_eq!(again.attachments, saved.attachments);
        assert_eq!(service.load_draft(id).unwrap().subject, "改过的主题");

        // 移除第一个附件：整份重写，序号跟着变
        let mut removed = again.clone();
        removed.attachments.remove(0);
        let store = service.store();
        assert!(!attachments_unchanged(&store, &removed).unwrap());
        drop(store);
        let after = service.save_draft(&removed).unwrap();
        assert_eq!(after.attachments.len(), 1);
        assert_eq!(after.attachments[0].index, Some(0));
        assert_eq!(after.attachments[0].filename, "说明.txt");
        let data = service.store().attachment_data(id, 0).unwrap().unwrap();
        assert_eq!(data.data, b"hello");
        assert_eq!(
            service.load_draft(id).unwrap().attachments,
            after.attachments
        );

        // 换发件账户：草稿搬到新账户的草稿箱，附件跟着走
        let other = service
            .save_account(
                &local_account("other@example.com"),
                Credential::Password { secret: "x".into() },
            )
            .unwrap();
        let mut moved = after.clone();
        moved.account_id = other.id;
        let moved = service.save_draft(&moved).unwrap();
        let new_id = moved.draft_id.unwrap();
        assert!(service.store().message(id).unwrap().is_none());
        let message = service.store().message(new_id).unwrap().unwrap();
        assert_eq!(message.account_id, other.id);
        assert_eq!(message.folder_id, drafts_folder(&service, other.id));
        assert_eq!(
            service
                .store()
                .attachment_data(new_id, 0)
                .unwrap()
                .unwrap()
                .data,
            b"hello"
        );

        // 删除：只能删草稿
        service.delete_draft(new_id).unwrap();
        assert!(service.store().message(new_id).unwrap().is_none());
        service.delete_draft(new_id).unwrap();
        assert_eq!(
            service.delete_draft(original).unwrap_err(),
            "只能删除草稿箱里的草稿"
        );
        assert!(service.load_draft(new_id).is_err());
    }

    fn assert_drafts_refreshed(rx: &Receiver<MailEvent>, account_id: AccountId, drafts: FolderId) {
        let events: Vec<(MailEventKind, Option<i64>)> = rx
            .try_iter()
            .filter(|ev| ev.account_id == Some(account_id))
            .filter(|ev| {
                matches!(
                    ev.kind,
                    MailEventKind::MessagesUpdated | MailEventKind::FoldersUpdated
                )
            })
            .map(|ev| (ev.kind, ev.folder_id))
            .collect();
        assert_eq!(
            events,
            vec![
                (MailEventKind::MessagesUpdated, Some(drafts)),
                (MailEventKind::FoldersUpdated, None)
            ]
        );
    }

    #[test]
    fn prepare_send_checks_before_saving() {
        let (dir, service, account, _) = service_with_account();
        let mut draft = service.new_draft(account.id).unwrap();

        let outcome = service.prepare_send(&draft);
        assert_eq!(outcome.error.as_deref(), Some("请至少填写一位收件人"));
        assert_eq!(outcome.repair_server_id, None);
        assert!(outcome.draft.is_none());

        draft.to = "不是地址".into();
        let error = service.prepare_send(&draft).error.unwrap();
        assert!(error.starts_with("收件人格式有误"), "{error}");

        // 太大的文件：读之前按大小拦下（稀疏文件，不真的写 25 MB）
        draft.to = "a@example.com".into();
        let big = dir.path().join("big.bin");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_ATTACHMENT_BYTES + 1)
            .unwrap();
        draft.attachments.push(ComposeAttachment {
            filename: "big.bin".into(),
            mime_type: String::new(),
            size: (MAX_ATTACHMENT_BYTES + 1) as i64,
            path: Some(big.display().to_string()),
            message_id: None,
            index: None,
        });
        let error = service.prepare_send(&draft).error.unwrap();
        assert!(error.contains("超过 25 MB"), "{error}");
        draft.attachments[0].path = Some("relative/big.bin".into());
        assert!(
            service
                .prepare_send(&draft)
                .error
                .unwrap()
                .contains("路径无效")
        );
        draft.attachments.clear();

        // 没有发信凭据：当场提示，不进撤销等待
        let no_credential = service
            .store()
            .add_account(&local_account("nocred@example.com"))
            .unwrap();
        let mut orphan = draft.clone();
        orphan.account_id = no_credential.id;
        assert_eq!(
            service.prepare_send(&orphan).error.as_deref(),
            Some("未找到该账户的发信凭据，请重新添加账户")
        );
        let drafts = drafts_folder(&service, account.id);
        assert!(
            service
                .list_messages(drafts, 0, 10)
                .unwrap()
                .items
                .is_empty(),
            "没通过检查时什么也不存"
        );

        // 通过：存进草稿箱，返回带 id 的草稿
        let ready = service.prepare_send(&draft);
        assert_eq!(ready.error, None);
        let saved = ready.draft.unwrap();
        assert!(saved.draft_id.is_some());
        let listed = service.list_messages(drafts, 0, 10).unwrap().items;
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_draft);
    }

    #[test]
    fn direct_send_failure_keeps_draft() {
        let (_dir, service, account, _) = service_with_account();
        let mut draft = service.new_draft(account.id).unwrap();
        draft.to = "a@example.com".into();
        draft.subject = "主题".into();
        let saved = service.prepare_send(&draft).draft.unwrap();
        let id = saved.draft_id.unwrap();

        // 测试账户的 SMTP 端口没有进程监听：连不上，草稿留着，不写「已发送」
        let outcome = service.send_draft(id);
        assert!(outcome.sent.is_none());
        assert!(outcome.error.is_some());
        assert_eq!(outcome.repair_server_id, None);
        assert!(service.load_draft(id).is_ok());
        assert!(
            service
                .store()
                .list_pending_ops(account.id)
                .unwrap()
                .is_empty()
        );

        // 草稿已经不在了
        service.delete_draft(id).unwrap();
        let outcome = service.send_draft(id);
        assert!(outcome.error.unwrap().contains("已不在草稿箱里"));
    }

    #[test]
    fn outgoing_message_appends_quote_like_desktop() {
        let (dir, service, account, inbox) = service_with_account();
        let original = seed_original(&service, account.id, inbox);
        let mut draft = service.reply_draft(original, false).unwrap();
        draft.body = format!("好的，收到。{}", draft.body);
        draft
            .attachments
            .push(picked_file(dir.path(), "回执.pdf", b"%PDF"));
        let saved = service.save_draft(&draft).unwrap();
        let SplitDraft {
            draft,
            attachments,
            inline,
        } = split_saved(
            service
                .store()
                .load_draft(saved.draft_id.unwrap())
                .unwrap()
                .unwrap(),
        );
        assert_eq!(inline.len(), 1, "引用用到的 logo 存在草稿里");
        let outgoing = build_outgoing(&account, &draft, attachments, inline.clone()).unwrap();
        let quote = draft.quote.as_ref().unwrap();
        assert_eq!(
            outgoing.body_text,
            format!("好的，收到。\n\n{}", quote.plain)
        );
        let html = outgoing.body_html.as_deref().unwrap();
        assert!(html.contains("好的，收到。"));
        assert!(html.contains("<blockquote"));
        assert!(html.contains("<p>Q4 营收</p>"));
        assert!(html.contains("写道："));
        assert!(html.contains("cid:logo@x"));
        assert_eq!(outgoing.attachments.len(), 2);
        assert_eq!(outgoing.attachments[0].filename, "回执.pdf");
        assert_eq!(outgoing.attachments[0].mime_type, "application/pdf");
        assert_eq!(outgoing.attachments[0].content_id, None);
        assert_eq!(outgoing.attachments[1].filename, "logo.png");
        assert_eq!(
            outgoing.attachments[1].content_id.as_deref(),
            Some("logo@x"),
            "引用里的图片按原 Content-ID 作为内嵌部分发出"
        );
        assert_eq!(
            outgoing.in_reply_to.as_deref(),
            Some("orig-300@example.com")
        );
        let raw = build_mime_message(&outgoing).unwrap().raw_rfc5322;
        let raw = String::from_utf8_lossy(&raw);
        assert!(raw.contains("multipart/alternative"));
        assert!(raw.contains("multipart/related"));
        assert!(raw.contains("Content-ID: <logo@x>"));
        assert!(raw.contains("In-Reply-To: <orig-300@example.com>"));

        // 「改为纯文本引用」后：没有 HTML 部分，纯文本原样
        let mut plain = draft.clone();
        plain.body = format!("{}\n\n{}", plain.body, quote.plain);
        plain.quote = None;
        let outgoing = build_outgoing(&account, &plain, Vec::new(), inline).unwrap();
        assert_eq!(outgoing.body_html, None);
        assert_eq!(outgoing.body_text, plain.body);
        assert!(
            outgoing.attachments.is_empty(),
            "没有 HTML 引用时不带内嵌图片"
        );
    }

    /// 引用里的内嵌图片跟着引用走：本机没有数据的图片从引用里去掉；保存后存在草稿里；附件没变时只更新文字也不丢；
    /// 改成纯文本引用后不再保存、不再发出。
    #[test]
    fn quote_images_follow_the_quote() {
        let (_dir, service, account, inbox) = service_with_account();
        // 原邮件引用了两张图：logo 在本机有数据，chart 没下载到
        let mut summary = summary(account.id, inbox, 310);
        summary.message_id = Some("img-310@example.com".into());
        let original = service.store().upsert_message(&summary, Some(7)).unwrap();
        let meta = |index: usize, name: &str, cid: &str| Attachment {
            index,
            filename: name.into(),
            mime_type: "image/png".into(),
            size: 3,
            content_id: Some(cid.into()),
            inline: true,
        };
        service
            .store()
            .save_body(
                original,
                &MessageBody {
                    text: Some("见图".into()),
                    html: Some(
                        "<p>见图<img src=\"cid:logo@x\"></p><p><img src=\"cid:chart@x\"></p>"
                            .into(),
                    ),
                    attachments: vec![
                        meta(0, "logo.png", "<logo@x>"),
                        meta(1, "chart.png", "chart@x"),
                    ],
                },
            )
            .unwrap();
        service
            .store()
            .save_attachments(
                original,
                &[AttachmentData {
                    index: 0,
                    filename: "logo.png".into(),
                    mime_type: "image/png".into(),
                    content_id: Some("<logo@x>".into()),
                    inline: true,
                    data: b"PNG".to_vec(),
                }],
            )
            .unwrap();

        let mut draft = service.reply_draft(original, false).unwrap();
        let quote = draft.quote.clone().unwrap();
        assert_eq!(quote.source_message_id, Some(original));
        assert!(quote.html.contains("cid:logo@x"));
        assert!(!quote.html.contains("cid:chart@x"), "没有数据的图片去掉");

        draft.body = format!("收到{}", draft.body);
        let saved = service.save_draft(&draft).unwrap();
        let id = saved.draft_id.unwrap();
        assert!(saved.attachments.is_empty(), "图片不进界面上的附件列表");
        let stored = service.store().load_draft(id).unwrap().unwrap();
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(
            stored.attachments[0].content_id.as_deref(),
            Some("<logo@x>")
        );
        assert!(stored.attachments[0].inline);

        // 只改文字：附件（含图片）不重写，也不丢
        let store = service.store();
        assert!(attachments_unchanged(&store, &saved).unwrap());
        drop(store);
        let mut edited = saved.clone();
        edited.subject = "改主题".into();
        service.save_draft(&edited).unwrap();
        let split = split_saved(service.store().load_draft(id).unwrap().unwrap());
        assert_eq!(split.inline.len(), 1);
        let outgoing =
            build_outgoing(&account, &split.draft, split.attachments, split.inline).unwrap();
        assert_eq!(outgoing.attachments.len(), 1);
        assert_eq!(
            outgoing.attachments[0].content_id.as_deref(),
            Some("<logo@x>")
        );
        assert!(outgoing.body_html.unwrap().contains("cid:logo@x"));

        // 改成纯文本引用：保存时去掉草稿里的图片，发信时也不带
        let mut plain = split.draft.clone();
        plain.body = format!("{}\n\n{}", plain.body, quote.plain);
        plain.quote = None;
        let store = service.store();
        assert!(!attachments_unchanged(&store, &plain).unwrap());
        drop(store);
        service.save_draft(&plain).unwrap();
        let split = split_saved(service.store().load_draft(id).unwrap().unwrap());
        assert!(split.inline.is_empty());
        assert!(split.draft.quote.is_none());
        let outgoing =
            build_outgoing(&account, &split.draft, split.attachments, split.inline).unwrap();
        assert!(outgoing.attachments.is_empty());
        assert_eq!(outgoing.body_html, None);
    }

    #[test]
    fn quote_marker_survives_and_foreign_html_drafts_become_text() {
        let quote = ComposeQuote {
            header: "在 x，y 写道：".into(),
            plain: "在 x，y 写道：\n> -->\n".into(),
            html: "<p>原文 --&gt;</p>".into(),
            source_message_id: None,
        };
        let encoded = encode_quote(&quote);
        assert_eq!(decode_quote(&encoded), Some(quote.clone()));
        // 桌面端读到时：清洗会去掉注释，只剩原邮件 HTML
        assert_eq!(sanitize_quoted_html(&encoded), quote.html);
        assert_eq!(decode_quote("<p>别的客户端的草稿</p>"), None);
        assert_eq!(decode_quote("<!--mini-mail-quote h=!!! p=-->x"), None);

        let split = split_saved(SavedDraft {
            message_id: Some(7),
            account_id: 1,
            to: String::new(),
            cc: String::new(),
            bcc: String::new(),
            subject: "网页版存的草稿".into(),
            body: String::new(),
            body_html: Some("<div>第一段</div><div>第二段</div>".into()),
            compose_format: ComposeFormat::Markdown,
            in_reply_to: None,
            references: None,
            reply_to_message: None,
            attachments: vec![AttachmentData {
                index: 0,
                filename: "inline.png".into(),
                mime_type: "image/png".into(),
                content_id: Some("cid1".into()),
                inline: true,
                data: b"x".to_vec(),
            }],
        });
        let draft = split.draft;
        assert!(draft.quote.is_none());
        assert!(draft.body.contains("第一段") && draft.body.contains("第二段"));
        assert!(draft.attachments.is_empty(), "内嵌图片不进附件列表");
        assert_eq!(split.inline.len(), 1);
    }

    #[test]
    fn mime_type_prefers_extension_then_valid_declared() {
        assert_eq!(outgoing_mime("a.pdf", "text/html"), "application/pdf");
        assert_eq!(outgoing_mime("a.bin", "Video/MP4"), "video/mp4");
        assert_eq!(
            outgoing_mime("a.bin", "text/html\r\nX: y"),
            "application/octet-stream"
        );
        assert_eq!(outgoing_mime("a.bin", ""), "application/octet-stream");
    }

    #[test]
    fn known_contacts_come_from_mail_history() {
        let (_dir, service, account, inbox) = service_with_account();
        seed_original(&service, account.id, inbox);
        let contacts = service.known_contacts(10).unwrap();
        let emails: Vec<&str> = contacts.iter().map(|c| c.email.as_str()).collect();
        assert!(emails.contains(&"wang@example.com"), "{emails:?}");
        assert!(emails.contains(&"boss@example.com"));
        let wang = contacts
            .iter()
            .find(|c| c.email == "wang@example.com")
            .unwrap();
        assert_eq!(wang.name.as_deref(), Some("王芳"));
    }
}
