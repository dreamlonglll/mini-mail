//! 写信窗口状态与界面：支持多收件人 / 抄送 / 密送、回复 / 全部回复 / 转发、添加附件、
//! 本地草稿箱保存与恢复，以及异步 SMTP 发信。

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use cpui::{
    Color, FileDialog, FileDialogOutcome, Frame, IconName, Key, Place, Rect, Scrollbar, Shortcut,
    Sizing, Ui, Waker,
};
use mail_core::markdown::{
    build_composed_html, extract_referenced_cids, markdown_to_email_html, markdown_to_plain_text,
};
use mail_core::model::{
    Account, AccountId, AccountSource, Address, AttachmentData, ComposeFormat, MailServerId,
    MessageBody, MessageId, SavedDraft,
};
use mail_core::oauth::{OAuthConfig, is_token_expiring, refresh_access_token_blocking};
use mail_core::relay::send::{RelaySendError, RelaySendTarget, send_outgoing_via_server_blocking};
use mail_core::reply::{decode_draft_quote, encode_draft_quote, quote_inline_images};
use mail_core::smtp::{
    OutgoingAttachment, OutgoingMessage, SmtpAuth, build_reply_html, guess_mime_type,
    parse_recipient_input, sanitize_quoted_html, send_mail_blocking_with_auth,
};
use mail_core::store::Store;
use mail_core::vault::{Credential, Vault};
use mail_html::Appearance as BodyAppearance;

use crate::body::{BodyView, COMPOSE_PREVIEW_TAG, render_fallback_body};
use crate::{format, motion};

const ADD_ATTACHMENTS_DIALOG: &str = "compose-add-attachments";
const INSERT_INLINE_IMAGE_DIALOG: &str = "compose-insert-inline-image";
const COMPOSE_CLOSE_DIALOG: &str = "compose-close-confirm";
const EMPTY_SUBJECT_DIALOG: &str = "compose-empty-subject";
/// Markdown 分栏/预览防抖重排延迟（避免高频打字时每帧重排 Blitz）。
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(120);
/// 单附件体积上限（25 MiB，匹配主流邮箱服务商 SMTP 限制）。
const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// 停止输入后自动保存到草稿箱的延迟。
const AUTO_SAVE_DELAY: Duration = Duration::from_secs(3);
/// 收件人自动补全下拉最多显示的候选数量。
const MAX_AUTOCOMPLETE_ITEMS: usize = 6;

cpui::actions! {
    /// 写信窗口的命令。
    pub enum ComposeCommand {
        Send = "compose-send",
        SaveDraft = "compose-save-draft",
        Close = "compose-close",
    }
}

/// 写信窗口首次打开时的默认焦点位置。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ComposeFocus {
    /// 聚焦收件人（新建、转发）。
    #[default]
    To,
    /// 聚焦正文开头（回复、全部回复、继续编辑已有收件人的草稿）。
    Body,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecipientKind {
    To,
    Cc,
    Bcc,
}

/// 收件人 / 抄送 / 密送胶囊输入字段：维护已确认的地址胶囊列表与正在输入的片段。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecipientField {
    pub chips: Vec<String>,
    pub input: String,
}

impl RecipientField {
    /// 从逗号/分号分隔的地址串解析为胶囊列表。
    pub fn from_raw(raw: &str) -> Self {
        let mut field = Self::default();
        for token in split_recipient_tokens(raw) {
            field.push_chip(&token);
        }
        field
    }

    /// 用新的原始地址串替换当前胶囊和输入。
    pub fn set_raw(&mut self, raw: &str) {
        *self = Self::from_raw(raw);
    }

    pub fn is_empty(&self) -> bool {
        self.chips.is_empty() && self.input.trim().is_empty()
    }

    /// 序列化为逗号分隔字符串，用于草稿落盘、脏检测与 SMTP 解析。
    pub fn to_raw(&self) -> String {
        let mut parts: Vec<&str> = self
            .chips
            .iter()
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .collect();
        let trimmed = self.input.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed);
        }
        parts.join(", ")
    }

    /// 添加一个地址胶囊，按标准化邮箱（或小写文本）去重；实际加入时返回 `true`。
    pub fn push_chip(&mut self, raw: &str) -> bool {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return false;
        }
        let key = recipient_dedup_key(trimmed);
        if self
            .chips
            .iter()
            .any(|existing| recipient_dedup_key(existing) == key)
        {
            return false;
        }
        self.chips.push(trimmed.to_owned());
        true
    }

    /// 检测输入中是否键入了逗号或分号分隔符，将分隔符前的条目立即转为胶囊。
    pub fn commit_delimiters(&mut self) -> bool {
        if !contains_unquoted_delimiter(&self.input) {
            return false;
        }
        let (tokens, tail) = split_tokens_with_tail(&self.input);
        let mut added = false;
        for token in tokens {
            if self.push_chip(&token) {
                added = true;
            }
        }
        self.input = tail;
        added
    }

    /// 将当前输入缓冲全部提交为胶囊并清空输入框（回车、失焦或点击发送时调用）。
    pub fn commit_input(&mut self) -> bool {
        if self.input.trim().is_empty() {
            self.input.clear();
            return false;
        }
        let raw = std::mem::take(&mut self.input);
        let mut added = false;
        for token in split_recipient_tokens(&raw) {
            if self.push_chip(&token) {
                added = true;
            }
        }
        added
    }

    fn existing_keys(&self) -> HashSet<String> {
        self.chips.iter().map(|c| recipient_dedup_key(c)).collect()
    }
}

fn is_recipient_delimiter(ch: char) -> bool {
    matches!(ch, ',' | '，' | ';' | '；')
}

fn contains_unquoted_delimiter(s: &str) -> bool {
    let mut in_quotes = false;
    for ch in s.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && is_recipient_delimiter(ch) {
            return true;
        }
    }
    false
}

fn split_recipient_tokens(raw: &str) -> Vec<String> {
    let (mut tokens, tail) = split_tokens_with_tail(raw);
    let trimmed = tail.trim();
    if !trimmed.is_empty() {
        tokens.push(trimmed.to_owned());
    }
    tokens
}

fn split_tokens_with_tail(raw: &str) -> (Vec<String>, String) {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            cur.push(ch);
        } else if !in_quotes && is_recipient_delimiter(ch) {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                tokens.push(trimmed.to_owned());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    (tokens, cur)
}

fn recipient_dedup_key(raw: &str) -> String {
    if let Ok(mut parsed) = parse_recipient_input(raw)
        && parsed.len() == 1
    {
        return parsed.pop().unwrap().email.trim().to_ascii_lowercase();
    }
    raw.trim().to_ascii_lowercase()
}

/// 校验单个收件人胶囊并返回 `(展示文案, 校验结果)`。
fn inspect_recipient_chip(raw: &str) -> (String, Result<Address, String>) {
    match parse_recipient_input(raw) {
        Ok(mut list) if list.len() == 1 => {
            let addr = list.pop().unwrap();
            let display = match addr.name.as_deref().map(str::trim) {
                Some(n) if !n.is_empty() => n.to_owned(),
                _ => addr.email.clone(),
            };
            (display, Ok(addr))
        }
        Ok(_) => (raw.to_owned(), Err("地址格式无效，请检查后重试".into())),
        Err(err) => (raw.to_owned(), Err(err.to_string())),
    }
}

/// 按当前输入片段从历史联系人中过滤尚未选中的补全候选。
fn matching_contacts(field: &RecipientField, contacts: &[Address]) -> Vec<Address> {
    let needle = field.input.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let existing = field.existing_keys();
    contacts
        .iter()
        .filter(|c| !existing.contains(&c.email.trim().to_ascii_lowercase()))
        .filter(|c| {
            c.email.to_ascii_lowercase().contains(&needle)
                || c.name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(&needle))
        })
        .take(MAX_AUTOCOMPLETE_ITEMS)
        .cloned()
        .collect()
}

/// 写信窗口一次帧交互产出的动作，由 [`MailApp`](crate::app::MailApp) 执行落盘或发信。
pub enum ComposeAction {
    None,
    SaveDraft {
        silent: bool,
        close_after: bool,
    },
    DiscardDraft,
    Send {
        account_id: AccountId,
        outgoing: Box<OutgoingMessage>,
    },
    /// 经服务器发信时令牌失效或证书变化：到主窗口重新配对这台服务器。
    RepairServer(MailServerId),
}

/// Markdown 写信视图模式：仅编辑、左右分栏实时预览、或仅看 Blitz 预览。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ComposeViewMode {
    #[default]
    Edit,
    Split,
    Preview,
}

/// Markdown 格式化工具栏动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MarkdownEditAction {
    Bold,
    Italic,
    Strike,
    Heading,
    Code,
    Quote,
    BulletList,
    OrderedList,
    Link,
    Table,
}

/// 用来比对写信内容是否产生未保存改动的轻量快照（附件仅比对文件名与字节数）。
#[derive(Clone, Default, PartialEq, Eq)]
struct ComposeSnapshot {
    account_id: Option<AccountId>,
    format: ComposeFormat,
    to: String,
    cc: String,
    bcc: String,
    subject: String,
    body: String,
    attachments: Vec<(String, usize, Option<String>)>,
}

/// 异步发信完成后的结果，回传给主状态写入“已发送”、触发 IMAP APPEND 与清理草稿。
pub struct SendOutcome {
    pub account_id: AccountId,
    pub outgoing: OutgoingMessage,
    pub message_id_hdr: String,
    pub raw_rfc5322: Vec<u8>,
    pub draft_id: Option<MessageId>,
    pub reply_to_message: Option<MessageId>,
    /// 经邮件服务器发出：「已发送」由服务器追加，本机不再排 `AppendSent`。
    pub via_server: bool,
}

/// 发信走哪条路：直连账户用本机凭据连 SMTP；经服务器的账户交给所属的邮件服务器发出。
pub enum SendRoute {
    Direct(Credential),
    Relay(RelaySendTarget),
}

/// 发信失败：错误文字，以及需要重新配对时所属的服务器（令牌失效或证书变化）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendFailure {
    pub message: String,
    pub repair_server: Option<MailServerId>,
}

impl SendFailure {
    pub fn new(message: impl Into<String>) -> SendFailure {
        SendFailure {
            message: message.into(),
            repair_server: None,
        }
    }

    fn relay(err: &RelaySendError, server_id: MailServerId) -> SendFailure {
        SendFailure {
            message: err.to_string(),
            repair_server: err.needs_repair().then_some(server_id),
        }
    }
}

/// 按账户来源选择发信路线：直连账户取本机凭据，经服务器的账户取服务器地址与设备令牌。
pub fn select_send_route(
    store: &Store,
    vault: &Vault,
    account: &Account,
) -> Result<SendRoute, SendFailure> {
    match account.source {
        AccountSource::Direct => vault
            .get(account.id)
            .cloned()
            .map(SendRoute::Direct)
            .ok_or_else(|| SendFailure::new("未找到该账户的发信凭据，请重新添加账户")),
        AccountSource::Relay { server_id, .. } => RelaySendTarget::resolve(store, vault, account)
            .map(SendRoute::Relay)
            .map_err(|e| SendFailure::relay(&e, server_id)),
    }
}

/// 写信窗口状态。
pub struct ComposeState {
    pub draft_id: Option<MessageId>,
    pub account_id: Option<AccountId>,
    /// 写信正文格式（Markdown / 纯文本）。
    pub format: ComposeFormat,
    /// Markdown 模式下的编辑/分栏/预览切换状态。
    pub view_mode: ComposeViewMode,
    /// 分栏模式下左侧编辑区宽度（逻辑像素）。
    split_width: f32,
    /// 下一个粘贴/插入内嵌图片使用的序号（生成 `cid:img-N@mini-mail`）。
    next_inline_image_id: u32,
    pub to: RecipientField,
    pub cc: RecipientField,
    pub bcc: RecipientField,
    pub show_cc_bcc: bool,
    pub subject: String,
    pub body: String,
    /// 回复/转发时清洗并保留的原邮件 HTML 片段（发信时生成 `multipart/alternative`）。
    pub quoted_html: Option<String>,
    /// 引用标题行（例如 `在 2026年12月14日，李雷 写道：` 或转发元信息）。
    pub quote_header: String,
    /// 与 `quoted_html` 配套的纯文本引用块（供 `text/plain` 回退段或切换为纯文本编辑）。
    pub quoted_plain: String,
    /// 发送时是否保留原邮件 HTML 引用格式。
    pub preserve_html_quote: bool,
    /// 是否展开显示原邮件引用摘要预览。
    show_html_quote_preview: bool,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub reply_to_message: Option<MessageId>,
    pub attachments: Vec<OutgoingAttachment>,
    pub initial_focus: ComposeFocus,
    focus_applied: bool,
    pending_focus_subject: bool,
    /// 上一帧正文编辑框是否持有焦点（用于快捷键与粘贴图片判定）。
    body_focused_last_frame: bool,
    /// 上一帧正文编辑框选区范围（供工具栏按钮包裹选中文本）。
    last_body_selection: Option<Range<usize>>,
    /// Blitz 实时预览视图缓存与防抖计时。
    preview_body: Option<BodyView>,
    preview_hash: u64,
    preview_dirty_at: Option<Instant>,
    preview_viewport: Option<Rect>,
    preview_background: Color,
    /// 上一帧拥有焦点的收件人字段（用于 Backspace 删胶囊与自动补全按键拦截）。
    focused_recipient: Option<RecipientKind>,
    /// 上一帧存在可见补全候选的字段。
    active_autocomplete: Option<RecipientKind>,
    autocomplete_index: usize,
    autocomplete_dismissed: Option<(RecipientKind, String)>,
    /// 打开或最近一次保存时的基线快照，用于判断是否有未保存改动。
    saved_snapshot: ComposeSnapshot,
    /// 仅包含默认签名时的初始正文，避免空白写信窗口误判为“有内容”而不断建空草稿。
    initial_signature_body: String,
    last_edit_at: Option<Instant>,
    auto_saved_at: Option<String>,
    pending_close_confirm: bool,
    force_close_confirmed: bool,
    /// 空主题发送二次确认暂存的发信请求。
    pending_empty_subject_send: Option<(AccountId, Box<OutgoingMessage>)>,
    error: Option<String>,
    error_seq: u64,
    /// 经服务器发信因令牌失效或证书变化失败：错误提示旁给出「重新配对服务器」。
    repair_server: Option<MailServerId>,
    sending: Option<Receiver<Result<SendOutcome, SendFailure>>>,
    #[cfg(test)]
    last_body_rect: Rect,
    #[cfg(test)]
    last_send_rect: Rect,
}

impl Default for ComposeState {
    fn default() -> Self {
        Self {
            draft_id: None,
            account_id: None,
            format: ComposeFormat::Markdown,
            view_mode: ComposeViewMode::Edit,
            split_width: 360.0,
            next_inline_image_id: 1,
            to: RecipientField::default(),
            cc: RecipientField::default(),
            bcc: RecipientField::default(),
            show_cc_bcc: false,
            subject: String::new(),
            body: String::new(),
            quoted_html: None,
            quote_header: String::new(),
            quoted_plain: String::new(),
            preserve_html_quote: false,
            show_html_quote_preview: false,
            in_reply_to: None,
            references: None,
            reply_to_message: None,
            attachments: Vec::new(),
            initial_focus: ComposeFocus::To,
            focus_applied: false,
            pending_focus_subject: false,
            body_focused_last_frame: false,
            last_body_selection: None,
            preview_body: None,
            preview_hash: 0,
            preview_dirty_at: None,
            preview_viewport: None,
            preview_background: Color::hex(0xffffff),
            focused_recipient: None,
            active_autocomplete: None,
            autocomplete_index: 0,
            autocomplete_dismissed: None,
            saved_snapshot: ComposeSnapshot::default(),
            initial_signature_body: String::new(),
            last_edit_at: None,
            auto_saved_at: None,
            pending_close_confirm: false,
            force_close_confirmed: false,
            pending_empty_subject_send: None,
            error: None,
            error_seq: 0,
            repair_server: None,
            sending: None,
            #[cfg(test)]
            last_body_rect: Rect::default(),
            #[cfg(test)]
            last_send_rect: Rect::default(),
        }
    }
}

