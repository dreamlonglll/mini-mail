use super::*;

impl MailApp {
    /// 打开（或带到前台）主窗口。
    pub(super) fn open_main(app: &mut AppControl<'_>) {
        app.open_window(Window::MAIN, main_options());
    }

    pub(super) fn any_syncing(&self) -> bool {
        !self.demo_mode
            && self
                .account_states
                .values()
                .any(|s| matches!(s, AccountSyncState::Syncing(_)))
    }

    pub(super) fn notifications_muted(&self) -> bool {
        self.mute_until.is_some_and(|until| Instant::now() < until)
    }

    /// 立即收取：演示模式下模拟一封新邮件并提醒；真实模式下触发全部账户 IMAP 增量同步。
    pub(super) fn fetch_now(&mut self) -> Option<String> {
        if self.demo_mode {
            self.incoming += 1;
            match demo::simulate_incoming(&mut self.store, self.incoming) {
                Ok(Some(id)) => {
                    self.refresh_snapshot();
                    self.reload_list();
                    self.notify_batch(&[id]);
                    return Some("已收取（演示：模拟了一封新邮件）".into());
                }
                Ok(None) => return None,
                Err(error) => {
                    log::warn!("模拟收取失败：{error}");
                    return Some(format!("模拟收取失败：{error}"));
                }
            }
        }
        if self.accounts.is_empty() {
            return Some("请先添加邮箱账户".into());
        }
        self.ensure_sync_engine();
        if let Some(engine) = &self.sync_engine {
            engine.sync_now(None);
            return Some("正在同步全部账户…".into());
        }
        None
    }

    /// 从指定邮件的主题与已缓存正文中提取验证码（无网络请求）。
    pub(super) fn detect_otp_for_message(&self, message: &MessageSummary) -> Option<DetectedOtp> {
        let body = self.store.body(message.id).ok().flatten();
        let sender_name = message.from.as_ref().and_then(|a| a.name.as_deref());
        let sender_email = message.from.as_ref().map(|a| a.email.as_str());
        otp::extract_from_message_with_sender(
            &message.subject,
            body.as_ref().and_then(|b| b.text.as_deref()),
            body.as_ref().and_then(|b| b.html.as_deref()),
            sender_name,
            sender_email,
        )
    }

    /// 静默将指定邮件标为已读（供自定义通知弹窗按钮与“复制验证码后自动标为已读”共用）。
    pub(super) fn mark_message_seen_silent(&mut self, id: MessageId) {
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        if message.flags.seen {
            self.notify_popup.mark_message_read(id);
            return;
        }
        if self.demo_mode {
            if let Err(err) = self.store.set_seen(id, true) {
                log::warn!("静默标记已读失败：{err:#}");
                return;
            }
        } else {
            match self.store.queue_set_seen(id, true) {
                Ok(queued) => {
                    if queued && let Some(engine) = &self.sync_engine {
                        engine.flush_pending_ops(message.account_id);
                    }
                }
                Err(err) => {
                    log::warn!("本地静默标记已读失败，已取消远端回写：{err:#}");
                    return;
                }
            }
        }
        self.apply_seen_in_memory(id, message.folder_id, true);
    }

