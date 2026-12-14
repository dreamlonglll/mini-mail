use super::*;

impl MailApp {
    /// 演示模式提示卡（侧栏底部）：支持一键收起为紧凑单行条，避免在矮窗口占据过多侧栏空间。
    pub(super) fn demo_card(&mut self, ui: &mut Ui<'_>) {
        let p = motion::enter_on_change(
            ui,
            "demo-banner",
            self.demo_mode,
            0.0,
            motion::standard(),
            self.reduced_motion,
        );
        let dy = motion::settle_offset(6.0, p, self.reduced_motion);
        let t = ui.theme();
        let bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.14 } else { 0.07 });
        let mut add_real = false;
        let mut leave = false;
        let mut toggle_collapse = false;
        ui.row().w_fill().px(10).pb(6).children(|ui| {
            if self.demo_card_collapsed {
                ui.row()
                    .w_fill()
                    .px(8)
                    .py(4)
                    .gap(4)
                    .items_center()
                    .rounded(8)
                    .bg(bg)
                    .border(1, t.accent.alpha(0.22))
                    .opacity(p)
                    .children(|ui| {
                        ui.icon(IconName::Info).text_color(t.accent);
                        ui.text("演示模式").text_sm().font_semibold().truncate();
                        ui.spacer();
                        if ui
                            .button("展开演示提示")
                            .icon(IconName::ChevronUp)
                            .small()
                            .ghost()
                            .icon_only()
                            .tooltip("展开演示模式提示")
                            .clicked()
                        {
                            toggle_collapse = true;
                        }
                        if ui.button("退出").small().ghost().clicked() {
                            leave = true;
                        }
                    });
            } else {
                ui.column()
                    .w_fill()
                    .p(10)
                    .gap(6)
                    .rounded(8)
                    .bg(bg)
                    .border(1, t.accent.alpha(0.22))
                    .opacity(p)
                    .offset(0.0, dy)
                    .children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Info).text_color(t.accent);
                            ui.text("演示模式").text_sm().font_semibold();
                            ui.spacer();
                            if ui
                                .button("收起演示提示")
                                .icon(IconName::ChevronDown)
                                .small()
                                .ghost()
                                .icon_only()
                                .tooltip("收起演示模式提示")
                                .clicked()
                            {
                                toggle_collapse = true;
                            }
                        });
                        ui.text("所有操作仅在内存中运行，不会影响你的真实账户数据。")
                            .text_sm()
                            .muted();
                        // 侧栏被压到最窄时两个按钮自动折成两行，不把卡片撑出侧栏。
                        ui.flow()
                            .w_fill()
                            .gap(6)
                            .pt(2)
                            .items_center()
                            .children(|ui| {
                                add_real = ui
                                    .button("添加真实账户")
                                    .icon(IconName::Plus)
                                    .small()
                                    .primary()
                                    .clicked();
                                leave = ui.button("退出演示").small().ghost().clicked();
                            });
                    });
            }
        });
        if toggle_collapse {
            self.demo_card_collapsed = !self.demo_card_collapsed;
        }
        if add_real {
            self.wizard.open(ui);
        }
        if leave {
            self.leave_demo_mode();
        }
    }

    /// 侧栏：顶部写邮件、中部账户与文件夹、底部（演示提示卡）+ 添加账户与设置。
    ///
    /// 侧栏铺一层很淡的底色和右侧两栏区分开；选中文件夹的高亮（`sidebar_item` 用的是 `theme.muted`）
    /// 在局部主题里换成强调色淡底，否则铺了底色就看不出选中了哪个文件夹。
    pub(super) fn sidebar(&mut self, ui: &mut Ui<'_>) {
        let mut folder = self.folder.unwrap_or(0);
        let mut ask_delete: Option<(AccountId, String)> = None;
        let mut edit_note_account: Option<Account> = None;
        let mut sync_account: Option<AccountId> = None;
        let mut toggle_account: Option<AccountId> = None;
        let mut toggle_folder: Option<FolderId> = None;
        let mut reauth_account: Option<Account> = None;
        let mut create_folder_for: Option<(AccountId, Option<String>, char)> = None;
        let mut create_archive_for: Option<(AccountId, char)> = None;
        let mut folder_ctx_action: Option<FolderContextAction> = None;
        let mut dropped_move: Option<(Vec<MessageId>, FolderId)> = None;
        let mut reset_vault = false;
        let mut open_wizard = false;
        let mut open_update: Option<ReleaseInfo> = None;
        let has_accounts = !self.accounts.is_empty();

        let t = ui.theme();
        let pane_bg = sidebar_background(&t);
        let mut local = t;
        local.muted = pane_bg.mix(t.accent, if t.is_dark() { 0.24 } else { 0.12 });
        let mut subdued_badge_theme = local;
        subdued_badge_theme.muted_foreground = t.muted_foreground.alpha(0.45);

        ui.column().fill().bg(pane_bg).children(|ui| {
            ui.row()
                .w_fill()
                .h(PANE_HEADER_H)
                .px(12)
                .items_center()
                .children(|ui| {
                    ui.button("写邮件")
                        .icon(IconName::Edit)
                        .primary()
                        .w_fill()
                        .action(Command::Compose)
                        .disabled(!has_accounts)
                        .tooltip("写一封新邮件 (Ctrl+N)");
                });

            ui.with_theme(local, |ui| {
                ui.scroll().fill().px(8).pb(8).gap(1).children(|ui| {
                    if let Some(vault_err) = &self.vault_error {
                        let t = ui.theme();
                        ui.column()
                            .w_fill()
                            .p(8)
                            .mb(6)
                            .gap(4)
                            .bg(t.warning.alpha(0.12))
                            .border(1, t.warning.alpha(0.35))
                            .rounded_md()
                            .children(|ui| {
                                ui.text("凭据文件无法解密，离线邮件仍可阅读")
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(t.warning);
                                ui.text(vault_err)
                                    .text_sm()
                                    .muted()
                                    .truncate()
                                    .tooltip(vault_err);
                                if motion::animated_action(
                                    ui,
                                    "sidebar-reset-vault",
                                    false,
                                    self.reduced_motion,
                                    |ui| {
                                        ui.button("备份并重置凭据文件").small().outline().response()
                                    },
                                )
                                .clicked()
                                {
                                    reset_vault = true;
                                }
                            });
                    }
                    for account in &self.accounts {
                        let sync_state = self.account_states.get(&account.id).cloned();
                        let acc_folders = self.folders_of(account.id);
                        // 账户级未读数排除垃圾邮件与已删除，避免噪音数字掩盖真实未读。
                        let account_unread: u32 = acc_folders
                            .iter()
                            .filter(|f| !matches!(f.role, FolderRole::Junk | FolderRole::Trash))
                            .map(|f| f.unread)
                            .sum();
                        let account_has_archive = acc_folders
                            .iter()
                            .any(|f| f.role == FolderRole::Archive && f.selectable);
                        let account_delimiter =
                            acc_folders.iter().find_map(|f| f.delimiter).unwrap_or('/');
                        let is_collapsed = self.collapsed_accounts.contains(&account.id);
                        let tree_rows = if is_collapsed {
                            Vec::new()
                        } else {
                            visible_folder_tree(&acc_folders, &self.collapsed_folders)
                        };
                        ui.key(account.id, |ui| {
                            let action = account_header(
                                ui,
                                account,
                                (!self.demo_mode).then_some(sync_state.as_ref()).flatten(),
                                account_unread,
                                is_collapsed,
                                !account_has_archive,
                            );
                            match action {
                                Some(AccountMenu::ToggleCollapse) => {
                                    toggle_account = Some(account.id);
                                }
                                Some(AccountMenu::Sync) => sync_account = Some(account.id),
                                Some(AccountMenu::CreateFolder) => {
                                    create_folder_for = Some((account.id, None, account_delimiter));
                                }
                                Some(AccountMenu::CreateArchive) => {
                                    create_archive_for = Some((account.id, account_delimiter));
                                }
                                Some(AccountMenu::EditNote) => {
                                    edit_note_account = Some(account.clone());
                                }
                                Some(AccountMenu::Reauth) => reauth_account = Some(account.clone()),
                                Some(AccountMenu::Remove) => {
                                    ask_delete = Some((account.id, account.title_label()));
                                }
                                None => {}
                            }
                            if !self.demo_mode {
                                match &sync_state {
                                    Some(AccountSyncState::AuthFailed(msg)) => {
                                        let t = ui.theme();
                                        ui.row()
                                            .w_fill()
                                            .px(8)
                                            .py(4)
                                            .mb(2)
                                            .gap(6)
                                            .items_center()
                                            .bg(t.warning.alpha(0.14))
                                            .rounded_sm()
                                            .children(|ui| {
                                                ui.text(msg)
                                                    .text_sm()
                                                    .text_color(t.warning)
                                                    .truncate()
                                                    .tooltip(msg);
                                                ui.spacer();
                                                if motion::animated_action(
                                                    ui,
                                                    ("sidebar-reauth", account.id),
                                                    false,
                                                    self.reduced_motion,
                                                    |ui| {
                                                        ui.button("重新授权")
                                                            .small()
                                                            .link()
                                                            .tooltip(msg)
                                                            .response()
                                                    },
                                                )
                                                .clicked()
                                                {
                                                    reauth_account = Some(account.clone());
                                                }
                                            });
                                    }
                                    Some(AccountSyncState::Error(msg)) => {
                                        let t = ui.theme();
                                        ui.row()
                                            .w_fill()
                                            .px(8)
                                            .py(4)
                                            .mb(2)
                                            .gap(6)
                                            .items_center()
                                            .bg(t.danger.alpha(0.10))
                                            .rounded_sm()
                                            .children(|ui| {
                                                ui.text(msg)
                                                    .text_sm()
                                                    .text_color(t.danger)
                                                    .truncate()
                                                    .tooltip(msg);
                                                ui.spacer();
                                                if motion::animated_action(
                                                    ui,
                                                    ("sidebar-retry", account.id),
                                                    false,
                                                    self.reduced_motion,
                                                    |ui| {
                                                        ui.button("重试")
                                                            .small()
                                                            .link()
                                                            .tooltip(msg)
                                                            .response()
                                                    },
                                                )
                                                .clicked()
                                                {
                                                    sync_account = Some(account.id);
                                                }
                                            });
                                    }
                                    _ => {}
                                }
                            }
                            // 文件夹树：行与行之间不留缝（每行自带 1px 下边距保持行距），树形连线才能上下接上。
                            ui.column().w_fill().children(|ui| {
                                for node in &tree_rows {
                                    let f = node.folder;
                                    let chevron = node
                                        .has_children
                                        .then(|| self.collapsed_folders.contains(&f.id));
                                    ui.key(f.id, |ui| {
                                        let ev = folder_tree_row(
                                            ui,
                                            node,
                                            &mut folder,
                                            chevron,
                                            subdued_badge_theme,
                                        );
                                        if ev.toggled {
                                            toggle_folder = Some(f.id);
                                        }
                                        if let Some((dragged, dest_id)) = ev.dropped {
                                            dropped_move = Some((dragged.ids, dest_id));
                                        }
                                        if let Some(ctx) = ev.context {
                                            folder_ctx_action = Some(ctx);
                                        }
                                    });
                                }
                            });
                        });
                    }
                });
            });

            if self.demo_mode {
                self.demo_card(ui);
            }
            ui.separator();
            ui.row()
                .w_fill()
                .px(8)
                .py(6)
                .gap(4)
                .items_center()
                .children(|ui| {
                    if ui
                        .button("添加账户")
                        .icon(IconName::Plus)
                        .ghost()
                        .tooltip("添加邮箱账户（支持 QQ / 163 / 126 / Gmail / Outlook / 自定义）")
                        .clicked()
                    {
                        open_wizard = true;
                    }
                    ui.spacer();
                    if let Some(rel) = self.update_badge_button(ui) {
                        open_update = Some(rel);
                    }
                    ui.button("设置")
                        .icon(IconName::Settings)
                        .ghost()
                        .icon_only()
                        .action(Command::Settings)
                        .tooltip("设置 (Ctrl+,)");
                });
        });

        if let Some(rel) = open_update {
            self.open_update_dialog(ui, rel);
        }

        if let Some(id) = toggle_account
            && !self.collapsed_accounts.remove(&id)
        {
            self.collapsed_accounts.insert(id);
        }
        if let Some(id) = toggle_folder
            && !self.collapsed_folders.remove(&id)
        {
            self.collapsed_folders.insert(id);
        }
        if Some(folder) != self.folder && folder != 0 {
            self.select_folder(folder);
        }
        if let Some((ids, dest_id)) = dropped_move {
            self.batch_move_to(ui, &ids, dest_id);
        }
        if let Some((acc_id, parent_path, delimiter)) = create_folder_for {
            self.pending_create_folder = Some(CreateFolderState {
                account_id: acc_id,
                parent_path,
                delimiter,
                name: String::new(),
                focus_requested: false,
            });
            ui.open_dialog(CREATE_FOLDER_DIALOG);
        }
        if let Some((acc_id, delimiter)) = create_archive_for
            && let Err(err) = self.create_folder_action(
                ui,
                acc_id,
                "Archive".into(),
                delimiter,
                FolderRole::Archive,
            )
        {
            ui.toast(format!("创建归档文件夹失败：{err}")).danger();
        }
        if let Some(ctx) = folder_ctx_action {
            match ctx {
                FolderContextAction::MarkAllSeen(fid) => {
                    self.mark_folder_all_seen_with_feedback(ui, fid);
                }
                FolderContextAction::CreateSubfolder(parent) => {
                    self.pending_create_folder = Some(CreateFolderState {
                        account_id: parent.account_id,
                        parent_path: Some(parent.path.clone()),
                        delimiter: parent.delimiter.unwrap_or('/'),
                        name: String::new(),
                        focus_requested: false,
                    });
                    ui.open_dialog(CREATE_FOLDER_DIALOG);
                }
                FolderContextAction::Rename(f) => {
                    let delim = f.delimiter.unwrap_or('/');
                    let (prefix, leaf) = match f.path.rsplit_once(delim) {
                        Some((p, l)) => (Some(format!("{p}{delim}")), l.to_owned()),
                        None => (None, f.path.clone()),
                    };
                    self.pending_rename_folder = Some(RenameFolderState {
                        folder_id: f.id,
                        account_id: f.account_id,
                        old_path: f.path,
                        parent_prefix: prefix,
                        new_leaf_name: leaf,
                        focus_requested: false,
                    });
                    ui.open_dialog(RENAME_FOLDER_DIALOG);
                }
                FolderContextAction::Delete(f) => {
                    self.pending_delete_folder = Some(DeleteFolderState {
                        folder_id: f.id,
                        account_id: f.account_id,
                        display_name: f.display_name().to_owned(),
                        path: f.path,
                    });
                    ui.open_dialog(DELETE_FOLDER_DIALOG);
                }
            }
        }
        if let Some(id) = sync_account {
            if self.demo_mode {
                if let Some(msg) = self.fetch_now() {
                    ui.toast(msg);
                }
            } else {
                self.ensure_sync_engine();
                if let Some(engine) = &self.sync_engine {
                    engine.sync_now(Some(id));
                }
            }
        }
        if reset_vault {
            self.pending_reset_vault = true;
            ui.open_dialog(RESET_VAULT_DIALOG);
        }
        if let Some(acc) = edit_note_account {
            self.open_edit_account_note(ui, &acc);
        }
        if let Some(acc) = reauth_account {
            self.open_reauth_for_account(ui, acc);
        }
        if let Some(target) = ask_delete {
            self.pending_delete_account = Some(target);
            ui.open_dialog(DELETE_ACCOUNT_DIALOG);
        }
        if open_wizard {
            self.wizard.open(ui);
        }
    }

    pub(super) fn open_reauth_for_account(&mut self, ui: &mut Ui<'_>, acc: Account) {
        let (cid, csec) = match self.vault.get(acc.id) {
            Some(Credential::OAuth2 {
                client_id,
                client_secret,
                ..
            }) => (Some(client_id.clone()), client_secret.clone()),
            _ => (None, None),
        };
        self.reauth_dialog.open(ui, acc, cid, csec);
    }

    pub(crate) fn open_edit_account_note(&mut self, ui: &mut Ui<'_>, account: &Account) {
        let current = account.normalized_note().unwrap_or("").to_owned();
        self.pending_edit_note = Some(EditAccountNoteState {
            account_id: account.id,
            email: account.email.clone(),
            had_note: !current.is_empty(),
            note: current,
            focus_requested: false,
        });
        ui.open_dialog(EDIT_ACCOUNT_NOTE_DIALOG);
    }

    pub(super) fn edit_account_note_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(mut state) = self.pending_edit_note.take() else {
            return;
        };
        let mut save = false;
        let mut clear_note = false;
        let mut close_now = false;

        ui.dialog(EDIT_ACCOUNT_NOTE_DIALOG)
            .title("修改账户备注")
            .children(|ui| {
                let t = ui.theme();
                ui.column().w(400).gap(12).children(|ui| {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(8)
                        .items_center()
                        .bg(t.muted)
                        .rounded_md()
                        .children(|ui| {
                            ui.icon(IconName::Mail).text_color(t.accent);
                            ui.text(&state.email).font_semibold().truncate();
                        });
                    ui.field("备注").children(|ui| {
                        let resp = ui
                            .text_input(&mut state.note)
                            .placeholder("例如：工作邮箱、个人主号（留空则清除备注）")
                            .w_fill()
                            .response();
                        if !state.focus_requested {
                            state.focus_requested = true;
                            ui.focus(&resp);
                        }
                        if resp.submitted() {
                            save = true;
                        }
                    });
                    ui.text("备注仅在本地界面展示，不会影响发信时的发件人名称。")
                        .text_sm()
                        .muted();
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if state.had_note && ui.button("清除备注").ghost().clicked() {
                            clear_note = true;
                        }
                        ui.spacer();
                        if ui.button("取消").ghost().clicked() {
                            close_now = true;
                        }
                        if ui.button("保存").icon(IconName::Check).primary().clicked() {
                            save = true;
                        }
                    });
                });
            });

        if clear_note {
            state.note.clear();
            save = true;
        }
        if save {
            match self
                .store
                .update_account_note(state.account_id, &state.note)
            {
                Ok(cleaned) => {
                    self.refresh_accounts_and_folders();
                    if cleaned.is_empty() {
                        ui.toast("已清除账户备注").success();
                    } else {
                        ui.toast(format!("已更新账户备注为「{cleaned}」")).success();
                    }
                    ui.close_dialog(EDIT_ACCOUNT_NOTE_DIALOG);
                    return;
                }
                Err(err) => {
                    ui.toast(format!("保存账户备注失败：{err}")).danger();
                }
            }
        }
        if close_now {
            ui.close_dialog(EDIT_ACCOUNT_NOTE_DIALOG);
        } else if !ui.dialog_dismissed(EDIT_ACCOUNT_NOTE_DIALOG) {
            self.pending_edit_note = Some(state);
        }
    }

    pub(super) fn delete_account_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some((id, email)) = self.pending_delete_account.clone() else {
            return;
        };
        let confirmed = ui
            .alert_dialog(DELETE_ACCOUNT_DIALOG, format!("移除账户 {email}？"))
            .description("这将清除该账户在本地缓存的文件夹、邮件以及加密保存的凭据，不会删除邮件服务器上的邮件。")
            .cancel("取消")
            .confirm("移除账户")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_delete_account = None;
            match self.remove_account(id) {
                Ok(()) => {
                    ui.toast(format!("已移除账户 {email}"));
                }
                Err(error) => {
                    ui.toast(format!("移除账户失败：{error}")).danger();
                }
            }
        } else if ui.dialog_dismissed(DELETE_ACCOUNT_DIALOG) {
            self.pending_delete_account = None;
        }
    }

    pub(super) fn permanent_delete_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some((id, subject)) = self.pending_permanent_delete.clone() else {
            return;
        };
        let shown_subject = if subject.trim().is_empty() {
            "（无主题）".to_owned()
        } else {
            subject
        };
        let confirmed = ui
            .alert_dialog(PERMANENT_DELETE_DIALOG, "永久删除这封邮件？")
            .description(format!(
                "「{shown_subject}」将从本地与服务器彻底删除，无法撤销。"
            ))
            .cancel("取消")
            .confirm("永久删除")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_permanent_delete = None;
            self.delete_permanently(ui, id);
        } else if ui.dialog_dismissed(PERMANENT_DELETE_DIALOG) {
            self.pending_permanent_delete = None;
        }
    }

    pub(super) fn confirm_reset_vault_dialog(&mut self, ui: &mut Ui<'_>) {
        if !self.pending_reset_vault {
            return;
        }
        let confirmed = ui
            .alert_dialog(RESET_VAULT_DIALOG, "备份并重置凭据文件？")
            .description("原 vault.bin 会备份到数据目录并清空已保存的账户密码与 OAuth2 令牌，之后需要为各账户重新登录或授权。")
            .cancel("取消")
            .confirm("备份并重置")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_reset_vault = false;
            match self.backup_and_reset_vault() {
                Ok(()) => ui
                    .toast("已备份旧凭据并重置，请为账户重新输入密码或授权")
                    .success(),
                Err(err) => ui.toast(format!("重置凭据文件失败：{err:#}")).danger(),
            };
        } else if ui.dialog_dismissed(RESET_VAULT_DIALOG) {
            self.pending_reset_vault = false;
        }
    }

    pub(super) fn confirm_rebuild_storage_dialog(&mut self, ui: &mut Ui<'_>) {
        if !self.pending_rebuild_storage {
            return;
        }
        let confirmed = ui
            .alert_dialog(REBUILD_STORAGE_DIALOG, "备份旧文件并重建本地数据库？")
            .description("当前受损数据库文件会被备份并新建空白本地缓存，本地未同步草稿不会自动迁移，之后需重新添加或同步账户。")
            .cancel("取消")
            .confirm("确认重建")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_rebuild_storage = false;
            match self.backup_and_rebuild_storage() {
                Ok(()) => ui.toast("已备份旧数据库并新建本地库").success(),
                Err(err) => ui.toast(format!("重建数据库失败：{err:#}")).danger(),
            };
        } else if ui.dialog_dismissed(REBUILD_STORAGE_DIALOG) {
            self.pending_rebuild_storage = false;
        }
    }

    pub(super) fn confirm_discard_draft_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some((id, subject)) = self.pending_discard_draft.clone() else {
            return;
        };
        let shown = if subject.trim().is_empty() {
            "（无主题草稿）".to_owned()
        } else {
            subject
        };
        let confirmed = ui
            .alert_dialog(DISCARD_DRAFT_DIALOG, "丢弃这封草稿？")
            .description(format!("「{shown}」将被立即删除且无法撤销。"))
            .cancel("取消")
            .confirm("丢弃草稿")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_discard_draft = None;
            let next = self.next_after_removal(id);
            if let Err(err) = self.store.delete_draft(id) {
                ui.toast(format!("丢弃草稿失败：{err:#}")).danger();
            } else {
                if self.selected == Some(id) {
                    self.finish_removal(next);
                } else {
                    self.refresh_folders_and_unread();
                    self.reload_list();
                }
                ui.toast("草稿已丢弃");
            }
        } else if ui.dialog_dismissed(DISCARD_DRAFT_DIALOG) {
            self.pending_discard_draft = None;
        }
    }

    pub(super) fn batch_permanent_delete_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(ids) = self.pending_batch_permanent_delete.clone() else {
            return;
        };
        let count = ids.len();
        let confirmed = ui
            .alert_dialog(
                BATCH_PERMANENT_DELETE_DIALOG,
                format!("永久删除选中的 {count} 封邮件？"),
            )
            .description("这些邮件将从本地与服务器彻底删除，无法撤销。")
            .cancel("取消")
            .confirm("永久删除")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_batch_permanent_delete = None;
            self.batch_delete_now(ui, &ids, true);
        } else if ui.dialog_dismissed(BATCH_PERMANENT_DELETE_DIALOG) {
            self.pending_batch_permanent_delete = None;
        }
    }

    pub(super) fn create_folder_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(mut state) = self.pending_create_folder.take() else {
            return;
        };
        let mut submit = false;
        let mut cancel = false;
        let reduced = self.reduced_motion;
        let title = if state.parent_path.is_some() {
            "新建子文件夹"
        } else {
            "新建文件夹"
        };

        ui.dialog(CREATE_FOLDER_DIALOG).title(title).children(|ui| {
            let t = ui.theme();
            ui.column().w(380).gap(12).children(|ui| {
                if let Some(parent) = &state.parent_path {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(6)
                        .gap(6)
                        .items_center()
                        .bg(t.muted)
                        .rounded_md()
                        .children(|ui| {
                            ui.icon(IconName::Folder).text_color(t.accent);
                            ui.text(format!("上级文件夹：{parent}"))
                                .text_sm()
                                .muted()
                                .truncate();
                        });
                }
                ui.field("文件夹名称").children(|ui| {
                    let resp = ui
                        .text_input(&mut state.name)
                        .placeholder("例如：项目通知、发票归档")
                        .w_fill()
                        .response();
                    if !state.focus_requested {
                        state.focus_requested = true;
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        submit = true;
                    }
                });
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.spacer();
                    if motion::animated_action(ui, "create-folder-cancel", false, reduced, |ui| {
                        ui.button("取消").ghost().response()
                    })
                    .clicked()
                    {
                        cancel = true;
                    }
                    if motion::animated_action(ui, "create-folder-confirm", false, reduced, |ui| {
                        ui.button("创建")
                            .icon(IconName::FolderPlus)
                            .primary()
                            .disabled(state.name.trim().is_empty())
                            .response()
                    })
                    .clicked()
                    {
                        submit = true;
                    }
                });
            });
        });

        if submit {
            let leaf = state.name.trim();
            if !leaf.is_empty() {
                let full_path = match &state.parent_path {
                    Some(parent) => format!("{parent}{}{leaf}", state.delimiter),
                    None => leaf.to_owned(),
                };
                match self.create_folder_action(
                    ui,
                    state.account_id,
                    full_path,
                    state.delimiter,
                    FolderRole::Other,
                ) {
                    Ok(()) => {
                        ui.close_dialog(CREATE_FOLDER_DIALOG);
                        return;
                    }
                    Err(err) => {
                        ui.toast(format!("创建文件夹失败：{err}")).danger();
                    }
                }
            }
        }
        if cancel {
            ui.close_dialog(CREATE_FOLDER_DIALOG);
        } else if !ui.dialog_dismissed(CREATE_FOLDER_DIALOG) {
            self.pending_create_folder = Some(state);
        }
    }

    pub(super) fn rename_folder_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(mut state) = self.pending_rename_folder.take() else {
            return;
        };
        let mut submit = false;
        let mut cancel = false;
        let reduced = self.reduced_motion;

        ui.dialog(RENAME_FOLDER_DIALOG)
            .title("重命名文件夹")
            .children(|ui| {
                ui.column().w(380).gap(12).children(|ui| {
                    ui.field("新名称").children(|ui| {
                        let resp = ui
                            .text_input(&mut state.new_leaf_name)
                            .placeholder("输入新的文件夹名称")
                            .w_fill()
                            .response();
                        if !state.focus_requested {
                            state.focus_requested = true;
                            ui.focus(&resp);
                        }
                        if resp.submitted() {
                            submit = true;
                        }
                    });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.spacer();
                        if motion::animated_action(
                            ui,
                            "rename-folder-cancel",
                            false,
                            reduced,
                            |ui| ui.button("取消").ghost().response(),
                        )
                        .clicked()
                        {
                            cancel = true;
                        }
                        if motion::animated_action(ui, "rename-folder-save", false, reduced, |ui| {
                            ui.button("保存")
                                .icon(IconName::Check)
                                .primary()
                                .disabled(state.new_leaf_name.trim().is_empty())
                                .response()
                        })
                        .clicked()
                        {
                            submit = true;
                        }
                    });
                });
            });

        if submit {
            let leaf = state.new_leaf_name.trim();
            if !leaf.is_empty() {
                let next_path = match &state.parent_prefix {
                    Some(prefix) => format!("{prefix}{leaf}"),
                    None => leaf.to_owned(),
                };
                match self.rename_folder_action(
                    ui,
                    state.folder_id,
                    state.account_id,
                    &state.old_path,
                    &next_path,
                ) {
                    Ok(()) => {
                        ui.close_dialog(RENAME_FOLDER_DIALOG);
                        return;
                    }
                    Err(err) => {
                        ui.toast(format!("重命名文件夹失败：{err}")).danger();
                    }
                }
            }
        }
        if cancel {
            ui.close_dialog(RENAME_FOLDER_DIALOG);
        } else if !ui.dialog_dismissed(RENAME_FOLDER_DIALOG) {
            self.pending_rename_folder = Some(state);
        }
    }

    pub(super) fn delete_folder_dialog(&mut self, ui: &mut Ui<'_>) {
        let Some(state) = self.pending_delete_folder.clone() else {
            return;
        };
        let confirmed = ui
            .alert_dialog(
                DELETE_FOLDER_DIALOG,
                format!("删除文件夹「{}」？", state.display_name),
            )
            .description(format!(
                "路径「{}」及其在本地缓存的邮件记录将被移除，并同步在邮件服务器上删除该文件夹，操作不可撤销。",
                state.path
            ))
            .cancel("取消")
            .confirm("删除文件夹")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_delete_folder = None;
            self.delete_folder_action(ui, state.folder_id, state.account_id);
        } else if ui.dialog_dismissed(DELETE_FOLDER_DIALOG) {
            self.pending_delete_folder = None;
        }
    }

    pub(super) fn any_main_dialog_open(&self, ui: &Ui<'_>) -> bool {
        ui.is_dialog_open(crate::settings::DIALOG_KEY)
            || ui.is_dialog_open(crate::wizard::DIALOG_KEY)
            || ui.is_dialog_open(crate::reauth::DIALOG_KEY)
            || ui.is_dialog_open(EDIT_ACCOUNT_NOTE_DIALOG)
            || ui.is_dialog_open(DELETE_ACCOUNT_DIALOG)
            || ui.is_dialog_open(PERMANENT_DELETE_DIALOG)
            || ui.is_dialog_open(BATCH_PERMANENT_DELETE_DIALOG)
            || ui.is_dialog_open(CREATE_FOLDER_DIALOG)
            || ui.is_dialog_open(RENAME_FOLDER_DIALOG)
            || ui.is_dialog_open(DELETE_FOLDER_DIALOG)
            || ui.is_dialog_open(RESET_VAULT_DIALOG)
            || ui.is_dialog_open(REBUILD_STORAGE_DIALOG)
            || ui.is_dialog_open(DISCARD_DRAFT_DIALOG)
            || ui.is_dialog_open(DANGEROUS_ATTACHMENT_DIALOG)
            || ui.is_dialog_open(CONFIRM_LINK_DIALOG)
    }
}