impl ComposeState {
    /// 从已保存的本地草稿恢复写信状态。
    pub fn from_saved_draft(draft: SavedDraft) -> ComposeState {
        let to = RecipientField::from_raw(&draft.to);
        let cc = RecipientField::from_raw(&draft.cc);
        let bcc = RecipientField::from_raw(&draft.bcc);
        let show_cc_bcc = !cc.is_empty() || !bcc.is_empty();
        let initial_focus = if to.is_empty() {
            ComposeFocus::To
        } else {
            ComposeFocus::Body
        };
        let attachments: Vec<OutgoingAttachment> = draft
            .attachments
            .into_iter()
            .map(|a| OutgoingAttachment {
                filename: a.filename,
                mime_type: a.mime_type,
                data: a.data,
                content_id: a.content_id,
            })
            .collect();
        let next_inline_image_id = (attachments
            .iter()
            .filter(|a| a.content_id.is_some())
            .count() as u32)
            .saturating_add(1);
        // 引用抬头与纯文本引用记在 body_html 开头的注释里；旧版本存的草稿没有，只恢复引用 HTML。
        let (quote_header, quoted_plain, quoted_html) = match draft.body_html.as_deref() {
            Some(stored) => match decode_draft_quote(stored) {
                Some(quote) => (quote.header, quote.plain, sanitize_quoted_html(&quote.html)),
                None => (String::new(), String::new(), sanitize_quoted_html(stored)),
            },
            None => Default::default(),
        };
        let (quote_header, quoted_plain, quoted_html) = if quoted_html.trim().is_empty() {
            Default::default()
        } else {
            (quote_header, quoted_plain, Some(quoted_html))
        };
        let preserve_html_quote = quoted_html.is_some();
        let mut state = ComposeState {
            draft_id: draft.message_id,
            account_id: Some(draft.account_id),
            format: draft.compose_format,
            next_inline_image_id,
            to,
            cc,
            bcc,
            show_cc_bcc,
            subject: draft.subject,
            body: draft.body,
            quoted_html,
            quote_header,
            quoted_plain,
            preserve_html_quote,
            in_reply_to: draft.in_reply_to,
            references: draft.references,
            reply_to_message: draft.reply_to_message,
            attachments,
            initial_focus,
            ..ComposeState::default()
        };
        state.mark_clean();
        state
    }

    fn recipient_field(&self, kind: RecipientKind) -> &RecipientField {
        match kind {
            RecipientKind::To => &self.to,
            RecipientKind::Cc => &self.cc,
            RecipientKind::Bcc => &self.bcc,
        }
    }

    fn recipient_field_mut(&mut self, kind: RecipientKind) -> &mut RecipientField {
        match kind {
            RecipientKind::To => &mut self.to,
            RecipientKind::Cc => &mut self.cc,
            RecipientKind::Bcc => &mut self.bcc,
        }
    }

    fn capture_snapshot(&self) -> ComposeSnapshot {
        ComposeSnapshot {
            account_id: self.account_id,
            format: self.format,
            to: self.to.to_raw(),
            cc: self.cc.to_raw(),
            bcc: self.bcc.to_raw(),
            subject: self.subject.clone(),
            body: self.body.clone(),
            attachments: self
                .attachments
                .iter()
                .map(|a| (a.filename.clone(), a.data.len(), a.content_id.clone()))
                .collect(),
        }
    }

    /// 记录初始默认签名正文，避免未编辑任何字的空白草稿触发关闭确认或自动保存。
    pub fn set_initial_signature_body(&mut self, body: &str) {
        self.initial_signature_body = body.to_owned();
    }

    /// 把当前内容记为已保存基线（打开写信窗口、保存草稿后调用）。
    pub fn mark_clean(&mut self) {
        self.saved_snapshot = self.capture_snapshot();
        self.last_edit_at = None;
        self.pending_close_confirm = false;
        self.force_close_confirmed = false;
    }

    /// 当前内容在草稿箱里没有对应的草稿：清掉基线，换信或关窗前才会先保存 / 提醒。
    pub fn mark_unsaved(&mut self) {
        self.draft_id = None;
        self.saved_snapshot = ComposeSnapshot::default();
    }

    /// 标记草稿保存成功并刷新底部“已保存 HH:MM”提示。
    pub fn mark_saved(&mut self, draft_id: MessageId) {
        self.draft_id = Some(draft_id);
        self.clear_error();
        self.mark_clean();
        self.auto_saved_at = Some(chrono::Local::now().format("%H:%M").to_string());
    }

    /// 当前内容相对打开/上次保存后是否有未保存改动。
    pub fn is_dirty(&self) -> bool {
        self.capture_snapshot() != self.saved_snapshot
    }

    /// 除了默认签名外，是否包含值得保护的用户输入内容。
    pub fn has_meaningful_content(&self) -> bool {
        !self.to.is_empty()
            || !self.cc.is_empty()
            || !self.bcc.is_empty()
            || !self.subject.trim().is_empty()
            || !self.attachments.is_empty()
            || (!self.body.trim().is_empty()
                && self.body.trim() != self.initial_signature_body.trim())
    }

    /// 关闭写信窗口前是否需要弹出防丢确认。
    pub fn should_confirm_close(&self) -> bool {
        !self.force_close_confirmed && self.is_dirty() && self.has_meaningful_content()
    }

    /// 供 `App::close_requested` 拦截系统关闭按钮后在写信窗口弹出确认框。
    pub fn request_close_confirm(&mut self) {
        self.pending_close_confirm = true;
    }

    /// 允许关闭写信窗口而不再次弹确认（发送成功、保存并关闭、丢弃草稿时调用）。
    pub fn allow_close(&mut self) {
        self.force_close_confirmed = true;
        self.pending_close_confirm = false;
    }