    pub(super) fn notify_batch(&mut self, ids: &[MessageId]) {
        if !self.settings.notifications_enabled
            || self.notifications_muted()
            || self.notify_suppressed_by_env
            || ids.is_empty()
        {
            return;
        }
        // 有其他应用全屏（看视频、玩游戏、放映演示）时不打扰：自定义弹窗与系统 Toast 都不发，
        // 新邮件照常入库，未读计数、托盘与任务栏角标照常更新。
        if (self.fullscreen_probe)() {
            log::info!(
                "检测到有应用处于全屏状态，跳过 {} 封新邮件的提醒",
                ids.len()
            );
            return;
        }

        if self.settings.custom_notifications {
            let mut notices = Vec::with_capacity(ids.len());
            for &id in ids {
                let Some(message) = self.message_by_id(id) else {
                    continue;
                };
                let otp = self.detect_otp_for_message(&message);
                let (sender, sender_email) = match &message.from {
                    Some(addr) => (addr.short().to_owned(), addr.email.clone()),
                    None => ("（无发件人）".to_owned(), String::new()),
                };
                notices.push(IncomingNotice {
                    message_id: id,
                    sender,
                    sender_email,
                    subject: message.subject.clone(),
                    preview: message.preview.clone(),
                    otp,
                    unread: !message.flags.seen,
                });
            }
            if !notices.is_empty() {
                self.notify_popup.push_batch(notices);
                if let Some(waker) = &self.waker {
                    waker.wake();
                }
            }
            // 开启自定义系统通知时抑制系统原生 Toast，避免右下角叠出双弹窗。
            return;
        }

        let Some(notifications) = &self.notifications else {
            return;
        };
        if ids.len() > 1 {
            let note = Notification::new("mini-mail").body(format!("收到 {} 封新邮件", ids.len()));
            if let Err(error) = notifications.send("batch-new-mail", note) {
                log::warn!("发送批量新邮件提醒失败：{error}");
            }
            return;
        }
        let id = ids[0];
        let Some(message) = self.message_by_id(id) else {
            return;
        };
        let from = message.from.as_ref().map_or("（无发件人）", |a| a.short());
        let otp = self.detect_otp_for_message(&message);
        let body = match (otp, message.preview.is_empty()) {
            (Some(otp), _) => format!("验证码：{}\n{}", otp.code, message.subject),
            (None, true) => message.subject.clone(),
            (None, false) => format!("{}\n{}", message.subject, message.preview),
        };
        if let Err(error) =
            notifications.send(format!("msg-{id}"), Notification::new(from).body(body))
        {
            log::warn!("发送新邮件提醒失败：{error}");
        }
    }

    /// 渲染自定义右下角通知弹窗，并分发复制验证码 / 标为已读 / 查看邮件动作。
    pub(super) fn render_notify_popup(&mut self, ui: &mut Ui<'_>) {
        self.apply_appearance(ui);
        let actions = self.notify_popup.show(ui, self.reduced_motion);
        for action in actions {
            match action {
                PopupAction::OpenMessage(msg_id) => {
                    if let Some(id) = msg_id
                        && let Some(folder) = self.message_by_id(id).map(|m| m.folder_id)
                    {
                        if !self.list.iter().any(|m| m.id == id) && self.folder != Some(folder) {
                            self.select_folder(folder);
                        }
                        self.select_message(id);
                        self.pending_scroll_to_selected = true;
                    }
                    self.pending_open_main = true;
                    if let Some(waker) = &self.waker {
                        waker.wake();
                    }
                }
                PopupAction::CopiedOtp { message_id, .. } => {
                    if self.settings.mark_read_on_copy_otp
                        && let Some(id) = message_id
                    {
                        self.mark_message_seen_silent(id);
                    }
                }
                PopupAction::MarkRead(id) => {
                    self.mark_message_seen_silent(id);
                }
                PopupAction::OpenCalendarEvent {
                    event_id,
                    occurrence_start,
                } => {
                    self.open_calendar_event(event_id, Some(occurrence_start));
                    self.pending_open_main = true;
                    if let Some(waker) = &self.waker {
                        waker.wake();
                    }
                }
                PopupAction::SnoozeReminder {
                    event_id,
                    occurrence_start,
                } => {
                    let snooze_until = chrono::Utc::now().timestamp() + 5 * 60;
                    let _ = self
                        .store
                        .snooze_reminder(event_id, occurrence_start, snooze_until);
                    if let Some(engine) = &self.calendar_engine {
                        engine.check_reminders_now();
                    }
                }
                PopupAction::OpenMeetingLink(url) => {
                    // 会议链接来自邮件邀请或订阅内容，和其他外部链接一样先在主窗口请用户确认。
                    self.pending_external_link = Some(url);
                    self.pending_open_main = true;
                    if let Some(waker) = &self.waker {
                        waker.wake();
                    }
                }
            }
        }
        self.sync_app_badge(ui);
    }