/// 计算侧栏账户下可见的文件夹树节点，支持按分隔符折叠自定义子文件夹。
pub(super) fn visible_folder_tree<'a>(
    folders: &[&'a Folder],
    collapsed: &HashSet<FolderId>,
) -> Vec<FolderTreeRow<'a>> {
    let path_to_idx: HashMap<&str, usize> = folders
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.as_str(), i))
        .collect();
    // 父文件夹：沿路径逐级向上找最近一个存在的文件夹（中间层缺失时挂到更上一级）。
    // 父路径总比自己短，不会成环。
    let parent_of = |f: &Folder| -> Option<usize> {
        if f.role != FolderRole::Other {
            return None;
        }
        let delim = f.delimiter?;
        let mut path = f.path.as_str();
        while let Some((parent, _)) = path.rsplit_once(delim) {
            if let Some(&i) = path_to_idx.get(parent) {
                return Some(i);
            }
            path = parent;
        }
        None
    };

    // 按传入顺序（角色、路径）建树，再先序遍历：子文件夹紧跟在父文件夹之后。
    // 不能直接用排序后的平铺列表：「工作 备份」会排进「工作」与「工作/项目A」之间，
    // INBOX 的子文件夹也会被排到系统文件夹后面。
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); folders.len()];
    let mut roots = Vec::new();
    for (i, f) in folders.iter().enumerate() {
        match parent_of(f) {
            Some(p) if p != i => children[p].push(i),
            _ => roots.push(i),
        }
    }

    struct Walk<'w, 'a> {
        folders: &'w [&'a Folder],
        children: &'w [Vec<usize>],
        collapsed: &'w HashSet<FolderId>,
        /// 从顶层到当前父文件夹，每一级“下面还有后续兄弟”的标记。
        open: Vec<bool>,
        out: Vec<FolderTreeRow<'a>>,
    }
    impl<'a> Walk<'_, 'a> {
        fn visit(&mut self, idx: usize, last: bool) {
            let f = self.folders[idx];
            let children = self.children;
            let kids = &children[idx];
            self.out.push(FolderTreeRow {
                folder: f,
                depth: self.open.len(),
                has_children: !kids.is_empty(),
                last,
                // 顶层那一级没有连线列，从第 1 级开始。
                rails: self.open.iter().skip(1).copied().collect(),
            });
            if kids.is_empty() || self.collapsed.contains(&f.id) {
                return;
            }
            self.open.push(!last);
            for (n, &child) in kids.iter().enumerate() {
                self.visit(child, n + 1 == kids.len());
            }
            self.open.pop();
        }
    }

    let mut walk = Walk {
        folders,
        children: &children,
        collapsed,
        open: Vec::new(),
        out: Vec::with_capacity(folders.len()),
    };
    let count = roots.len();
    for (n, &root) in roots.iter().enumerate() {
        walk.visit(root, n + 1 == count);
    }
    walk.out
}