    /// 转为可存入 SQLite 草稿箱的 [`SavedDraft`]。
    pub fn to_saved_draft(&self, fallback_account: AccountId) -> SavedDraft {
        let attachments = self
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| AttachmentData {
                index: i,
                filename: a.filename.clone(),
                mime_type: a.mime_type.clone(),
                content_id: a.content_id.clone(),
                inline: a.content_id.is_some(),
                data: a.data.clone(),
            })
            .collect();
        // 引用 HTML 前面记下抬头与纯文本引用，草稿重新打开后发出的邮件仍带「在 …，… 写道：」与纯文本引用。
        let body_html = if self.preserve_html_quote {
            self.quoted_html
                .as_deref()
                .map(|html| encode_draft_quote(&self.quote_header, &self.quoted_plain, html))
        } else {
            None
        };
        SavedDraft {
            message_id: self.draft_id,
            account_id: self.account_id.unwrap_or(fallback_account),
            to: self.to.to_raw(),
            cc: self.cc.to_raw(),
            bcc: self.bcc.to_raw(),
            subject: self.subject.clone(),
            body: self.body.clone(),
            body_html,
            compose_format: self.format,
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            reply_to_message: self.reply_to_message,
            attachments,
        }
    }

    pub fn is_sending(&self) -> bool {
        self.sending.is_some()
    }

    /// 测试用：进入「正在发送」状态。返回的发送端要留着，丢掉就等于发信线程中止。
    #[cfg(test)]
    pub(crate) fn simulate_sending(
        &mut self,
    ) -> std::sync::mpsc::Sender<Result<SendOutcome, SendFailure>> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.sending = Some(rx);
        tx
    }

    pub fn set_error(&mut self, msg: impl Into<String>) {
        self.error = Some(msg.into());
        self.error_seq = self.error_seq.wrapping_add(1);
        self.repair_server = None;
    }

    /// 显示发信失败；需要重新配对时在错误提示旁给出入口。
    pub fn set_send_failure(&mut self, failure: SendFailure) {
        self.set_error(format!("发送失败：{}", failure.message));
        self.repair_server = failure.repair_server;
    }

    /// 发信前就取不到发信路线（缺凭据、缺设备令牌）：原样显示原因。
    pub fn set_route_failure(&mut self, failure: SendFailure) {
        self.set_error(failure.message);
        self.repair_server = failure.repair_server;
    }

    pub fn clear_error(&mut self) {
        self.error = None;
        self.repair_server = None;
    }

    /// 复制一份不含后台发送句柄的写信状态快照，供发信撤回缓冲或发送失败后无损还原继续编辑。
    pub fn clone_for_restore(&self) -> ComposeState {
        ComposeState {
            draft_id: self.draft_id,
            account_id: self.account_id,
            format: self.format,
            view_mode: self.view_mode,
            split_width: self.split_width,
            next_inline_image_id: self.next_inline_image_id,
            to: self.to.clone(),
            cc: self.cc.clone(),
            bcc: self.bcc.clone(),
            show_cc_bcc: self.show_cc_bcc,
            subject: self.subject.clone(),
            body: self.body.clone(),
            quoted_html: self.quoted_html.clone(),
            quote_header: self.quote_header.clone(),
            quoted_plain: self.quoted_plain.clone(),
            preserve_html_quote: self.preserve_html_quote,
            show_html_quote_preview: self.show_html_quote_preview,
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            reply_to_message: self.reply_to_message,
            attachments: self.attachments.clone(),
            initial_focus: ComposeFocus::Body,
            saved_snapshot: self.saved_snapshot.clone(),
            initial_signature_body: self.initial_signature_body.clone(),
            auto_saved_at: self.auto_saved_at.clone(),
            ..ComposeState::default()
        }
    }

    /// 供 `App::paint` 绘制写信窗口的 Blitz 实时预览像素块。
    pub fn paint_preview(&mut self, frame: &mut Frame<'_>, rect: Rect) {
        if let Some(preview) = &mut self.preview_body {
            preview.paint(frame, rect, self.preview_viewport);
            frame.round_corners(rect, 6.0, self.preview_background);
        }
    }

    /// 在后台线程启动真实发信：直连账户走 SMTP（支持密码与 OAuth2 `XOAUTH2`，令牌临期自动刷新并写回 Vault），
    /// 经服务器的账户交给所属的邮件服务器发出。
    pub fn start_send(
        &mut self,
        account: Account,
        route: SendRoute,
        data_dir: Option<PathBuf>,
        outgoing: OutgoingMessage,
        waker: Waker,
    ) {
        self.clear_error();
        self.sending = Some(spawn_send(
            account,
            route,
            data_dir,
            outgoing,
            self.draft_id,
            self.reply_to_message,
            waker,
        ));
    }

    /// 轮询后台发信结果；成功返回 `Some(SendOutcome)`，失败写入窗口错误提示。
    pub fn poll_send(&mut self) -> Option<SendOutcome> {
        let rx = self.sending.as_ref()?;
        match rx.try_recv() {
            Ok(Ok(outcome)) => {
                self.sending = None;
                self.clear_error();
                Some(outcome)
            }
            Ok(Err(failure)) => {
                self.sending = None;
                self.set_send_failure(failure);
                None
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.sending = None;
                self.set_error("发信线程意外中止，草稿内容已保留");
                None
            }
        }
    }

    /// 渲染写信窗口界面并返回用户本帧触发的动作。
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        accounts: &[Account],
        known_contacts: &[Address],
        demo_mode: bool,
        reduced_motion: bool,
    ) -> ComposeAction {
        let title_base = if self.subject.trim().is_empty() {
            if self.draft_id.is_some() {
                "写邮件（草稿）".to_owned()
            } else {
                "写邮件".to_owned()
            }
        } else {
            self.subject.clone()
        };
        let title = if self.is_dirty() && self.has_meaningful_content() {
            format!("• {title_base}")
        } else {
            title_base
        };
        ui.set_title(title);

        let before_frame = self.capture_snapshot();
        self.poll_attachment_dialog(ui);

        if std::mem::take(&mut self.pending_close_confirm) {
            ui.open_dialog(COMPOSE_CLOSE_DIALOG);
        }

        let options: Vec<(AccountId, String)> = accounts
            .iter()
            .map(|a| (a.id, a.selector_label()))
            .collect();
        let mut from_id = self
            .account_id
            .filter(|id| options.iter().any(|(k, _)| k == id))
            .or_else(|| options.first().map(|(k, _)| *k))
            .unwrap_or(0);

        let sending = self.is_sending();
        let modal_open =
            ui.is_dialog_open(COMPOSE_CLOSE_DIALOG) || ui.is_dialog_open(EMPTY_SUBJECT_DIALOG);

        // 文件拖入支持：松手后批量添加为附件。
        if !sending && !modal_open {
            let dropped: Vec<PathBuf> = ui.dropped_files().to_vec();
            if !dropped.is_empty() {
                let added = self.add_attachment_paths(&dropped);
                if added > 0 {
                    ui.toast(format!("已添加 {added} 个附件")).success();
                }
            }
        }

        // 收件人空输入按 Backspace 删除最后一个胶囊。
        if !sending
            && !modal_open
            && let Some(kind) = self.focused_recipient
        {
            let field = self.recipient_field(kind);
            if field.input.is_empty() && !field.chips.is_empty() && ui.take_key(Key::Backspace) {
                self.recipient_field_mut(kind).chips.pop();
            }
        }

        // 自动补全键盘导航（在声明 text_input 与读取 Esc 关闭命令前截获按键）。
        let mut autocomplete_consumed_esc = false;
        let mut autocomplete_consumed_enter = false;
        if !sending
            && !modal_open
            && let Some(kind) = self.active_autocomplete
        {
            let candidates = self.autocomplete_candidates(kind, known_contacts);
            if !candidates.is_empty() {
                if self.autocomplete_index >= candidates.len() {
                    self.autocomplete_index = 0;
                }
                if ui.take_key(Key::Down) {
                    self.autocomplete_index = (self.autocomplete_index + 1) % candidates.len();
                } else if ui.take_key(Key::Up) {
                    self.autocomplete_index = if self.autocomplete_index == 0 {
                        candidates.len() - 1
                    } else {
                        self.autocomplete_index - 1
                    };
                } else if ui.take_key(Key::Enter) || ui.take_key(Key::Tab) {
                    let chosen = &candidates[self.autocomplete_index];
                    self.apply_autocomplete_pick(kind, chosen);
                    autocomplete_consumed_enter = true;
                } else if ui.take_key(Key::Escape) {
                    let query = self.recipient_field(kind).input.clone();
                    self.autocomplete_dismissed = Some((kind, query));
                    autocomplete_consumed_esc = true;
                }
            }
        }

        ui.set_action_enabled(ComposeCommand::Send, !sending && !modal_open);
        ui.set_action_enabled(ComposeCommand::SaveDraft, !sending && !modal_open);
        ui.set_action_enabled(
            ComposeCommand::Close,
            !sending && !modal_open && !autocomplete_consumed_esc,
        );

        let mut action = ComposeAction::None;
        let mut remove_att: Option<usize> = None;
        let mut add_att = false;
        let mut insert_inline_img = false;
        let mut pending_md_action: Option<MarkdownEditAction> = None;
        let mut request_close = false;
        let mut trigger_send = false;

        // Markdown 快捷键（Ctrl+B / Ctrl+I / Ctrl+K）。
        // 注意：Ctrl+V 属于 CPUI TextInput 认领的编辑粘贴键，`ui.shortcut_pressed(Ctrl+V)` 在正文框聚焦时
        // 恒为 false，因此剪贴板图片粘贴在声明正文框后通过 `body_resp.pasted()` 捕获。
        if !sending
            && !modal_open
            && self.format == ComposeFormat::Markdown
            && self.view_mode != ComposeViewMode::Preview
            && self.body_focused_last_frame
        {
            if ui.shortcut_pressed(Shortcut::command('b')) {
                pending_md_action = Some(MarkdownEditAction::Bold);
            } else if ui.shortcut_pressed(Shortcut::command('i')) {
                pending_md_action = Some(MarkdownEditAction::Italic);
            } else if ui.shortcut_pressed(Shortcut::command('k')) {
                pending_md_action = Some(MarkdownEditAction::Link);
            }
        }

        // Ctrl+Enter：多行正文框会认领 Key::Enter，必须在声明输入框前截获，避免正文多插入一个换行。
        if !sending
            && !modal_open
            && ui
                .input()
                .shortcuts
                .contains(&Shortcut::command(Key::Enter))
        {
            let _ = ui.take_key(Key::Enter);
            trigger_send = true;
        }
        if ui.action(ComposeCommand::Send) && !sending && !modal_open {
            trigger_send = true;
        }
        if ui.action(ComposeCommand::SaveDraft) && !sending && !modal_open {
            action = ComposeAction::SaveDraft {
                silent: false,
                close_after: false,
            };
        }
        if ui.action(ComposeCommand::Close) && !sending && !modal_open && !autocomplete_consumed_esc
        {
            // 消耗本帧 Escape，避免稍后打开未保存确认对话框时被同一帧的 escape_closes 立即关掉。
            let _ = ui.take_key(Key::Escape);
            request_close = true;
        }

        let mut to_resp = None;
        let mut cc_resp = None;
        let mut bcc_resp = None;
        let mut subject_resp = None;
        let mut body_resp = None;
        let mut send_resp = None;

        let mut next_focused_recipient: Option<RecipientKind> = None;
        let mut active_overlay: Option<(RecipientKind, Rect, Vec<Address>)> = None;
        let mut lost_focus_field: Option<RecipientKind> = None;

        let t = ui.theme();
        let footer_bg = t
            .background
            .mix(t.muted, if t.is_dark() { 0.45 } else { 0.6 });
        let hovering_files = ui.files_hovering() && !sending && !modal_open;

        ui.stack().fill().children(|ui| {
            ui.column().fill().children(|ui| {
                field_row(ui, "发件人", |ui| {
                    if options.len() > 1 {
                        ui.select(&mut from_id, &options).w_fill().disabled(sending);
                    } else if let Some((_, label)) = options.first() {
                        ui.text(label).truncate();
                        ui.spacer();
                    }
                    let cc_label = if self.show_cc_bcc {
                        "隐藏抄送/密送"
                    } else {
                        "抄送 / 密送"
                    };
                    if ui
                        .button(cc_label)
                        .small()
                        .ghost()
                        .disabled(sending)
                        .clicked()
                    {
                        self.show_cc_bcc = !self.show_cc_bcc;
                    }
                });
                ui.separator();

                let to_out = render_recipient_row(
                    ui,
                    "收件人",
                    "输入邮箱或姓名，逗号 / 回车确认",
                    "收件人",
                    &mut self.to,
                    sending,
                    !autocomplete_consumed_enter,
                );
                if to_out.input_resp.focused() {
                    next_focused_recipient = Some(RecipientKind::To);
                }
                if to_out.input_resp.lost_focus() {
                    lost_focus_field = Some(RecipientKind::To);
                }
                if to_out.input_resp.changed() {
                    self.clear_dismissed_if_changed(RecipientKind::To);
                }
                if to_out.input_resp.focused() {
                    let cands = self.autocomplete_candidates(RecipientKind::To, known_contacts);
                    if !cands.is_empty() {
                        active_overlay = Some((RecipientKind::To, to_out.row_rect, cands));
                    }
                }
                to_resp = Some(to_out.input_resp);
                ui.separator();

                if self.show_cc_bcc {
                    ui.key("compose-cc-bcc", |ui| {
                        let cc_out = render_recipient_row(
                            ui,
                            "抄送",
                            "选填，逗号 / 回车确认",
                            "抄送",
                            &mut self.cc,
                            sending,
                            !autocomplete_consumed_enter,
                        );
                        if cc_out.input_resp.focused() {
                            next_focused_recipient = Some(RecipientKind::Cc);
                        }
                        if cc_out.input_resp.lost_focus() {
                            lost_focus_field = Some(RecipientKind::Cc);
                        }
                        if cc_out.input_resp.changed() {
                            self.clear_dismissed_if_changed(RecipientKind::Cc);
                        }
                        if cc_out.input_resp.focused() {
                            let cands =
                                self.autocomplete_candidates(RecipientKind::Cc, known_contacts);
                            if !cands.is_empty() {
                                active_overlay =
                                    Some((RecipientKind::Cc, cc_out.row_rect, cands));
                            }
                        }
                        cc_resp = Some(cc_out.input_resp);
                        ui.separator();

                        let bcc_out = render_recipient_row(
                            ui,
                            "密送",
                            "选填，收件人彼此不可见",
                            "密送",
                            &mut self.bcc,
                            sending,
                            !autocomplete_consumed_enter,
                        );
                        if bcc_out.input_resp.focused() {
                            next_focused_recipient = Some(RecipientKind::Bcc);
                        }
                        if bcc_out.input_resp.lost_focus() {
                            lost_focus_field = Some(RecipientKind::Bcc);
                        }
                        if bcc_out.input_resp.changed() {
                            self.clear_dismissed_if_changed(RecipientKind::Bcc);
                        }
                        if bcc_out.input_resp.focused() {
                            let cands =
                                self.autocomplete_candidates(RecipientKind::Bcc, known_contacts);
                            if !cands.is_empty() {
                                active_overlay =
                                    Some((RecipientKind::Bcc, bcc_out.row_rect, cands));
                            }
                        }
                        bcc_resp = Some(bcc_out.input_resp);
                        ui.separator();
                    });
                }

                field_row(ui, "主题", |ui| {
                    subject_resp = Some(
                        ui.text_input(&mut self.subject)
                            .placeholder("邮件主题")
                            .aria_label("主题")
                            .unframed()
                            .w_fill()
                            .disabled(sending)
                            .response(),
                    );
                });
                ui.separator();

                if !self.attachments.is_empty() {
                    ui.key("compose-attachments", |ui| {
                        let total_bytes: usize = self.attachments.iter().map(|a| a.data.len()).sum();
                        let over_warn = total_bytes > MAX_ATTACHMENT_BYTES;
                        let inline_count = self
                            .attachments
                            .iter()
                            .filter(|a| a.content_id.is_some())
                            .count();
                        let regular_count = self.attachments.len() - inline_count;
                        ui.column().w_fill().px(16).pt(10).gap(6).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.icon(if over_warn {
                                    IconName::Alert
                                } else {
                                    IconName::Paperclip
                                })
                                .text_color(if over_warn {
                                    t.warning
                                } else {
                                    t.muted_foreground
                                });
                                let count_desc = match (regular_count, inline_count) {
                                    (r, 0) => format!("共 {r} 个附件"),
                                    (0, i) => format!("共 {i} 张内嵌图片"),
                                    (r, i) => format!("共 {r} 个附件 · {i} 张内嵌图片"),
                                };
                                let summary = if over_warn {
                                    format!(
                                        "{count_desc} · 总计 {}（超过 25 MB，部分邮箱服务器可能拒收）",
                                        format::size(total_bytes)
                                    )
                                } else {
                                    format!("{count_desc} · 总计 {}", format::size(total_bytes))
                                };
                                ui.text(summary).text_sm().text_color(if over_warn {
                                    t.warning
                                } else {
                                    t.muted_foreground
                                });
                            });
                            ui.flow().w_fill().gap(6).children(|ui| {
                                for (idx, att) in self.attachments.iter().enumerate() {
                                    let is_inline = att.content_id.is_some();
                                    ui.key(idx, |ui| {
                                        ui.row()
                                            .pl(10)
                                            .pr(4)
                                            .py(4)
                                            .gap(6)
                                            .items_center()
                                            .bg(t.muted)
                                            .border(1, t.border)
                                            .rounded(8)
                                            .children(|ui| {
                                                ui.icon(if is_inline {
                                                    IconName::Image
                                                } else {
                                                    IconName::Paperclip
                                                })
                                                .text_color(if is_inline {
                                                    t.accent
                                                } else {
                                                    t.muted_foreground
                                                });
                                                ui.text(&att.filename).text_sm();
                                                ui.text(format::size(att.data.len())).text_sm().muted();
                                                if ui
                                                    .button(format!("移除附件 {}", att.filename))
                                                    .icon(IconName::Close)
                                                    .small()
                                                    .ghost()
                                                    .icon_only()
                                                    .disabled(sending)
                                                    .tooltip("移除")
                                                    .clicked()
                                                {
                                                    remove_att = Some(idx);
                                                }
                                            });
                                    });
                                }
                            });
                        });
                    });
                }

                // 精简格式工具栏：Markdown 格式化按钮 + 视图模式（编辑/分栏/预览）+ 格式切换（Markdown/纯文本）。
                let prev_format = self.format;
                let prev_view_mode = self.view_mode;
                let toolbar_bg = t
                    .background
                    .mix(t.muted, if t.is_dark() { 0.35 } else { 0.45 });
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(5)
                    .gap(4)
                    .items_center()
                    .bg(toolbar_bg)
                    .children(|ui| {
                        if self.format == ComposeFormat::Markdown {
                            let md_editable = !sending && self.view_mode != ComposeViewMode::Preview;
                            let mut md_btn =
                                |ui: &mut Ui<'_>,
                                 key: &'static str,
                                 label: &str,
                                 tip: &str,
                                 act: MarkdownEditAction| {
                                    if motion::animated_action(
                                        ui,
                                        key,
                                        false,
                                        reduced_motion,
                                        |ui| {
                                            let btn = ui
                                                .button(label)
                                                .small()
                                                .ghost()
                                                .disabled(!md_editable);
                                            if tip.is_empty() {
                                                btn.response()
                                            } else {
                                                btn.tooltip(tip).response()
                                            }
                                        },
                                    )
                                    .clicked()
                                    {
                                        pending_md_action = Some(act);
                                    }
                                };
                            md_btn(ui, "md-bold", "B", "加粗 (Ctrl+B)", MarkdownEditAction::Bold);
                            md_btn(ui, "md-italic", "I", "斜体 (Ctrl+I)", MarkdownEditAction::Italic);
                            md_btn(ui, "md-strike", "S", "删除线", MarkdownEditAction::Strike);
                            md_btn(
                                ui,
                                "md-heading",
                                "H",
                                "标题",
                                MarkdownEditAction::Heading,
                            );
                            md_btn(
                                ui,
                                "md-code",
                                "</>",
                                "代码",
                                MarkdownEditAction::Code,
                            );
                            md_btn(ui, "md-quote", "引用", "", MarkdownEditAction::Quote);
                            md_btn(
                                ui,
                                "md-ul",
                                "列表",
                                "无序列表",
                                MarkdownEditAction::BulletList,
                            );
                            md_btn(
                                ui,
                                "md-ol",
                                "1.",
                                "有序列表",
                                MarkdownEditAction::OrderedList,
                            );
                            md_btn(
                                ui,
                                "md-link",
                                "链接",
                                "链接 (Ctrl+K)",
                                MarkdownEditAction::Link,
                            );
                            md_btn(ui, "md-table", "表格", "", MarkdownEditAction::Table);
                            if motion::animated_action(
                                ui,
                                "md-image",
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button("插图")
                                        .icon(IconName::Image)
                                        .small()
                                        .ghost()
                                        .disabled(!md_editable)
                                        .tooltip("插入图片 (Ctrl+V)")
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                insert_inline_img = true;
                            }
                        } else {
                            ui.text("纯文本模式").text_sm().muted();
                        }
                        ui.spacer();
                        if self.format == ComposeFormat::Markdown {
                            ui.segmented(&mut self.view_mode)
                                .small()
                                .aria_label("写信预览模式")
                                .children(|g| {
                                    g.item(ComposeViewMode::Edit, "编辑");
                                    g.item(ComposeViewMode::Split, "分栏");
                                    g.item(ComposeViewMode::Preview, "预览");
                                });
                        }
                        ui.segmented(&mut self.format)
                            .small()
                            .aria_label("写信正文格式")
                            .children(|g| {
                                g.item(ComposeFormat::Markdown, "Markdown");
                                g.item(ComposeFormat::Plain, "纯文本");
                            });
                    });
                ui.separator();

                if self.format == ComposeFormat::Plain {
                    self.view_mode = ComposeViewMode::Edit;
                }
                let switched_to_preview = (self.format != prev_format
                    || self.view_mode != prev_view_mode)
                    && self.format == ComposeFormat::Markdown
                    && self.view_mode != ComposeViewMode::Edit;

                let placeholder_text = if self.format == ComposeFormat::Markdown {
                    "支持 Markdown 语法（**加粗**、`代码`、表格、Ctrl+V 粘贴截图；也可直接拖入文件添加附件）"
                } else {
                    "输入正文…（也可将文件直接拖入此窗口添加为附件）"
                };

                let show_editor =
                    self.format == ComposeFormat::Plain || self.view_mode != ComposeViewMode::Preview;
                let show_preview =
                    self.format == ComposeFormat::Markdown && self.view_mode != ComposeViewMode::Edit;

                // 用稳定 key 隔离正文编辑区，避免上方条件块（抄送/密送、附件条显隐）在同帧二次结算时
                // 改变正文 TextInput 的位置 ID，导致 replace_text / select_text / focus 落空。
                ui.key("compose-body", |ui| {
                    ui.column()
                        .w_fill()
                        .h_fill()
                        .min_h(120)
                        .children(|ui| {
                            if show_editor && show_preview {
                                let win_w = ui.window_size().0.max(480.0);
                                let mut left_w =
                                    self.split_width.clamp(220.0, (win_w - 220.0).max(220.0));
                                ui.resizable(&mut left_w)
                                    .min(200)
                                    .max((win_w - 200.0).max(220.0))
                                    .first(|ui| {
                                        ui.column().fill().px(14).py(10).children(|ui| {
                                            body_resp = Some(
                                                ui.text_input(&mut self.body)
                                                    .placeholder(placeholder_text)
                                                    .aria_label("邮件正文")
                                                    .multiline(12)
                                                    .unframed()
                                                    .disabled(sending)
                                                    .w_fill()
                                                    .h_fill()
                                                    .response(),
                                            );
                                        });
                                    })
                                    .second(|ui| {
                                        self.render_preview_pane(ui, switched_to_preview);
                                    });
                                if (left_w - self.split_width).abs() > 0.5 {
                                    self.split_width = left_w;
                                }
                            } else if show_preview {
                                self.render_preview_pane(ui, switched_to_preview);
                            } else {
                                ui.column().fill().px(16).py(10).children(|ui| {
                                    body_resp = Some(
                                        ui.text_input(&mut self.body)
                                            .placeholder(placeholder_text)
                                            .aria_label("邮件正文")
                                            .multiline(12)
                                            .unframed()
                                            .disabled(sending)
                                            .w_fill()
                                            .h_fill()
                                            .response(),
                                    );
                                });
                            }
                        });
                });

                if self.quoted_html.is_some() {
                    let quote_p = motion::enter_on_change(
                        ui,
                        "compose-html-quote-bar",
                        self.preserve_html_quote,
                        0.4,
                        motion::fast(),
                        reduced_motion,
                    );
                    let quote_dy = motion::settle_offset(3.0, quote_p, reduced_motion);
                    let mut toggle_html_quote = false;
                    let mut toggle_quote_preview = false;
                    let bar_bg = if self.preserve_html_quote {
                        t.background
                            .mix(t.accent, if t.is_dark() { 0.16 } else { 0.08 })
                    } else {
                        t.muted
                    };
                    let bar_border = if self.preserve_html_quote {
                        t.accent.alpha(0.30)
                    } else {
                        t.border
                    };
                    ui.column()
                        .w_fill()
                        .px(16)
                        .pb(8)
                        .gap(6)
                        .opacity(quote_p)
                        .offset(0.0, quote_dy)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(6)
                                .gap(6)
                                .items_center()
                                .rounded_md()
                                .bg(bar_bg)
                                .border(1, bar_border)
                                .children(|ui| {
                                    ui.icon(IconName::Code).size(14).text_color(
                                        if self.preserve_html_quote {
                                            t.accent
                                        } else {
                                            t.muted_foreground
                                        },
                                    );
                                    ui.text(if self.preserve_html_quote {
                                        "回复/转发时保留原邮件 HTML 排版格式"
                                    } else {
                                        "已切换为纯文本引用发送（不附带原邮件 HTML）"
                                    })
                                    .text_sm()
                                    .truncate();
                                    ui.spacer();
                                    if motion::animated_action(
                                        ui,
                                        "compose-quote-preview-toggle",
                                        self.show_html_quote_preview,
                                        reduced_motion,
                                        |ui| {
                                            ui.button(if self.show_html_quote_preview {
                                                "收起引用"
                                            } else {
                                                "查看引用"
                                            })
                                            .icon(if self.show_html_quote_preview {
                                                IconName::ChevronUp
                                            } else {
                                                IconName::ChevronDown
                                            })
                                            .small()
                                            .ghost()
                                            .response()
                                        },
                                    )
                                    .clicked()
                                    {
                                        toggle_quote_preview = true;
                                    }
                                    if motion::animated_action(
                                        ui,
                                        "compose-html-quote-toggle",
                                        self.preserve_html_quote,
                                        reduced_motion,
                                        |ui| {
                                            ui.button(if self.preserve_html_quote {
                                                "改用纯文本"
                                            } else {
                                                "恢复 HTML 引用"
                                            })
                                            .small()
                                            .outline()
                                            .disabled(sending)
                                            .response()
                                        },
                                    )
                                    .clicked()
                                    {
                                        toggle_html_quote = true;
                                    }
                                });
                            if self.show_html_quote_preview {
                                let (header, shown) = quote_preview_parts(
                                    &self.quote_header,
                                    &self.quoted_plain,
                                    self.quoted_html.as_deref(),
                                );
                                ui.scroll()
                                    .w_fill()
                                    .max_h(140)
                                    .px(10)
                                    .py(8)
                                    .gap(4)
                                    .rounded_md()
                                    .bg(t.muted)
                                    .border(1, t.border)
                                    .children(|ui| {
                                        if let Some(header) = header {
                                            ui.text(header).text_size(11).font_semibold().muted();
                                        }
                                        if !shown.is_empty() {
                                            ui.text(shown).text_sm().muted();
                                        }
                                    });
                            }
                        });
                    if toggle_quote_preview {
                        self.show_html_quote_preview = !self.show_html_quote_preview;
                    }
                    if toggle_html_quote {
                        if self.preserve_html_quote {
                            self.preserve_html_quote = false;
                            self.show_html_quote_preview = false;
                            // 切到纯文本模式时把原邮件纯文本引用并入编辑框，方便用户直接删改。
                            if !self.quoted_plain.trim().is_empty()
                                && !self.body.contains(self.quoted_plain.trim())
                            {
                                if !self.body.ends_with('\n') && !self.body.is_empty() {
                                    self.body.push('\n');
                                }
                                self.body.push('\n');
                                self.body.push_str(&self.quoted_plain);
                            }
                        } else {
                            self.preserve_html_quote = true;
                        }
                    }
                }

                if let Some(error) = &self.error {
                    let reveal = motion::enter_on_change(
                        ui,
                        "compose-error",
                        self.error_seq,
                        0.0,
                        motion::fast(),
                        reduced_motion,
                    );
                    let dy = motion::settle_offset(4.0, reveal, reduced_motion);
                    ui.column()
                        .w_fill()
                        .px(16)
                        .pb(10)
                        .opacity(reveal)
                        .offset(0.0, dy)
                        .gap(6)
                        .children(|ui| {
                            ui.alert(error).danger();
                            if let Some(server_id) = self.repair_server {
                                ui.row().w_fill().justify_end().children(|ui| {
                                    if ui
                                        .button("重新配对服务器")
                                        .icon(IconName::Link)
                                        .small()
                                        .outline()
                                        .clicked()
                                    {
                                        action = ComposeAction::RepairServer(server_id);
                                    }
                                });
                            }
                        });
                }

                ui.separator();
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(10)
                    .gap(4)
                    .items_center()
                    .bg(footer_bg)
                    .children(|ui| {
                        if ui
                            .button("添加附件")
                            .icon(IconName::Paperclip)
                            .ghost()
                            .disabled(sending)
                            .tooltip("单个不超过 25 MB")
                            .clicked()
                        {
                            add_att = true;
                        }
                        if ui
                            .button("存草稿")
                            .icon(IconName::Save)
                            .ghost()
                            .disabled(sending)
                            .tooltip("存草稿 (Ctrl+S)")
                            .clicked()
                        {
                            action = ComposeAction::SaveDraft {
                                silent: false,
                                close_after: false,
                            };
                        }
                        if self.draft_id.is_some()
                            && ui
                                .button("丢弃草稿")
                                .icon(IconName::Trash)
                                .ghost()
                                .disabled(sending)
                                .clicked()
                        {
                            action = ComposeAction::DiscardDraft;
                        }
                        ui.spacer();
                        if let Some(saved_at) = &self.auto_saved_at
                            && !self.is_dirty()
                        {
                            ui.text(format_args!("已保存草稿 {saved_at}"))
                                .text_sm()
                                .muted()
                                .truncate();
                        } else if self.is_dirty() && self.has_meaningful_content() {
                            ui.text("有未保存修改").text_sm().muted().truncate();
                        } else if demo_mode {
                            ui.text("演示模式：发送后直接存入已发送")
                                .text_sm()
                                .muted()
                                .truncate();
                        }
                        if ui
                            .button("取消")
                            .ghost()
                            .disabled(sending)
                            .tooltip("取消 (Esc)")
                            .clicked()
                        {
                            request_close = true;
                        }
                        let send_label = if sending { "正在发送…" } else { "发送" };
                        let send_btn = ui
                            .button(send_label)
                            .icon(IconName::Send)
                            .primary()
                            .loading(sending)
                            .tooltip("发送 (Ctrl+Enter)")
                            .response();
                        if send_btn.clicked() {
                            trigger_send = true;
                        }
                        send_resp = Some(send_btn);
                    });
            });

            let drop_p = ui.animate_with(
                "compose-file-drop",
                if hovering_files { 1.0 } else { 0.0 },
                motion::fast(),
            );
            if hovering_files {
                // 拖入文件悬停提示层：虚线边框卡片，平滑淡入微上浮，松开即添加为附件。
                let drop_dy = motion::settle_offset(6.0, drop_p, reduced_motion);
                ui.column()
                    .fill()
                    .center()
                    .bg(t.background.alpha(0.76 * drop_p))
                    .opacity(drop_p)
                    .children(|ui| {
                        ui.column()
                            .px(28)
                            .py(22)
                            .gap(8)
                            .items_center()
                            .rounded(12)
                            .bg(t.surface)
                            .border(2, t.accent)
                            .border_dashed()
                            .offset(0.0, drop_dy)
                            .children(|ui| {
                                ui.icon(IconName::Paperclip).size(28).text_color(t.accent);
                                ui.text("松开鼠标添加附件").font_semibold();
                                ui.text("支持一次拖入多个文件（单个不超过 25 MB）")
                                    .text_sm()
                                    .muted();
                            });
                    });
            }
        });

        #[cfg(test)]
        {
            if let Some(r) = &body_resp {
                self.last_body_rect = r.rect();
            }
            if let Some(r) = &send_resp {
                self.last_send_rect = r.rect();
            }
        }
        #[cfg(not(test))]
        let _ = &send_resp;

        // 历史联系人自动补全浮层（锚定在当前聚焦收件人行下方，带轻柔触发侧入场动画）。
        let mut picked_contact: Option<(RecipientKind, Address)> = None;
        let overlay_token = active_overlay.as_ref().map(|(k, _, _)| *k);
        let ac_enter = motion::enter_on_change(
            ui,
            "compose-ac-enter",
            overlay_token,
            0.0,
            motion::popover_in(),
            reduced_motion,
        );
        if let Some((kind, anchor, candidates)) = &active_overlay {
            let sel_idx = self
                .autocomplete_index
                .min(candidates.len().saturating_sub(1));
            self.autocomplete_index = sel_idx;
            let width = anchor.w.clamp(260.0, 440.0);
            let highlight_bg = t
                .surface
                .mix(t.accent, if t.is_dark() { 0.24 } else { 0.12 });
            let ac_dy = -motion::settle_offset(4.0, ac_enter, reduced_motion);
            ui.overlay(Place::Below(*anchor))
                .w(width)
                .p(4)
                .gap(2)
                .bg(t.surface)
                .border(1, t.border)
                .rounded_md()
                .shadow(
                    12,
                    2,
                    cpui::Color::hex(0x000000).alpha(if t.is_dark() { 0.35 } else { 0.12 }),
                )
                .opacity(ac_enter)
                .offset(0.0, ac_dy)
                .children(|ui| {
                    for (idx, contact) in candidates.iter().enumerate() {
                        let is_selected = idx == sel_idx;
                        let item_bg = if is_selected {
                            highlight_bg
                        } else {
                            t.surface.alpha(0.0)
                        };
                        let (_, item_resp) = ui
                            .row()
                            .w_fill()
                            .px(8)
                            .py(6)
                            .gap(8)
                            .items_center()
                            .rounded_sm()
                            .bg(item_bg)
                            .hover(|s| s.bg(highlight_bg))
                            .children_with_response(|ui| {
                                ui.icon(IconName::User).text_color(t.muted_foreground);
                                match contact.name.as_deref().map(str::trim) {
                                    Some(name) if !name.is_empty() => {
                                        ui.text(name).text_sm().font_semibold().truncate();
                                        ui.text(&contact.email).text_sm().muted().truncate();
                                    }
                                    _ => {
                                        ui.text(&contact.email).text_sm().truncate();
                                    }
                                }
                            });
                        if item_resp.hovered() {
                            self.autocomplete_index = idx;
                        }
                        if item_resp.pressed() || item_resp.clicked() {
                            picked_contact = Some((*kind, contact.clone()));
                        }
                    }
                });
        }

        if let Some((kind, contact)) = picked_contact {
            self.apply_autocomplete_pick(kind, &contact);
            let resp = match kind {
                RecipientKind::To => to_resp,
                RecipientKind::Cc => cc_resp,
                RecipientKind::Bcc => bcc_resp,
            };
            if let Some(resp) = resp {
                ui.focus(&resp);
            }
            next_focused_recipient = Some(kind);
        } else if let Some(lost_kind) = lost_focus_field {
            self.recipient_field_mut(lost_kind).commit_input();
        }

        self.focused_recipient = next_focused_recipient;
        self.active_autocomplete = active_overlay.map(|(kind, _, _)| kind);

        if !self.focus_applied {
            self.focus_applied = true;
            match self.initial_focus {
                ComposeFocus::To => {
                    if let Some(resp) = to_resp {
                        ui.focus(&resp);
                    }
                }
                ComposeFocus::Body => {
                    if let Some(resp) = body_resp {
                        ui.focus(&resp);
                        ui.select_text(&resp, 0..0);
                    }
                }
            }
        }
        if std::mem::take(&mut self.pending_focus_subject)
            && let Some(resp) = subject_resp
        {
            ui.focus(&resp);
        }

        self.body_focused_last_frame = body_resp.as_ref().is_some_and(cpui::Response::focused);
        if let Some(resp) = &body_resp
            && let Some(sel) = ui.text_selection(resp)
        {
            self.last_body_selection = Some(sel.range());
        }

        if let Some(md_act) = pending_md_action
            && let Some(resp) = &body_resp
        {
            let sel = ui
                .text_selection(resp)
                .map(|s| s.range())
                .or_else(|| self.last_body_selection.clone())
                .unwrap_or(self.body.len()..self.body.len());
            let (replace_range, replacement, next_sel) =
                compute_markdown_edit(&self.body, sel, md_act);
            ui.replace_text(resp, replace_range, &replacement);
            ui.select_text(resp, next_sel);
            ui.focus(resp);
        }

        // Markdown 剪贴板图片粘贴：
        // - 正文框持有焦点时由 `body_resp.pasted()` 捕获（覆盖 Ctrl+V / Cmd+V / Shift+Insert / 右键粘贴）；
        // - 刚切到「分栏」等未聚焦任何输入框时，若非头部字段聚焦，也允许直接按粘贴快捷键贴图。
        let body_pasted = body_resp.as_ref().is_some_and(cpui::Response::pasted);
        let header_focused = [&to_resp, &cc_resp, &bcc_resp, &subject_resp]
            .iter()
            .any(|r| r.as_ref().is_some_and(cpui::Response::focused));
        let window_paste_shortcut = !header_focused
            && (ui.shortcut_pressed(Shortcut::command('v'))
                || (cfg!(not(target_vendor = "apple"))
                    && ui.shortcut_pressed(Shortcut::new(Key::Insert).shift())));
        if !sending
            && !modal_open
            && self.format == ComposeFormat::Markdown
            && self.view_mode != ComposeViewMode::Preview
            && (body_pasted || window_paste_shortcut)
            && ui
                .clipboard_text()
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            if let Some(img) = ui.clipboard_image() {
                self.insert_clipboard_png(ui, body_resp.as_ref(), img.into_png());
            } else {
                #[cfg(not(test))]
                let image_paths = crate::platform::clipboard_image_files();
                #[cfg(test)]
                let image_paths: Vec<PathBuf> = Vec::new();
                if !image_paths.is_empty() {
                    let count =
                        self.insert_inline_image_paths(ui, body_resp.as_ref(), &image_paths);
                    if count > 0 {
                        ui.toast(if count == 1 {
                            "已粘贴图片到正文".to_owned()
                        } else {
                            format!("已粘贴 {count} 张图片到正文")
                        })
                        .success();
                    }
                }
            }
        }

        self.poll_inline_image_dialog(ui, body_resp.as_ref());

        if trigger_send && !sending {
            // 发送前自动提交尚未按回车的收件人文本。
            self.to.commit_input();
            self.cc.commit_input();
            self.bcc.commit_input();
            match self.build_outgoing(accounts, from_id) {
                Ok(outgoing) => {
                    self.error = None;
                    if outgoing.subject.trim().is_empty() {
                        self.pending_empty_subject_send = Some((from_id, Box::new(outgoing)));
                        ui.open_dialog(EMPTY_SUBJECT_DIALOG);
                    } else {
                        action = ComposeAction::Send {
                            account_id: from_id,
                            outgoing: Box::new(outgoing),
                        };
                    }
                }
                Err(err) => {
                    self.set_error(err);
                }
            }
        }

        if from_id != 0 {
            self.account_id = Some(from_id);
        }
        if let Some(idx) = remove_att
            && idx < self.attachments.len()
        {
            let removed = self.attachments.remove(idx);
            if removed.content_id.is_some() {
                self.preview_hash = 0;
            }
        }
        if add_att {
            let dialog = FileDialog::open_files().title("选择附件");
            ui.show_file_dialog(ADD_ATTACHMENTS_DIALOG, dialog);
        }
        if insert_inline_img {
            let dialog = FileDialog::open_files()
                .title("插入内嵌图片")
                .filter("图片文件", &["png", "jpg", "jpeg", "gif", "webp"]);
            ui.show_file_dialog(INSERT_INLINE_IMAGE_DIALOG, dialog);
        }

        // 记录编辑时间戳，停止输入 3 秒后静默自动保存草稿，防止内容意外丢失。
        let after_frame = self.capture_snapshot();
        if after_frame != before_frame {
            self.last_edit_at = Some(Instant::now());
        }
        if matches!(action, ComposeAction::None)
            && !sending
            && !request_close
            && !modal_open
            && !accounts.is_empty()
            && self.is_dirty()
            && self.has_meaningful_content()
        {
            let edited_at = *self.last_edit_at.get_or_insert_with(Instant::now);
            let elapsed = edited_at.elapsed();
            if elapsed >= AUTO_SAVE_DELAY {
                action = ComposeAction::SaveDraft {
                    silent: true,
                    close_after: false,
                };
            } else {
                ui.request_repaint_after(AUTO_SAVE_DELAY - elapsed);
            }
        }

        if request_close {
            if self.should_confirm_close() {
                let _ = ui.take_key(Key::Escape);
                ui.open_dialog(COMPOSE_CLOSE_DIALOG);
            } else {
                self.allow_close();
                ui.close_window();
            }
        }

        // 空主题发送二次提醒弹窗（保留 CPUI 退场动画，不瞬闪消失）。
        let empty_spec =
            self.pending_empty_subject_send
                .is_some()
                .then(|| motion::AlertDialogSpec {
                    title: "这封邮件没有主题".to_owned(),
                    description: "主题为空可能会让收件人难以识别邮件内容，确定要继续发送吗？"
                        .to_owned(),
                    confirm: "仍然发送".to_owned(),
                    cancel: "回去填写".to_owned(),
                    danger: false,
                });
        match motion::retained_alert_dialog(ui, EMPTY_SUBJECT_DIALOG, empty_spec) {
            motion::AlertOutcome::Confirmed => {
                if let Some((account_id, outgoing)) = self.pending_empty_subject_send.take() {
                    action = ComposeAction::Send {
                        account_id,
                        outgoing,
                    };
                }
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_empty_subject_send = None;
                self.pending_focus_subject = true;
            }
            motion::AlertOutcome::None => {}
        }

        // 未保存关闭确认弹窗：提供“保存草稿并关闭 / 不保存并关闭 / 继续编辑”三选。
        let mut close_confirm_choice: Option<u8> = None;
        ui.dialog(COMPOSE_CLOSE_DIALOG)
            .title("保存未发送的邮件？")
            .children(|ui| {
                ui.column().w_fill().gap(14).children(|ui| {
                    ui.text("当前写信内容有尚未保存的修改。是否先存入「草稿箱」再关闭？")
                        .muted();
                    ui.row()
                        .w_fill()
                        .gap(8)
                        .justify_end()
                        .items_center()
                        .children(|ui| {
                            if motion::animated_action(
                                ui,
                                "compose-close-keep",
                                false,
                                reduced_motion,
                                |ui| ui.button("继续编辑").ghost().response(),
                            )
                            .clicked()
                            {
                                close_confirm_choice = Some(0);
                            }
                            if motion::animated_action(
                                ui,
                                "compose-close-discard",
                                false,
                                reduced_motion,
                                |ui| ui.button("不保存并关闭").danger().response(),
                            )
                            .clicked()
                            {
                                close_confirm_choice = Some(1);
                            }
                            if motion::animated_action(
                                ui,
                                "compose-close-save",
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button("保存草稿并关闭")
                                        .icon(IconName::Save)
                                        .primary()
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                close_confirm_choice = Some(2);
                            }
                        });
                });
            });
        match close_confirm_choice {
            Some(0) => {
                ui.close_dialog(COMPOSE_CLOSE_DIALOG);
                ui.request_repaint();
            }
            Some(1) => {
                ui.close_dialog(COMPOSE_CLOSE_DIALOG);
                self.allow_close();
                ui.close_window();
            }
            Some(2) => {
                ui.close_dialog(COMPOSE_CLOSE_DIALOG);
                action = ComposeAction::SaveDraft {
                    silent: false,
                    close_after: true,
                };
            }
            _ => {}
        }

        action
    }

    fn clear_dismissed_if_changed(&mut self, kind: RecipientKind) {
        if let Some((k, prev)) = &self.autocomplete_dismissed
            && *k == kind
            && prev != &self.recipient_field(kind).input
        {
            self.autocomplete_dismissed = None;
        }
    }

    fn autocomplete_candidates(&self, kind: RecipientKind, contacts: &[Address]) -> Vec<Address> {
        let field = self.recipient_field(kind);
        if let Some((k, dismissed)) = &self.autocomplete_dismissed
            && *k == kind
            && dismissed == &field.input
        {
            return Vec::new();
        }
        matching_contacts(field, contacts)
    }

    fn apply_autocomplete_pick(&mut self, kind: RecipientKind, addr: &Address) {
        let formatted = addr.to_string();
        let field = self.recipient_field_mut(kind);
        field.push_chip(&formatted);
        field.input.clear();
        self.autocomplete_index = 0;
        self.autocomplete_dismissed = None;
    }

    fn add_attachment_paths(&mut self, paths: &[PathBuf]) -> usize {
        let mut added = 0usize;
        for path in paths {
            if path.is_dir() {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("文件夹");
                self.set_error(format!("不支持直接添加文件夹「{name}」，请先压缩后再添加"));
                continue;
            }
            match std::fs::read(path) {
                Ok(data) if data.len() > MAX_ATTACHMENT_BYTES => {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("附件");
                    self.set_error(format!("附件「{name}」超过 25 MB 限制"));
                }
                Ok(data) => {
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("attachment")
                        .to_owned();
                    let mime_type = guess_mime_type(&filename).to_owned();
                    self.attachments.push(OutgoingAttachment {
                        filename,
                        mime_type,
                        data,
                        content_id: None,
                    });
                    added += 1;
                }
                Err(err) => {
                    self.set_error(format!("读取附件失败：{err}"));
                }
            }
        }
        added
    }
}

