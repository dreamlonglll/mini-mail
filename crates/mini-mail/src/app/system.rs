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

    pub(super) fn notify_batch(&self, ids: &[MessageId]) {
        if !self.settings.notifications_enabled || self.notifications_muted() || ids.is_empty() {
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
        let body = if message.preview.is_empty() {
            message.subject.clone()
        } else {
            format!("{}\n{}", message.subject, message.preview)
        };
        if let Err(error) =
            notifications.send(format!("msg-{id}"), Notification::new(from).body(body))
        {
            log::warn!("发送新邮件提醒失败：{error}");
        }
    }

    pub(super) fn refresh_tray(&mut self) {
        let Some(tray) = &self.tray else {
            return;
        };
        let muted = self.notifications_muted();
        let state = (self.inbox_unread, self.autostart_cached, muted);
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
                self.settings = next.clone();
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
            }
            SettingsAction::SetAutostart(enable) => match platform::set_autostart(enable) {
                Ok(()) => {
                    self.autostart_cached = enable;
                    self.tray_state = None;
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
                if let Err(err) = platform::open_url(&url) {
                    ui.toast(err).danger();
                }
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
                if let Err(err) = platform::open_url(&url) {
                    ui.toast(err).danger();
                }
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
            UpdateStage::FetchingChecksum => {
                format!("发现新版本 {}（正在获取校验值…）", release.version)
            }
            UpdateStage::Downloading { .. } => {
                format!("正在下载更新 {}（{}%）", release.version, stage.percent())
            }
            UpdateStage::Verifying => format!("正在校验更新 {}…", release.version),
            UpdateStage::Ready { .. } => format!("新版本 {} 已就绪，点击安装", release.version),
            UpdateStage::Idle | UpdateStage::Failed(_) => {
                format!("发现新版本 {}，点击查看更新说明", release.version)
            }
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

pub(super) fn effective_reduced_motion(pref: MotionPreference) -> bool {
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