    /// 按收件箱未读总数格式化任务栏/Dock 角标文案；0 封未读返回 `None`。
    pub(super) fn badge_text_for_unread(unread: u32) -> Option<String> {
        if unread == 0 {
            None
        } else if unread > 99 {
            Some("99+".to_owned())
        } else {
            Some(unread.to_string())
        }
    }

    /// 同步主窗口标题栏中的未读计数文案。
    pub(super) fn sync_main_window_title(&self, ui: &mut Ui<'_>) {
        let unread = self.inbox_unread;
        let title = match (self.demo_mode, unread > 0) {
            (true, true) => format!("mini-mail（演示 · {unread} 封未读）"),
            (true, false) => "mini-mail（演示）".to_owned(),
            (false, true) => format!("mini-mail（{unread} 封未读）"),
            (false, false) => "mini-mail".to_owned(),
        };
        ui.set_title(title);
    }

    /// 将当前未读数同步到 `cpui` 应用级角标（任务栏 / Dock）。
    ///
    /// 任何活跃窗口（主窗、自定义通知弹窗、写信窗）均可驱动；当目标值与上一次下发给
    /// `cpui::Runner` 的 `applied_badge` 不一致时，先反转再写入以保证新窗口或刚恢复的旧窗口
    /// `Context.badge` 必定产生 `FrameOutput::badge` 变化事件。
    pub(super) fn sync_app_badge(&mut self, ui: &mut Ui<'_>) {
        let desired = Self::badge_text_for_unread(self.inbox_unread);
        if self.applied_badge == desired {
            return;
        }
        match &desired {
            Some(text) => {
                ui.clear_badge();
                ui.set_badge(text);
            }
            None => {
                // 新窗口的 `Context.badge` 初始为 `None`，直接 `clear_badge()` 不会置脏位；
                // 同帧内先写占位符再清空，既不会闪烁，也能让 `Runner` 收到 `Some(None)` 清除旧角标。
                ui.set_badge(" ");
                ui.clear_badge();
            }
        }
        self.applied_badge = desired;
    }

    pub(super) fn refresh_tray(&mut self) {
        let muted = self.notifications_muted();
        let state = (self.inbox_unread, self.autostart_cached, muted);
        #[cfg(test)]
        {
            self.test_last_tray_state = Some(state);
        }
        let Some(tray) = &self.tray else {
            return;
        };
        if self.tray_state == Some(state) {
            return;
        }
        self.tray_state = Some(state);
        let (unread, autostart, muted) = state;
        tray.set_icon(&icon::app_icon(32, unread > 0));
        tray.set_tooltip(&if unread > 0 {
            format!("mini-mail · {unread} 封未读")
        } else {
            "mini-mail".to_owned()
        });
        let mute_item = if muted {
            TrayItem::new("unmute", "恢复新邮件提醒")
        } else {
            TrayItem::new("mute-1h", "暂停提醒（1 小时）")
        };
        tray.set_menu(
            &TrayMenu::new()
                .item(TrayItem::new("open", "打开 mini-mail"))
                .item(TrayItem::new("fetch", "立即收取"))
                .item(mute_item)
                .separator()
                .item(TrayItem::new("autostart", "开机自启").checked(autostart))
                .separator()
                .item(TrayItem::new("quit", "退出")),
        );
    }

