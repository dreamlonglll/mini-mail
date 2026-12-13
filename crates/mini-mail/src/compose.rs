//! 写信窗口状态与界面：支持多收件人 / 抄送 / 密送、回复 / 全部回复 / 转发、添加附件、
//! 本地草稿箱保存与恢复，以及异步 SMTP 发信。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use cpui::{FileDialog, FileDialogOutcome, IconName, Key, Shortcut, Ui, Waker};
use mail_core::model::{Account, AccountId, Address, AttachmentData, MessageId, SavedDraft};
use mail_core::oauth::{OAuthConfig, is_token_expiring, refresh_access_token_blocking};
use mail_core::smtp::{
    OutgoingAttachment, OutgoingMessage, SmtpAuth, guess_mime_type, parse_recipient_input,
    send_mail_blocking_with_auth,
};
use mail_core::vault::{Credential, Vault};

use crate::{format, motion};

const ADD_ATTACHMENTS_DIALOG: &str = "compose-add-attachments";
const COMPOSE_CLOSE_DIALOG: &str = "compose-close-confirm";
/// 单附件体积上限（25 MiB，匹配主流邮箱服务商 SMTP 限制）。
const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// 停止输入后自动保存到草稿箱的延迟。
const AUTO_SAVE_DELAY: Duration = Duration::from_secs(3);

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
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub show_cc_bcc: bool,
    pub subject: String,
    pub body: String,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub reply_to_message: Option<MessageId>,
    pub attachments: Vec<OutgoingAttachment>,
    pub initial_focus: ComposeFocus,
    focus_applied: bool,
    /// 打开或最近一次保存时的基线快照，用于判断是否有未保存改动。
    saved_snapshot: ComposeSnapshot,
    /// 仅包含默认签名时的初始正文，避免空白写信窗口误判为“有内容”而不断建空草稿。
    initial_signature_body: String,
    last_edit_at: Option<Instant>,
    auto_saved_at: Option<String>,
    pending_close_confirm: bool,
    force_close_confirmed: bool,
    error: Option<String>,
    error_seq: u64,
    sending: Option<Receiver<Result<SendOutcome, String>>>,
}