/// 文件夹右键菜单动作。
pub(super) enum FolderContextAction {
    MarkAllSeen(FolderId),
    CreateSubfolder(Folder),
    Rename(Folder),
    Delete(Folder),
}

/// 侧栏文件夹行一帧内的交互结果。
#[derive(Default)]
pub(super) struct FolderRowEvents {
    pub(super) toggled: bool,
    pub(super) dropped: Option<(DraggedMessages, FolderId)>,
    pub(super) context: Option<FolderContextAction>,
}

/// 侧栏文件夹树的一行：祖先竖线 + 接到父文件夹的拐角 + 文件夹项；展开的父文件夹从图标下方伸出竖线。
pub(super) fn folder_tree_row(
    ui: &mut Ui<'_>,
    node: &FolderTreeRow<'_>,
    current: &mut FolderId,
    chevron: Option<bool>,
    subdued: cpui::Theme,
) -> FolderRowEvents {
    let t = ui.theme();
    let line = t.border;
    // 竖线落在文件夹图标正中的下方（取整到像素，避免半像素发虚）。
    let icon = t.font_size + 2.0;
    let line_x = (SIDEBAR_ITEM_PAD + icon / 2.0 - 0.5).round();
    let mut events = FolderRowEvents::default();
    ui.row().w_fill().pl(FOLDER_ROW_PL).children(|ui| {
        for &through in &node.rails {
            ui.row().w(TREE_INDENT).self_stretch().children(|ui| {
                if through {
                    ui.row().ml(line_x).w(1).h_fill().bg(line).children(|_| {});
                }
            });
        }
        if node.depth > 0 {
            // ├ / └：竖线从行顶往下（最后一个子项只到行中线），横线从竖线接到本行文件夹的左缘。
            ui.stack().w(TREE_INDENT).self_stretch().children(|ui| {
                ui.column().w_fill().h_fill().children(|ui| {
                    ui.row().ml(line_x).w(1).h_fill().bg(line).children(|_| {});
                    if node.last {
                        ui.row().h_fill().children(|_| {});
                    }
                });
                ui.row().w_fill().h_fill().items_center().children(|ui| {
                    ui.row().ml(line_x).w_fill().h(1).bg(line).children(|_| {});
                });
            });
        }
        ui.stack().w_fill().children(|ui| {
            ui.column().w_fill().pb(1).children(|ui| {
                events = folder_item(ui, node.folder, current, chevron, subdued);
            });
            if chevron == Some(false) {
                // 展开的父文件夹：从图标下方一路画到行底，接上第一个子项的连线。
                ui.column().w_fill().h_fill().children(|ui| {
                    ui.row().h_fill().children(|_| {});
                    ui.column().w_fill().h_fill().pt(icon / 2.0).children(|ui| {
                        ui.row().ml(line_x).w(1).h_fill().bg(line).children(|_| {});
                    });
                });
            }
        });
    });
    events
}