    /// 按设置同步内嵌本机 Streamable HTTP MCP 服务的启停与监听端口。
    pub(super) fn sync_mcp_server(&mut self) {
        if self.demo_mode || self.storage_error.is_some() || !self.settings.mcp.enabled {
            self.mcp_server = None;
            self.mcp_events_rx = None;
            self.mcp_status = McpServerStatus::Stopped;
            return;
        }
        if self.settings.mcp.auth_token.trim().is_empty() {
            self.settings.mcp.auth_token = generate_mcp_token();
            let _ = self.store.save_settings(&self.settings);
        }
        let target_port = self.settings.mcp.port;
        if self
            .mcp_server
            .as_ref()
            .is_some_and(|h| h.port() == target_port)
        {
            self.mcp_status = McpServerStatus::Running { port: target_port };
            return;
        }
        // 先释放旧端口再绑定新端口。
        self.mcp_server = None;
        self.mcp_events_rx = None;
        let (tx, rx) = mpsc::channel::<McpEvent>();
        let waker = self.waker.clone();
        let db_path = self.data_dir.join("mail.db");
        match McpHttpHandle::start(
            db_path,
            target_port,
            Arc::new(move |ev| {
                let _ = tx.send(ev);
                if let Some(w) = &waker {
                    w.wake();
                }
            }),
        ) {
            Ok(handle) => {
                self.mcp_server = Some(handle);
                self.mcp_events_rx = Some(rx);
                self.mcp_status = McpServerStatus::Running { port: target_port };
            }
            Err(err) => {
                let msg = format!("{err:#}");
                log::warn!("启动本地 MCP 服务失败：{msg}");
                self.mcp_status = McpServerStatus::Error(msg);
            }
        }
    }

    /// 消费本地 MCP 服务产出的草稿创建 / 状态更新事件，实时刷新界面并触发 IMAP 回写。
    pub(super) fn drain_mcp_events(&mut self) {
        let events: Vec<McpEvent> = match &self.mcp_events_rx {
            Some(rx) => rx.try_iter().collect(),
            None => return,
        };
        if events.is_empty() {
            return;
        }
        let mut need_refresh = false;
        let mut flush_accounts = HashSet::new();
        for ev in events {
            match ev {
                McpEvent::DraftCreated { subject, .. } => {
                    need_refresh = true;
                    let title = if subject.trim().is_empty() {
                        "（无主题）".to_owned()
                    } else {
                        subject
                    };
                    self.push_main_toast(
                        format!("MCP 已创建草稿「{title}」，请在草稿箱核对后手动发送"),
                        true,
                    );
                }
                McpEvent::FlagsUpdated { account_id } => {
                    need_refresh = true;
                    flush_accounts.insert(account_id);
                }
                McpEvent::CalendarUpdated { calendar_id } => {
                    self.refresh_calendars_snapshot();
                    if let Some(engine) = &self.calendar_engine {
                        engine.flush_pending(calendar_id);
                        engine.check_reminders_now();
                    }
                    self.push_main_toast("MCP 已新增一条日程", true);
                }
            }
        }
        if need_refresh {
            self.refresh_folders_and_unread();
            self.reload_list();
        }
        if let Some(engine) = &self.sync_engine {
            for acc_id in flush_accounts {
                engine.flush_pending_ops(acc_id);
            }
        }
    }

