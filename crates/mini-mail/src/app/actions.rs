use super::*;

impl MailApp {
    pub(super) fn apply_row_action(&mut self, ui: &mut Ui<'_>, id: MessageId, action: RowAction) {
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        match action {
            RowAction::EditDraft => match self.store.load_draft(id) {
                Ok(Some(saved)) => {
                    self.open_compose(ui, ComposeState::from_saved_draft(saved));
                }
                Ok(None) => {
                    ui.toast("未找到该草稿内容").warning();
                }
                Err(err) => {
                    ui.toast(format!("读取草稿失败：{err:#}")).danger();
                }
            },
            RowAction::DiscardDraft => {
                self.pending_discard_draft = Some((id, message.subject.clone()));
                ui.open_dialog(DISCARD_DRAFT_DIALOG);
            }
            RowAction::Reply => {
                let full_text = self.plain_text_for(&message);
                let (self_email, sig) = self.account_email_and_signature(message.account_id);
                self.open_compose(
                    ui,
                    reply_draft(&message, &full_text, &self_email, &sig, false),
                );
            }
            RowAction::ReplyAll => {
                let full_text = self.plain_text_for(&message);
                let (self_email, sig) = self.account_email_and_signature(message.account_id);
                self.open_compose(
                    ui,
                    reply_draft(&message, &full_text, &self_email, &sig, true),
                );
            }
            RowAction::Forward => {
                let full_text = self.plain_text_for(&message);
                let (_, sig) = self.account_email_and_signature(message.account_id);
                let attachments = self.forwardable_attachments(message.id);
                self.open_compose(ui, forward_draft(&message, &full_text, &sig, attachments));
            }
            RowAction::ToggleSeen => self.toggle_seen_for(ui, id),
            RowAction::ToggleFlag => self.toggle_flag_for(ui, id),
            RowAction::Archive => {
                if let Some(dest_id) = self.archive_folder_for(message.account_id)
                    && dest_id != message.folder_id
                {
                    self.move_message_with_undo(ui, id, dest_id);
                }
            }
            RowAction::MoveTo(dest_id) => self.move_message_with_undo(ui, id, dest_id),
            RowAction::Delete => self.delete_with_feedback(ui, id),
        }
    }

