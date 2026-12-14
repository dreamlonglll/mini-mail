//! 写信窗口状态与界面：支持多收件人 / 抄送 / 密送、回复 / 全部回复 / 转发、添加附件、
//! 本地草稿箱保存与恢复，以及异步 SMTP 发信。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use cpui::{FileDialog, FileDialogOutcome, IconName, Key, Place, Rect, Shortcut, Ui, Waker};
use mail_core::model::{Account, AccountId, Address, AttachmentData, MessageId, SavedDraft};
use mail_core::oauth::{OAuthConfig, is_token_expiring, refresh_access_token_blocking};
use mail_core::smtp::{
    OutgoingAttachment, OutgoingMessage, SmtpAuth, build_reply_html, guess_mime_type,
    parse_recipient_input, sanitize_quoted_html, send_mail_blocking_with_auth,
};
use mail_core::vault::{Credential, Vault};

use crate::{format, motion};

const ADD_ATTACHMENTS_DIALOG: &str = "compose-add-attachments";
const COMPOSE_CLOSE_DIALOG: &str = "compose-close-confirm";
const EMPTY_SUBJECT_DIALOG: &str = "compose-empty-subject";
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
}

/// 用来比对写信内容是否产生未保存改动的轻量快照（附件仅比对文件名与字节数）。
#[derive(Clone, Default, PartialEq, Eq)]
struct ComposeSnapshot {
    account_id: Option<AccountId>,
    to: String,
    cc: String,
    bcc: String,
    subject: String,
    body: String,
    attachments: Vec<(String, usize)>,
}

/// 异步发信完成后的结果，回传给主状态写入“已发送”、触发 IMAP APPEND 与清理草稿。
pub struct SendOutcome {
    pub account_id: AccountId,
    pub outgoing: OutgoingMessage,
    pub message_id_hdr: String,
    pub raw_rfc5322: Vec<u8>,
    pub draft_id: Option<MessageId>,
    pub reply_to_message: Option<MessageId>,
}