    pub(super) fn handle_settings_action(&mut self, ui: &mut Ui<'_>, action: SettingsAction) {
        match action {
            SettingsAction::None => {}
            SettingsAction::UpdateSettings(next) => {
                let poll_changed = next.poll_interval_mins != self.settings.poll_interval_mins;
                let plain_changed = next.default_plain_text != self.settings.default_plain_text;
                let theme_changed = next.theme != self.settings.theme;
                let prerelease_changed =
                    next.include_prerelease_updates != self.settings.include_prerelease_updates;
                let mirror_changed = next.update_download_url != self.settings.update_download_url;
                let mcp_changed = next.mcp != self.settings.mcp;
                self.settings = next.clone();
                if !self.settings.notifications_enabled || !self.settings.custom_notifications {
                    self.notify_popup.clear();
                }
                self.reduced_motion = effective_reduced_motion(self.settings.motion);
                if plain_changed {
                    self.prefer_plain_text = self.settings.default_plain_text;
                }
                if theme_changed {
                    ui.set_appearance(theme_to_appearance(self.settings.theme));
                    self.applied_theme = Some(self.settings.theme);
                }
                if mirror_changed {
                    self.updater
                        .set_download_template(self.settings.update_download_url.clone());
                }
                if let Err(err) = self.store.save_settings(&self.settings) {
                    ui.toast(format!("保存设置失败：{err}")).danger();
                    return;
                }
                if mirror_changed {
                    ui.toast("已保存更新包下载源设置").success();
                }
                if prerelease_changed {
                    let include_pre = resolve_include_prerelease(
                        self.settings.include_prerelease_updates,
                        env!("CARGO_PKG_VERSION"),
                    );
                    if should_recheck_on_prerelease_toggle(
                        include_pre,
                        &self.updater.manual_state(),
                    ) {
                        self.updater.check_manual(include_pre);
                    }
                    if !self.demo_mode {
                        self.updater.check_startup(include_pre);
                    }
                }
                if poll_changed && !self.demo_mode && self.sync_engine.is_some() {
                    self.sync_engine = None;
                    self.ensure_sync_engine();
                }
                if mcp_changed {
                    self.sync_mcp_server();
                }
            }
            SettingsAction::SetAutostart(enable) => match platform::set_autostart(enable) {
                Ok(()) => {
                    self.autostart_cached = enable;
                    self.tray_state = None;
                    self.refresh_tray();
                    ui.toast(if enable {
                        "已开启开机自启（后台托盘运行）"
                    } else {
                        "已关闭开机自启"
                    })
                    .success();
                }
                Err(err) => {
                    ui.toast(format!("修改开机自启失败：{err}")).danger();
                }
            },
            SettingsAction::UntrustSender(email) => {
                if let Err(err) = self.store.set_sender_trusted(&email, false) {
                    ui.toast(format!("取消信任失败：{err}")).danger();
                } else {
                    self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
                    self.body = None;
                    self.body_rect = None;
                    ui.toast(format!("已取消信任 {email}"));
                }
            }
            SettingsAction::SaveAccountSettings {
                account,
                server_changed,
            } => {
                if let Err(err) = self.store.update_account(&account) {
                    ui.toast(format!("保存账户信息失败：{err}")).danger();
                } else {
                    self.refresh_snapshot();
                    if server_changed && !self.demo_mode {
                        self.ensure_sync_engine();
                        if let Some(engine) = &self.sync_engine {
                            engine.reload_accounts();
                            engine.reconnect_account(account.id);
                        }
                        ui.toast("已保存账户与服务器设置，正在重新连接…").success();
                    } else {
                        ui.toast("已保存账户备注、发件人名称与签名").success();
                    }
                }
            }
            SettingsAction::CheckUpdate => {
                let include_pre = resolve_include_prerelease(
                    self.settings.include_prerelease_updates,
                    env!("CARGO_PKG_VERSION"),
                );
                self.updater.check_manual(include_pre);
            }
            SettingsAction::UnignoreUpdateVersion => {
                self.set_ignored_update_version(ui, None);
            }
            SettingsAction::StartUpdateDownload(release) => {
                self.updater.start_download(release);
            }
            SettingsAction::CancelUpdateDownload => {
                self.updater.cancel_download();
            }
            SettingsAction::InstallReadyUpdate(version) => {
                self.install_ready_update(ui, &version);
            }
            SettingsAction::RevealDownloadedUpdate(version) => {
                if let Err(err) = self.updater.reveal_downloaded(&version) {
                    ui.toast(err).danger();
                }
            }
            SettingsAction::OpenUrl(url) => {
                self.open_app_url(ui, &url);
            }
            SettingsAction::ConnectServer => {
                ui.close_dialog(settings::DIALOG_KEY);
                self.set_workspace_mode(WorkspaceMode::Mail, true);
                self.wizard.open_relay(ui);
            }
            SettingsAction::RenameServer { server_id, name } => {
                match self.rename_mail_server(server_id, &name) {
                    Ok(name) => {
                        ui.toast(format!("服务器已改名为「{name}」")).success();
                    }
                    Err(err) => {
                        ui.toast(format!("服务器改名失败：{err}")).danger();
                    }
                }
            }
            SettingsAction::RepairServer(server_id) => {
                ui.close_dialog(settings::DIALOG_KEY);
                self.open_repair_wizard(ui, server_id);
            }
            SettingsAction::AddAccountsFromServer(server_id) => {
                ui.close_dialog(settings::DIALOG_KEY);
                self.open_add_from_server_wizard(ui, server_id);
            }
            SettingsAction::PushAccountsToServer {
                request,
                server_id,
                account_ids,
            } => {
                let job = relay_glue::RelayJob::Push {
                    request,
                    server_id,
                    account_ids,
                };
                if let Err(err) = self.start_relay_job(job) {
                    self.settings_dialog
                        .relay_push_finished(request, server_id, Err(err));
                }
            }
            SettingsAction::RemoveServer(server_id) => match self.remove_mail_server(server_id) {
                Ok(name) => {
                    ui.toast(format!("已移除邮件服务器「{name}」及其账户在本机的缓存"))
                        .success();
                }
                Err(err) => {
                    ui.toast(format!("移除邮件服务器失败：{err}")).danger();
                }
            },
            SettingsAction::RecheckServer(server_id) => {
                self.relay_server_info.remove(&server_id);
            }
        }
    }