/// 文件夹项：图标 + 名称 + 未读数 + 拖拽投放目标 + 右键管理菜单。
pub(super) fn folder_item(
    ui: &mut Ui<'_>,
    f: &Folder,
    current: &mut FolderId,
    chevron: Option<bool>,
    subdued: cpui::Theme,
) -> FolderRowEvents {
    let name = f.display_name();
    // 收件箱未读用高辨识度的强调色徽标；垃圾邮件 / 已删除的未读弱化对比度，不与收件箱争抢注意力。
    let pill = f.role == FolderRole::Inbox && f.unread > 0;
    let dim = matches!(f.role, FolderRole::Junk | FolderRole::Trash) && f.unread > 0;
    let theme = if dim { subdued } else { ui.theme() };
    let mut events = FolderRowEvents::default();
    let is_system = matches!(
        f.role,
        FolderRole::Inbox
            | FolderRole::Sent
            | FolderRole::Drafts
            | FolderRole::Trash
            | FolderRole::Junk
    );
    let was_drop_hovered = ui.local(("folder-drop-hov", f.id), || false);
    let accent = ui.theme().accent;
    let drop_ring_bg = accent.alpha(if ui.theme().is_dark() { 0.20 } else { 0.12 });

    let (_, container_resp) = ui.with_theme(theme, |ui| {
        ui.column()
            .w_fill()
            .rounded_md()
            .when(was_drop_hovered && f.selectable, |c| {
                c.bg(drop_ring_bg).border(1, accent)
            })
            .children_with_response(|ui| {
                let Some(collapsed) = chevron else {
                    if pill {
                        ui.stack().w_fill().items_center().children(|ui| {
                            ui.sidebar_item(current, f.id, name).icon(folder_icon(f));
                            ui.row()
                                .justify_self_end()
                                .pr(8)
                                .children(|ui| unread_pill(ui, f.unread));
                        });
                    } else {
                        ui.sidebar_item(current, f.id, name)
                            .icon(folder_icon(f))
                            .when(f.unread > 0, |item| item.badge(f.unread));
                    }
                    return;
                };
                // 有子文件夹：sidebar_item 只画图标与选中底色（无障碍名称照旧），名称、折叠箭头、
                // 未读数叠在上层一行，箭头紧跟名称；名称过长时先截断名称，箭头始终可见。
                let t = ui.theme();
                let text_x = SIDEBAR_ITEM_PAD * 2.0 + t.font_size + 2.0;
                ui.stack().w_fill().items_center().children(|ui| {
                    ui.sidebar_item(current, f.id, "")
                        .icon(folder_icon(f))
                        .aria_label(name);
                    ui.row()
                        .w_fill()
                        .pl(text_x)
                        .pr(8)
                        .gap(2)
                        .items_center()
                        .children(|ui| {
                            ui.text(name).text_color(t.foreground).truncate();
                            let (icon, tip) = if collapsed {
                                (IconName::ChevronRight, "展开子文件夹")
                            } else {
                                (IconName::ChevronDown, "收起子文件夹")
                            };
                            let mut tiny = t;
                            tiny.control_height_sm = TREE_CHEVRON_W;
                            events.toggled = ui.with_theme(tiny, |ui| {
                                ui.button(format!("{tip} {name}"))
                                    .icon(icon)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .tooltip(tip)
                                    .clicked()
                            });
                            ui.spacer();
                            if pill {
                                unread_pill(ui, f.unread);
                            } else if f.unread > 0 {
                                ui.text(f.unread).text_sm().muted();
                            }
                        });
                });
            })
    });

    // 支持把列表中的单封/多封邮件拖放到该文件夹。
    let mut hovered_now = false;
    if f.selectable {
        let mut target = ui.drop_target::<DraggedMessages>(&container_resp);
        hovered_now = target.hovered();
        if let Some(dragged) = target.drop()
            && dragged.account_id == f.account_id
            && dragged.from_folder != f.id
        {
            events.dropped = Some((dragged, f.id));
        }
    }
    ui.local_mut(("folder-drop-hov", f.id), || false, |v| *v = hovered_now);

    ui.context_menu(&container_resp).children(|ui| {
        if f.unread > 0 && ui.menu_item("全部标为已读").icon(IconName::Check).clicked() {
            events.context = Some(FolderContextAction::MarkAllSeen(f.id));
        }
        if ui
            .menu_item("新建子文件夹…")
            .icon(IconName::FolderPlus)
            .clicked()
        {
            events.context = Some(FolderContextAction::CreateSubfolder(f.clone()));
        }
        if !is_system {
            ui.menu_separator();
            if ui.menu_item("重命名…").icon(IconName::Edit).clicked() {
                events.context = Some(FolderContextAction::Rename(f.clone()));
            }
            if ui
                .menu_item("删除文件夹…")
                .icon(IconName::Trash)
                .danger()
                .clicked()
            {
                events.context = Some(FolderContextAction::Delete(f.clone()));
            }
        }
    });

    events
}