    pub(super) fn toggle_flag_for(&mut self, ui: &mut Ui<'_>, id: MessageId) {
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        if self.demo_mode {
            match self.store.toggle_flagged(id) {
                Ok(flagged) => {
                    if let Some(m) = self.list.iter_mut().find(|m| m.id == id) {
                        m.flags.flagged = flagged;
                        self.mark_list_dirty();
                    }
                }
                Err(e) => {
                    log::warn!("切换星标失败：{e:#}");
                    ui.toast(format!("切换星标失败：{e:#}")).danger();
                }
            }
        } else {
            match self.store.queue_toggle_flagged(id) {
                Ok(Some((flagged, queued))) => {
                    if let Some(m) = self.list.iter_mut().find(|m| m.id == id) {
                        m.flags.flagged = flagged;
                        self.mark_list_dirty();
                    }
                    if queued && let Some(engine) = &self.sync_engine {
                        engine.flush_pending_ops(message.account_id);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    log::warn!("本地切换星标失败，未下发远端指令：{e:#}");
                    ui.toast(format!("切换星标失败：{e:#}")).danger();
                }
            }
        }
    }

    pub(super) fn toggle_seen_for(&mut self, ui: &mut Ui<'_>, id: MessageId) {
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        let next_seen = !message.flags.seen;
        if self.demo_mode {
            if let Err(e) = self.store.set_seen(id, next_seen) {
                log::warn!("切换已读状态失败：{e:#}");
                ui.toast(format!("修改已读状态失败：{e:#}")).danger();
                return;
            }
        } else {
            match self.store.queue_set_seen(id, next_seen) {
                Ok(queued) => {
                    if queued && let Some(engine) = &self.sync_engine {
                        engine.flush_pending_ops(message.account_id);
                    }
                }
                Err(e) => {
                    log::warn!("本地修改已读状态失败，未下发远端指令：{e:#}");
                    ui.toast(format!("修改已读状态失败：{e:#}")).danger();
                    return;
                }
            }
        }
        self.apply_seen_in_memory(id, message.folder_id, next_seen);
        ui.toast(if next_seen {
            "已标为已读"
        } else {
            "已标为未读"
        });
    }

    pub(super) fn flush_expired_undo(&mut self) {
        if self
            .pending_undo
            .as_ref()
            .is_some_and(|u| Instant::now() >= u.expires_at)
        {
            self.flush_pending_undo();
        }
    }

    pub(super) fn flush_pending_undo(&mut self) {
        let Some(undo) = self.pending_undo.take() else {
            return;
        };
        if !self.demo_mode
            && let Some(engine) = &self.sync_engine
        {
            if undo.is_trash {
                engine.delete_message(undo.account_id, undo.orig_folder_id, undo.orig_uid);
            } else {
                engine.move_message(
                    undo.account_id,
                    undo.orig_folder_id,
                    undo.dest_folder_id,
                    undo.orig_uid,
                );
            }
        }
    }

    pub(super) fn perform_undo(&mut self, ui: &mut Ui<'_>) {
        let Some(undo) = self.pending_undo.take() else {
            return;
        };
        match self
            .store
            .move_message(undo.message_id, undo.orig_folder_id)
        {
            Ok(()) => {
                self.refresh_folders_and_unread();
                self.reload_list();
                if self.list.iter().any(|m| m.id == undo.message_id) {
                    self.select_message(undo.message_id);
                    self.pending_scroll_to_selected = true;
                }
                ui.toast("已撤销操作").success();
            }
            Err(err) => {
                ui.toast(format!("撤销失败：{err:#}")).danger();
            }
        }
    }

    pub(super) fn move_message_with_undo(
        &mut self,
        ui: &mut Ui<'_>,
        id: MessageId,
        dest_folder: FolderId,
    ) {
        let Some(msg) = self.message_by_id(id) else {
            return;
        };
        let was_selected = self.selected == Some(id);
        let next = self.next_after_removal(id);
        let dest_name = self
            .folder_by_id(dest_folder)
            .map(|f| f.display_name().to_owned())
            .unwrap_or_else(|| "目标文件夹".into());
        if let Err(e) = self.store.move_message(id, dest_folder) {
            log::warn!("移动邮件失败：{e:#}");
            ui.toast(format!("移动邮件失败：{e:#}")).danger();
            return;
        }
        self.flush_pending_undo();
        self.pending_undo = Some(PendingUndo {
            message_id: id,
            account_id: msg.account_id,
            orig_folder_id: msg.folder_id,
            dest_folder_id: dest_folder,
            orig_uid: msg.uid,
            is_trash: false,
            expires_at: Instant::now() + UNDO_WINDOW,
        });
        if was_selected {
            self.finish_removal(next);
        } else {
            self.refresh_folders_and_unread();
            self.reload_list();
        }
        ui.toast(format!("已移动到 {dest_name}"))
            .action("撤销", Command::Undo)
            .duration(UNDO_WINDOW);
    }

    pub(super) fn delete_with_feedback(&mut self, ui: &mut Ui<'_>, id: MessageId) {
        let Some(msg) = self.message_by_id(id) else {
            return;
        };
        let trash_id = self.trash_folder_for(msg.account_id);
        let will_permanently_delete = match trash_id {
            Some(tid) => tid == msg.folder_id,
            None => true,
        };
        if will_permanently_delete {
            self.pending_permanent_delete = Some((id, msg.subject));
            ui.open_dialog(PERMANENT_DELETE_DIALOG);
            return;
        }
        let trash_id = trash_id.expect("已检查存在");
        let was_selected = self.selected == Some(id);
        let next = self.next_after_removal(id);
        if let Err(e) = self.store.move_message(id, trash_id) {
            log::warn!("移入已删除失败：{e:#}");
            ui.toast(format!("删除邮件失败：{e:#}")).danger();
            return;
        }
        self.flush_pending_undo();
        self.pending_undo = Some(PendingUndo {
            message_id: id,
            account_id: msg.account_id,
            orig_folder_id: msg.folder_id,
            dest_folder_id: trash_id,
            orig_uid: msg.uid,
            is_trash: true,
            expires_at: Instant::now() + UNDO_WINDOW,
        });
        if was_selected {
            self.finish_removal(next);
        } else {
            self.refresh_folders_and_unread();
            self.reload_list();
        }
        ui.toast("已移至「已删除」")
            .action("撤销", Command::Undo)
            .duration(UNDO_WINDOW);
    }

    pub(super) fn delete_permanently(&mut self, ui: &mut Ui<'_>, id: MessageId) {
        let info = self.message_by_id(id);
        let was_selected = self.selected == Some(id);
        let next = self.next_after_removal(id);
        if self.demo_mode {
            if let Err(e) = self.store.delete_message(id) {
                log::warn!("永久删除邮件失败：{e:#}");
                ui.toast(format!("永久删除失败：{e:#}")).danger();
                return;
            }
        } else {
            match self.store.queue_delete_message(id) {
                Ok(queued) => {
                    if queued
                        && let Some(msg) = info
                        && let Some(engine) = &self.sync_engine
                    {
                        engine.flush_pending_ops(msg.account_id);
                    }
                }
                Err(e) => {
                    log::warn!("本地永久删除失败，未下发远端指令：{e:#}");
                    ui.toast(format!("永久删除失败：{e:#}")).danger();
                    return;
                }
            }
        }
        if was_selected {
            self.finish_removal(next);
        } else {
            self.refresh_folders_and_unread();
            self.reload_list();
        }
        ui.toast("已永久删除邮件");
    }

    pub(super) fn next_after_removal(&self, id: MessageId) -> Option<MessageId> {
        let visible = self.visible_message_ids();
        visible
            .iter()
            .position(|&vid| vid == id)
            .and_then(|i| {
                visible
                    .get(i + 1)
                    .or_else(|| i.checked_sub(1).and_then(|j| visible.get(j)))
            })
            .copied()
    }

    pub(super) fn finish_removal(&mut self, next: Option<MessageId>) {
        self.refresh_folders_and_unread();
        self.reload_list();
        self.selected = None;
        self.clear_opened_body();
        if let Some(next) = next.filter(|n| self.list.iter().any(|m| m.id == *n)) {
            self.select_message(next);
        }
    }
}