    /// 计算当前应当在侧栏/顶栏展示的更新版本：优先正在下载或已就绪的更新，否则看启动自检结果是否满足播报条件。
    pub(super) fn announced_or_active_update(&self) -> Option<ReleaseInfo> {
        let current = env!("CARGO_PKG_VERSION");
        if let Some((release, stage)) = self.updater.active_release() {
            let active = stage.is_busy() || matches!(stage, UpdateStage::Ready { .. });
            if active && compare_versions(&release.version, current).is_gt() {
                return Some(release);
            }
        }
        let include_pre =
            resolve_include_prerelease(self.settings.include_prerelease_updates, current);
        let ignored = self.settings.ignored_update_version.as_deref();
        self.updater
            .startup_release()
            .filter(|rel| should_announce(rel, current, ignored, include_pre))
    }

    pub(super) fn open_update_dialog(&mut self, ui: &mut Ui<'_>, release: ReleaseInfo) {
        self.update_dialog_release = Some(release);
        ui.open_dialog(update_dialog::DIALOG_KEY);
    }

    pub(super) fn set_ignored_update_version(&mut self, ui: &mut Ui<'_>, version: Option<String>) {
        self.settings.ignored_update_version = version;
        if let Err(err) = self.store.save_settings(&self.settings) {
            ui.toast(format!("保存设置失败：{err}")).danger();
        }
    }

    pub(super) fn handle_update_dialog_action(
        &mut self,
        ui: &mut Ui<'_>,
        action: UpdateDialogAction,
    ) {
        match action {
            UpdateDialogAction::None => {}
            UpdateDialogAction::IgnoreVersion(version) => {
                self.set_ignored_update_version(ui, Some(version));
            }
            UpdateDialogAction::OpenUrl(url) => {
                self.open_app_url(ui, &url);
            }
            UpdateDialogAction::StartDownload(release) => {
                self.updater.start_download(release);
            }
            UpdateDialogAction::CancelDownload => {
                self.updater.cancel_download();
            }
            UpdateDialogAction::InstallReady(version) => {
                self.install_ready_update(ui, &version);
            }
            UpdateDialogAction::RevealDownloaded(version) => {
                if let Err(err) = self.updater.reveal_downloaded(&version) {
                    ui.toast(err).danger();
                }
            }
        }
    }

    pub(super) fn drain_updater_events(&mut self, ui: &mut Ui<'_>) {
        let events = self.updater.take_events();
        if events.is_empty() {
            return;
        }
        let dialog_visible =
            ui.is_dialog_open(update_dialog::DIALOG_KEY) || ui.is_dialog_open(settings::DIALOG_KEY);
        if dialog_visible {
            return;
        }
        for event in events {
            match event {
                UpdaterEvent::Ready(release) => {
                    self.update_dialog_release = Some(release.clone());
                    ui.toast(format!("新版本 {} 已下载就绪", release.version))
                        .key("app-update")
                        .description("已通过 SHA256 校验，点击查看并安装更新")
                        .action("查看更新", UpdateToastAction::OpenUpdate)
                        .success();
                }
                UpdaterEvent::Failed(release, err) => {
                    self.update_dialog_release = Some(release.clone());
                    ui.toast(format!("下载 {} 更新失败", release.version))
                        .key("app-update")
                        .description(err.describe())
                        .action("查看详情", UpdateToastAction::OpenUpdate)
                        .danger();
                }
            }
        }
    }

