use super::*;

impl MailApp {
    pub(super) fn original_html_for(&self, message: &MessageSummary) -> Option<String> {
        self.store
            .body(message.id)
            .ok()
            .flatten()
            .and_then(|b| b.html)
            .filter(|h| !h.trim().is_empty())
    }

    pub(super) fn open_reply(&mut self, ui: &mut Ui<'_>, message: &MessageSummary, all: bool) {
        let full = self.plain_text_for(message);
        let orig_html = self.original_html_for(message);
        let (self_email, sig) = self.account_email_and_signature(message.account_id);
        let draft = reply_draft(message, &full, orig_html.as_deref(), &self_email, &sig, all);
        self.open_compose(ui, draft);
    }

    pub(super) fn open_forward(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        let full = self.plain_text_for(message);
        let orig_html = self.original_html_for(message);
        let (_, sig) = self.account_email_and_signature(message.account_id);
        let attachments = self.forwardable_attachments(message.id);
        let draft = forward_draft(message, &full, orig_html.as_deref(), &sig, attachments);
        self.open_compose(ui, draft);
    }

    pub(super) fn plain_text_for(&self, message: &MessageSummary) -> String {
        if self.selected == Some(message.id) {
            return self.current_plain_text(message);
        }
        if let Ok(Some(body)) = self.store.body(message.id) {
            let text = mail_core::content::Document::from_body(&body).plain_text();
            if !text.trim().is_empty() {
                return text;
            }
        }
        message.preview.clone()
    }

    pub(super) fn current_plain_text(&self, message: &MessageSummary) -> String {
        let text = self
            .body
            .as_ref()
            .filter(|b| b.message == message.id)
            .map(BodyView::plain_text)
            .unwrap_or_default();
        if !text.trim().is_empty() {
            return text;
        }
        message.preview.clone()
    }

