use mail_core::reply::QuotedDraft;

use super::*;

/// 写信窗口暂时不能换成另一封信的原因。
enum ComposeOccupied {
    Sending,
    SaveFailed(String),
}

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
        let inline = self.quote_inline_resources(message.id, orig_html.as_deref());
        let mut draft = reply_draft(
            message,
            &full,
            orig_html.as_deref(),
            &self_email,
            &sig,
            all,
            inline,
        );
        draft.format = self.settings.default_compose_format;
        self.open_compose(ui, draft);
    }

    pub(super) fn open_forward(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        let full = self.plain_text_for(message);
        let orig_html = self.original_html_for(message);
        let (_, sig) = self.account_email_and_signature(message.account_id);
        let attachments = self.forwardable_attachments(message.id);
        let inline = self.quote_inline_resources(message.id, orig_html.as_deref());
        let mut draft = forward_draft(
            message,
            &full,
            orig_html.as_deref(),
            &sig,
            attachments,
            inline,
        );
        draft.format = self.settings.default_compose_format;
        self.open_compose(ui, draft);
    }

    /// 原邮件里带 Content-ID、本机存有数据的资源：保留原排版引用时，引用用到的图片要随信带上
    /// （[`mail_core::reply::quote_inline_images`] 挑选）。原邮件 HTML 里没有 `cid:` 时不读库。
    pub(super) fn quote_inline_resources(
        &self,
        message_id: MessageId,
        original_html: Option<&str>,
    ) -> Vec<OutgoingAttachment> {
        if !original_html.is_some_and(|h| h.to_ascii_lowercase().contains("cid:")) {
            return Vec::new();
        }
        let metas = self
            .store
            .body(message_id)
            .ok()
            .flatten()
            .map(|b| b.attachments)
            .unwrap_or_default();
        metas
            .into_iter()
            .filter(|meta| meta.content_id.is_some())
            .filter_map(|meta| {
                let data = self.store.attachment_data(message_id, meta.index).ok()??;
                Some(OutgoingAttachment {
                    filename: data.filename,
                    mime_type: data.mime_type,
                    data: data.data,
                    content_id: data.content_id.or(meta.content_id),
                })
            })
            .collect()
    }

    /// 「复制到写信」：用已发送邮件的收件人、抄送、密送、主题、正文和附件新建一封邮件。
    ///
    /// 正文还没下载时先去服务器取，取到后由 [`Self::poll_pending_copy_to_compose`] 再打开写信窗口。
    pub(super) fn copy_to_compose(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        let body = match self.store.body(message.id) {
            Ok(body) => body,
            Err(err) => {
                ui.toast(format!("读取邮件内容失败：{err:#}")).danger();
                return;
            }
        };
        let Some(body) = body else {
            self.request_body_for_copy(ui, message);
            return;
        };
        let bcc = self.store.message_bcc(message.id).unwrap_or_else(|err| {
            log::warn!("读取密送失败，复制时不带密送：{err:#}");
            Vec::new()
        });
        let (attachments, missing) = self.message_attachments_for_compose(message.id);
        let draft = copy_draft(message, &body, &bcc, attachments);
        self.open_compose(ui, draft);
        if missing > 0 {
            ui.toast(format!("有 {missing} 个附件没能读取，没有带上"))
                .warning();
        }
    }

    fn request_body_for_copy(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        let Some(engine) = self.sync_engine.as_ref().filter(|_| !self.demo_mode) else {
            ui.toast("这封邮件的正文还没有下载，暂时无法复制到写信")
                .warning();
            return;
        };
        if !self.loading_bodies.contains(&message.id) {
            self.body_errors.remove(&message.id);
            self.loading_bodies.insert(message.id);
            engine.fetch_body(
                message.account_id,
                message.folder_id,
                message.id,
                message.uid,
            );
        }
        self.pending_copy_to_compose = Some(message.id);
        ui.toast("正在下载邮件内容，下载完成后打开写信窗口");
    }

    /// 等待中的「复制到写信」：正文下载好就打开写信窗口，下载失败就提示。
    pub(super) fn poll_pending_copy_to_compose(&mut self, ui: &mut Ui<'_>) {
        let Some(id) = self.pending_copy_to_compose else {
            return;
        };
        if let Some(err) = self.body_errors.get(&id) {
            let text = format!("下载邮件内容失败，无法复制到写信：{err}");
            self.pending_copy_to_compose = None;
            ui.toast(text).danger();
            return;
        }
        if self.loading_bodies.contains(&id) {
            return;
        }
        self.pending_copy_to_compose = None;
        let has_body = self.store.body(id).ok().flatten().is_some();
        match self.message_by_id(id) {
            Some(message) if has_body => self.copy_to_compose(ui, &message),
            _ => {
                ui.toast("没有取到这封邮件的内容，无法复制到写信").warning();
            }
        }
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
        self.message_attachments_for_compose(message_id).0
    }

    /// 取出邮件里的普通附件（不含正文内嵌图片），返回 `(附件, 本地没有数据的个数)`。
    pub(super) fn message_attachments_for_compose(
        &self,
        message_id: MessageId,
    ) -> (Vec<OutgoingAttachment>, usize) {
        let metas = self
            .store
            .body(message_id)
            .ok()
            .flatten()
            .map(|b| b.attachments)
            .unwrap_or_default();
        let mut out = Vec::new();
        let mut missing = 0;
        for meta in metas
            .into_iter()
            .filter(|a| !a.inline || a.content_id.is_none())
        {
            match self.store.attachment_data(message_id, meta.index) {
                Ok(Some(data)) => out.push(OutgoingAttachment {
                    filename: data.filename,
                    mime_type: data.mime_type,
                    data: data.data,
                    content_id: None,
                }),
                _ => missing += 1,
            }
        }
        (out, missing)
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
        state.format = self.settings.default_compose_format;
        state.set_initial_signature_body(&body);
        state.body = body;
        state.mark_clean();
        state
    }

    pub(super) fn save_compose_draft_silently(&mut self) -> Result<MessageId, String> {
        let fallback = self.accounts.first().map_or(0, |a| a.id);
        let saved = self.compose.to_saved_draft(fallback);
        let id = self.store_draft(&saved)?;
        self.compose.mark_saved(id);
        Ok(id)
    }

    /// 存进草稿箱，并刷新文件夹计数与正在看的草稿列表。
    fn store_draft(&mut self, draft: &SavedDraft) -> Result<MessageId, String> {
        if self.accounts.is_empty() {
            return Err("请先添加邮箱账户再保存草稿".into());
        }
        match self.store.save_draft(draft) {
            Ok(id) => {
                self.refresh_folders_and_unread();
                let viewing_drafts = self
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

    /// 换掉写信窗口的内容之前，先安置正在写的那封：有未保存的改动就存进草稿箱。
    /// 返回那封信对应的草稿（没有就是 `None`）；返回 `Err` 时写信窗口不能动，调用方不得覆盖 `self.compose`。
    fn park_current_compose(
        &mut self,
        ui: &mut Ui<'_>,
    ) -> Result<Option<MessageId>, ComposeOccupied> {
        if self.compose.is_sending() {
            return Err(ComposeOccupied::Sending);
        }
        if !self.compose_open {
            return Ok(None);
        }
        if self.compose.is_dirty() && self.compose.has_meaningful_content() {
            self.save_compose_draft_silently()
                .map_err(ComposeOccupied::SaveFailed)?;
            ui.toast("原写信内容已自动保存到「草稿箱」");
        }
        Ok(self.compose.draft_id)
    }

    pub(super) fn open_compose(&mut self, ui: &mut Ui<'_>, mut draft: ComposeState) {
        match self.park_current_compose(ui) {
            Ok(_) => {}
            Err(ComposeOccupied::Sending) => {
                ui.toast("上一封邮件正在发送中，请稍候完成后再新建或回复")
                    .warning();
                return;
            }
            Err(ComposeOccupied::SaveFailed(err)) => {
                ui.toast(format!("保护原草稿失败：{err}")).danger();
                return;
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
            .size(780, 620)
            .min_size(520, 420)
            .icon(icon::app_icon(64, false))
            .centered();
        ui.open_window(compose_window(), options);
    }

    /// 用撤回或发送失败的邮件重开写信窗口。调用前先 [`Self::park_current_compose`]，`parked` 是它返回的草稿。
    fn open_compose_restored(
        &mut self,
        ui: &mut Ui<'_>,
        mut draft: ComposeState,
        parked: Option<MessageId>,
    ) {
        // 恢复的邮件若没有自己的草稿（或那份草稿正被写信窗口里更新的内容占用），就当作还没保存过：
        // 否则一字未改时关窗、再换别的信都会悄悄丢掉它，或者把更新的草稿盖掉。
        if draft.draft_id.is_none() || draft.draft_id == parked {
            draft.mark_unsaved();
        }
        if draft.account_id.is_none() {
            draft.account_id = self.new_draft().account_id;
        }
        self.refresh_contacts_if_dirty();
        self.compose = draft;
        self.compose_open = true;
        self.close_compose_requested = false;
        let options = Options::new("写邮件")
            .size(780, 620)
            .min_size(520, 420)
            .icon(icon::app_icon(64, false))
            .centered();
        ui.open_window(compose_window(), options);
    }

    pub(super) fn finish_sent_mail(
        &mut self,
        outcome: SendOutcome,
        demo: bool,
        close_compose: bool,
    ) {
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
        // 经邮件服务器发出的邮件由服务器按服务商规则追加到「已发送」，本机不再排 AppendSent。
        if !demo && !outcome.via_server {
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
        if close_compose {
            self.compose.allow_close();
            self.close_compose_requested = true;
        }
        self.push_main_toast(
            if demo {
                "演示模式：邮件已保存到「已发送」"
            } else {
                "邮件已发送并保存到「已发送」"
            },
            true,
        );
    }

    /// 将一封邮件加入发信撤回缓冲队列：倒计时到期前可随时撤回并恢复写信窗口。
    pub(super) fn enqueue_pending_send(
        &mut self,
        account_id: AccountId,
        outgoing: OutgoingMessage,
        snapshot: ComposeState,
        delay: Duration,
    ) {
        let id = self.next_pending_send_id;
        self.next_pending_send_id = self.next_pending_send_id.wrapping_add(1).max(1);
        let now = Instant::now();
        self.pending_sends.push(PendingSend {
            id,
            account_id,
            outgoing,
            draft_id: snapshot.draft_id,
            reply_to_message: snapshot.reply_to_message,
            compose_snapshot: Box::new(snapshot),
            deadline: now + delay,
            total_duration: delay,
        });
    }

    /// 立即投递指定的缓冲发信任务（到期自动调用，或用户点击「立即发送」触发）。
    pub(super) fn dispatch_pending_send(&mut self, item: PendingSend) {
        let subject = if item.outgoing.subject.trim().is_empty() {
            "（无主题）".to_owned()
        } else {
            item.outgoing.subject.clone()
        };
        if self.demo_mode {
            match build_mime_message(&item.outgoing) {
                Ok(receipt) => {
                    let outcome = SendOutcome {
                        account_id: item.account_id,
                        outgoing: item.outgoing,
                        message_id_hdr: receipt.message_id,
                        raw_rfc5322: receipt.raw_rfc5322,
                        draft_id: item.draft_id,
                        reply_to_message: item.reply_to_message,
                        via_server: false,
                    };
                    self.finish_sent_mail(outcome, true, false);
                }
                Err(err) => {
                    self.failed_send = Some(FailedSend {
                        subject,
                        error: format!("构造邮件失败：{err}"),
                        compose_snapshot: item.compose_snapshot,
                        repair_server: None,
                    });
                }
            }
            return;
        }

        let Some(account) = self
            .accounts
            .iter()
            .find(|a| a.id == item.account_id)
            .cloned()
        else {
            self.failed_send = Some(FailedSend {
                subject,
                error: "未找到所选发件账户".into(),
                compose_snapshot: item.compose_snapshot,
                repair_server: None,
            });
            return;
        };
        let route = match self.send_route_for(&account) {
            Ok(route) => route,
            Err(failure) => {
                self.failed_send = Some(FailedSend {
                    subject,
                    error: failure.message,
                    compose_snapshot: item.compose_snapshot,
                    repair_server: failure.repair_server,
                });
                return;
            }
        };
        let Some(waker) = self.waker.clone() else {
            self.failed_send = Some(FailedSend {
                subject,
                error: "无法唤醒后台发信调度，请重新打开写信窗口发送".into(),
                compose_snapshot: item.compose_snapshot,
                repair_server: None,
            });
            return;
        };
        let rx = spawn_send(
            account,
            route,
            Some(self.data_dir.clone()),
            item.outgoing,
            item.draft_id,
            item.reply_to_message,
            waker,
        );
        self.in_flight_sends.push(InFlightSend {
            subject,
            compose_snapshot: item.compose_snapshot,
            rx,
        });
    }

    /// 轮询已到期的发信缓冲任务与后台投递结果。
    pub(super) fn poll_pending_and_inflight_sends(&mut self, ui: Option<&mut Ui<'_>>) {
        let now = Instant::now();
        let mut due = Vec::new();
        let mut remaining = Vec::new();
        for item in self.pending_sends.drain(..) {
            if now >= item.deadline {
                due.push(item);
            } else {
                remaining.push(item);
            }
        }
        self.pending_sends = remaining;
        for item in due {
            self.dispatch_pending_send(item);
        }

        let mut still_running = Vec::new();
        let mut completed = Vec::new();
        let mut failed = Vec::new();
        for task in self.in_flight_sends.drain(..) {
            match task.rx.try_recv() {
                Ok(Ok(outcome)) => completed.push(outcome),
                Ok(Err(failure)) => failed.push(FailedSend {
                    subject: task.subject,
                    error: failure.message,
                    compose_snapshot: task.compose_snapshot,
                    repair_server: failure.repair_server,
                }),
                Err(mpsc::TryRecvError::Empty) => still_running.push(task),
                Err(mpsc::TryRecvError::Disconnected) => failed.push(FailedSend {
                    subject: task.subject,
                    error: "发信线程意外中止，原邮件内容已保留".into(),
                    compose_snapshot: task.compose_snapshot,
                    repair_server: None,
                }),
            }
        }
        self.in_flight_sends = still_running;
        for outcome in completed {
            self.finish_sent_mail(outcome, false, false);
        }
        if let Some(fail) = failed.pop() {
            self.push_main_toast(
                format!("发送「{}」失败：{}", fail.subject, fail.error),
                false,
            );
            self.failed_send = Some(fail);
        }

        if let Some(ui) = ui
            && let Some(next_deadline) = self.pending_sends.iter().map(|p| p.deadline).min()
        {
            let wait = next_deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(120));
            ui.request_repaint_after(wait);
        }
    }

    /// 撤销指定缓冲中的发信，并无损重新打开写信窗口供用户继续修改。
    ///
    /// 写信窗口里若有另一封正在写的信，先把它存进草稿箱；窗口实在腾不出来，就把撤回的这封存进草稿箱。
    pub(super) fn cancel_pending_send_and_restore(&mut self, ui: &mut Ui<'_>, id: u64) -> bool {
        let Some(pos) = self.pending_sends.iter().position(|p| p.id == id) else {
            return false;
        };
        if let Ok(parked) = self.park_current_compose(ui) {
            let item = self.pending_sends.remove(pos);
            self.open_compose_restored(ui, *item.compose_snapshot, parked);
            ui.toast("已撤回发送，可继续编辑邮件").success();
            return true;
        }
        let fallback = self.accounts.first().map_or(0, |a| a.id);
        let mut saved = self.pending_sends[pos]
            .compose_snapshot
            .to_saved_draft(fallback);
        if saved.message_id == self.compose.draft_id {
            // 写信窗口里的信用着同一份草稿，发完会把它删掉，撤回的内容要另存一份。
            saved.message_id = None;
        }
        match self.store_draft(&saved) {
            Ok(_) => {
                self.pending_sends.remove(pos);
                ui.toast("已撤回发送，邮件已保存到「草稿箱」").success();
                true
            }
            Err(err) => {
                ui.toast(format!("撤回失败，邮件仍会按时发出：{err}"))
                    .danger();
                false
            }
        }
    }

    /// 重新编辑发送失败的邮件；写信窗口腾不出来时保留失败条，稍后可以再点。
    pub(super) fn reopen_failed_send(&mut self, ui: &mut Ui<'_>) {
        if self.failed_send.is_none() {
            return;
        }
        match self.park_current_compose(ui) {
            Ok(parked) => {
                if let Some(fail) = self.failed_send.take() {
                    self.open_compose_restored(ui, *fail.compose_snapshot, parked);
                }
            }
            Err(ComposeOccupied::Sending) => {
                ui.toast("写信窗口里的邮件正在发送，请稍候再重新编辑")
                    .warning();
            }
            Err(ComposeOccupied::SaveFailed(err)) => {
                ui.toast(format!("保护原草稿失败：{err}")).danger();
            }
        }
    }

    /// 退出应用前将尚未到期的缓冲发信落盘为本地草稿，避免静默丢失。
    pub(super) fn flush_pending_sends_to_drafts_on_quit(&mut self) {
        let fallback = self.accounts.first().map_or(0, |a| a.id);
        if fallback == 0 {
            self.pending_sends.clear();
            return;
        }
        for item in self.pending_sends.drain(..) {
            let saved = item.compose_snapshot.to_saved_draft(fallback);
            if let Err(err) = self.store.save_draft(&saved) {
                log::error!("退出前保护缓冲发信为草稿失败：{err:#}");
            }
        }
    }

    /// 主窗口底部的发信撤回缓冲条与发送失败恢复条。
    pub(super) fn pending_send_bar(&mut self, ui: &mut Ui<'_>) {
        if self.pending_sends.is_empty() && self.failed_send.is_none() {
            return;
        }
        let t = ui.theme();
        let reduced = self.reduced_motion;
        let mut cancel_id: Option<u64> = None;
        let mut send_now_id: Option<u64> = None;
        let mut reopen_failed = false;
        let mut dismiss_failed = false;
        let mut repair_failed: Option<MailServerId> = None;

        if let Some(pending) = self.pending_sends.last() {
            let reveal = motion::enter_on_change(
                ui,
                "undo-send-bar",
                pending.id,
                0.0,
                motion::fast(),
                reduced,
            );
            let dy = motion::settle_offset(6.0, reveal, reduced);
            let rem = pending.deadline.saturating_duration_since(Instant::now());
            let total = pending.total_duration.as_secs_f32().max(0.1);
            let progress = (1.0 - rem.as_secs_f32() / total).clamp(0.0, 1.0);
            let secs_left = rem.as_secs_f32().ceil() as u64;
            let subject = if pending.outgoing.subject.trim().is_empty() {
                "（无主题）"
            } else {
                pending.outgoing.subject.as_str()
            };
            let extra = self.pending_sends.len().saturating_sub(1);
            let summary = if extra > 0 {
                format!("正在准备发送「{subject}」（剩余 {secs_left} 秒 · 队列还有 {extra} 封）")
            } else {
                format!("正在准备发送「{subject}」（剩余 {secs_left} 秒）")
            };
            let bar_bg = t
                .surface
                .mix(t.accent, if t.is_dark() { 0.16 } else { 0.08 });
            ui.column()
                .w_fill()
                .bg(bar_bg)
                .opacity(reveal)
                .offset(0.0, dy)
                .children(|ui| {
                    ui.separator();
                    ui.row()
                        .w_fill()
                        .px(16)
                        .py(8)
                        .gap(10)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Send).size(15).text_color(t.accent);
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.text(summary).text_sm().font_medium().truncate();
                                ui.progress(f64::from(progress)).w_fill();
                            });
                            if motion::animated_action(
                                ui,
                                ("undo-send-now", pending.id),
                                false,
                                reduced,
                                |ui| ui.button("立即发送").small().ghost().response(),
                            )
                            .clicked()
                            {
                                send_now_id = Some(pending.id);
                            }
                            if motion::animated_action(
                                ui,
                                ("undo-send-cancel", pending.id),
                                true,
                                reduced,
                                |ui| {
                                    ui.button("撤销发送")
                                        .icon(IconName::Undo)
                                        .small()
                                        .primary()
                                        .tooltip("撤销发送 (Ctrl+Z)")
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                cancel_id = Some(pending.id);
                            }
                        });
                });
        }

        if let Some(failed) = &self.failed_send {
            let bg = t
                .surface
                .mix(t.danger, if t.is_dark() { 0.18 } else { 0.09 });
            ui.column().w_fill().bg(bg).children(|ui| {
                ui.separator();
                ui.column().w_fill().px(16).py(8).gap(4).children(|ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.icon(IconName::Warning).size(15).text_color(t.danger);
                        ui.text(format!("发送「{}」失败", failed.subject))
                            .text_sm()
                            .font_medium()
                            .text_color(t.danger)
                            .truncate()
                            .tooltip(&failed.subject);
                        ui.spacer();
                        if let Some(server_id) = failed.repair_server
                            && ui
                                .button("重新配对服务器")
                                .icon(IconName::Link)
                                .small()
                                .outline()
                                .clicked()
                        {
                            repair_failed = Some(server_id);
                        }
                        if motion::animated_action(ui, "failed-send-reopen", false, reduced, |ui| {
                            ui.button("重新编辑").small().outline().response()
                        })
                        .clicked()
                        {
                            reopen_failed = true;
                        }
                        if ui.button("忽略").small().ghost().clicked() {
                            dismiss_failed = true;
                        }
                    });
                    ui.text(&failed.error)
                        .text_sm()
                        .text_color(t.danger)
                        .w_fill()
                        .selectable();
                });
            });
        }

        if let Some(id) = cancel_id {
            self.cancel_pending_send_and_restore(ui, id);
        } else if let Some(id) = send_now_id
            && let Some(pos) = self.pending_sends.iter().position(|p| p.id == id)
        {
            let item = self.pending_sends.remove(pos);
            self.dispatch_pending_send(item);
        }
        if reopen_failed {
            self.reopen_failed_send(ui);
        } else if dismiss_failed {
            self.failed_send = None;
        } else if let Some(server_id) = repair_failed {
            // 失败条保留：重新配对后可以「重新编辑」再发。
            self.open_repair_wizard(ui, server_id);
        }
    }

    /// 发信前按账户来源取发信路线；先从磁盘重新读凭据（后台同步线程可能刚刷新过 OAuth2 令牌，或刚重新配对过）。
    pub(super) fn send_route_for(&mut self, account: &Account) -> Result<SendRoute, SendFailure> {
        if let Ok(fresh) = Vault::open(self.data_dir.join("vault.bin")) {
            self.vault = fresh;
        }
        select_send_route(&self.store, &self.vault, account)
    }

    pub(super) fn compose(&mut self, ui: &mut Ui<'_>) {
        ui.set_appearance(theme_to_appearance(self.settings.theme));
        if let Some(outcome) = self.compose.poll_send() {
            self.finish_sent_mail(outcome, false, true);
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
                let undo_secs = self.settings.undo_send_secs;
                if self.demo_mode {
                    if undo_secs > 0 {
                        if let Err(err) = build_mime_message(&outgoing) {
                            self.compose.set_error(format!("构造邮件失败：{err}"));
                            return;
                        }
                        let snap = self.compose.clone_for_restore();
                        self.enqueue_pending_send(
                            account_id,
                            outgoing,
                            snap,
                            Duration::from_secs(u64::from(undo_secs)),
                        );
                        self.compose.allow_close();
                        self.compose_open = false;
                        if let Some(waker) = &self.waker {
                            waker.wake();
                        }
                        ui.close_window();
                        return;
                    }
                    match build_mime_message(&outgoing) {
                        Ok(receipt) => {
                            let outcome = SendOutcome {
                                account_id,
                                outgoing,
                                message_id_hdr: receipt.message_id,
                                raw_rfc5322: receipt.raw_rfc5322,
                                draft_id: self.compose.draft_id,
                                reply_to_message: self.compose.reply_to_message,
                                via_server: false,
                            };
                            self.finish_sent_mail(outcome, true, true);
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
                // 按账户来源分支：直连账户取本机凭据走 SMTP，经服务器的账户取设备令牌交给服务器发出。
                // 撤回发送的延迟仍在本地：先确认取得到发信路线，再进缓冲队列，到点后重新读取。
                let route = match self.send_route_for(&account) {
                    Ok(route) => route,
                    Err(failure) => {
                        self.compose.set_route_failure(failure);
                        return;
                    }
                };
                if undo_secs > 0 {
                    let snap = self.compose.clone_for_restore();
                    self.enqueue_pending_send(
                        account_id,
                        outgoing,
                        snap,
                        Duration::from_secs(u64::from(undo_secs)),
                    );
                    self.compose.allow_close();
                    self.compose_open = false;
                    if let Some(waker) = &self.waker {
                        waker.wake();
                    }
                    ui.close_window();
                    return;
                }
                let data_dir = Some(self.data_dir.clone());
                let waker = self.waker.clone().unwrap_or_else(|| ui.waker());
                self.compose
                    .start_send(account, route, data_dir, outgoing, waker);
            }
            ComposeAction::RepairServer(server_id) => {
                // 配对界面在主窗口：带到前台后打开，写信窗口保持不动，配对好后可以直接再发。
                self.pending_repair_server = Some(server_id);
                self.pending_open_main = true;
                if let Some(waker) = &self.waker {
                    waker.wake();
                }
            }
        }
    }
}

/// 签名加在正文开头：空一行后是签名（引用放在签名后面）。
fn signature_part(signature: &str) -> String {
    if signature.trim().is_empty() {
        String::new()
    } else {
        format!("\n\n{}", signature.trim())
    }
}

/// 把回复 / 转发的预填内容放进写信状态：原邮件有 HTML 时保留原排版引用（正文只放签名），否则把纯文本引用接在签名后面。
///
/// 保留原排版时，引用用到的原邮件内嵌图片（`inline` 里挑）作为内嵌图片加进附件，与粘贴的截图一样随草稿保存、随信发出；
/// 取不到数据的图片从引用里去掉。
fn apply_quote(
    state: &mut ComposeState,
    signature: &str,
    quoted: QuotedDraft,
    inline: Vec<OutgoingAttachment>,
) {
    let sig_part = signature_part(signature);
    state.subject = quoted.subject;
    if let Some(html) = quoted.quoted_html {
        let (html, images) =
            mail_core::reply::quote_inline_images(&html, inline, |a| a.content_id.as_deref());
        state.body = sig_part;
        state.quoted_html = Some(html);
        state.quote_header = quoted.quote_header;
        state.quoted_plain = quoted.quoted_plain;
        state.preserve_html_quote = true;
        state.attachments.extend(images);
    } else {
        state.body = format!("{sig_part}\n\n{}", quoted.quoted_plain);
    }
}

/// 回复 / 全部回复（收件人、主题、引用的规则见 [`mail_core::reply`]）。`inline` 是原邮件里带 Content-ID 的资源，
/// 保留原排版引用时随信带上被引用的那些。
pub(super) fn reply_draft(
    message: &MessageSummary,
    full_text: &str,
    original_html: Option<&str>,
    self_email: &str,
    signature: &str,
    all: bool,
    inline: Vec<OutgoingAttachment>,
) -> ComposeState {
    let quoted = mail_core::reply::reply(
        message,
        full_text,
        original_html,
        self_email,
        all,
        &format::full_date(message.date),
    );
    let mut state = ComposeState::default();
    state.account_id = Some(message.account_id);
    state.to.set_raw(&quoted.to.join(", "));
    state.cc.set_raw(&quoted.cc.join(", "));
    state.show_cc_bcc = !quoted.cc.is_empty();
    state.in_reply_to = quoted.in_reply_to.clone();
    state.references = quoted.references.clone();
    apply_quote(&mut state, signature, quoted, inline);
    state.reply_to_message = Some(message.id);
    state.initial_focus = ComposeFocus::Body;
    state.mark_clean();
    state
}

/// 转发：带上原邮件的普通附件（引用的规则见 [`mail_core::reply`]）；`inline` 同 [`reply_draft`]。
pub(super) fn forward_draft(
    message: &MessageSummary,
    text: &str,
    original_html: Option<&str>,
    signature: &str,
    attachments: Vec<OutgoingAttachment>,
    inline: Vec<OutgoingAttachment>,
) -> ComposeState {
    let quoted = mail_core::reply::forward(
        message,
        text,
        original_html,
        &format::full_date(message.date),
    );
    let mut state = ComposeState::default();
    state.account_id = Some(message.account_id);
    state.attachments = attachments;
    apply_quote(&mut state, signature, quoted, inline);
    state.mark_clean();
    state
}

/// 「复制到写信」的新邮件：收件人、抄送、密送、主题原样照搬，正文取原邮件文字，附件照带。
///
/// 写信编辑器只有 Markdown 和纯文本，排不出原邮件的 HTML。为了正文能直接改、发出去的和看到的一致，
/// 正文优先用原邮件的 `text/plain` 部分（没有时从 HTML 提取文字），写信格式设为纯文本。
/// 这是一封新邮件，不带 `In-Reply-To` / `References`，也不会把哪封邮件标成已回复。
pub(super) fn copy_draft(
    message: &MessageSummary,
    body: &mail_core::model::MessageBody,
    bcc: &[Address],
    attachments: Vec<OutgoingAttachment>,
) -> ComposeState {
    let mut state = ComposeState::default();
    state.account_id = Some(message.account_id);
    state.format = mail_core::model::ComposeFormat::Plain;
    state.to = recipient_field(&message.to);
    state.cc = recipient_field(&message.cc);
    state.bcc = recipient_field(bcc);
    state.show_cc_bcc = !state.cc.is_empty() || !state.bcc.is_empty();
    state.subject = message.subject.clone();
    state.body = copied_body_text(body);
    state.attachments = attachments;
    state.initial_focus = if state.to.is_empty() {
        ComposeFocus::To
    } else {
        ComposeFocus::Body
    };
    state.mark_clean();
    state
}

/// 原邮件正文的文字：优先 `text/plain` 部分，没有时从 HTML 提取，统一成 `\n` 换行。
fn copied_body_text(body: &mail_core::model::MessageBody) -> String {
    let text = match body.text.as_deref().filter(|t| !t.trim().is_empty()) {
        Some(text) => text.to_owned(),
        None if body.html.as_deref().is_some_and(|h| !h.trim().is_empty()) => {
            mail_core::content::Document::from_body(body).plain_text()
        }
        None => String::new(),
    };
    text.replace("\r\n", "\n").trim_end().to_owned()
}

/// 每个地址一个胶囊；名字里有分隔符时加引号，免得发信解析时被拆成两个地址。
fn recipient_field(addrs: &[Address]) -> crate::compose::RecipientField {
    let mut field = crate::compose::RecipientField::default();
    for addr in addrs {
        let email = addr.email.trim();
        if email.is_empty() {
            continue;
        }
        let name = addr
            .name
            .as_deref()
            .map(|n| n.replace('"', ""))
            .filter(|n| !n.trim().is_empty());
        let token = match name {
            Some(name) if name.contains([',', ';', '，', '；']) => {
                format!("\"{}\" <{email}>", name.trim())
            }
            Some(name) => format!("{} <{email}>", name.trim()),
            None => email.to_owned(),
        };
        field.push_chip(&token);
    }
    field
}