struct RecipientRowOutput {
    input_resp: cpui::Response,
    row_rect: Rect,
}

/// 渲染收件人 / 抄送 / 密送胶囊输入行：地址胶囊 + 行内无边框输入 + 即时格式校验。
fn render_recipient_row(
    ui: &mut Ui<'_>,
    label: &str,
    placeholder: &str,
    aria_label: &str,
    field: &mut RecipientField,
    disabled: bool,
    commit_on_enter: bool,
) -> RecipientRowOutput {
    let t = ui.theme();
    let focus_bg = t
        .background
        .mix(t.accent, if t.is_dark() { 0.08 } else { 0.04 });
    let mut remove_idx: Option<usize> = None;

    let (input_resp, row_resp) = ui
        .row()
        .w_fill()
        .min_h(44)
        .px(16)
        .py(6)
        .gap(12)
        .items_start()
        .focus_within(|s| s.bg(focus_bg))
        .children_with_response(|ui| {
            ui.text(label).muted().w(48).mt(5);
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                let mut chip_btn_theme = t;
                chip_btn_theme.control_height_sm = 18.0;
                for (idx, raw) in field.chips.iter().enumerate() {
                    let (display, check) = inspect_recipient_chip(raw);
                    ui.key(idx, |ui| match check {
                        Ok(addr) => {
                            let full_tip = addr.to_string();
                            let (_, chip_resp) = ui
                                .row()
                                .pl(8)
                                .pr(3)
                                .py(2)
                                .gap(4)
                                .items_center()
                                .bg(t.muted)
                                .border(1, t.border)
                                .rounded_full()
                                .children_with_response(|ui| {
                                    ui.text(&display).text_sm();
                                    if ui.with_theme(chip_btn_theme, |ui| {
                                        ui.button(format!("移除收件人 {display}"))
                                            .icon(IconName::Close)
                                            .small()
                                            .ghost()
                                            .icon_only()
                                            .disabled(disabled)
                                            .tooltip("移除")
                                            .clicked()
                                    }) {
                                        remove_idx = Some(idx);
                                    }
                                });
                            ui.tooltip(&chip_resp, full_tip);
                        }
                        Err(err) => {
                            let err_tip = format!("地址格式有误：{err}");
                            let (_, chip_resp) = ui
                                .row()
                                .pl(8)
                                .pr(3)
                                .py(2)
                                .gap(4)
                                .items_center()
                                .bg(t.danger.alpha(0.10))
                                .border(1, t.danger)
                                .rounded_full()
                                .children_with_response(|ui| {
                                    ui.icon(IconName::Alert).text_color(t.danger);
                                    ui.text(&display).text_sm().text_color(t.danger);
                                    if ui.with_theme(chip_btn_theme, |ui| {
                                        ui.button(format!("移除无效地址 {display}"))
                                            .icon(IconName::Close)
                                            .small()
                                            .ghost()
                                            .icon_only()
                                            .disabled(disabled)
                                            .tooltip("移除无效地址")
                                            .clicked()
                                    }) {
                                        remove_idx = Some(idx);
                                    }
                                });
                            ui.tooltip(&chip_resp, err_tip);
                        }
                    });
                }
                let ph = if field.chips.is_empty() {
                    placeholder
                } else {
                    "继续添加…"
                };
                ui.row().min_w(140).w_fill().children(|ui| {
                    ui.text_input(&mut field.input)
                        .placeholder(ph)
                        .aria_label(aria_label)
                        .unframed()
                        .w_fill()
                        .disabled(disabled)
                        .response()
                })
            })
        });

    if let Some(idx) = remove_idx
        && idx < field.chips.len()
    {
        field.chips.remove(idx);
    }
    if input_resp.changed() {
        field.commit_delimiters();
    }
    if commit_on_enter && input_resp.submitted() {
        field.commit_input();
    }

    RecipientRowOutput {
        input_resp,
        row_rect: row_resp.rect(),
    }
}