impl ComposeState {
    /// 从已保存的本地草稿恢复写信状态。
    pub fn from_saved_draft(draft: SavedDraft) -> ComposeState {
        let show_cc_bcc = !draft.cc.trim().is_empty() || !draft.bcc.trim().is_empty();
        let initial_focus = if draft.to.trim().is_empty() {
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
        let mut state = ComposeState {
            draft_id: draft.message_id,
            account_id: Some(draft.account_id),
            to: draft.to,
            cc: draft.cc,
            bcc: draft.bcc,
            show_cc_bcc,
            subject: draft.subject,
            body: draft.body,
            in_reply_to: draft.in_reply_to,
            references: draft.references,
            reply_to_message: draft.reply_to_message,
            attachments,
            initial_focus,
            focus_applied: false,
            saved_snapshot: ComposeSnapshot::default(),
            initial_signature_body: String::new(),
            last_edit_at: None,
            auto_saved_at: None,
            pending_close_confirm: false,
            force_close_confirmed: false,
            error: None,
            error_seq: 0,
            sending: None,
        };
        state.mark_clean();
        state
    }

    fn capture_snapshot(&self) -> ComposeSnapshot {
        ComposeSnapshot {
            account_id: self.account_id,
            to: self.to.clone(),
            cc: self.cc.clone(),
            bcc: self.bcc.clone(),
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
        !self.to.trim().is_empty()
            || !self.cc.trim().is_empty()
            || !self.bcc.trim().is_empty()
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
        SavedDraft {
            message_id: self.draft_id,
            account_id: self.account_id.unwrap_or(fallback_account),
            to: self.to.clone(),
            cc: self.cc.clone(),
            bcc: self.bcc.clone(),
            subject: self.subject.clone(),
            body: self.body.clone(),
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

    /// 在后台线程启动真实的 SMTP 发信（支持密码与 OAuth2 `XOAUTH2`，令牌临期自动刷新并写回 Vault）。
    pub fn start_smtp_send(
        &mut self,
        account: Account,
        credential: Credential,
        data_dir: Option<PathBuf>,
        outgoing: OutgoingMessage,
        waker: Waker,
    ) {
        let draft_id = self.draft_id;
        let reply_to_message = self.reply_to_message;
        let (tx, rx) = mpsc::channel();
        self.error = None;
        self.sending = Some(rx);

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
            .map(|a| (a.id, format!("{} <{}>", a.display_name, a.email)))
            .collect();
        let mut from_id = self
            .account_id
            .filter(|id| options.iter().any(|(k, _)| k == id))
            .or_else(|| options.first().map(|(k, _)| *k))
            .unwrap_or(0);

        let sending = self.is_sending();
        let close_dialog_open = ui.is_dialog_open(COMPOSE_CLOSE_DIALOG);
        ui.set_action_enabled(ComposeCommand::Send, !sending && !close_dialog_open);
        ui.set_action_enabled(ComposeCommand::SaveDraft, !sending && !close_dialog_open);
        ui.set_action_enabled(ComposeCommand::Close, !sending && !close_dialog_open);

        let mut action = ComposeAction::None;
        let mut remove_att: Option<usize> = None;
        let mut add_att = false;
        let mut request_close = false;
        let mut trigger_send = false;

        // Ctrl+Enter：多行正文框会认领 Key::Enter，必须在声明输入框前截获，避免正文多插入一个换行。
        if !sending
            && !close_dialog_open
            && ui
                .input()
                .shortcuts
                .contains(&Shortcut::command(Key::Enter))
        {
            let _ = ui.take_key(Key::Enter);
            trigger_send = true;
        }
        if ui.action(ComposeCommand::Send) && !sending && !close_dialog_open {
            trigger_send = true;
        }
        if ui.action(ComposeCommand::SaveDraft) && !sending && !close_dialog_open {
            action = ComposeAction::SaveDraft {
                silent: false,
                close_after: false,
            };
        }
        if ui.action(ComposeCommand::Close) && !sending && !close_dialog_open {
            request_close = true;
        }

        let mut to_resp = None;
        let mut body_resp = None;

        // 版式：无边框的字段行（发件人 / 收件人 / 抄送 / 密送 / 主题）用细线分隔，聚焦的那一行淡淡着色；
        // 正文是一整块无边框的编辑区；底部操作栏铺一层浅底，与编辑区分开。
        let t = ui.theme();
        let footer_bg = t
            .background
            .mix(t.muted, if t.is_dark() { 0.45 } else { 0.6 });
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
            field_row(ui, "收件人", |ui| {
                to_resp = Some(
                    ui.text_input(&mut self.to)
                        .placeholder("多个地址用逗号分隔，如 张三 <a@example.com>")
                        .aria_label("收件人")
                        .unframed()
                        .w_fill()
                        .disabled(sending)
                        .response(),
                );
            });
            ui.separator();
            if self.show_cc_bcc {
                field_row(ui, "抄送", |ui| {
                    ui.text_input(&mut self.cc)
                        .placeholder("选填，多个地址用逗号分隔")
                        .aria_label("抄送")
                        .unframed()
                        .w_fill()
                        .disabled(sending);
                });
                ui.separator();
                field_row(ui, "密送", |ui| {
                    ui.text_input(&mut self.bcc)
                        .placeholder("选填，收件人彼此不可见")
                        .aria_label("密送")
                        .unframed()
                        .w_fill()
                        .disabled(sending);
                });
                ui.separator();
            }
            field_row(ui, "主题", |ui| {
                ui.text_input(&mut self.subject)
                    .placeholder("邮件主题")
                    .aria_label("主题")
                    .unframed()
                    .w_fill()
                    .disabled(sending);
            });
            ui.separator();

            if !self.attachments.is_empty() {
                ui.flow().w_fill().px(16).pt(10).gap(6).children(|ui| {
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
                                    ui.icon(IconName::Paperclip).text_color(t.muted_foreground);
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
            }

            ui.column().w_fill().h_fill().px(16).py(10).children(|ui| {
                body_resp = Some(
                    ui.text_input(&mut self.body)
                        .placeholder("输入正文…")
                        .aria_label("邮件正文")
                        .multiline(12)
                        .unframed()
                        .disabled(sending)
                        .w_fill()
                        .h_fill()
                        .response(),
                );
            });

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
                        .tooltip("添加附件（单个不超过 25 MB）")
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
                    if ui
                        .button(send_label)
                        .icon(IconName::Send)
                        .primary()
                        .loading(sending)
                        .tooltip("发送邮件 (Ctrl+Enter)")
                        .clicked()
                    {
                        trigger_send = true;
                    }
                });
        });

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

        if trigger_send && !sending {
            match self.build_outgoing(accounts, from_id) {
                Ok(outgoing) => {
                    self.error = None;
                    action = ComposeAction::Send {
                        account_id: from_id,
                        outgoing: Box::new(outgoing),
                    };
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
            && !close_dialog_open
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
                ui.open_dialog(COMPOSE_CLOSE_DIALOG);
            } else {
                self.allow_close();
                ui.close_window();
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
                for path in paths {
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
                        }
                        Err(err) => {
                            self.set_error(format!("读取附件失败：{err}"));
                        }
                    }
                }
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
        let to = parse_recipient_input(&self.to).map_err(|e| format!("收件人格式有误：{e}"))?;
        let cc = parse_recipient_input(&self.cc).map_err(|e| format!("抄送格式有误：{e}"))?;
        let bcc = parse_recipient_input(&self.bcc).map_err(|e| format!("密送格式有误：{e}"))?;
        if to.is_empty() && cc.is_empty() && bcc.is_empty() {
            return Err("请至少填写一位收件人".into());
        }
        Ok(OutgoingMessage {
            from: Address::new(&account.display_name, &account.email),
            to,
            cc,
            bcc,
            subject: self.subject.trim().to_owned(),
            body_text: self.body.clone(),
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            attachments: self.attachments.clone(),
        })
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
        .map_err(|e| e.to_string())?,
        Credential::OAuth2 {
            provider,
            client_id,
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
                let cfg = OAuthConfig::for_provider(*provider, effective_id.clone());
                let refreshed = refresh_access_token_blocking(&cfg, refresh_token)
                    .map_err(|e| format!("刷新 OAuth2 令牌失败：{e}"))?;
                active_token = refreshed.access_token.clone();
                if let Some(dir) = data_dir
                    && let Ok(mut vault) = Vault::open(dir.join("vault.bin"))
                {
                    let _ = vault.set(account.id, refreshed.into_credential(effective_id));
                }
            }
            send_mail_blocking_with_auth(
                &account.smtp,
                &account.login,
                SmtpAuth::XOAuth2(&active_token),
                &outgoing,
                SEND_TIMEOUT,
            )
            .map_err(|e| e.to_string())?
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
}