    pub(super) fn account_email_and_signature(&self, account_id: AccountId) -> (String, String) {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| (a.email.clone(), a.signature.clone()))
            .unwrap_or_default()
    }

    pub(super) fn forwardable_attachments(&self, message_id: MessageId) -> Vec<OutgoingAttachment> {
        let metas = self
            .store
            .body(message_id)
            .ok()
            .flatten()
            .map(|b| b.attachments)
            .unwrap_or_default();
        let mut out = Vec::new();
        for meta in metas
            .into_iter()
            .filter(|a| !a.inline || a.content_id.is_none())
        {
            if let Ok(Some(data)) = self.store.attachment_data(message_id, meta.index) {
                out.push(OutgoingAttachment {
                    filename: data.filename,
                    mime_type: data.mime_type,
                    data: data.data,
                });
            }
        }
        out
    }

    pub(super) fn new_draft(&self) -> ComposeState {
        let current_account = self
            .folder
            .and_then(|fid| self.folder_by_id(fid))
            .map(|f| f.account_id)
            .or_else(|| {
                self.selected
                    .and_then(|id| self.message_by_id(id))
                    .map(|m| m.account_id)
            })
            .or_else(|| self.accounts.first().map(|a| a.id));
        let body = current_account
            .and_then(|id| self.accounts.iter().find(|a| a.id == id))
            .map(|a| a.signature.trim())
            .filter(|s| !s.is_empty())
            .map(|sig| format!("\n\n{sig}"))
            .unwrap_or_default();
        let mut state = ComposeState::default();
        state.account_id = current_account;
        state.set_initial_signature_body(&body);
        state.body = body;
        state.mark_clean();
        state
    }

    pub(super) fn save_compose_draft_silently(&mut self) -> Result<MessageId, String> {
        let fallback = self.accounts.first().map_or(0, |a| a.id);
        if fallback == 0 {
            return Err("请先添加邮箱账户再保存草稿".into());
        }
        let saved = self.compose.to_saved_draft(fallback);
        match self.store.save_draft(&saved) {
            Ok(id) => {
                self.compose.mark_saved(id);
                self.refresh_folders_and_unread();
                let viewing_drafts = self.unified_role == Some(FolderRole::Drafts)
                    || self
                        .folder
                        .and_then(|fid| self.folder_by_id(fid))
                        .is_some_and(|f| f.role == FolderRole::Drafts);
                if viewing_drafts || (self.search_all_folders && !self.query.trim().is_empty()) {
                    self.reload_list();
                }
                Ok(id)
            }
            Err(err) => Err(format!("保存草稿失败：{err}")),
        }
    }

    pub(super) fn open_compose(&mut self, ui: &mut Ui<'_>, mut draft: ComposeState) {
        if self.compose_open {
            if self.compose.is_sending() {
                ui.toast("上一封邮件正在发送中，请稍候完成后再新建或回复")
                    .warning();
                return;
            }
            if self.compose.is_dirty() && self.compose.has_meaningful_content() {
                match self.save_compose_draft_silently() {
                    Ok(_) => {
                        ui.toast("原写信内容已自动保存到「草稿箱」");
                    }
                    Err(err) => {
                        ui.toast(format!("保护原草稿失败：{err}")).danger();
                        return;
                    }
                }
            }
        }
        if draft.account_id.is_none() {
            draft.account_id = self.new_draft().account_id;
        }
        self.refresh_contacts_if_dirty();
        draft.mark_clean();
        self.compose = draft;
        self.compose_open = true;
        self.close_compose_requested = false;
        let options = Options::new("写邮件")
            .size(720, 600)
            .min_size(500, 380)
            .icon(icon::app_icon(64, false))
            .centered();
        ui.open_window(compose_window(), options);
    }

    pub(super) fn finish_sent_mail(&mut self, outcome: SendOutcome, demo: bool) {
        let local_sent_id = match self.store.record_sent_message(
            outcome.account_id,
            &outcome.outgoing,
            &outcome.message_id_hdr,
        ) {
            Ok(id) => Some(id),
            Err(err) => {
                log::warn!("写入本地已发送失败：{err:#}");
                None
            }
        };
        if let Some(draft_id) = outcome.draft_id {
            let _ = self.store.delete_draft(draft_id);
            if self.selected == Some(draft_id) {
                self.selected = None;
                self.clear_opened_body();
            }
        }
        if let Some(orig_id) = outcome.reply_to_message {
            if demo {
                let _ = self.store.set_answered(orig_id, true);
            } else if let Ok(true) = self.store.queue_set_answered(orig_id, true)
                && let Some(engine) = &self.sync_engine
            {
                engine.flush_pending_ops(outcome.account_id);
            }
        }
        if !demo {
            match self.store.queue_append_sent(
                outcome.account_id,
                local_sent_id,
                Some(&outcome.message_id_hdr),
                &outcome.raw_rfc5322,
            ) {
                Ok(_) => {
                    if let Some(engine) = &self.sync_engine {
                        engine.flush_pending_ops(outcome.account_id);
                    }
                }
                Err(err) => {
                    log::error!("持久化已发送 APPEND 任务失败：{err:#}");
                }
            }
        }
        self.contacts_dirty = true;
        self.refresh_folders_and_unread();
        self.reload_list();
        self.compose.allow_close();
        self.close_compose_requested = true;
        self.push_main_toast(
            if demo {
                "演示模式：邮件已保存到「已发送」"
            } else {
                "邮件已发送并保存到「已发送」"
            },
            true,
        );
    }

    pub(super) fn compose(&mut self, ui: &mut Ui<'_>) {
        ui.set_appearance(theme_to_appearance(self.settings.theme));
        if let Some(outcome) = self.compose.poll_send() {
            self.finish_sent_mail(outcome, false);
        }
        if self.close_compose_requested {
            self.close_compose_requested = false;
            ui.close_window();
            return;
        }

        let action = self.compose.show(
            ui,
            &self.accounts,
            &self.known_contacts_cache,
            self.demo_mode,
            self.reduced_motion,
        );

        match action {
            ComposeAction::None => {}
            ComposeAction::SaveDraft {
                silent,
                close_after,
            } => match self.save_compose_draft_silently() {
                Ok(_) => {
                    if close_after {
                        self.compose.allow_close();
                        self.compose_open = false;
                        self.push_main_toast("草稿已保存到「草稿箱」", true);
                        ui.close_window();
                    } else if !silent {
                        ui.toast("草稿已保存到「草稿箱」").success();
                    }
                }
                Err(err) => {
                    self.compose.set_error(err);
                }
            },
            ComposeAction::DiscardDraft => {
                if let Some(id) = self.compose.draft_id.take() {
                    let _ = self.store.delete_draft(id);
                    if self.selected == Some(id) {
                        self.selected = None;
                        self.clear_opened_body();
                    }
                    self.refresh_folders_and_unread();
                    self.reload_list();
                    self.push_main_toast("草稿已丢弃", false);
                }
                self.compose.allow_close();
                self.compose_open = false;
                ui.close_window();
            }
            ComposeAction::Send {
                account_id,
                outgoing,
            } => {
                let outgoing = *outgoing;
                if self.demo_mode {
                    match build_mime_message(&outgoing) {
                        Ok(receipt) => {
                            let outcome = SendOutcome {
                                account_id,
                                outgoing,
                                message_id_hdr: receipt.message_id,
                                raw_rfc5322: receipt.raw_rfc5322,
                                draft_id: self.compose.draft_id,
                                reply_to_message: self.compose.reply_to_message,
                            };
                            self.finish_sent_mail(outcome, true);
                            self.close_compose_requested = false;
                            ui.close_window();
                        }
                        Err(err) => self.compose.set_error(format!("构造邮件失败：{err}")),
                    }
                    return;
                }

                let Some(account) = self.accounts.iter().find(|a| a.id == account_id).cloned()
                else {
                    self.compose.set_error("未找到所选发件账户");
                    return;
                };
                // 若后台同步线程刚刷新过 OAuth2 令牌，先从磁盘 vault.bin 读最新凭据，避免用旧令牌发信。
                let cred = if !self.demo_mode {
                    if let Ok(fresh) = Vault::open(self.data_dir.join("vault.bin")) {
                        self.vault = fresh;
                    }
                    self.vault.get(account.id).cloned()
                } else {
                    self.vault.get(account.id).cloned()
                };
                let Some(credential) = cred else {
                    self.compose
                        .set_error("未找到该账户的发信凭据，请重新添加账户");
                    return;
                };
                let data_dir = (!self.demo_mode).then(|| self.data_dir.clone());
                let waker = self.waker.clone().unwrap_or_else(|| ui.waker());
                self.compose
                    .start_smtp_send(account, credential, data_dir, outgoing, waker);
            }
        }
    }
}