/// 写信窗口的一条字段行：左侧固定宽度的灰色标签 + 右侧内容；行内有焦点时整行淡淡着色。
fn field_row(ui: &mut Ui<'_>, label: &str, content: impl FnOnce(&mut Ui<'_>)) {
    let t = ui.theme();
    let focus_bg = t
        .background
        .mix(t.accent, if t.is_dark() { 0.08 } else { 0.04 });
    ui.row()
        .w_fill()
        .min_h(44)
        .px(16)
        .gap(12)
        .items_center()
        .focus_within(|s| s.bg(focus_bg))
        .children(|ui| {
            ui.text(label).muted().w(48);
            content(ui);
        });
}

impl ComposeState {
    fn poll_attachment_dialog(&mut self, ui: &mut Ui<'_>) {
        match ui.file_dialog_outcome(ADD_ATTACHMENTS_DIALOG) {
            Some(FileDialogOutcome::Chosen(paths)) => {
                let paths = paths.to_vec();
                self.add_attachment_paths(&paths);
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.set_error("当前环境无法打开系统文件选择对话框");
            }
            _ => {}
        }
    }

    /// 新插入图片的 Content-ID：`img-N@mini-mail`，跳过附件里已经用掉的（回复 mini-mail 发出的邮件时，
    /// 引用带进来的内嵌图片可能也叫这个名字）。
    fn alloc_inline_image_cid(&mut self) -> String {
        loop {
            let id = self.next_inline_image_id.max(1);
            self.next_inline_image_id = id.saturating_add(1);
            let cid = format!("img-{id}@mini-mail");
            let taken = self.attachments.iter().any(|a| {
                a.content_id
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case(&cid))
            });
            if !taken {
                return cid;
            }
        }
    }

    /// 保留原排版的引用 HTML 与它用到的内嵌图片（没有保留引用时为 `None`）：图片从附件里按 Content-ID 挑，
    /// 附件里已经没有的图片从引用里去掉（规则见 [`mail_core::reply::quote_inline_images`]）。
    fn quote_with_images(&self) -> Option<(String, Vec<&OutgoingAttachment>)> {
        let html = self
            .quoted_html
            .as_deref()
            .filter(|h| self.preserve_html_quote && !h.trim().is_empty())?;
        let inline: Vec<&OutgoingAttachment> = self
            .attachments
            .iter()
            .filter(|a| a.content_id.is_some())
            .collect();
        Some(quote_inline_images(html, inline, |a| {
            a.content_id.as_deref()
        }))
    }

    /// 发信用的引用：同 [`Self::quote_with_images`]，图片复制一份放进待发邮件。
    fn quote_html_for_send(&self) -> Option<(String, Vec<OutgoingAttachment>)> {
        self.quote_with_images()
            .map(|(html, images)| (html, images.into_iter().cloned().collect()))
    }

    fn insert_body_snippet(
        &mut self,
        ui: &mut Ui<'_>,
        body_resp: Option<&cpui::Response>,
        snippet: &str,
        newline_if_append: bool,
    ) {
        if let Some(resp) = body_resp {
            let sel = ui
                .text_selection(resp)
                .map(|s| s.range())
                .or_else(|| self.last_body_selection.clone())
                .unwrap_or(self.body.len()..self.body.len());
            let mut start = sel.start.min(self.body.len());
            while start > 0 && !self.body.is_char_boundary(start) {
                start -= 1;
            }
            let mut end = sel.end.min(self.body.len()).max(start);
            while end > start && !self.body.is_char_boundary(end) {
                end -= 1;
            }
            let caret = start + snippet.len();
            ui.replace_text(resp, start..end, snippet);
            ui.select_text(resp, caret..caret);
            ui.focus(resp);
        } else {
            if newline_if_append && !self.body.is_empty() && !self.body.ends_with('\n') {
                self.body.push('\n');
            }
            self.body.push_str(snippet);
        }
        self.preview_hash = 0;
    }

    fn insert_clipboard_png(
        &mut self,
        ui: &mut Ui<'_>,
        body_resp: Option<&cpui::Response>,
        png: Vec<u8>,
    ) {
        if png.len() > MAX_ATTACHMENT_BYTES {
            self.set_error("剪贴板图片超过 25 MB 限制");
            return;
        }
        let cid = self.alloc_inline_image_cid();
        let filename = format!("pasted-{}.png", self.next_inline_image_id - 1);
        self.attachments.push(OutgoingAttachment {
            filename,
            mime_type: "image/png".into(),
            data: png,
            content_id: Some(cid.clone()),
        });
        let snippet = format!("![图片](cid:{cid})");
        self.insert_body_snippet(ui, body_resp, &snippet, false);
        ui.toast("已粘贴图片到正文").success();
    }

    fn insert_inline_image_paths(
        &mut self,
        ui: &mut Ui<'_>,
        body_resp: Option<&cpui::Response>,
        paths: &[PathBuf],
    ) -> usize {
        let mut inserted = String::new();
        let mut count = 0usize;
        for path in paths {
            match std::fs::read(path) {
                Ok(data) if data.len() > MAX_ATTACHMENT_BYTES => {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("图片");
                    self.set_error(format!("图片「{name}」超过 25 MB 限制"));
                }
                Ok(data) => {
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("image.png")
                        .to_owned();
                    let mime_type = guess_mime_type(&filename).to_owned();
                    let cid = self.alloc_inline_image_cid();
                    self.attachments.push(OutgoingAttachment {
                        filename: filename.clone(),
                        mime_type,
                        data,
                        content_id: Some(cid.clone()),
                    });
                    if !inserted.is_empty() {
                        inserted.push('\n');
                    }
                    inserted.push_str(&format!("![{filename}](cid:{cid})"));
                    count += 1;
                }
                Err(err) => self.set_error(format!("读取图片失败：{err}")),
            }
        }
        if !inserted.is_empty() {
            self.insert_body_snippet(ui, body_resp, &inserted, true);
        }
        count
    }

    fn poll_inline_image_dialog(&mut self, ui: &mut Ui<'_>, body_resp: Option<&cpui::Response>) {
        match ui.file_dialog_outcome(INSERT_INLINE_IMAGE_DIALOG) {
            Some(FileDialogOutcome::Chosen(paths)) => {
                let paths = paths.to_vec();
                self.insert_inline_image_paths(ui, body_resp, &paths);
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.set_error("当前环境无法打开系统文件选择对话框");
            }
            _ => {}
        }
    }

    fn compute_preview_hash(&self, is_dark: bool) -> u64 {
        let mut h = DefaultHasher::new();
        self.body.hash(&mut h);
        self.preserve_html_quote.hash(&mut h);
        self.quote_header.hash(&mut h);
        self.quoted_html.hash(&mut h);
        is_dark.hash(&mut h);
        for att in &self.attachments {
            if let Some(cid) = &att.content_id {
                cid.hash(&mut h);
                att.data.len().hash(&mut h);
            }
        }
        h.finish().max(1)
    }

    fn compile_markdown_preview_html(&self) -> (String, String) {
        let inner = if self.body.trim().is_empty() {
            String::from(
                "<p style=\"color: #888;\">（预览区：输入 Markdown 内容后将实时展示最终邮件排版）</p>",
            )
        } else {
            markdown_to_email_html(&self.body)
        };
        // 与发信时一致：附件里已经没有的引用图片不显示
        let quote_html = self.quote_with_images().map(|(html, _)| html);
        let q_hdr = quote_html.as_ref().map(|_| self.quote_header.as_str());
        let full_html = build_composed_html(&inner, q_hdr, quote_html.as_deref());
        let plain = markdown_to_plain_text(&self.body);
        (plain, full_html)
    }

    fn sync_preview_body(&mut self, ui: &mut Ui<'_>, force_immediate: bool) {
        let theme = ui.theme();
        self.preview_background = theme.background;
        let is_dark = theme.is_dark();
        let target_hash = self.compute_preview_hash(is_dark);
        let needs_rebuild = self.preview_body.is_none() || self.preview_hash != target_hash;
        if !needs_rebuild {
            self.preview_dirty_at = None;
            return;
        }
        let now = Instant::now();
        if !force_immediate && self.preview_hash != 0 && self.preview_body.is_some() {
            let dirty_since = *self.preview_dirty_at.get_or_insert(now);
            let elapsed = now.saturating_duration_since(dirty_since);
            if elapsed < PREVIEW_DEBOUNCE {
                ui.request_repaint_after(PREVIEW_DEBOUNCE - elapsed);
                return;
            }
        }
        self.preview_dirty_at = None;
        self.preview_hash = target_hash;

        let (plain, html) = self.compile_markdown_preview_html();
        let inline_res: Vec<(String, Vec<u8>)> = self
            .attachments
            .iter()
            .filter_map(|a| Some((a.content_id.clone()?, a.data.clone())))
            .collect();
        let msg_body = MessageBody {
            text: Some(plain),
            html: Some(html),
            attachments: Vec::new(),
        };
        let appearance = if is_dark {
            let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            BodyAppearance::Dark {
                canvas: [
                    to_u8(theme.background.r),
                    to_u8(theme.background.g),
                    to_u8(theme.background.b),
                ],
            }
        } else {
            BodyAppearance::Light
        };
        let avail_w = self
            .preview_viewport
            .filter(|r| r.w > 1.0)
            .map(|r| (r.w - 16.0).max(160.0))
            .unwrap_or(360.0);
        self.preview_body = Some(BodyView::new(
            0,
            &msg_body,
            &inline_res,
            None,
            None,
            avail_w,
            ui.scale_factor(),
            appearance,
        ));
    }

    fn render_preview_pane(&mut self, ui: &mut Ui<'_>, force_immediate: bool) {
        self.sync_preview_body(ui, force_immediate);
        let t = ui.theme();
        let scale = ui.scale_factor();
        let pane_bg = t.background;
        // 滚动区自己不进命中列表，Response::rect() 恒为空；外面包一层可响应的 column 获取真实视口矩形。
        let (_, viewport_resp) = ui.column().fill().children_with_response(|ui| {
            ui.scroll()
                .fill()
                .bg(pane_bg)
                .scrollbar(Scrollbar::Auto)
                .children(|ui| {
                    if let Some(preview) = &mut self.preview_body {
                        let avail_w = self
                            .preview_viewport
                            .filter(|r| r.w > 1.0)
                            .map(|r| (r.w - 16.0).max(160.0))
                            .unwrap_or(360.0);
                        preview.layout(avail_w, scale, 1.0);
                        if preview.is_blitz_failed() {
                            ui.column().w_fill().p(14).children(|ui| {
                                render_fallback_body(ui, preview.fallback_doc(), None);
                            });
                        } else {
                            let height = preview.height();
                            let rev = preview.revision();
                            let area_resp = ui.column().w_fill().px(8).py(8).children(|ui| {
                                ui.custom_area(COMPOSE_PREVIEW_TAG, Sizing::FILL, height)
                                    .revision(rev)
                                    .response()
                            });
                            if let Some(vp) = self.preview_viewport.filter(|r| r.h > 1.0) {
                                let r = area_resp.rect();
                                if r.h > 0.0 {
                                    preview.ensure_visible(vp.y - r.y, vp.y + vp.h - r.y);
                                } else {
                                    preview.ensure_visible(0.0, vp.h.max(800.0));
                                }
                            } else {
                                preview.ensure_visible(0.0, 800.0);
                            }
                        }
                    }
                });
        });
        let vp = viewport_resp.rect();
        if vp.w > 1.0 && vp.h > 1.0 {
            self.preview_viewport = Some(vp);
        }
    }

    fn build_outgoing(
        &self,
        accounts: &[Account],
        account_id: AccountId,
    ) -> Result<OutgoingMessage, String> {
        let Some(account) = accounts.iter().find(|a| a.id == account_id) else {
            return Err("请先选择有效的发件账户".into());
        };
        let to =
            parse_recipient_input(&self.to.to_raw()).map_err(|e| format!("收件人格式有误：{e}"))?;
        let cc =
            parse_recipient_input(&self.cc.to_raw()).map_err(|e| format!("抄送格式有误：{e}"))?;
        let bcc =
            parse_recipient_input(&self.bcc.to_raw()).map_err(|e| format!("密送格式有误：{e}"))?;
        if to.is_empty() && cc.is_empty() && bcc.is_empty() {
            return Err("请至少填写一位收件人".into());
        }

        // 保留原排版的引用：引用用到的内嵌图片随信带上，附件里已经没有的图片从引用里去掉
        let (quote_html, quote_images) = match self.quote_html_for_send() {
            Some((html, images)) => (Some(html), images),
            None => (None, Vec::new()),
        };
        let (body_text, body_html, attachments) = match self.format {
            ComposeFormat::Markdown => {
                let inner_html = markdown_to_email_html(&self.body);
                let plain_core = markdown_to_plain_text(&self.body);
                let (plain, quote_hdr) = if quote_html.is_some() {
                    let combined_plain = if !self.quoted_plain.trim().is_empty()
                        && !plain_core.contains(self.quoted_plain.trim())
                    {
                        if plain_core.trim().is_empty() {
                            self.quoted_plain.clone()
                        } else {
                            format!("{}\n\n{}", plain_core.trim_end(), self.quoted_plain)
                        }
                    } else {
                        plain_core
                    };
                    (combined_plain, Some(self.quote_header.as_str()))
                } else {
                    (plain_core, None)
                };
                let full_html = build_composed_html(&inner_html, quote_hdr, quote_html.as_deref());
                // 自动剔除正文中已删掉 `cid:` 引用的孤儿内嵌图片（引用用到的另算），保留所有普通附件。
                let referenced_cids = extract_referenced_cids(&self.body);
                let mut kept_atts: Vec<OutgoingAttachment> = self
                    .attachments
                    .iter()
                    .filter(|att| match &att.content_id {
                        Some(cid) => referenced_cids.contains(&cid.to_ascii_lowercase()),
                        None => true,
                    })
                    .cloned()
                    .collect();
                append_inline_images(&mut kept_atts, quote_images);
                (plain, Some(full_html), kept_atts)
            }
            ComposeFormat::Plain => {
                let (plain, html) = if let Some(quote_html) = quote_html.as_deref() {
                    let plain = if !self.quoted_plain.trim().is_empty()
                        && !self.body.contains(self.quoted_plain.trim())
                    {
                        if self.body.trim().is_empty() {
                            self.quoted_plain.clone()
                        } else {
                            format!("{}\n\n{}", self.body.trim_end(), self.quoted_plain)
                        }
                    } else {
                        self.body.clone()
                    };
                    let html = build_reply_html(&self.body, &self.quote_header, quote_html);
                    (plain, Some(html))
                } else {
                    (self.body.clone(), None)
                };
                // 纯文本模式下只带引用用到的内嵌图片，其余孤立的内嵌 cid 图不带。
                let mut kept_atts: Vec<OutgoingAttachment> = self
                    .attachments
                    .iter()
                    .filter(|att| att.content_id.is_none())
                    .cloned()
                    .collect();
                append_inline_images(&mut kept_atts, quote_images);
                (plain, html, kept_atts)
            }
        };

        Ok(OutgoingMessage {
            from: Address::new(&account.display_name, &account.email),
            to,
            cc,
            bcc,
            subject: self.subject.trim().to_owned(),
            body_text,
            body_html,
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            attachments,
            calendar_part: None,
        })
    }
}