/// 收件箱未读数的强调色圆角徽标。
pub(super) fn unread_pill(ui: &mut Ui<'_>, unread: u32) {
    let t = ui.theme();
    let accent = t.accent;
    ui.row()
        .px(6)
        .py(1)
        .rounded_full()
        .bg(accent.alpha(if t.is_dark() { 0.26 } else { 0.14 }))
        .children(|ui| {
            ui.text(unread)
                .text_size(11)
                .font_semibold()
                .tabular_nums(true)
                .text_color(accent);
        });
}

/// 侧栏账户标题右侧的同步状态指示点（绿 = IDLE 在线，蓝 = 同步中，红 = 同步异常）。
///
/// 仅在状态切换时做 160ms 平滑色值过渡，稳态 0% CPU（不做持续呼吸闪烁）。
pub(super) fn account_status_dot(ui: &mut Ui<'_>, account_id: AccountId, state: &AccountSyncState) {
    let (target_ok, target_sync, target_err, tip) = match state {
        AccountSyncState::Idle => (0.0, 0.0, 0.0, String::new()),
        AccountSyncState::Listening => (1.0, 0.0, 0.0, "实时推送已连接（IMAP IDLE）".to_owned()),
        AccountSyncState::Syncing(msg) => (0.0, 1.0, 0.0, msg.clone()),
        AccountSyncState::AuthFailed(msg) => (0.0, 0.0, 1.0, format!("需要重新授权：{msg}")),
        AccountSyncState::Error(msg) => (0.0, 0.0, 1.0, format!("同步异常：{msg}")),
    };
    let ok = ui.animate_with(("sync-dot-ok", account_id), target_ok, motion::fast());
    let sync = ui.animate_with(("sync-dot-sync", account_id), target_sync, motion::fast());
    let err = ui.animate_with(("sync-dot-err", account_id), target_err, motion::fast());
    let alpha = (ok + sync + err).clamp(0.0, 1.0);
    if alpha < 0.01 {
        return;
    }

    let t = ui.theme();
    // 按当前权重在 success / accent / danger 间平滑混色。
    let color = Color {
        r: (t.success.r * ok + t.accent.r * sync + t.danger.r * err) / alpha,
        g: (t.success.g * ok + t.accent.g * sync + t.danger.g * err) / alpha,
        b: (t.success.b * ok + t.accent.b * sync + t.danger.b * err) / alpha,
        a: alpha,
    };

    let dot = ui.canvas(10, 10).aria_label(&tip).paint(|p| {
        p.rounded(Rect::new(1.5, 1.5, 7.0, 7.0), 3.5, color);
    });
    if !tip.is_empty() {
        ui.tooltip_with(&dot, tip);
    }
}