    pub(super) fn install_ready_update(&mut self, ui: &mut Ui<'_>, version: &str) {
        let Some((release, path, mode)) = self.updater.ready_info(version) else {
            return;
        };
        if !path.is_file() {
            let msg = format!("安装包不存在：{}", path.display());
            self.updater.mark_launch_failed(release, msg.clone());
            ui.toast(msg).danger();
            return;
        }
        match mode {
            InstallMode::WindowsSilent => {
                if self.compose.is_sending() {
                    ui.toast("邮件正在发送中，请等待发送完成后再重启更新")
                        .warning();
                    return;
                }
                if self.compose_open
                    && self.compose.is_dirty()
                    && self.compose.has_meaningful_content()
                    && let Err(err) = self.save_compose_draft_silently()
                {
                    ui.toast(format!("自动保存草稿失败，已取消重启更新：{err}"))
                        .danger();
                    return;
                }
                self.flush_pending_undo();
                self.sync_engine = None;
                let _ = self.store.save_settings(&self.settings);
                match spawn_windows_silent_installer(&path) {
                    Ok(()) => {
                        self.quit_requested = true;
                    }
                    Err(err) => {
                        self.updater.mark_launch_failed(release, err.clone());
                        ui.toast(format!("启动静默更新失败：{err}")).danger();
                    }
                }
            }
            InstallMode::WindowsInteractive
            | InstallMode::OpenInstaller
            | InstallMode::RevealPackage => {
                if let Err(err) = platform::open_verified_installer(&path) {
                    self.updater.mark_launch_failed(release, err.clone());
                    ui.toast(err).danger();
                }
            }
        }
    }

    /// 渲染更新提示按钮（发现新版 / 下载中 / 已就绪），供侧栏底部与欢迎页顶栏共用。
    pub(super) fn update_badge_button(&mut self, ui: &mut Ui<'_>) -> Option<ReleaseInfo> {
        let release = self.announced_or_active_update()?;
        let stage = self.updater.stage_for(&release.version);
        let ready = matches!(stage, UpdateStage::Ready { .. });
        let tip = match &stage {
            UpdateStage::FetchingChecksum => format!("正在更新 {}", release.version),
            UpdateStage::Downloading { .. } => {
                format!("下载更新 {} · {}%", release.version, stage.percent())
            }
            UpdateStage::Verifying => format!("校验更新 {}…", release.version),
            UpdateStage::Ready { .. } => format!("新版本 {} 已就绪", release.version),
            UpdateStage::Idle | UpdateStage::Failed(_) => format!("发现新版本 {}", release.version),
        };
        let mut btn_theme = ui.theme();
        btn_theme.foreground = if ready {
            btn_theme.success
        } else {
            btn_theme.accent
        };
        let clicked = ui.with_theme(btn_theme, |ui| {
            ui.button(format!("更新 {}", release.version))
                .icon(if ready {
                    IconName::Rocket
                } else {
                    IconName::Download
                })
                .ghost()
                .icon_only()
                .tooltip(tip)
                .clicked()
        });
        clicked.then_some(release)
    }
}

/// 最终是否减弱动效：环境变量的强制值优先，其次才是设置里的动效偏好。
pub(super) fn effective_reduced_motion(pref: MotionPreference) -> bool {
    if let Some(forced) = platform::reduced_motion_override() {
        return forced;
    }
    match pref {
        MotionPreference::System => platform::prefers_reduced_motion(),
        MotionPreference::Standard => false,
        MotionPreference::Reduced => true,
    }
}

pub(super) fn theme_to_appearance(mode: ThemeMode) -> Appearance {
    match mode {
        ThemeMode::System => Appearance::System,
        ThemeMode::Light => Appearance::Light,
        ThemeMode::Dark => Appearance::Dark,
    }
}