/// 写信窗口状态。
#[derive(Default)]
pub struct ComposeState {
    pub draft_id: Option<MessageId>,
    pub account_id: Option<AccountId>,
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
    sending: Option<Receiver<Result<SendOutcome, String>>>,
    #[cfg(test)]
    last_body_rect: Rect,
    #[cfg(test)]
    last_send_rect: Rect,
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
        let attachments = draft
            .attachments
            .into_iter()
            .map(|a| OutgoingAttachment {
                filename: a.filename,
                mime_type: a.mime_type,
                data: a.data,
            })
            .collect();
        let quoted_html = draft
            .body_html
            .as_deref()
            .map(sanitize_quoted_html)
            .filter(|s| !s.trim().is_empty());
        let preserve_html_quote = quoted_html.is_some();
        let mut state = ComposeState {
            draft_id: draft.message_id,
            account_id: Some(draft.account_id),
            to,
            cc,
            bcc,
            show_cc_bcc,
            subject: draft.subject,
            body: draft.body,
            quoted_html,
            quote_header: String::new(),
            quoted_plain: String::new(),
            preserve_html_quote,
            show_html_quote_preview: false,
            in_reply_to: draft.in_reply_to,
            references: draft.references,
            reply_to_message: draft.reply_to_message,
            attachments,
            initial_focus,
            focus_applied: false,
            pending_focus_subject: false,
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
            sending: None,
            #[cfg(test)]
            last_body_rect: Rect::default(),
            #[cfg(test)]
            last_send_rect: Rect::default(),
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
            to: self.to.to_raw(),
            cc: self.cc.to_raw(),
            bcc: self.bcc.to_raw(),
            subject: self.subject.clone(),
            body: self.body.clone(),
            attachments: self
                .attachments
                .iter()
                .map(|a| (a.filename.clone(), a.data.len()))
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
                content_id: None,
                inline: false,
                data: a.data.clone(),
            })
            .collect();
        let body_html = if self.preserve_html_quote {
            self.quoted_html.clone()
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
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            reply_to_message: self.reply_to_message,
            attachments,
        }
    }

    pub fn is_sending(&self) -> bool {
        self.sending.is_some()
    }

    pub fn set_error(&mut self, msg: impl Into<String>) {
        self.error = Some(msg.into());
        self.error_seq = self.error_seq.wrapping_add(1);
    }

    pub fn clear_error(&mut self) {
        self.error = None;
    }

    /// 复制一份不含后台发送句柄的写信状态快照，供发信撤回缓冲或发送失败后无损还原继续编辑。
    pub fn clone_for_restore(&self) -> ComposeState {
        ComposeState {
            draft_id: self.draft_id,
            account_id: self.account_id,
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
            focus_applied: false,
            pending_focus_subject: false,
            focused_recipient: None,
            active_autocomplete: None,
            autocomplete_index: 0,
            autocomplete_dismissed: None,
            saved_snapshot: self.saved_snapshot.clone(),
            initial_signature_body: self.initial_signature_body.clone(),
            last_edit_at: None,
            auto_saved_at: self.auto_saved_at.clone(),
            pending_close_confirm: false,
            force_close_confirmed: false,
            pending_empty_subject_send: None,
            error: None,
            error_seq: 0,
            sending: None,
            #[cfg(test)]
            last_body_rect: Rect::default(),
            #[cfg(test)]
            last_send_rect: Rect::default(),
        }
    }

    /// 在后台线程启动真实的 SMTP 发信（支持密码与 OAuth2 `XOAUTH2`，令牌临期自动刷新并写回 Vault）。
    pub fn start_smtp_send(
        &mut self,
        account: Account,
        credential: Credential,
        data_dir: Option<PathBuf>,
        outgoing: OutgoingMessage,
        waker: Waker,
    ) {
        self.error = None;
        self.sending = Some(spawn_smtp_send(
            account,
            credential,
            data_dir,
            outgoing,
            self.draft_id,
            self.reply_to_message,
            waker,
        ));
    }

    /// 轮询后台 SMTP 发信结果；成功返回 `Some(SendOutcome)`，失败写入窗口错误提示。
    pub fn poll_send(&mut self) -> Option<SendOutcome> {
        let rx = self.sending.as_ref()?;
        match rx.try_recv() {
            Ok(Ok(outcome)) => {
                self.sending = None;
                self.error = None;
                Some(outcome)
            }
            Ok(Err(err)) => {
                self.sending = None;
                self.set_error(format!("发送失败：{err}"));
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
        let mut request_close = false;
        let mut trigger_send = false;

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
                        let cands = self.autocomplete_candidates(RecipientKind::Cc, known_contacts);
                        if !cands.is_empty() {
                            active_overlay = Some((RecipientKind::Cc, cc_out.row_rect, cands));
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
                            active_overlay = Some((RecipientKind::Bcc, bcc_out.row_rect, cands));
                        }
                    }
                    bcc_resp = Some(bcc_out.input_resp);
                    ui.separator();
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
                    let total_bytes: usize = self.attachments.iter().map(|a| a.data.len()).sum();
                    let over_warn = total_bytes > MAX_ATTACHMENT_BYTES;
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
                            let summary = if over_warn {
                                format!(
                                    "共 {} 个附件 · 总计 {}（超过 25 MB，部分邮箱服务器可能拒收）",
                                    self.attachments.len(),
                                    format::size(total_bytes)
                                )
                            } else {
                                format!(
                                    "共 {} 个附件 · 总计 {}",
                                    self.attachments.len(),
                                    format::size(total_bytes)
                                )
                            };
                            ui.text(summary).text_sm().text_color(if over_warn {
                                t.warning
                            } else {
                                t.muted_foreground
                            });
                        });
                        ui.flow().w_fill().gap(6).children(|ui| {
                            for (idx, att) in self.attachments.iter().enumerate() {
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
                                            ui.icon(IconName::Paperclip)
                                                .text_color(t.muted_foreground);
                                            ui.text(&att.filename).text_sm();
                                            ui.text(format::size(att.data.len())).text_sm().muted();
                                            if ui
                                                .button(format!("移除附件 {}", att.filename))
                                                .icon(IconName::Close)
                                                .small()
                                                .ghost()
                                                .icon_only()
                                                .disabled(sending)
                                                .tooltip("移除此附件")
                                                .clicked()
                                            {
                                                remove_att = Some(idx);
                                            }
                                        });
                                });
                            }
                        });
                    });
                }

                ui.column()
                    .w_fill()
                    .h_fill()
                    .min_h(120)
                    .px(16)
                    .py(10)
                    .children(|ui| {
                        body_resp = Some(
                            ui.text_input(&mut self.body)
                                .placeholder("输入正文…（也可将文件直接拖入此窗口添加为附件）")
                                .aria_label("邮件正文")
                                .multiline(12)
                                .unframed()
                                .disabled(sending)
                                .w_fill()
                                .h_fill()
                                .response(),
                        );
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
                        .children(|ui| {
                            ui.alert(error).danger();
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
                            .tooltip("添加附件，或直接拖拽文件到窗口（单个不超过 25 MB）")
                            .clicked()
                        {
                            add_att = true;
                        }
                        if ui
                            .button("存草稿")
                            .icon(IconName::Save)
                            .ghost()
                            .disabled(sending)
                            .tooltip("保存到「草稿箱」(Ctrl+S)")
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
                            .tooltip("关闭写信窗口 (Esc)")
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
                            .tooltip("发送邮件 (Ctrl+Enter)")
                            .response();
                        if send_btn.clicked() {
                            trigger_send = true;
                        }
                        send_resp = Some(send_btn);
                    });
            });

            if hovering_files {
                // 拖入文件悬停提示层：虚线边框卡片，松开即添加为附件。
                ui.column()
                    .fill()
                    .center()
                    .bg(t.background.alpha(0.76))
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

        // 历史联系人自动补全浮层（锚定在当前聚焦收件人行下方）。
        let mut picked_contact: Option<(RecipientKind, Address)> = None;
        if let Some((kind, anchor, candidates)) = &active_overlay {
            let sel_idx = self
                .autocomplete_index
                .min(candidates.len().saturating_sub(1));
            self.autocomplete_index = sel_idx;
            let width = anchor.w.clamp(260.0, 440.0);
            let highlight_bg = t
                .surface
                .mix(t.accent, if t.is_dark() { 0.24 } else { 0.12 });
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
            self.attachments.remove(idx);
        }
        if add_att {
            let dialog = FileDialog::open_files().title("选择附件");
            ui.show_file_dialog(ADD_ATTACHMENTS_DIALOG, dialog);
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

        // 空主题发送二次提醒弹窗。
        if self.pending_empty_subject_send.is_some() {
            let confirmed = ui
                .alert_dialog(EMPTY_SUBJECT_DIALOG, "这封邮件没有主题")
                .description("主题为空可能会让收件人难以识别邮件内容，确定要继续发送吗？")
                .cancel("回去填写")
                .confirm("仍然发送")
                .confirmed();
            if confirmed {
                if let Some((account_id, outgoing)) = self.pending_empty_subject_send.take() {
                    action = ComposeAction::Send {
                        account_id,
                        outgoing,
                    };
                }
            } else if ui.dialog_dismissed(EMPTY_SUBJECT_DIALOG) {
                self.pending_empty_subject_send = None;
                self.pending_focus_subject = true;
            }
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
                            if ui.button("继续编辑").ghost().clicked() {
                                close_confirm_choice = Some(0);
                            }
                            if ui.button("不保存并关闭").danger().clicked() {
                                close_confirm_choice = Some(1);
                            }
                            if ui
                                .button("保存草稿并关闭")
                                .icon(IconName::Save)
                                .primary()
                                .clicked()
                            {
                                close_confirm_choice = Some(2);
                            }
                        });
                });
            });
        match close_confirm_choice {
            Some(0) => ui.close_dialog(COMPOSE_CLOSE_DIALOG),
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
        let (body_text, body_html) = if self.preserve_html_quote
            && let Some(orig_html) = self.quoted_html.as_deref().filter(|s| !s.trim().is_empty())
        {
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
            let html = build_reply_html(&self.body, &self.quote_header, orig_html);
            (plain, Some(html))
        } else {
            (self.body.clone(), None)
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
            attachments: self.attachments.clone(),
        })
    }
}

/// 在后台线程执行一次真实 SMTP 发信并返回结果通道（供直发与发信撤回缓冲到期投递共用）。
pub fn spawn_smtp_send(
    account: Account,
    credential: Credential,
    data_dir: Option<PathBuf>,
    outgoing: OutgoingMessage,
    draft_id: Option<MessageId>,
    reply_to_message: Option<MessageId>,
    waker: Waker,
) -> Receiver<Result<SendOutcome, String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("mini-mail-smtp".into())
        .spawn(move || {
            let res = send_with_credential(
                &account,
                credential,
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
                    match Vault::open(dir.join("vault.bin")).and_then(|mut vault| {
                        vault.set(
                            account.id,
                            refreshed.into_credential_with_secret(effective_id, effective_secret),
                        )
                    }) {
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
}