/// 侧栏账户分组标题上的操作。
pub(super) enum AccountMenu {
    ToggleCollapse,
    Sync,
    CreateFolder,
    CreateArchive,
    EditNote,
    Reauth,
    Remove,
}

/// 侧栏账户分组标题：折叠按钮 + 彩色首字母头像 + 备注/邮箱 + 账户级未读数 + 同步状态点 + “更多”菜单。
pub(super) fn account_header(
    ui: &mut Ui<'_>,
    account: &Account,
    state: Option<&AccountSyncState>,
    unread: u32,
    collapsed: bool,
    offer_create_archive: bool,
) -> Option<AccountMenu> {
    let mut action = None;
    let note = account.normalized_note();
    let t = ui.theme();
    ui.row()
        .w_fill()
        .items_center()
        .pl(TREE_ROW_PL)
        .pr(2)
        .pt(12)
        .pb(4)
        .gap(5)
        .children(|ui| {
            let mut tiny = t;
            tiny.control_height_sm = TREE_CHEVRON_W;
            let chev = if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            let chev_tip = if collapsed {
                "展开账户文件夹"
            } else {
                "收起账户文件夹"
            };
            if ui.with_theme(tiny, |ui| {
                ui.button(format!("{chev_tip} {}", account.email))
                    .icon(chev)
                    .small()
                    .ghost()
                    .icon_only()
                    .tooltip(chev_tip)
                    .clicked()
            }) {
                action = Some(AccountMenu::ToggleCollapse);
            }
            sender_avatar(ui, account.avatar_name(), &account.email, 22.0);
            let (_, title_resp) = ui.column().w_fill().gap(1).children_with_response(|ui| {
                if let Some(note) = note {
                    ui.text(note).text_sm().font_semibold().truncate();
                    ui.text(&account.email).text_size(11).muted().truncate();
                } else {
                    ui.text(&account.email)
                        .text_sm()
                        .font_semibold()
                        .muted()
                        .truncate();
                }
            });
            let title_tip = match note {
                Some(note) => format!("{note} · {}", account.email),
                None => account.email.clone(),
            };
            ui.tooltip(&title_resp, title_tip);
            if unread > 0 {
                ui.row()
                    .px(5)
                    .py(1)
                    .rounded_full()
                    .bg(t.accent.alpha(if t.is_dark() { 0.22 } else { 0.12 }))
                    .children(|ui| {
                        ui.text(unread)
                            .text_size(11)
                            .font_semibold()
                            .tabular_nums(true)
                            .text_color(t.accent);
                    });
            }
            if let Some(state) = state {
                account_status_dot(ui, account.id, state);
            }
            let trigger = ui
                .button(format!("账户操作 {}", account.email))
                .icon(IconName::More)
                .small()
                .ghost()
                .icon_only()
                .tooltip("账户操作")
                .response();
            ui.dropdown_menu(&trigger).children(|ui| {
                if ui.menu_item("立即收取").icon(IconName::Refresh).clicked() {
                    action = Some(AccountMenu::Sync);
                }
                if ui
                    .menu_item("新建文件夹…")
                    .icon(IconName::FolderPlus)
                    .clicked()
                {
                    action = Some(AccountMenu::CreateFolder);
                }
                if offer_create_archive
                    && ui
                        .menu_item("创建「归档」文件夹")
                        .icon(IconName::Archive)
                        .clicked()
                {
                    action = Some(AccountMenu::CreateArchive);
                }
                if ui.menu_item("修改备注…").icon(IconName::Edit).clicked() {
                    action = Some(AccountMenu::EditNote);
                }
                if ui
                    .menu_item("更新密码 / 重新授权…")
                    .icon(IconName::Shield)
                    .clicked()
                {
                    action = Some(AccountMenu::Reauth);
                }
                ui.menu_separator();
                if ui
                    .menu_item("移除账户…")
                    .icon(IconName::Trash)
                    .danger()
                    .clicked()
                {
                    action = Some(AccountMenu::Remove);
                }
            });
        });
    action
}

/// 侧栏底色：在背景上叠一层很淡的 muted，与右侧两栏区分开。
pub(super) fn sidebar_background(t: &cpui::Theme) -> Color {
    t.background
        .mix(t.muted, if t.is_dark() { 0.45 } else { 0.6 })
}

pub(super) fn folder_icon(folder: &Folder) -> IconName {
    match folder.role {
        FolderRole::Inbox => IconName::Inbox,
        FolderRole::Sent => IconName::Send,
        FolderRole::Drafts => IconName::Edit,
        FolderRole::Trash => IconName::Trash,
        FolderRole::Junk => IconName::Ban,
        FolderRole::Archive => IconName::Archive,
        FolderRole::Flagged => IconName::Star,
        FolderRole::Other => IconName::Folder,
    }
}