/// 把引用用到的内嵌图片并进要发出的附件；正文里也引用了同一张图（已在 `kept` 里）时不重复带。
fn append_inline_images(kept: &mut Vec<OutgoingAttachment>, images: Vec<OutgoingAttachment>) {
    for image in images {
        let duplicate = kept
            .iter()
            .any(|k| match (&k.content_id, &image.content_id) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                _ => false,
            });
        if !duplicate {
            kept.push(image);
        }
    }
}

/// 根据当前正文与选区计算 Markdown 工具栏编辑操作，返回 `(替换范围, 替换文本, 新选区范围)`。
fn compute_markdown_edit(
    body: &str,
    sel: Range<usize>,
    action: MarkdownEditAction,
) -> (Range<usize>, String, Range<usize>) {
    let clamp = |mut p: usize| {
        p = p.min(body.len());
        while !body.is_char_boundary(p) {
            p -= 1;
        }
        p
    };
    let start = clamp(sel.start.min(sel.end));
    let end = clamp(sel.start.max(sel.end));
    let selected = &body[start..end];

    let wrap_inline = |prefix: &str, suffix: &str, placeholder: &str| {
        if selected.is_empty() {
            let out = format!("{prefix}{placeholder}{suffix}");
            let sel_start = start + prefix.len();
            let sel_end = sel_start + placeholder.len();
            (start..end, out, sel_start..sel_end)
        } else if selected.starts_with(prefix)
            && selected.ends_with(suffix)
            && selected.len() >= prefix.len() + suffix.len()
        {
            let inner = &selected[prefix.len()..selected.len() - suffix.len()];
            (start..end, inner.to_owned(), start..start + inner.len())
        } else {
            let out = format!("{prefix}{selected}{suffix}");
            let sel_start = start + prefix.len();
            let sel_end = sel_start + selected.len();
            (start..end, out, sel_start..sel_end)
        }
    };

    let line_start = body[..start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = body[end..].find('\n').map_or(body.len(), |i| end + i);

    match action {
        MarkdownEditAction::Bold => wrap_inline("**", "**", "加粗文本"),
        MarkdownEditAction::Italic => wrap_inline("*", "*", "斜体文本"),
        MarkdownEditAction::Strike => wrap_inline("~~", "~~", "删除线文本"),
        MarkdownEditAction::Code => {
            if selected.contains('\n') {
                let out = format!("```\n{selected}\n```");
                let inner_start = start + 4;
                (start..end, out, inner_start..inner_start + selected.len())
            } else {
                wrap_inline("`", "`", "code")
            }
        }
        MarkdownEditAction::Heading => {
            let line = &body[line_start..line_end];
            let next_line = if let Some(rest) = line.strip_prefix("### ") {
                rest.to_owned()
            } else if let Some(rest) = line.strip_prefix("## ") {
                format!("### {rest}")
            } else if let Some(rest) = line.strip_prefix("# ") {
                format!("## {rest}")
            } else if line.trim().is_empty() {
                "## 标题".to_owned()
            } else {
                format!("## {line}")
            };
            let caret = line_start + next_line.len();
            (line_start..line_end, next_line, caret..caret)
        }
        MarkdownEditAction::Quote => {
            let block = &body[line_start..line_end];
            let next = if block.trim().is_empty() {
                "> 引用内容".to_owned()
            } else {
                block
                    .lines()
                    .map(|l| format!("> {l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let caret = line_start + next.len();
            (line_start..line_end, next, caret..caret)
        }
        MarkdownEditAction::BulletList => {
            let block = &body[line_start..line_end];
            let next = if block.trim().is_empty() {
                "- 列表项".to_owned()
            } else {
                block
                    .lines()
                    .map(|l| format!("- {l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let caret = line_start + next.len();
            (line_start..line_end, next, caret..caret)
        }
        MarkdownEditAction::OrderedList => {
            let block = &body[line_start..line_end];
            let next = if block.trim().is_empty() {
                "1. 列表项".to_owned()
            } else {
                block
                    .lines()
                    .enumerate()
                    .map(|(i, l)| format!("{}. {l}", i + 1))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let caret = line_start + next.len();
            (line_start..line_end, next, caret..caret)
        }
        MarkdownEditAction::Link => {
            let label = if selected.is_empty() {
                "链接文字"
            } else {
                selected
            };
            let url = "https://";
            let out = format!("[{label}]({url})");
            let url_start = start + 1 + label.len() + 2;
            (start..end, out, url_start..url_start + url.len())
        }
        MarkdownEditAction::Table => {
            let need_leading_nl = start > 0 && !body[..start].ends_with('\n');
            let prefix = if need_leading_nl { "\n\n" } else { "" };
            let tpl = format!("{prefix}| 列 1 | 列 2 |\n| --- | --- |\n| 内容 1 | 内容 2 |\n");
            let caret = start + tpl.len();
            (start..end, tpl, caret..caret)
        }
    }
}

/// 在后台线程执行一次真实发信并返回结果通道（供直发、发信撤回缓冲到期投递与会议回复共用）。
pub fn spawn_send(
    account: Account,
    route: SendRoute,
    data_dir: Option<PathBuf>,
    outgoing: OutgoingMessage,
    draft_id: Option<MessageId>,
    reply_to_message: Option<MessageId>,
    waker: Waker,
) -> Receiver<Result<SendOutcome, SendFailure>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("mini-mail-smtp".into())
        .spawn(move || {
            let res = send_with_route(
                &account,
                route,
                data_dir.as_deref(),
                outgoing,
                draft_id,
                reply_to_message,
            );
            let _ = tx.send(res);
            waker.wake();
        })
        .ok();
    rx
}

/// 按发信路线发出邮件：直连账户走 SMTP，经服务器的账户调用 `POST /v1/send`（同一幂等键自动重试）。
fn send_with_route(
    account: &Account,
    route: SendRoute,
    data_dir: Option<&std::path::Path>,
    outgoing: OutgoingMessage,
    draft_id: Option<MessageId>,
    reply_to_message: Option<MessageId>,
) -> Result<SendOutcome, SendFailure> {
    match route {
        SendRoute::Direct(credential) => send_with_credential(
            account,
            credential,
            data_dir,
            outgoing,
            draft_id,
            reply_to_message,
        )
        .map_err(SendFailure::new),
        SendRoute::Relay(target) => {
            let receipt = send_outgoing_via_server_blocking(&target, &outgoing)
                .map_err(|e| SendFailure::relay(&e, target.server.id))?;
            Ok(SendOutcome {
                account_id: account.id,
                outgoing,
                message_id_hdr: receipt.message_id,
                raw_rfc5322: receipt.raw_rfc5322,
                draft_id,
                reply_to_message,
                via_server: true,
            })
        }
    }
}

fn send_with_credential(
    account: &Account,
    credential: Credential,
    data_dir: Option<&std::path::Path>,
    outgoing: OutgoingMessage,
    draft_id: Option<MessageId>,
    reply_to_message: Option<MessageId>,
) -> Result<SendOutcome, String> {
    let receipt = match &credential {
        Credential::Password { secret } => send_mail_blocking_with_auth(
            &account.smtp,
            &account.login,
            SmtpAuth::Password(secret),
            &outgoing,
            SEND_TIMEOUT,
        )
        .map_err(|e| format!("{e:#}"))?,
        Credential::OAuth2 {
            provider,
            client_id,
            client_secret,
            access_token,
            refresh_token,
            expires_at,
            graph_access_token,
            graph_expires_at,
        } => {
            let mut active_token = access_token.clone();
            if expires_at.is_some_and(is_token_expiring) {
                let effective_id = if client_id.trim().is_empty() {
                    OAuthConfig::env_client_id(*provider)
                } else {
                    client_id.clone()
                };
                let cfg = OAuthConfig::for_provider_with_secret(
                    *provider,
                    effective_id.clone(),
                    client_secret.as_deref(),
                );
                let effective_secret = cfg.client_secret.clone();
                let refreshed = refresh_access_token_blocking(&cfg, refresh_token)
                    .map_err(|e| format!("刷新 OAuth2 令牌失败：{e:#}"))?;
                active_token = refreshed.access_token.clone();
                if let Some(dir) = data_dir {
                    let mut next_cred =
                        refreshed.into_credential_with_secret(effective_id, effective_secret);
                    if let Credential::OAuth2 {
                        graph_access_token: dst_gt,
                        graph_expires_at: dst_ge,
                        ..
                    } = &mut next_cred
                    {
                        *dst_gt = graph_access_token.clone();
                        *dst_ge = *graph_expires_at;
                    }
                    match Vault::open(dir.join("vault.bin"))
                        .and_then(|mut vault| vault.set(account.id, next_cred))
                    {
                        Ok(()) => {}
                        Err(err) => {
                            log::error!("发信刷新令牌后写回 vault 失败：{err:#}");
                        }
                    }
                }
            }
            send_mail_blocking_with_auth(
                &account.smtp,
                &account.login,
                SmtpAuth::XOAuth2(&active_token),
                &outgoing,
                SEND_TIMEOUT,
            )
            .map_err(|e| format!("{e:#}"))?
        }
    };

    Ok(SendOutcome {
        account_id: account.id,
        outgoing,
        message_id_hdr: receipt.message_id,
        raw_rfc5322: receipt.raw_rfc5322,
        draft_id,
        reply_to_message,
        via_server: false,
    })
}

/// 将引用抬头与正文拆分为预览区两段，避免 `quoted_plain` 开头自带抬头时重复渲染。
fn quote_preview_parts<'a>(
    quote_header: &'a str,
    quoted_plain: &str,
    quoted_html: Option<&str>,
) -> (Option<&'a str>, String) {
    let header = quote_header.trim();
    let header_opt = (!header.is_empty()).then_some(header);
    let plain_trimmed = quoted_plain.trim();
    let raw_body = if !plain_trimmed.is_empty() {
        if let Some(h) = header_opt
            && let Some(rest) = plain_trimmed.strip_prefix(h)
        {
            rest.trim_start_matches(['\r', '\n'])
        } else {
            plain_trimmed
        }
    } else {
        quoted_html.unwrap_or_default().trim()
    };
    let shown: String = raw_body.chars().take(1200).collect();
    (header_opt, shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_route_follows_account_source_and_flags_repair() {
        use mail_core::model::{AuthMethod, MailServer, Security, ServerConfig};

        let mut store = Store::open_in_memory().unwrap();
        let mut vault = Vault::in_memory();
        let config = |host: &str| ServerConfig {
            host: host.into(),
            port: 993,
            security: Security::Tls,
        };
        let account = |email: &str, source: AccountSource| Account {
            id: 0,
            display_name: String::new(),
            email: email.into(),
            login: email.into(),
            imap: config("imap.example.test"),
            smtp: config("smtp.example.test"),
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source,
        };

        // 直连账户：有凭据走本机 SMTP，没有凭据给出提示且不要求重新配对。
        let direct = store
            .add_account(&account("lilei@example.test", AccountSource::Direct))
            .unwrap();
        let missing = select_send_route(&store, &vault, &direct)
            .err()
            .expect("没有凭据时不能发信");
        assert!(missing.message.contains("未找到该账户的发信凭据"));
        assert_eq!(missing.repair_server, None);
        vault
            .set(
                direct.id,
                Credential::Password {
                    secret: "app-password".into(),
                },
            )
            .unwrap();
        assert!(matches!(
            select_send_route(&store, &vault, &direct),
            Ok(SendRoute::Direct(Credential::Password { .. }))
        ));

        // 经服务器的账户：有设备令牌就交给服务器发出。
        let server = store
            .add_mail_server(&MailServer {
                id: 0,
                name: "家里的服务器".into(),
                base_url: "https://relay.example.test:8443".into(),
                tls_pin: None,
                device_id: "device".into(),
                server_epoch: "epoch".into(),
                change_cursor: 0,
                sort_order: 0,
                created_at: 0,
            })
            .unwrap();
        let relay = store
            .add_account(&account(
                "alice@example.test",
                AccountSource::Relay {
                    server_id: server.id,
                    remote_account_id: 7,
                },
            ))
            .unwrap();
        let no_token = select_send_route(&store, &vault, &relay)
            .err()
            .expect("没有设备令牌时不能经服务器发信");
        assert_eq!(
            no_token.repair_server,
            Some(server.id),
            "令牌缺失应提示重新配对这台服务器"
        );
        assert!(no_token.message.contains("重新配对"));

        vault
            .set_server_token(server.id, "device-token".into())
            .unwrap();
        match select_send_route(&store, &vault, &relay) {
            Ok(SendRoute::Relay(target)) => {
                assert_eq!(target.server.id, server.id);
                assert_eq!(target.remote_account_id, 7);
            }
            Ok(SendRoute::Direct(_)) => panic!("经服务器的账户不能走直连"),
            Err(err) => panic!("应能经服务器发信：{}", err.message),
        }

        // 所属服务器不存在：说明原因，但重新配对也无从谈起。
        let orphan = Account {
            source: AccountSource::Relay {
                server_id: server.id + 100,
                remote_account_id: 7,
            },
            ..relay.clone()
        };
        let missing_server = select_send_route(&store, &vault, &orphan)
            .err()
            .expect("服务器不存在时不能发信");
        assert_eq!(missing_server.repair_server, None);
        assert!(
            missing_server
                .message
                .contains("未找到该账户所属的邮件服务器")
        );
    }

    #[test]
    fn compose_dirty_and_close_confirm_ignore_default_signature() {
        let mut c = ComposeState::default();
        c.set_initial_signature_body("\n\n-- \n李雷");
        c.body = "\n\n-- \n李雷".into();
        c.mark_clean();
        assert!(!c.is_dirty());
        assert!(!c.has_meaningful_content());
        assert!(!c.should_confirm_close());

        c.body.insert_str(0, "你好");
        assert!(c.is_dirty());
        assert!(c.has_meaningful_content());
        assert!(c.should_confirm_close());

        c.mark_saved(42);
        assert_eq!(c.draft_id, Some(42));
        assert!(!c.is_dirty());
        assert!(!c.should_confirm_close());

        c.subject = "修改主题".into();
        assert!(c.should_confirm_close());
        c.allow_close();
        assert!(!c.should_confirm_close());
    }

    #[test]
    fn recipient_field_splits_deduplicates_and_validates_chips() {
        let mut field = RecipientField::from_raw(
            "\"张, 三\" <zhang@example.com>, han@example.com; HAN@example.com",
        );
        assert_eq!(field.chips.len(), 2);
        assert_eq!(field.chips[0], "\"张, 三\" <zhang@example.com>");
        assert_eq!(field.chips[1], "han@example.com");

        field.input = "li@example.com，invalid-addr；next".into();
        assert!(field.commit_delimiters());
        assert_eq!(field.chips.len(), 4);
        assert_eq!(field.input, "next");

        let (label_ok, res_ok) = inspect_recipient_chip(&field.chips[2]);
        assert_eq!(label_ok, "li@example.com");
        assert!(res_ok.is_ok());

        let (label_bad, res_bad) = inspect_recipient_chip(&field.chips[3]);
        assert_eq!(label_bad, "invalid-addr");
        assert!(res_bad.is_err());

        field.commit_input();
        assert_eq!(field.chips.len(), 5);
        assert!(field.input.is_empty());
        assert!(field.to_raw().contains("next"));
    }

    #[test]
    fn matching_contacts_excludes_existing_and_filters_by_name_or_email() {
        let contacts = vec![
            Address::new("韩梅梅", "han@example.com"),
            Address::new("李伟", "liwei@example.com"),
            Address::new("GitHub", "notifications@github.com"),
        ];
        let mut field = RecipientField::from_raw("han@example.com");
        field.input = "han".into();
        // 韩梅梅已选，应被排除；其余联系人均不含 han，因此无匹配。
        assert!(matching_contacts(&field, &contacts).is_empty());

        field.input = "李".into();
        let matched = matching_contacts(&field, &contacts);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].email, "liwei@example.com");
    }

    #[test]
    fn escape_opens_close_confirm_dialog_instead_of_dismissing_immediately() {
        struct Harness {
            compose: ComposeState,
            dialog_open: bool,
        }
        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let _ = self.compose.show(ui, &[], &[], true, true);
                self.dialog_open = ui.is_dialog_open(COMPOSE_CLOSE_DIALOG);
            }
        }

        let mut compose = ComposeState::default();
        compose.mark_clean();
        compose.subject = "未保存主题".into();
        assert!(compose.should_confirm_close());

        let mut target = cpui::Offscreen::new(720.0, 600.0, 1.0).expect("创建离屏画布失败");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(crate::app::keymap());
        let mut app = Harness {
            compose,
            dialog_open: false,
        };

        // 首帧稳定布局与初始状态。
        ctx.frame(&mut target, &mut app);
        assert!(!app.dialog_open);

        // 第一次按 Esc：应打开未保存确认对话框，而不是在同一帧被立即 dismiss。
        ctx.input.push_shortcut(Shortcut::new(Key::Escape));
        ctx.frame(&mut target, &mut app);
        assert!(
            app.dialog_open,
            "按 Esc 触发关闭确认后，对话框应保持打开状态"
        );

        // 再按一次 Esc：此时弹窗本身作为顶层 closer 接收 Esc 并关闭（回到继续编辑）。
        ctx.input.push_shortcut(Shortcut::new(Key::Escape));
        ctx.frame(&mut target, &mut app);
        assert!(!app.dialog_open, "在关闭确认弹窗打开时再按 Esc 应关闭弹窗");
    }

    #[test]
    fn quote_preview_strips_duplicate_header() {
        let header = "在 2026年12月13日 周日 09:35，极客周刊 <weekly@example.com> 写道：";
        let plain = format!("{header}\n> 第一行\n> 第二行\n");
        let (h, body) = quote_preview_parts(header, &plain, Some("<p>raw</p>"));
        assert_eq!(h, Some(header));
        assert!(
            !body.starts_with(header),
            "预览正文不应再重复显示抬头：{body:?}"
        );
        assert!(body.starts_with("> 第一行"));
    }

    #[test]
    fn quote_preview_panel_stays_bounded_and_keeps_editor_and_footer_in_view() {
        struct Harness {
            compose: ComposeState,
        }
        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let _ = self.compose.show(ui, &[], &[], true, true);
            }
        }

        let header = "在 2026年12月13日 周日 09:35，极客周刊 <weekly@example.com> 写道：";
        let long_lines: String = (0..60)
            .map(|i| format!("> 第 {i} 行很长的引用内容测试滚动上限\n"))
            .collect();
        let mut compose = ComposeState {
            quoted_html: Some("<p>长引用</p>".into()),
            quote_header: header.into(),
            quoted_plain: format!("{header}\n{long_lines}"),
            preserve_html_quote: true,
            show_html_quote_preview: true,
            ..Default::default()
        };
        compose.mark_clean();

        let mut target = cpui::Offscreen::new(720.0, 600.0, 1.0).expect("创建离屏画布失败");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(crate::app::keymap());
        let mut app = Harness { compose };
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        let body_r = app.compose.last_body_rect;
        let send_r = app.compose.last_send_rect;
        assert!(
            body_r.h >= 100.0,
            "展开 60 行引用预览后，正文编辑框仍应保留至少 100px 高度，实际={body_r:?}"
        );
        assert!(
            send_r.h > 0.0 && send_r.y + send_r.h <= 600.0,
            "展开 60 行引用预览后，底部发送按钮应完整位于 600px 窗内，实际={send_r:?}"
        );
    }

    #[test]
    fn markdown_toolbar_helpers_wrap_toggle_and_build_html_with_pruned_cids() {
        let (r, s, next) = compute_markdown_edit("hello world", 6..11, MarkdownEditAction::Bold);
        assert_eq!(r, 6..11);
        assert_eq!(s, "**world**");
        assert_eq!(next, 8..13);

        // 对已经加粗的选区再按加粗会取消包裹。
        let (r2, s2, _) = compute_markdown_edit("**world**", 0..9, MarkdownEditAction::Bold);
        assert_eq!(r2, 0..9);
        assert_eq!(s2, "world");

        // 标题在 ## / ### / 普通之间循环。
        let (_, h2, _) = compute_markdown_edit("标题行", 0..0, MarkdownEditAction::Heading);
        assert_eq!(h2, "## 标题行");
        let (_, h3, _) = compute_markdown_edit("## 标题行", 0..0, MarkdownEditAction::Heading);
        assert_eq!(h3, "### 标题行");
        let (_, plain, _) = compute_markdown_edit("### 标题行", 0..0, MarkdownEditAction::Heading);
        assert_eq!(plain, "标题行");

        // Markdown 模式发信应生成内联 CSS HTML，并自动剔除正文中已删除的孤儿 cid 图片。
        let srv = mail_core::model::ServerConfig {
            host: "mail.example.com".into(),
            port: 993,
            security: mail_core::model::Security::Tls,
        };
        let acc = Account {
            id: 1,
            display_name: "李雷".into(),
            email: "lilei@example.com".into(),
            login: "lilei@example.com".into(),
            imap: srv.clone(),
            smtp: srv,
            auth: mail_core::model::AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: mail_core::model::AccountSource::Direct,
        };
        let mut compose = ComposeState {
            format: ComposeFormat::Markdown,
            subject: "Markdown 测试".into(),
            body: "**重要** 见图 ![图](cid:img-1@mini-mail)".into(),
            attachments: vec![
                OutgoingAttachment {
                    filename: "keep.png".into(),
                    mime_type: "image/png".into(),
                    data: vec![1, 2, 3],
                    content_id: Some("img-1@mini-mail".into()),
                },
                OutgoingAttachment {
                    filename: "orphan.png".into(),
                    mime_type: "image/png".into(),
                    data: vec![4, 5, 6],
                    content_id: Some("img-2@mini-mail".into()),
                },
                OutgoingAttachment {
                    filename: "doc.pdf".into(),
                    mime_type: "application/pdf".into(),
                    data: vec![7, 8],
                    content_id: None,
                },
            ],
            ..ComposeState::default()
        };
        compose.to.set_raw("han@example.com");
        let out = compose.build_outgoing(&[acc], 1).unwrap();
        let html = out.body_html.as_deref().unwrap();
        assert!(html.contains("<strong>重要</strong>"));
        assert!(html.contains("cid:img-1@mini-mail"));
        assert_eq!(out.attachments.len(), 2, "孤儿内嵌图应被自动剔除");
        assert!(out.attachments.iter().any(|a| a.filename == "keep.png"));
        assert!(out.attachments.iter().any(|a| a.filename == "doc.pdf"));
    }

    /// 测引用用的直连发件账户（id 1）。
    fn quote_test_account() -> Account {
        let srv = mail_core::model::ServerConfig {
            host: "mail.example.com".into(),
            port: 993,
            security: mail_core::model::Security::Tls,
        };
        Account {
            id: 1,
            display_name: "李雷".into(),
            email: "lilei@example.com".into(),
            login: "lilei@example.com".into(),
            imap: srv.clone(),
            smtp: srv,
            auth: mail_core::model::AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: mail_core::model::AccountSource::Direct,
        }
    }

    fn quote_test_image(name: &str, cid: &str) -> OutgoingAttachment {
        OutgoingAttachment {
            filename: name.into(),
            mime_type: "image/png".into(),
            data: vec![0x89, b'P', b'N', b'G'],
            content_id: Some(cid.into()),
        }
    }

    /// 回复保留原排版时，引用用到的原邮件内嵌图片随信发出；改成不保留、或图片已从附件移除时不带，引用里也不留裂图。
    #[test]
    fn quoted_html_carries_its_inline_images() {
        let acc = quote_test_account();
        let image = quote_test_image;
        let quoted = "<p>Logo：<img src=\"cid:logo@corp\"></p><p><img src=\"cid:chart@corp\"></p>";
        for format in [ComposeFormat::Plain, ComposeFormat::Markdown] {
            let mut compose = ComposeState {
                format,
                subject: "Re: 设计稿".into(),
                body: "收到".into(),
                quoted_html: Some(quoted.into()),
                quote_header: "在 …，张伟 写道：".into(),
                preserve_html_quote: true,
                attachments: vec![
                    image("logo.png", "logo@corp"),
                    image("chart.png", "chart@corp"),
                    OutgoingAttachment {
                        filename: "doc.pdf".into(),
                        mime_type: "application/pdf".into(),
                        data: vec![7, 8],
                        content_id: None,
                    },
                ],
                ..ComposeState::default()
            };
            compose.to.set_raw("zhang@corp.example");

            let out = compose
                .build_outgoing(std::slice::from_ref(&acc), 1)
                .unwrap();
            let html = out.body_html.as_deref().unwrap();
            assert!(html.contains("cid:logo@corp") && html.contains("cid:chart@corp"));
            let names: Vec<&str> = out
                .attachments
                .iter()
                .map(|a| a.filename.as_str())
                .collect();
            assert_eq!(names, ["doc.pdf", "logo.png", "chart.png"], "{format:?}");
            assert_eq!(
                out.attachments[1].content_id.as_deref(),
                Some("logo@corp"),
                "按原来的 Content-ID 作为内嵌部分发出"
            );

            // 用户把其中一张图从附件里移除：引用里去掉这张，不留裂图
            compose.attachments.remove(1);
            let out = compose
                .build_outgoing(std::slice::from_ref(&acc), 1)
                .unwrap();
            let html = out.body_html.as_deref().unwrap();
            assert!(html.contains("cid:logo@corp") && !html.contains("cid:chart@corp"));
            assert_eq!(out.attachments.len(), 2, "{format:?}");

            // 不保留原排版：引用的内嵌图片一张都不带
            compose.preserve_html_quote = false;
            let out = compose
                .build_outgoing(std::slice::from_ref(&acc), 1)
                .unwrap();
            let names: Vec<&str> = out
                .attachments
                .iter()
                .map(|a| a.filename.as_str())
                .collect();
            assert_eq!(names, ["doc.pdf"], "{format:?}");
        }
    }

    /// 保留原排版的回复存成草稿、重新打开后再发：引用抬头、纯文本引用、引用 HTML 和引用里的图片都还在。
    #[test]
    fn reopened_draft_still_sends_the_whole_quote() {
        let acc = quote_test_account();
        let header = "在 2026年12月17日 周四 10:39，张伟 <zhang@corp.example> 写道：";
        for format in [ComposeFormat::Plain, ComposeFormat::Markdown] {
            let mut compose = ComposeState {
                format,
                subject: "Re: 设计稿".into(),
                body: "收到".into(),
                quoted_html: Some("<p>Logo：<img src=\"cid:logo@corp\"></p>".into()),
                quote_header: header.into(),
                quoted_plain: format!("{header}\n> Logo 见下图"),
                preserve_html_quote: true,
                attachments: vec![quote_test_image("logo.png", "logo@corp")],
                ..ComposeState::default()
            };
            compose.to.set_raw("zhang@corp.example");

            let reopened = ComposeState::from_saved_draft(compose.to_saved_draft(1));
            assert!(reopened.preserve_html_quote);
            assert_eq!(reopened.quote_header, compose.quote_header, "{format:?}");
            assert_eq!(reopened.quoted_plain, compose.quoted_plain, "{format:?}");
            assert_eq!(reopened.quoted_html, compose.quoted_html, "{format:?}");

            let out = reopened
                .build_outgoing(std::slice::from_ref(&acc), 1)
                .unwrap();
            assert!(
                out.body_text.contains(header) && out.body_text.contains("> Logo 见下图"),
                "纯文本部分带着引用：{format:?}"
            );
            let html = out.body_html.as_deref().unwrap();
            assert!(html.contains("张伟") && html.contains("写道"), "{format:?}");
            assert!(html.contains("cid:logo@corp"), "{format:?}");
            assert_eq!(out.attachments.len(), 1, "{format:?}");
            assert_eq!(out.attachments[0].content_id.as_deref(), Some("logo@corp"));
        }
    }

    #[test]
    fn inline_image_cids_skip_ones_already_taken() {
        let mut compose = ComposeState {
            attachments: vec![OutgoingAttachment {
                filename: "quoted.png".into(),
                mime_type: "image/png".into(),
                data: vec![1],
                content_id: Some("IMG-1@mini-mail".into()),
            }],
            ..ComposeState::default()
        };
        assert_eq!(compose.alloc_inline_image_cid(), "img-2@mini-mail");
        assert_eq!(compose.alloc_inline_image_cid(), "img-3@mini-mail");
    }

    #[test]
    fn compose_split_preview_renders_blitz_offscreen_without_panicking() {
        struct SplitHarness {
            compose: ComposeState,
        }
        impl cpui::App for SplitHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let _ = self.compose.show(ui, &[], &[], true, true);
            }
            fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
                if tag == COMPOSE_PREVIEW_TAG {
                    self.compose.paint_preview(frame, rect);
                }
            }
        }

        let compose = ComposeState {
            format: ComposeFormat::Markdown,
            view_mode: ComposeViewMode::Split,
            body: "# 周报\n\n- **完成** Markdown 预览\n\n| A | B |\n|---|---|\n| 1 | 2 |".into(),
            ..ComposeState::default()
        };
        let mut target = cpui::Offscreen::new(920.0, 620.0, 1.0).unwrap();
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(crate::app::keymap());
        let mut h = SplitHarness { compose };
        ctx.frame(&mut target, &mut h);
        ctx.frame(&mut target, &mut h);
        ctx.frame(&mut target, &mut h);
        assert!(h.compose.preview_body.is_some());
        let vp = h
            .compose
            .preview_viewport
            .expect("预览视口应有真实测量矩形");
        assert!(
            vp.w > 250.0 && vp.h > 150.0,
            "分栏预览视口不应退化为 0 导致宽度锁死在 160px，实际={vp:?}"
        );
    }

    #[test]
    fn paste_clipboard_image_works_in_markdown_split_and_edit_modes() {
        let swatch = cpui::Bitmap::from_rgba(2, 1, vec![37, 99, 235, 255, 255, 255, 255, 255])
            .expect("构造测试位图失败");
        let sample_img =
            cpui::ClipboardImage::from_bitmap(&swatch).expect("编码测试剪贴板图片失败");

        struct PasteHarness {
            compose: ComposeState,
            clipboard_img: Option<cpui::ClipboardImage>,
        }
        impl cpui::App for PasteHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(img) = &self.clipboard_img {
                    ui.copy_image(img.clone());
                }
                let _ = self.compose.show(ui, &[], &[], true, true);
            }
            fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
                if tag == COMPOSE_PREVIEW_TAG {
                    self.compose.paint_preview(frame, rect);
                }
            }
        }

        for view_mode in [ComposeViewMode::Split, ComposeViewMode::Edit] {
            let mut compose = ComposeState {
                format: ComposeFormat::Markdown,
                view_mode,
                initial_focus: ComposeFocus::Body,
                ..ComposeState::default()
            };
            compose.mark_clean();

            let mut target = cpui::Offscreen::new(920.0, 620.0, 1.0).unwrap();
            let mut ctx = cpui::Context::new(cpui::Theme::light());
            ctx.set_keymap(crate::app::keymap());
            let mut h = PasteHarness {
                compose,
                clipboard_img: None,
            };
            // 首两帧稳定布局并让正文框拿到焦点。
            ctx.frame(&mut target, &mut h);
            ctx.frame(&mut target, &mut h);
            assert!(
                h.compose.body_focused_last_frame,
                "{view_mode:?} 下正文框应持有焦点"
            );

            // 模拟剪贴板有图片且用户在正文框按 Ctrl+V。
            h.clipboard_img = Some(sample_img.clone());
            ctx.input.push_shortcut(Shortcut::command('v'));
            ctx.frame(&mut target, &mut h);

            assert_eq!(
                h.compose.attachments.len(),
                1,
                "{view_mode:?} 下按 Ctrl+V 应粘贴剪贴板图片为内嵌附件"
            );
            assert_eq!(
                h.compose.attachments[0].content_id.as_deref(),
                Some("img-1@mini-mail")
            );
            assert!(
                h.compose.body.contains("![图片](cid:img-1@mini-mail)"),
                "{view_mode:?} 下正文应插入图片 Markdown，实际={:?}",
                h.compose.body
            );
            if view_mode == ComposeViewMode::Split {
                let expected_hash = h.compose.compute_preview_hash(false);
                assert_eq!(
                    h.compose.preview_hash, expected_hash,
                    "分栏模式下粘贴图片后预览应同步到包含新图片的正文"
                );
            }

            // 粘贴首图触发附件条从无到有后，正文框应保持焦点且可继续连续粘贴第二张图。
            assert!(
                h.compose.body_focused_last_frame,
                "{view_mode:?} 下粘贴首图后正文框应保持焦点"
            );
            ctx.input.push_shortcut(Shortcut::command('v'));
            ctx.frame(&mut target, &mut h);
            assert_eq!(h.compose.attachments.len(), 2);
            assert_eq!(
                h.compose.body, "![图片](cid:img-1@mini-mail)![图片](cid:img-2@mini-mail)",
                "{view_mode:?} 下连续两次粘贴应按光标位置依次插入两张图"
            );
        }
    }

    #[test]
    fn paste_clipboard_image_respects_focus_and_text_clipboard_boundaries() {
        let swatch = cpui::Bitmap::from_rgba(2, 1, vec![37, 99, 235, 255, 255, 255, 255, 255])
            .expect("构造测试位图失败");
        let sample_img =
            cpui::ClipboardImage::from_bitmap(&swatch).expect("编码测试剪贴板图片失败");

        struct Harness {
            compose: ComposeState,
            clipboard_img: Option<cpui::ClipboardImage>,
            clipboard_text: Option<String>,
        }
        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(text) = &self.clipboard_text {
                    ui.copy_text(text);
                } else if let Some(img) = &self.clipboard_img {
                    ui.copy_image(img.clone());
                }
                let _ = self.compose.show(ui, &[], &[], true, true);
            }
            fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
                if tag == COMPOSE_PREVIEW_TAG {
                    self.compose.paint_preview(frame, rect);
                }
            }
        }

        // 1. 焦点在「收件人」时按 Ctrl+V，绝不能误把图片贴进正文。
        {
            let mut compose = ComposeState {
                format: ComposeFormat::Markdown,
                view_mode: ComposeViewMode::Split,
                initial_focus: ComposeFocus::To,
                ..ComposeState::default()
            };
            compose.mark_clean();
            let mut target = cpui::Offscreen::new(920.0, 620.0, 1.0).unwrap();
            let mut ctx = cpui::Context::new(cpui::Theme::light());
            ctx.set_keymap(crate::app::keymap());
            let mut h = Harness {
                compose,
                clipboard_img: Some(sample_img.clone()),
                clipboard_text: None,
            };
            ctx.frame(&mut target, &mut h);
            ctx.frame(&mut target, &mut h);
            ctx.input.push_shortcut(Shortcut::command('v'));
            ctx.frame(&mut target, &mut h);
            assert!(
                h.compose.attachments.is_empty(),
                "收件人框聚焦时按 Ctrl+V 不应粘贴图片到正文"
            );
        }

        // 2. 剪贴板有非空文本时按 Ctrl+V，不触发贴图。
        {
            let mut compose = ComposeState {
                format: ComposeFormat::Markdown,
                view_mode: ComposeViewMode::Split,
                initial_focus: ComposeFocus::Body,
                ..ComposeState::default()
            };
            compose.mark_clean();
            let mut target = cpui::Offscreen::new(920.0, 620.0, 1.0).unwrap();
            let mut ctx = cpui::Context::new(cpui::Theme::light());
            ctx.set_keymap(crate::app::keymap());
            let mut h = Harness {
                compose,
                clipboard_img: None,
                clipboard_text: Some("纯文本内容".into()),
            };
            ctx.frame(&mut target, &mut h);
            ctx.frame(&mut target, &mut h);
            ctx.input.push_shortcut(Shortcut::command('v'));
            ctx.frame(&mut target, &mut h);
            assert!(
                h.compose.attachments.is_empty(),
                "剪贴板为非空文本时不应粘贴图片"
            );
        }

        // 3. 刚从编辑切到分栏且没有任何输入框聚焦时，按 Ctrl+V 仍可贴图并同步分栏预览。
        {
            let mut compose = ComposeState {
                format: ComposeFormat::Markdown,
                view_mode: ComposeViewMode::Edit,
                initial_focus: ComposeFocus::Body,
                ..ComposeState::default()
            };
            compose.mark_clean();
            let mut target = cpui::Offscreen::new(920.0, 620.0, 1.0).unwrap();
            let mut ctx = cpui::Context::new(cpui::Theme::light());
            ctx.set_keymap(crate::app::keymap());
            let mut h = Harness {
                compose,
                clipboard_img: None,
                clipboard_text: None,
            };
            ctx.frame(&mut target, &mut h);
            ctx.frame(&mut target, &mut h);
            // 切换到分栏模式（新 text_input ID 尚未聚焦），模拟用户刚点完「分栏」就按 Ctrl+V。
            h.compose.view_mode = ComposeViewMode::Split;
            ctx.frame(&mut target, &mut h);
            assert!(
                !h.compose.body_focused_last_frame,
                "切换分栏后新正文框尚未获得焦点"
            );

            h.clipboard_img = Some(sample_img);
            ctx.input.push_shortcut(Shortcut::command('v'));
            ctx.frame(&mut target, &mut h);
            assert_eq!(h.compose.attachments.len(), 1);
            assert!(h.compose.body.contains("![图片](cid:img-1@mini-mail)"));
            let expected_hash = h.compose.compute_preview_hash(false);
            assert_eq!(h.compose.preview_hash, expected_hash);
        }
    }
}