/// 主题前加 `Re:` / `Fwd:`，已经带了同类前缀（含中文客户端的“回复：”“转发：”）就不重复加。
pub(super) fn prefixed(subject: &str, prefix: &str, known: &[&str]) -> String {
    let lower = subject.trim_start().to_lowercase();
    if known.iter().any(|p| lower.starts_with(p)) {
        subject.to_owned()
    } else {
        format!("{prefix} {subject}")
    }
}

pub(super) fn reply_subject(subject: &str) -> String {
    prefixed(
        subject,
        "Re:",
        &["re:", "回复：", "回复:", "答复：", "答复:"],
    )
}

pub(super) fn forward_subject(subject: &str) -> String {
    prefixed(subject, "Fwd:", &["fw:", "fwd:", "转发：", "转发:"])
}

pub(super) fn reply_draft(
    message: &MessageSummary,
    full_text: &str,
    original_html: Option<&str>,
    self_email: &str,
    signature: &str,
    all: bool,
) -> ComposeState {
    // 遵循 RFC 5322：存在 Reply-To 时优先回复 Reply-To，否则回复 From。
    let to_list: Vec<String> = if !message.reply_to.is_empty() {
        message.reply_to.iter().map(|a| a.email.clone()).collect()
    } else {
        message.from.iter().map(|a| a.email.clone()).collect()
    };
    let self_lower = self_email.trim().to_ascii_lowercase();
    let mut seen: HashSet<String> = to_list
        .iter()
        .map(|e| e.trim().to_ascii_lowercase())
        .collect();
    if !self_lower.is_empty() {
        seen.insert(self_lower);
    }

    let mut cc_list = Vec::new();
    if all {
        for addr in message.to.iter().chain(&message.cc) {
            let lower = addr.email.trim().to_ascii_lowercase();
            if !lower.is_empty() && seen.insert(lower) {
                cc_list.push(addr.email.clone());
            }
        }
    }

    let from = message
        .from
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let quote_header = format!("在 {}，{} 写道：", format::full_date(message.date), from);
    let quoted: String = full_text.lines().map(|l| format!("> {l}\n")).collect();
    let quoted_plain = format!("{quote_header}\n{quoted}");
    let sig_part = if signature.trim().is_empty() {
        String::new()
    } else {
        format!("\n\n{}", signature.trim())
    };
    let references =
        build_references_chain(message.references.as_deref(), message.message_id.as_deref());
    let cleaned_html = original_html
        .map(mail_core::smtp::sanitize_quoted_html)
        .filter(|h| !h.trim().is_empty());

    let mut state = ComposeState::default();
    state.account_id = Some(message.account_id);
    state.to.set_raw(&to_list.join(", "));
    state.cc.set_raw(&cc_list.join(", "));
    state.show_cc_bcc = !cc_list.is_empty();
    state.subject = reply_subject(&message.subject);
    if let Some(html) = cleaned_html {
        state.body = sig_part;
        state.quoted_html = Some(html);
        state.quote_header = quote_header;
        state.quoted_plain = quoted_plain;
        state.preserve_html_quote = true;
    } else {
        state.body = format!("{sig_part}\n\n{quoted_plain}");
    }
    state.in_reply_to = message.message_id.clone();
    state.references = references;
    state.reply_to_message = Some(message.id);
    state.initial_focus = ComposeFocus::Body;
    state.mark_clean();
    state
}

pub(super) fn forward_draft(
    message: &MessageSummary,
    text: &str,
    original_html: Option<&str>,
    signature: &str,
    attachments: Vec<OutgoingAttachment>,
) -> ComposeState {
    let from = message
        .from
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let quote_header = format!(
        "---------- 转发的邮件 ----------\n发件人：{from}\n日期：{}\n主题：{}",
        format::full_date(message.date),
        message.subject
    );
    let quoted: String = text.lines().map(|l| format!("> {l}\n")).collect();
    let quoted_plain = format!("{quote_header}\n\n{quoted}");
    let sig_part = if signature.trim().is_empty() {
        String::new()
    } else {
        format!("\n\n{}", signature.trim())
    };
    let cleaned_html = original_html
        .map(mail_core::smtp::sanitize_quoted_html)
        .filter(|h| !h.trim().is_empty());
    let mut state = ComposeState::default();
    state.account_id = Some(message.account_id);
    state.subject = forward_subject(&message.subject);
    if let Some(html) = cleaned_html {
        state.body = sig_part;
        state.quoted_html = Some(html);
        state.quote_header = quote_header;
        state.quoted_plain = quoted_plain;
        state.preserve_html_quote = true;
    } else {
        state.body = format!("{sig_part}\n\n{quoted_plain}");
    }
    state.attachments = attachments;
    state.mark_clean();
    state
}
