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
                self.open_reply(ui, &message, false);
            }
            RowAction::ReplyAll => {
                self.open_reply(ui, &message, true);
            }
            RowAction::Forward => {
                self.open_forward(ui, &message);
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
            if let Some(pending_id) = self.pending_sends.last().map(|p| p.id) {
                self.cancel_pending_send_and_restore(ui, pending_id);
            }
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

    pub(super) fn clear_multi_selection(&mut self) {
        self.selection_mode = false;
        self.selected_ids.clear();
        self.selection_anchor = None;
    }

    pub(super) fn toggle_message_in_selection(&mut self, id: MessageId) {
        if !self.selected_ids.remove(&id) {
            self.selected_ids.insert(id);
        }
        self.selection_anchor = Some(id);
        if !self.selected_ids.is_empty() {
            self.selection_mode = true;
        }
    }

    pub(super) fn select_range_to(&mut self, target_id: MessageId) {
        let visible = self.visible_message_ids();
        let Some(end_idx) = visible.iter().position(|&id| id == target_id) else {
            self.toggle_message_in_selection(target_id);
            return;
        };
        let anchor_id = self.selection_anchor.or(self.selected).unwrap_or(target_id);
        let start_idx = visible
            .iter()
            .position(|&id| id == anchor_id)
            .unwrap_or(end_idx);
        let (lo, hi) = if start_idx <= end_idx {
            (start_idx, end_idx)
        } else {
            (end_idx, start_idx)
        };
        for &id in &visible[lo..=hi] {
            self.selected_ids.insert(id);
        }
        self.selection_anchor = Some(anchor_id);
        self.selection_mode = true;
    }

    pub(super) fn toggle_select_all_visible(&mut self) {
        let visible = self.visible_message_ids();
        let all_selected =
            !visible.is_empty() && visible.iter().all(|id| self.selected_ids.contains(id));
        if all_selected {
            self.selected_ids.clear();
        } else {
            self.selected_ids = visible.into_iter().collect();
            self.selection_mode = true;
        }
    }

    /// 将指定文件夹内全部未读邮件标为已读并通知远端同步。
    pub(super) fn mark_folder_all_seen_with_feedback(
        &mut self,
        ui: &mut Ui<'_>,
        folder_id: FolderId,
    ) {
        let account_id = self.folder_by_id(folder_id).map(|f| f.account_id);
        let marked = if self.demo_mode {
            match self.store.mark_folder_all_seen(folder_id) {
                Ok(n) => n,
                Err(err) => {
                    ui.toast(format!("全部标为已读失败：{err:#}")).danger();
                    return;
                }
            }
        } else {
            match self.store.queue_mark_folder_all_seen(folder_id) {
                Ok((n, queued)) => {
                    if queued
                        && let Some(acc_id) = account_id
                        && let Some(engine) = &self.sync_engine
                    {
                        engine.flush_pending_ops(acc_id);
                    }
                    n
                }
                Err(err) => {
                    ui.toast(format!("全部标为已读失败：{err:#}")).danger();
                    return;
                }
            }
        };
        if marked == 0 {
            ui.toast("当前文件夹已没有未读邮件");
            return;
        }
        let matches_current = self.folder == Some(folder_id)
            || self
                .unified_role
                .is_some_and(|r| self.folder_by_id(folder_id).is_some_and(|f| f.role == r));
        if matches_current {
            for m in &mut self.list {
                if m.folder_id == folder_id {
                    m.flags.seen = true;
                }
            }
            self.mark_list_dirty();
        }
        self.refresh_folders_and_unread();
        ui.toast(format!("已将 {marked} 封未读邮件标为已读"))
            .success();
    }

    /// 在统一视图下将所有账户对应标准角色文件夹中的未读邮件全部标为已读。
    pub(super) fn mark_unified_role_all_seen_with_feedback(
        &mut self,
        ui: &mut Ui<'_>,
        role: FolderRole,
    ) {
        let targets: Vec<(AccountId, FolderId)> = self
            .folders
            .iter()
            .filter(|f| f.role == role && f.selectable)
            .map(|f| (f.account_id, f.id))
            .collect();
        let mut total_marked = 0usize;
        let mut accounts_to_flush = HashSet::new();
        for (acc_id, fid) in &targets {
            if self.demo_mode {
                match self.store.mark_folder_all_seen(*fid) {
                    Ok(n) => total_marked += n,
                    Err(err) => {
                        ui.toast(format!("全部标为已读失败：{err:#}")).danger();
                        return;
                    }
                }
            } else {
                match self.store.queue_mark_folder_all_seen(*fid) {
                    Ok((n, queued)) => {
                        total_marked += n;
                        if queued {
                            accounts_to_flush.insert(*acc_id);
                        }
                    }
                    Err(err) => {
                        ui.toast(format!("全部标为已读失败：{err:#}")).danger();
                        return;
                    }
                }
            }
        }
        if let Some(engine) = &self.sync_engine {
            for acc_id in accounts_to_flush {
                engine.flush_pending_ops(acc_id);
            }
        }
        if total_marked == 0 {
            ui.toast("当前视图已没有未读邮件");
            return;
        }
        let target_ids: HashSet<FolderId> = targets.iter().map(|(_, fid)| *fid).collect();
        if self.unified_role == Some(role)
            || self.folder.is_some_and(|fid| target_ids.contains(&fid))
        {
            for m in &mut self.list {
                if target_ids.contains(&m.folder_id) {
                    m.flags.seen = true;
                }
            }
            self.mark_list_dirty();
        }
        self.refresh_folders_and_unread();
        ui.toast(format!("已将 {total_marked} 封未读邮件标为已读"))
            .success();
    }

    /// 批量设置已读/未读状态。
    pub(super) fn batch_set_seen(&mut self, ui: &mut Ui<'_>, seen: bool) {
        let ids: Vec<MessageId> = self.selected_ids.iter().copied().collect();
        if ids.is_empty() {
            return;
        }
        let mut affected = 0usize;
        let mut accounts_to_flush = HashSet::new();
        for id in ids {
            let Some(msg) = self.message_by_id(id) else {
                continue;
            };
            if msg.flags.seen == seen {
                continue;
            }
            let res = if self.demo_mode {
                self.store.set_seen(id, seen).map(|()| false)
            } else {
                self.store.queue_set_seen(id, seen)
            };
            match res {
                Ok(queued) => {
                    if queued {
                        accounts_to_flush.insert(msg.account_id);
                    }
                    self.apply_seen_in_memory(id, msg.folder_id, seen);
                    affected += 1;
                }
                Err(err) => log::warn!("批量更新已读失败（id={id}）：{err:#}"),
            }
        }
        if let Some(engine) = &self.sync_engine {
            for acc_id in accounts_to_flush {
                engine.flush_pending_ops(acc_id);
            }
        }
        if affected > 0 {
            ui.toast(if seen {
                format!("已将 {affected} 封邮件标为已读")
            } else {
                format!("已将 {affected} 封邮件标为未读")
            })
            .success();
        } else {
            ui.toast("所选邮件状态未发生变化");
        }
    }

    /// 批量加星标 / 取消星标。
    pub(super) fn batch_set_flagged(&mut self, ui: &mut Ui<'_>, flagged: bool) {
        let ids: Vec<MessageId> = self.selected_ids.iter().copied().collect();
        if ids.is_empty() {
            return;
        }
        let mut affected = 0usize;
        let mut accounts_to_flush = HashSet::new();
        for id in ids {
            let Some(msg) = self.message_by_id(id) else {
                continue;
            };
            if msg.flags.flagged == flagged {
                continue;
            }
            let res = if self.demo_mode {
                self.store.toggle_flagged(id).map(|_| false)
            } else {
                self.store
                    .queue_toggle_flagged(id)
                    .map(|opt| opt.is_some_and(|(_, q)| q))
            };
            match res {
                Ok(queued) => {
                    if queued {
                        accounts_to_flush.insert(msg.account_id);
                    }
                    if let Some(m) = self.list.iter_mut().find(|m| m.id == id) {
                        m.flags.flagged = flagged;
                    }
                    affected += 1;
                }
                Err(err) => log::warn!("批量修改星标失败（id={id}）：{err:#}"),
            }
        }
        if affected > 0 {
            self.mark_list_dirty();
        }
        if let Some(engine) = &self.sync_engine {
            for acc_id in accounts_to_flush {
                engine.flush_pending_ops(acc_id);
            }
        }
        if affected > 0 {
            ui.toast(if flagged {
                format!("已为 {affected} 封邮件加星标")
            } else {
                format!("已取消 {affected} 封邮件的星标")
            })
            .success();
        }
    }

    /// 批量移动邮件（也用于拖拽单封或多封邮件到侧栏文件夹）。
    pub(super) fn batch_move_to(
        &mut self,
        ui: &mut Ui<'_>,
        ids: &[MessageId],
        dest_folder: FolderId,
    ) {
        let Some(dest) = self.folder_by_id(dest_folder).cloned() else {
            return;
        };
        if !dest.selectable {
            ui.toast("目标文件夹不可存放邮件").warning();
            return;
        }
        let mut moved = 0usize;
        let mut accounts_to_flush = HashSet::new();
        let mut moved_selected = false;
        for &id in ids {
            let Some(msg) = self.message_by_id(id) else {
                continue;
            };
            if msg.account_id != dest.account_id || msg.folder_id == dest.id {
                continue;
            }
            let res = if self.demo_mode {
                self.store.move_message(id, dest.id).map(|()| false)
            } else {
                self.store.queue_move_message(id, dest.id)
            };
            match res {
                Ok(queued) => {
                    if queued {
                        accounts_to_flush.insert(msg.account_id);
                    }
                    if self.selected == Some(id) {
                        moved_selected = true;
                    }
                    self.selected_ids.remove(&id);
                    moved += 1;
                }
                Err(err) => log::warn!("批量移动邮件失败（id={id}）：{err:#}"),
            }
        }
        if let Some(engine) = &self.sync_engine {
            for acc_id in accounts_to_flush {
                engine.flush_pending_ops(acc_id);
            }
        }
        if moved > 0 {
            if self.selected_ids.is_empty() {
                self.selection_mode = false;
                self.selection_anchor = None;
            }
            self.refresh_folders_and_unread();
            self.reload_list();
            if moved_selected {
                self.selected = None;
                self.clear_opened_body();
            }
            ui.toast(format!(
                "已移动 {moved} 封邮件到「{}」",
                dest.display_name()
            ))
            .success();
        }
    }

    /// 批量归档当前选中的邮件。
    pub(super) fn batch_archive(&mut self, ui: &mut Ui<'_>) {
        let ids: Vec<MessageId> = self.selected_ids.iter().copied().collect();
        if ids.is_empty() {
            return;
        }
        let mut archived = 0usize;
        let mut accounts_to_flush = HashSet::new();
        let mut archived_selected = false;
        for id in ids {
            let Some(msg) = self.message_by_id(id) else {
                continue;
            };
            let Some(dest_id) = self
                .archive_folder_for(msg.account_id)
                .filter(|&fid| fid != msg.folder_id)
            else {
                continue;
            };
            let res = if self.demo_mode {
                self.store.move_message(id, dest_id).map(|()| false)
            } else {
                self.store.queue_move_message(id, dest_id)
            };
            match res {
                Ok(queued) => {
                    if queued {
                        accounts_to_flush.insert(msg.account_id);
                    }
                    if self.selected == Some(id) {
                        archived_selected = true;
                    }
                    self.selected_ids.remove(&id);
                    archived += 1;
                }
                Err(err) => log::warn!("批量归档失败（id={id}）：{err:#}"),
            }
        }
        if let Some(engine) = &self.sync_engine {
            for acc_id in accounts_to_flush {
                engine.flush_pending_ops(acc_id);
            }
        }
        if archived > 0 {
            if self.selected_ids.is_empty() {
                self.selection_mode = false;
                self.selection_anchor = None;
            }
            self.refresh_folders_and_unread();
            self.reload_list();
            if archived_selected {
                self.selected = None;
                self.clear_opened_body();
            }
            ui.toast(format!("已归档 {archived} 封邮件")).success();
        } else {
            ui.toast("当前账户尚未设置「归档」文件夹，可在侧栏账户菜单中一键创建")
                .warning();
        }
    }

    /// 批量删除（已在垃圾箱则触发永久删除确认弹窗）。
    pub(super) fn batch_delete(&mut self, ui: &mut Ui<'_>) {
        let ids: Vec<MessageId> = self.selected_ids.iter().copied().collect();
        if ids.is_empty() {
            return;
        }
        let any_permanent = ids.iter().any(|&id| {
            self.message_by_id(id).is_some_and(|m| {
                self.trash_folder_for(m.account_id)
                    .is_none_or(|tid| tid == m.folder_id)
            })
        });
        if any_permanent {
            self.pending_batch_permanent_delete = Some(ids);
            ui.open_dialog(BATCH_PERMANENT_DELETE_DIALOG);
            return;
        }
        self.batch_delete_now(ui, &ids, false);
    }

    pub(super) fn batch_delete_now(&mut self, ui: &mut Ui<'_>, ids: &[MessageId], permanent: bool) {
        let mut deleted = 0usize;
        let mut accounts_to_flush = HashSet::new();
        let mut removed_selected = false;
        for &id in ids {
            let Some(msg) = self.message_by_id(id) else {
                continue;
            };
            let res = if self.demo_mode {
                self.store.delete_message(id).map(|()| false)
            } else {
                self.store.queue_delete_message(id)
            };
            match res {
                Ok(queued) => {
                    if queued {
                        accounts_to_flush.insert(msg.account_id);
                    }
                    if self.selected == Some(id) {
                        removed_selected = true;
                    }
                    self.selected_ids.remove(&id);
                    deleted += 1;
                }
                Err(err) => log::warn!("批量删除邮件失败（id={id}）：{err:#}"),
            }
        }
        if let Some(engine) = &self.sync_engine {
            for acc_id in accounts_to_flush {
                engine.flush_pending_ops(acc_id);
            }
        }
        if deleted > 0 {
            if self.selected_ids.is_empty() {
                self.selection_mode = false;
                self.selection_anchor = None;
            }
            self.refresh_folders_and_unread();
            self.reload_list();
            if removed_selected {
                self.selected = None;
                self.clear_opened_body();
            }
            ui.toast(if permanent {
                format!("已永久删除 {deleted} 封邮件")
            } else {
                format!("已将 {deleted} 封邮件移至「已删除」")
            })
            .success();
        }
    }

    /// 创建自定义文件夹（或一键创建 Archive 归档文件夹）。
    pub(super) fn create_folder_action(
        &mut self,
        ui: &mut Ui<'_>,
        account_id: AccountId,
        path: String,
        delimiter: char,
        role: FolderRole,
    ) -> Result<(), String> {
        let cleaned = path.trim().to_owned();
        if cleaned.is_empty() {
            return Err("文件夹名称不能为空".into());
        }
        let created = self
            .store
            .create_folder(account_id, &cleaned, Some(delimiter), role)
            .map_err(|e| format!("{e:#}"))?;
        self.refresh_folders_and_unread();
        if !self.demo_mode {
            self.ensure_sync_engine();
            if let Some(engine) = &self.sync_engine {
                engine.create_folder(account_id, created.path.clone());
            }
        }
        ui.toast(format!("已创建文件夹「{}」", created.display_name()))
            .success();
        Ok(())
    }

    /// 重命名自定义文件夹（同步级联更新子文件夹并通知服务器）。
    pub(super) fn rename_folder_action(
        &mut self,
        ui: &mut Ui<'_>,
        folder_id: FolderId,
        account_id: AccountId,
        old_path: &str,
        new_path: &str,
    ) -> Result<(), String> {
        let cleaned = new_path.trim();
        if cleaned.is_empty() {
            return Err("文件夹名称不能为空".into());
        }
        let renamed = self
            .store
            .rename_folder(folder_id, cleaned)
            .map_err(|e| format!("{e:#}"))?;
        self.refresh_folders_and_unread();
        if !self.demo_mode {
            self.ensure_sync_engine();
            if let Some(engine) = &self.sync_engine {
                engine.rename_folder(account_id, old_path.to_owned(), renamed.path.clone());
            }
        }
        ui.toast(format!("已重命名为「{}」", renamed.display_name()))
            .success();
        Ok(())
    }

    /// 删除自定义文件夹并通知服务器。
    pub(super) fn delete_folder_action(
        &mut self,
        ui: &mut Ui<'_>,
        folder_id: FolderId,
        account_id: AccountId,
    ) {
        match self.store.delete_folder(folder_id) {
            Ok(old_path) => {
                if self.folder == Some(folder_id) {
                    self.folder = None;
                    self.selected = None;
                    self.clear_opened_body();
                }
                self.refresh_folders_and_unread();
                self.pick_default_folder();
                self.reload_list();
                if !self.demo_mode {
                    self.ensure_sync_engine();
                    if let Some(engine) = &self.sync_engine {
                        engine.delete_folder(account_id, old_path);
                    }
                }
                ui.toast("已删除文件夹").success();
            }
            Err(err) => {
                ui.toast(format!("删除文件夹失败：{err:#}")).danger();
            }
        }
    }
}
