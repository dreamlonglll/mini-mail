//! 日历模块与应用主状态（`MailApp`）之间的胶水层：
//! - 工作区切换（邮件 / 日历）与键盘快捷键（零动效瞬切）；
//! - 后台 `CalendarEngine` 生命周期、同步状态刷新与托盘常驻日程提醒通知；
//! - 日历侧栏（展开态迷你月历 + 日历勾选列表 + 折叠态图标轨）；
//! - 邮件内 `.ics` 会议邀请的 RSVP 响应（本地入库 + SMTP iMIP `METHOD:REPLY` 发信）；
//! - 邮件一键转为日程、日程跳转回关联邮件、导入/导出 `.ics` 文件对话框。

use chrono::{Local, TimeZone, Timelike, Utc};
use cpui::{Color, CursorIcon, FileDialog, FileDialogOutcome, IconName, Rect, Ui};
use cpui_notify::Notification;
use mail_core::calendar::ics::{
    build_rsvp_reply_ics, parse_ics, serialize_calendar_ics, serialize_event_ics,
};
use mail_core::calendar::model::{
    CalendarEventId, CalendarInvite, CalendarKind, DueReminder, EventOccurrence, EventStatus,
    InviteMethod, ParticipationStatus,
};
use mail_core::calendar::sync::{CalendarEngine, CalendarEngineEvent, CalendarSyncState};
use mail_core::model::{Address, MessageId, MessageSummary};
use mail_core::smtp::{CalendarMimePart, OutgoingAttachment, OutgoingMessage};

use crate::calendar_ui::{
    ADD_CALENDAR_DIALOG, CalendarUiAction, CalendarViewMode, EVENT_EDITOR_DIALOG,
    EXPORT_ICS_DIALOG, EventEditorDraft, IMPORT_ICS_DIALOG, cpui_to_naive_date, default_export_dir,
    event_color, format_event_time_range, format_short_clock_range, naive_to_cpui_date,
    safe_ics_filename,
};
use crate::compose::spawn_send;
use crate::motion;

use super::*;

/// 主窗口工作区模式：邮件（默认）或日历。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum WorkspaceMode {
    #[default]
    Mail,
    Calendar,
}

impl WorkspaceMode {
    pub(super) fn index(self) -> usize {
        match self {
            WorkspaceMode::Mail => 0,
            WorkspaceMode::Calendar => 1,
        }
    }
}

/// 阅读区缓存的当前邮件会议邀请解析快照。
#[derive(Clone, Debug)]
pub(super) struct OpenedInviteSnapshot {
    pub invite: CalendarInvite,
    pub saved_event_id: Option<CalendarEventId>,
    pub saved_status: Option<ParticipationStatus>,
    /// 已应答后用户点了「更改回复」，重新展开三个应答按钮。
    pub rsvp_reopened: bool,
    pub conflicts: Vec<EventOccurrence>,
}

impl MailApp {
    /// 切换主窗口工作区模式（`instant = true` 时零动画，供键盘快捷键 `Ctrl+1` / `Ctrl+2` 使用）。
    pub(super) fn set_workspace_mode(&mut self, mode: WorkspaceMode, instant: bool) {
        if self.workspace_mode == mode {
            return;
        }
        self.workspace_mode = mode;
        self.workspace_snap_next = instant;
        if mode == WorkspaceMode::Calendar {
            self.refresh_calendars_snapshot();
            self.calendar_ui.ensure_occurrences_loaded(&self.store);
        }
    }

    /// 刷新内存中的日历列表快照并标记事件缓存失效。
    pub(super) fn refresh_calendars_snapshot(&mut self) {
        self.calendar_ui.calendars = self.store.list_calendars().unwrap_or_default();
        self.calendar_ui.bump_revision();
        // 同步刷新阅读区可能打开的会议邀请状态与冲突缓存。
        self.refresh_opened_invite_state();
    }

    /// 仅重新查当前打开邮件的会议邀请匹配状态与冲突（不重新解析邮件附件）。
    pub(super) fn refresh_opened_invite_state(&mut self) {
        let Some(cache) = &mut self.opened_cache else {
            return;
        };
        let Some(snap) = &mut cache.calendar_invite else {
            return;
        };
        let existing = self
            .store
            .find_calendar_event_by_uid(&snap.invite.event.uid)
            .ok()
            .flatten();
        snap.saved_event_id = existing.as_ref().map(|e| e.id);
        snap.saved_status = existing.as_ref().map(|e| e.my_status);
        snap.conflicts = self
            .store
            .find_conflicting_occurrences(
                snap.invite.event.start_ts,
                snap.invite.event.end_ts,
                Some(&snap.invite.event.uid),
            )
            .unwrap_or_default();
    }

    /// 展开或收起当前打开邮件会议邀请卡片的应答按钮。
    pub(super) fn set_invite_rsvp_reopened(&mut self, reopened: bool) {
        if let Some(snap) = self
            .opened_cache
            .as_mut()
            .and_then(|c| c.calendar_invite.as_mut())
        {
            snap.rsvp_reopened = reopened;
        }
    }

    /// 启动后台日历同步与提醒引擎（真实模式下开启，演示模式不连网）。
    pub(super) fn ensure_calendar_engine(&mut self) {
        if self.demo_mode || self.storage_error.is_some() || self.calendar_engine.is_some() {
            return;
        }
        let Some(waker) = self.waker.clone() else {
            return;
        };
        match CalendarEngine::start(
            self.data_dir.clone(),
            Arc::new(move || {
                waker.wake();
            }),
        ) {
            Ok(engine) => {
                engine.check_reminders_now();
                engine.sync_now(None);
                self.calendar_engine = Some(engine);
            }
            Err(err) => {
                log::warn!("启动后台日历引擎失败：{err:#}");
            }
        }
    }

    /// 消费后台日历同步与准点提醒事件。
    pub(super) fn drain_calendar_events(&mut self) {
        let events = match &self.calendar_engine {
            Some(engine) => engine.drain_events(),
            None => return,
        };
        if events.is_empty() {
            return;
        }
        let mut need_refresh = false;
        for ev in events {
            match ev {
                CalendarEngineEvent::SyncState { calendar_id, state } => {
                    self.calendar_ui.sync_states.insert(calendar_id, state);
                }
                CalendarEngineEvent::CalendarsUpdated => {
                    need_refresh = true;
                }
                CalendarEngineEvent::EventsUpdated { .. } => {
                    need_refresh = true;
                }
                CalendarEngineEvent::ReminderDue(reminder) => {
                    self.notify_calendar_reminder(&reminder);
                }
                CalendarEngineEvent::SyncNotice { message, .. } => {
                    self.push_main_toast(message, false);
                }
            }
        }
        if need_refresh {
            self.refresh_calendars_snapshot();
        }
    }

    /// 推送到点的日程提醒（优先走右下角自定义通知弹窗，否则回退系统原生通知）。
    pub(super) fn notify_calendar_reminder(&mut self, reminder: &DueReminder) {
        if !self.settings.notifications_enabled
            || self.notifications_muted()
            || self.notify_suppressed_by_env
        {
            return;
        }
        if (self.fullscreen_probe)() {
            log::info!(
                "检测到全屏应用，跳过日程「{}」的桌面弹窗提醒",
                reminder.title
            );
            return;
        }
        let clock = format_short_clock_range(
            reminder.occurrence_start,
            reminder.occurrence_end,
            reminder.all_day,
        );
        let time_hint = if reminder.reminder_mins == 0 {
            format!("现在开始 · {clock}")
        } else {
            format!("{} 分钟后开始 · {clock}", reminder.reminder_mins)
        };

        if self.settings.custom_notifications {
            self.notify_popup.push_reminder(reminder, time_hint);
            if let Some(waker) = &self.waker {
                waker.wake();
            }
            return;
        }

        if let Some(notifications) = &self.notifications {
            let mut body = time_hint;
            if !reminder.location.trim().is_empty() {
                body.push('\n');
                body.push_str(reminder.location.trim());
            }
            let key = format!("cal-{}-{}", reminder.event_id, reminder.occurrence_start);
            let note = Notification::new(&reminder.title).body(body);
            if let Err(err) = notifications.send(key, note) {
                log::warn!("发送日程系统通知失败：{err}");
            }
        }
    }

    pub(super) fn any_calendar_syncing(&self) -> bool {
        !self.demo_mode
            && self
                .calendar_ui
                .sync_states
                .values()
                .any(|s| matches!(s, CalendarSyncState::Syncing))
    }

    /// 打开日历工作区并定位到指定日程。
    pub(super) fn open_calendar_event(
        &mut self,
        event_id: CalendarEventId,
        occurrence_start: Option<i64>,
    ) {
        self.set_workspace_mode(WorkspaceMode::Calendar, false);
        if let Some(ts) = occurrence_start.or_else(|| {
            self.store
                .calendar_event(event_id)
                .ok()
                .flatten()
                .map(|e| e.start_ts)
        }) && let Some(dt) = Utc.timestamp_opt(ts, 0).single()
        {
            let day = dt.with_timezone(&Local).date_naive();
            self.calendar_ui.anchor_date = day;
            self.calendar_ui.selected_date = day;
        }
        self.calendar_ui.selected_event_id = Some(event_id);
        self.calendar_ui.selected_event_detail = self.store.calendar_event(event_id).ok().flatten();
        self.calendar_ui.bump_revision();
    }

    /// 从日程跳转回关联的原始邮件。
    pub(super) fn jump_to_message_from_calendar(&mut self, message_id: MessageId) {
        self.set_workspace_mode(WorkspaceMode::Mail, false);
        if let Some(msg) = self.store.message(message_id).ok().flatten() {
            if self.folder != Some(msg.folder_id) {
                self.select_folder(msg.folder_id);
            }
            self.select_message(msg.id);
            self.pending_scroll_to_selected = true;
        }
    }

    /// 展开态侧栏顶部紧凑的「邮件 / 日历」分段模式切换器（240ms `EASE_IN_OUT` 滑块胶囊，原生按钮完整支持键盘与 UIA）。
    pub(super) fn render_workspace_mode_switcher_expanded(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let dark = t.is_dark();
        let inset = 2.0f32;
        let pill_h = 26.0f32;
        let track_bg = sidebar_background(&t).mix(t.foreground, if dark { 0.08 } else { 0.05 });
        let pill_bg = if dark {
            t.surface.mix(t.accent, 0.22)
        } else {
            t.surface
        };
        let pill_border = t.accent.alpha(if dark { 0.34 } else { 0.20 });

        let prev_slots = ui.local("ws-seg-slots", || [(0.0f32, 0.0f32); 2]);
        let slots_ready = prev_slots.iter().all(|&(_, w)| w > 0.0);
        let cur_idx = self.workspace_mode.index();
        let (tx, tw) = prev_slots[cur_idx];
        let snap_pill = self.reduced_motion || self.workspace_snap_next;

        let mut next_mode = self.workspace_mode;
        let mut rects = [Rect::default(); 2];

        let mut btn_th = t;
        btn_th.control_height_sm = pill_h;
        btn_th.font_size_sm = 12.0;

        ui.with_theme(btn_th, |ui| {
            ui.row().w_fill().px(10).pb(6).children(|ui| {
                ui.stack()
                    .w_fill()
                    .p(inset)
                    .rounded(8)
                    .bg(track_bg)
                    .border(1, t.border.alpha(0.75))
                    .children(|ui| {
                        ui.key("ws-mode-pill-layer", |ui| {
                            if slots_ready {
                                let (gx, gw) = motion::glide_span(
                                    ui,
                                    "ws-mode-pill",
                                    (self.workspace_mode, tx, tw),
                                    self.workspace_mode,
                                    tx,
                                    tw,
                                    motion::glide(),
                                    snap_pill,
                                );
                                ui.row()
                                    .absolute()
                                    .left(gx + inset)
                                    .top(inset)
                                    .w(gw)
                                    .h(pill_h)
                                    .rounded(6)
                                    .bg(pill_bg)
                                    .border(1, pill_border)
                                    .children(|_| {});
                            }
                        });

                        ui.key("ws-mode-btns", |ui| {
                            ui.row().w_fill().gap(2).items_center().children(|ui| {
                                for (mode, label, icon, tip) in [
                                    (
                                        WorkspaceMode::Mail,
                                        "邮件",
                                        IconName::Mail,
                                        "切换到邮件 (Ctrl+1)",
                                    ),
                                    (
                                        WorkspaceMode::Calendar,
                                        "日历",
                                        IconName::Calendar,
                                        "切换到日历 (Ctrl+2)",
                                    ),
                                ] {
                                    let active = self.workspace_mode == mode;
                                    let resp = ui.row().fill().children(|ui| {
                                        if slots_ready {
                                            let mut item_th = ui.theme();
                                            item_th.foreground =
                                                if active { t.accent } else { t.muted_foreground };
                                            item_th.muted = if active {
                                                t.background.alpha(0.0)
                                            } else {
                                                t.foreground.alpha(if dark { 0.06 } else { 0.05 })
                                            };
                                            ui.with_theme(item_th, |ui| {
                                                ui.button(label)
                                                    .icon(icon)
                                                    .small()
                                                    .ghost()
                                                    .w_fill()
                                                    .tooltip(tip)
                                                    .response()
                                            })
                                        } else if active {
                                            let mut act_th = ui.theme();
                                            act_th.secondary = pill_bg;
                                            act_th.secondary_foreground = t.accent;
                                            ui.with_theme(act_th, |ui| {
                                                ui.button(label)
                                                    .icon(icon)
                                                    .small()
                                                    .w_fill()
                                                    .tooltip(tip)
                                                    .response()
                                            })
                                        } else {
                                            let mut item_th = ui.theme();
                                            item_th.foreground = t.muted_foreground;
                                            ui.with_theme(item_th, |ui| {
                                                ui.button(label)
                                                    .icon(icon)
                                                    .small()
                                                    .ghost()
                                                    .w_fill()
                                                    .tooltip(tip)
                                                    .response()
                                            })
                                        }
                                    });
                                    if resp.clicked() {
                                        next_mode = mode;
                                    }
                                    rects[mode.index()] = resp.rect();
                                }
                            });
                        });
                    });
            });
        });

        if rects.iter().all(|r| r.w > 0.0) {
            let origin_x = rects[0].x;
            let slots = [
                (rects[0].x - origin_x, rects[0].w),
                (rects[1].x - origin_x, rects[1].w),
            ];
            ui.local_mut("ws-seg-slots", || [(0.0f32, 0.0f32); 2], |v| *v = slots);
            if !slots_ready {
                ui.request_repaint();
            }
        }

        if next_mode != self.workspace_mode {
            self.set_workspace_mode(next_mode, false);
        }
    }

    /// 折叠态 56px 侧栏顶部的「邮件 / 日历」图标切换钮。
    pub(super) fn render_workspace_mode_switcher_rail(&mut self, ui: &mut Ui<'_>) {
        let mut next_mode = self.workspace_mode;
        ui.column()
            .w_fill()
            .gap(4)
            .pb(6)
            .items_center()
            .children(|ui| {
                for (mode, label, icon, tip) in [
                    (WorkspaceMode::Mail, "邮件", IconName::Mail, "邮件 (Ctrl+1)"),
                    (
                        WorkspaceMode::Calendar,
                        "日历",
                        IconName::Calendar,
                        "日历 (Ctrl+2)",
                    ),
                ] {
                    let active = self.workspace_mode == mode;
                    if motion::animated_action(
                        ui,
                        ("rail-ws-mode", mode.index()),
                        active,
                        self.reduced_motion,
                        |ui| {
                            ui.button(label)
                                .icon(icon)
                                .ghost()
                                .icon_only()
                                .tooltip(tip)
                                .response()
                        },
                    )
                    .clicked()
                    {
                        next_mode = mode;
                    }
                }
            });
        if next_mode != self.workspace_mode {
            self.set_workspace_mode(next_mode, false);
        }
    }

    /// 日历模式下的展开态侧栏内容：原生迷你月历 + 日历本勾选列表 + 底部导入/添加/设置栏。
    pub(super) fn sidebar_calendar_expanded_body_and_footer(
        &mut self,
        ui: &mut Ui<'_>,
        actions: &mut SidebarFrameActions,
    ) {
        let t = ui.theme();
        let mut cal_action = CalendarUiAction::None;
        let mut open_add_wizard = false;

        ui.scroll()
            .fill()
            .px(10)
            .pt(2)
            .pb(10)
            .gap(10)
            .children(|ui| {
                // 1. 内嵌 CPUI 原生迷你月历
                let mut picked = Some(naive_to_cpui_date(self.calendar_ui.selected_date));
                ui.row().w_fill().center().py(2).children(|ui| {
                    if ui.calendar(&mut picked).changed()
                        && let Some(d) = picked
                    {
                        let nd = cpui_to_naive_date(d);
                        self.calendar_ui.selected_date = nd;
                        self.calendar_ui.anchor_date = nd;
                        self.calendar_ui.nav_direction = 0;
                        self.calendar_ui.nav_instant = false;
                        self.calendar_ui.nav_epoch = self.calendar_ui.nav_epoch.wrapping_add(1);
                    }
                });

                ui.separator();

                // 2. 日历列表标题 + 快速新增按钮
                ui.row().w_fill().px(2).items_center().children(|ui| {
                    ui.text("我的日历").text_size(11).font_semibold().muted();
                    ui.spacer();
                    if ui
                        .button("添加日历")
                        .icon(IconName::Plus)
                        .small()
                        .ghost()
                        .icon_only()
                        .tooltip("添加本地日历、网络订阅或云端同步日历")
                        .clicked()
                    {
                        open_add_wizard = true;
                    }
                });

                // 3. 日历条目（彩色复选圆点 + 同步状态 + 右键菜单）
                let calendars = self.calendar_ui.calendars.clone();
                let sync_states = self.calendar_ui.sync_states.clone();
                for cal in &calendars {
                    let c = event_color(cal.color);
                    let sync_st = sync_states.get(&cal.id);
                    let mut vis = cal.visible;
                    ui.key(("cal-sb-row", cal.id), |ui| {
                        let (_, row_resp) = ui
                            .row()
                            .w_fill()
                            .px(6)
                            .py(5)
                            .gap(8)
                            .items_center()
                            .rounded(6)
                            .hover(|s| s.bg(t.muted.alpha(0.55)))
                            .children_with_response(|ui| {
                                // 彩色勾选框
                                ui.row()
                                    .size(14, 14)
                                    .center()
                                    .rounded(4)
                                    .bg(if vis {
                                        c
                                    } else {
                                        Color::hex(0x000000).alpha(0.0)
                                    })
                                    .border(1.5, c)
                                    .children(|ui| {
                                        if vis {
                                            ui.icon(IconName::Check)
                                                .size(10)
                                                .text_color(Color::hex(0xffffff));
                                        }
                                    });
                                ui.column().fill().gap(1).children(|ui| {
                                    ui.text(&cal.name).text_size(12).truncate();
                                    if cal.kind != CalendarKind::Local {
                                        let sub = match sync_st {
                                            Some(CalendarSyncState::Syncing) => "同步中…",
                                            Some(CalendarSyncState::AuthRequired(_)) => {
                                                "需要重新授权"
                                            }
                                            Some(CalendarSyncState::Error(_)) => "同步出错",
                                            _ => cal.kind.label(),
                                        };
                                        let sub_txt = ui.text(sub).text_size(10).truncate();
                                        match sync_st {
                                            Some(CalendarSyncState::AuthRequired(_)) => {
                                                sub_txt.text_color(t.warning);
                                            }
                                            Some(CalendarSyncState::Error(_)) => {
                                                sub_txt.text_color(t.danger);
                                            }
                                            Some(CalendarSyncState::Syncing) => {
                                                sub_txt.text_color(t.accent);
                                            }
                                            _ => {
                                                sub_txt.muted();
                                            }
                                        }
                                    }
                                });
                                if cal.read_only {
                                    ui.icon(IconName::Lock)
                                        .size(11)
                                        .text_color(t.muted_foreground.alpha(0.65))
                                        .tooltip("只读日历");
                                }
                            });
                        if row_resp.hovered() {
                            ui.set_cursor(CursorIcon::Pointer);
                        }
                        if row_resp.clicked() {
                            vis = !vis;
                            cal_action = CalendarUiAction::ToggleCalendarVisible(cal.id, vis);
                        }
                        ui.context_menu(&row_resp).children(|ui| {
                            if cal.kind.supports_remote_sync()
                                && ui.menu_item("立即同步").icon(IconName::Refresh).clicked()
                            {
                                cal_action = CalendarUiAction::SyncCalendar(Some(cal.id));
                            }
                            if !cal.read_only
                                && ui
                                    .menu_item("导入 .ics 日历文件")
                                    .icon(IconName::Upload)
                                    .clicked()
                            {
                                cal_action = CalendarUiAction::RequestImportIcs(cal.id);
                            }
                            if ui
                                .menu_item("导出为 .ics 文件")
                                .icon(IconName::Download)
                                .clicked()
                            {
                                cal_action = CalendarUiAction::RequestExportCalendar(cal.id);
                            }
                            if calendars.len() > 1 {
                                ui.menu_separator();
                                if ui
                                    .menu_item("移除此日历")
                                    .icon(IconName::Trash)
                                    .danger()
                                    .clicked()
                                {
                                    self.calendar_ui.pending_delete_calendar =
                                        Some((cal.id, cal.name.clone()));
                                    ui.open_dialog(crate::calendar_ui::DELETE_CALENDAR_DIALOG);
                                }
                            }
                        });
                    });
                }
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
                    .button("添加日历")
                    .icon(IconName::Plus)
                    .ghost()
                    .tooltip("新建本地日历、订阅 .ics 或同步 CalDAV / Google / Outlook")
                    .clicked()
                {
                    open_add_wizard = true;
                }
                if ui
                    .button("导入 .ics")
                    .icon(IconName::Upload)
                    .ghost()
                    .icon_only()
                    .tooltip("从本地 .ics 文件导入日程")
                    .clicked()
                    && let Some(cid) = self.calendar_ui.default_writable_calendar_id()
                {
                    cal_action = CalendarUiAction::RequestImportIcs(cid);
                }
                ui.spacer();
                if let Some(rel) = self.update_badge_button(ui) {
                    actions.open_update = Some(rel);
                }
                ui.button("设置")
                    .icon(IconName::Settings)
                    .ghost()
                    .icon_only()
                    .action(Command::Settings)
                    .tooltip("设置 (Ctrl+,)");
            });

        if open_add_wizard {
            self.open_add_calendar_wizard(ui);
        }
        if !matches!(cal_action, CalendarUiAction::None) {
            self.handle_calendar_ui_action(ui, cal_action);
        }
    }

    pub(super) fn open_add_calendar_wizard(&mut self, ui: &mut Ui<'_>) {
        // 经邮件服务器收发的账户没有本机令牌，不作为云端日历的默认账户。
        let first_oauth = self
            .accounts
            .iter()
            .find(|a| {
                a.source.is_direct() && matches!(a.auth, mail_core::model::AuthMethod::OAuth2(_))
            })
            .map(|a| a.id);
        let next_color = mail_core::calendar::model::CALENDAR_PALETTE
            [self.calendar_ui.calendars.len() % mail_core::calendar::model::CALENDAR_PALETTE.len()];
        self.calendar_ui
            .add_wizard
            .reset_for_open(next_color, first_oauth);
        ui.open_dialog(ADD_CALENDAR_DIALOG);
    }

    /// 打开新建日程弹窗（默认落在选中日期的下一个整点）。
    pub(super) fn open_new_calendar_event_dialog(&mut self, ui: &mut Ui<'_>) {
        self.refresh_calendars_snapshot();
        let cal_id = match self.calendar_ui.default_writable_calendar_id() {
            Some(id) => id,
            None => match self.store.ensure_default_calendar() {
                Ok(id) => {
                    self.refresh_calendars_snapshot();
                    id
                }
                Err(err) => {
                    ui.toast(format!("无法获取默认日历：{err}")).danger();
                    return;
                }
            },
        };
        let next_hour = (Local::now().hour() + 1).min(22);
        self.calendar_ui.editor = Some(EventEditorDraft::new_at(
            cal_id,
            self.calendar_ui.selected_date,
            next_hour,
        ));
        ui.open_dialog(EVENT_EDITOR_DIALOG);
    }

    /// 邮件一键转为日程：自动带入邮件主题、摘要与 `source_message_id` 打开新建日程弹窗。
    pub(super) fn create_event_from_message(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        self.refresh_calendars_snapshot();
        let cal_id = match self.calendar_ui.default_writable_calendar_id() {
            Some(id) => id,
            None => match self.store.ensure_default_calendar() {
                Ok(id) => {
                    self.refresh_calendars_snapshot();
                    id
                }
                Err(err) => {
                    ui.toast(format!("无法获取默认日历：{err}")).danger();
                    return;
                }
            },
        };
        let today = Local::now().date_naive();
        let next_hour = (Local::now().hour() + 1).min(22);
        let mut draft = EventEditorDraft::new_at(cal_id, today, next_hour);
        draft.title = if message.subject.trim().is_empty() {
            "邮件跟进日程".into()
        } else {
            message.subject.trim().to_owned()
        };
        draft.source_message_id = Some(message.id);
        let preview = self.plain_text_for(message);
        let snippet: String = preview.trim().chars().take(600).collect();
        if let Some(from) = &message.from {
            draft.description = format!("来源邮件发件人：{from}\n\n{snippet}");
        } else {
            draft.description = snippet;
        }
        self.calendar_ui.editor = Some(draft);
        ui.open_dialog(EVENT_EDITOR_DIALOG);
    }

    /// 处理邮件内会议邀请卡片的「接受 / 暂定 / 拒绝 / 仅加入日历」动作。
    pub(super) fn respond_to_calendar_invite(
        &mut self,
        ui: &mut Ui<'_>,
        message: &MessageSummary,
        invite: &CalendarInvite,
        response: Option<ParticipationStatus>,
    ) {
        let existing = self
            .store
            .find_calendar_event_by_uid(&invite.event.uid)
            .ok()
            .flatten();
        let cal_id = existing
            .as_ref()
            .map(|e| e.calendar_id)
            .or_else(|| self.calendar_ui.default_writable_calendar_id())
            .or_else(|| self.store.ensure_default_calendar().ok());
        let Some(cal_id) = cal_id else {
            ui.toast("未找到可写日历，无法保存日程").danger();
            return;
        };

        let mut ev = invite.event.clone();
        ev.id = existing.as_ref().map_or(0, |e| e.id);
        ev.calendar_id = cal_id;
        ev.source_message_id = Some(message.id);
        ev.status = if invite.method == InviteMethod::Cancel {
            EventStatus::Cancelled
        } else {
            EventStatus::Confirmed
        };
        // 「仅加入日历」不会回复组织者：需要应答的邀请保持「待回复」，卡片仍可继续应答。
        ev.my_status = response.unwrap_or(match invite.method {
            InviteMethod::Request | InviteMethod::Counter => ParticipationStatus::NeedsAction,
            _ => ParticipationStatus::Accepted,
        });
        if let Some(acc) = self.accounts.iter().find(|a| a.id == message.account_id) {
            for att in &mut ev.attendees {
                if att.email.eq_ignore_ascii_case(&acc.email) {
                    att.status = ev.my_status;
                }
            }
        }

        let saved = match self.store.upsert_calendar_event(&ev, true) {
            Ok(s) => s,
            Err(err) => {
                ui.toast(format!("写入日历失败：{err:#}")).danger();
                return;
            }
        };
        self.refresh_calendars_snapshot();
        self.set_invite_rsvp_reopened(false);
        if let Some(engine) = &self.calendar_engine {
            engine.flush_pending(cal_id);
            engine.check_reminders_now();
        }

        let Some(status) = response else {
            ui.toast(format!("已将「{}」加入日历", saved.title))
                .success();
            return;
        };

        // 若存在组织者且处于真实模式，异步通过 SMTP 发送标准 RFC 6047 iMIP METHOD:REPLY 邮件。
        let organizer_email = ev
            .organizer
            .as_ref()
            .map(|o| o.email.clone())
            .or_else(|| message.from.as_ref().map(|a| a.email.clone()))
            .filter(|e| !e.trim().is_empty());

        if !self.demo_mode
            && let Some(org_email) = organizer_email
            && let Some(account) = self
                .accounts
                .iter()
                .find(|a| a.id == message.account_id)
                .cloned()
        {
            let reply_ics = build_rsvp_reply_ics(
                &ev,
                (!account.display_name.trim().is_empty()).then_some(account.display_name.as_str()),
                &account.email,
                status,
            );
            let outgoing = OutgoingMessage {
                from: Address::new(&account.display_name, &account.email),
                to: vec![Address::new(
                    ev.organizer
                        .as_ref()
                        .and_then(|o| o.name.as_deref())
                        .unwrap_or(""),
                    org_email,
                )],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: format!("{}：{}", status.label(), ev.title),
                body_text: format!(
                    "{} 已回复「{}」会议邀请：{}\n时间：{}",
                    account.display_name,
                    ev.title,
                    status.label(),
                    format_event_time_range(ev.start_ts, ev.end_ts, ev.all_day)
                ),
                body_html: None,
                in_reply_to: message.message_id.clone(),
                references: message.references.clone(),
                attachments: vec![OutgoingAttachment {
                    filename: "reply.ics".into(),
                    mime_type: "text/calendar; method=REPLY".into(),
                    data: reply_ics.as_bytes().to_vec(),
                    content_id: None,
                }],
                calendar_part: Some(CalendarMimePart {
                    method: "REPLY".into(),
                    ics_content: reply_ics,
                }),
            };
            self.dispatch_calendar_imip_mail(
                ui,
                &account,
                outgoing,
                &format!("已{}并回复组织者", status.label()),
            );
        } else {
            ui.toast(format!("已标记为「{}」并更新到本地日历", status.label()))
                .success();
        }
    }

    /// 后台发送一封 iMIP 会议邮件（RSVP 回复或会议邀请），不阻塞界面。
    fn dispatch_calendar_imip_mail(
        &mut self,
        ui: &mut Ui<'_>,
        account: &Account,
        outgoing: OutgoingMessage,
        success_hint: &str,
    ) {
        if self.demo_mode {
            ui.toast(format!("{success_hint}（演示模式未真实发信）"))
                .success();
            return;
        }
        let _ = self.vault.reload();
        // 直连账户用本机凭据走 SMTP；经服务器的账户交给所属邮件服务器发出（本机没有邮箱凭据）。
        let route = match select_send_route(&self.store, &self.vault, account) {
            Ok(route) => route,
            Err(failure) => {
                let text = if account.source.is_direct() {
                    "本地日程已保存，但缺少发信凭据未能发送邮件通知".to_owned()
                } else {
                    format!(
                        "本地日程已保存，但未能经邮件服务器发送通知：{}",
                        failure.message
                    )
                };
                ui.toast(text).warning();
                return;
            }
        };
        let Some(waker) = self.waker.clone() else {
            ui.toast("本地日程已保存，当前环境无法启动后台发信线程")
                .warning();
            return;
        };
        let subject = outgoing.subject.clone();
        let rx = spawn_send(
            account.clone(),
            route,
            Some(self.data_dir.clone()),
            outgoing,
            None,
            None,
            waker,
        );
        self.in_flight_sends.push(InFlightSend {
            subject,
            compose_snapshot: Box::new(ComposeState::default()),
            rx,
        });
        ui.toast(format!("{success_hint}，正在发送通知邮件…"))
            .success();
    }

    /// 统一处理日历主区与弹窗产出的动作。
    pub(super) fn handle_calendar_ui_action(&mut self, ui: &mut Ui<'_>, action: CalendarUiAction) {
        match action {
            CalendarUiAction::None => {}
            CalendarUiAction::SaveEvent {
                mut event,
                send_invite_email,
            } => {
                // 若要发会议邀请邮件，自动填入当前活跃邮箱为组织者。
                let sender_account = self
                    .selected_sidebar_account()
                    .and_then(|aid| self.accounts.iter().find(|a| a.id == aid))
                    .or_else(|| self.accounts.first())
                    .cloned();
                if send_invite_email
                    && event.organizer.is_none()
                    && let Some(acc) = &sender_account
                {
                    event.organizer = Some(mail_core::calendar::model::Attendee::new(
                        (!acc.display_name.trim().is_empty()).then(|| acc.display_name.clone()),
                        &acc.email,
                    ));
                }

                match self.store.upsert_calendar_event(&event, true) {
                    Ok(saved) => {
                        self.calendar_ui.selected_event_id = Some(saved.id);
                        self.calendar_ui.selected_event_detail = Some(saved.clone());
                        self.refresh_calendars_snapshot();
                        if let Some(engine) = &self.calendar_engine {
                            engine.flush_pending(saved.calendar_id);
                            engine.check_reminders_now();
                        }
                        if send_invite_email
                            && !saved.attendees.is_empty()
                            && let Some(acc) = sender_account
                        {
                            let ics = serialize_event_ics(&saved, Some(InviteMethod::Request));
                            let to: Vec<Address> = saved
                                .attendees
                                .iter()
                                .map(|a| Address::new(a.name.as_deref().unwrap_or(""), &a.email))
                                .collect();
                            let outgoing = OutgoingMessage {
                                from: Address::new(&acc.display_name, &acc.email),
                                to,
                                cc: Vec::new(),
                                bcc: Vec::new(),
                                subject: format!("会议邀请：{}", saved.title),
                                body_text: format!(
                                    "您收到一条会议邀请：{}\n时间：{}\n地点：{}\n{}",
                                    saved.title,
                                    format_event_time_range(
                                        saved.start_ts,
                                        saved.end_ts,
                                        saved.all_day
                                    ),
                                    if saved.location.trim().is_empty() {
                                        "未填写"
                                    } else {
                                        saved.location.trim()
                                    },
                                    saved.description
                                ),
                                body_html: None,
                                in_reply_to: None,
                                references: None,
                                attachments: vec![OutgoingAttachment {
                                    filename: "invite.ics".into(),
                                    mime_type: "text/calendar; method=REQUEST".into(),
                                    data: ics.as_bytes().to_vec(),
                                    content_id: None,
                                }],
                                calendar_part: Some(CalendarMimePart {
                                    method: "REQUEST".into(),
                                    ics_content: ics,
                                }),
                            };
                            self.dispatch_calendar_imip_mail(ui, &acc, outgoing, "日程已保存");
                        } else {
                            ui.toast(format!("已保存日程「{}」", saved.title)).success();
                        }
                    }
                    Err(err) => {
                        ui.toast(format!("保存日程失败：{err:#}")).danger();
                    }
                }
            }
            CalendarUiAction::DeleteEvent(event_id) => {
                let cal_id = self
                    .store
                    .calendar_event(event_id)
                    .ok()
                    .flatten()
                    .map(|e| e.calendar_id);
                match self.store.delete_calendar_event(event_id, true) {
                    Ok(()) => {
                        if self.calendar_ui.selected_event_id == Some(event_id) {
                            self.calendar_ui.selected_event_id = None;
                            self.calendar_ui.selected_event_detail = None;
                        }
                        self.refresh_calendars_snapshot();
                        if let (Some(cid), Some(engine)) = (cal_id, &self.calendar_engine) {
                            engine.flush_pending(cid);
                        }
                        ui.toast("已删除日程").success();
                    }
                    Err(err) => {
                        ui.toast(format!("删除日程失败：{err:#}")).danger();
                    }
                }
            }
            CalendarUiAction::AddCalendars { items } => {
                let mut added_ids = Vec::new();
                for (cal, standalone_secret) in items {
                    match self.store.create_calendar(&cal) {
                        Ok(created) => {
                            if let Some(sec) = standalone_secret
                                && !sec.is_empty()
                                && let Err(err) = self.vault.set_caldav_secret(created.id, sec)
                            {
                                log::warn!("保存 CalDAV 凭据失败：{err:#}");
                            }
                            added_ids.push(created.id);
                        }
                        Err(err) => {
                            ui.toast(format!("创建日历失败：{err:#}")).danger();
                        }
                    }
                }
                if !added_ids.is_empty() {
                    self.refresh_calendars_snapshot();
                    self.ensure_calendar_engine();
                    if let Some(engine) = &self.calendar_engine {
                        for cid in &added_ids {
                            engine.sync_now(Some(*cid));
                        }
                    }
                    ui.toast(format!("已添加 {} 本日历", added_ids.len()))
                        .success();
                }
            }
            CalendarUiAction::ToggleCalendarVisible(cid, visible) => {
                if let Err(err) = self.store.set_calendar_visible(cid, visible) {
                    ui.toast(format!("切换日历显隐失败：{err:#}")).danger();
                } else {
                    self.refresh_calendars_snapshot();
                }
            }
            CalendarUiAction::DeleteCalendar(cid) => match self.store.delete_calendar(cid) {
                Ok(()) => {
                    let _ = self.vault.remove_caldav_secret(cid);
                    self.calendar_ui.sync_states.remove(&cid);
                    self.refresh_calendars_snapshot();
                    ui.toast("已移除日历").success();
                }
                Err(err) => {
                    ui.toast(format!("移除日历失败：{err:#}")).danger();
                }
            },
            CalendarUiAction::SyncCalendar(cid) => {
                if self.demo_mode {
                    ui.toast("演示模式仅展示本地模拟日程");
                } else {
                    self.ensure_calendar_engine();
                    if let Some(engine) = &self.calendar_engine {
                        engine.sync_now(cid);
                        ui.toast("正在同步远端日历…");
                    }
                }
            }
            CalendarUiAction::RequestExportEvent(eid) => {
                if let Ok(Some(ev)) = self.store.calendar_event(eid) {
                    let ics = serialize_event_ics(&ev, None);
                    let fname = safe_ics_filename(&ev.title);
                    self.calendar_ui.pending_export_ics = Some((fname.clone(), ics));
                    let dialog = FileDialog::save_file()
                        .title("导出日程为 .ics")
                        .directory(default_export_dir())
                        .file_name(fname)
                        .filter("iCalendar 日历文件", &["ics"]);
                    ui.show_file_dialog(EXPORT_ICS_DIALOG, dialog);
                }
            }
            CalendarUiAction::RequestExportCalendar(cid) => {
                if let Ok(Some(cal)) = self.store.calendar(cid) {
                    let events = self.store.list_calendar_events_in(cid).unwrap_or_default();
                    let ics = serialize_calendar_ics(&cal.name, &events);
                    let fname = safe_ics_filename(&cal.name);
                    self.calendar_ui.pending_export_ics = Some((fname.clone(), ics));
                    let dialog = FileDialog::save_file()
                        .title("导出整本日历为 .ics")
                        .directory(default_export_dir())
                        .file_name(fname)
                        .filter("iCalendar 日历文件", &["ics"]);
                    ui.show_file_dialog(EXPORT_ICS_DIALOG, dialog);
                }
            }
            CalendarUiAction::RequestImportIcs(cid) => {
                self.calendar_ui.pending_import_target = Some(cid);
                let dialog = FileDialog::open_file()
                    .title("选择要导入的 .ics 日历文件")
                    .filter("iCalendar 日历文件", &["ics", "ical"]);
                ui.show_file_dialog(IMPORT_ICS_DIALOG, dialog);
            }
            CalendarUiAction::OpenMeetingUrl(url) => {
                self.follow_link(
                    ui,
                    &LinkHit {
                        href: url,
                        text: String::new(),
                    },
                );
            }
            CalendarUiAction::JumpToMessage(mid) => {
                self.jump_to_message_from_calendar(mid);
            }
            CalendarUiAction::OAuthReauthCompleted(acc_id, cred) => {
                match self.vault.set(acc_id, cred) {
                    Ok(()) => {
                        ui.toast("云端日历授权已更新，请拉取日历列表").success();
                    }
                    Err(err) => {
                        ui.toast(format!("保存授权凭据失败：{err:#}")).danger();
                    }
                }
            }
            CalendarUiAction::OpenUrl(url) => {
                self.open_app_url(ui, &url);
            }
        }
    }

    /// 轮询导入/导出 `.ics` 原生系统文件对话框结果。
    pub(super) fn poll_calendar_file_dialogs(&mut self, ui: &mut Ui<'_>) {
        match ui.file_dialog_outcome(IMPORT_ICS_DIALOG) {
            Some(FileDialogOutcome::Chosen([path, ..])) => {
                let target_cal = self
                    .calendar_ui
                    .pending_import_target
                    .take()
                    .or_else(|| self.calendar_ui.default_writable_calendar_id());
                if let Some(cal_id) = target_cal {
                    match std::fs::read_to_string(path) {
                        Ok(raw) => {
                            let (_, events) = parse_ics(&raw);
                            if events.is_empty() {
                                ui.toast("未在该文件中解析到有效日程（VEVENT）").warning();
                            } else {
                                let mut imported = 0usize;
                                for mut ev in events {
                                    ev.id = 0;
                                    ev.calendar_id = cal_id;
                                    if self.store.upsert_calendar_event(&ev, true).is_ok() {
                                        imported += 1;
                                    }
                                }
                                self.refresh_calendars_snapshot();
                                if let Some(engine) = &self.calendar_engine {
                                    engine.flush_pending(cal_id);
                                    engine.check_reminders_now();
                                }
                                ui.toast(format!("已成功导入 {imported} 条日程")).success();
                            }
                        }
                        Err(err) => {
                            ui.toast(format!("读取 .ics 文件失败：{err}")).danger();
                        }
                    }
                }
            }
            Some(FileDialogOutcome::Cancelled) => {
                self.calendar_ui.pending_import_target = None;
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.calendar_ui.pending_import_target = None;
                ui.toast("当前环境无法打开系统文件选择对话框").warning();
            }
            _ => {}
        }

        match ui.file_dialog_outcome(EXPORT_ICS_DIALOG) {
            Some(FileDialogOutcome::Chosen([chosen, ..])) => {
                if let Some((fname, content)) = self.calendar_ui.pending_export_ics.take() {
                    let target = platform::normalize_save_dialog_path(chosen, &fname);
                    match std::fs::write(&target, content.as_bytes()) {
                        Ok(()) => {
                            ui.toast(format!("已导出至 {}", target.display())).success();
                        }
                        Err(err) => {
                            ui.toast(format!("导出 .ics 失败：{err}")).danger();
                        }
                    }
                }
            }
            Some(FileDialogOutcome::Cancelled) => {
                self.calendar_ui.pending_export_ics = None;
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.calendar_ui.pending_export_ics = None;
                ui.toast("当前环境无法打开系统保存对话框").warning();
            }
            _ => {}
        }
    }

    /// 处理日历与工作区快捷键（遵循 `/animate`：键盘操作全部零动效瞬切）。
    pub(super) fn handle_calendar_shortcuts(&mut self, ui: &mut Ui<'_>) {
        if self.any_main_dialog_open(ui) {
            return;
        }
        if ui.action(Command::SwitchMail) {
            self.set_workspace_mode(WorkspaceMode::Mail, true);
            return;
        }
        if ui.action(Command::SwitchCalendar) {
            self.set_workspace_mode(WorkspaceMode::Calendar, true);
            return;
        }
        if self.workspace_mode != WorkspaceMode::Calendar {
            return;
        }
        // 搜索框聚焦时不劫持单键导航。
        if !self.calendar_ui.search_focused {
            if ui.key_pressed(Key::Left) {
                self.calendar_ui.step_period(-1, true);
            } else if ui.key_pressed(Key::Right) {
                self.calendar_ui.step_period(1, true);
            }
            let text = ui.input().text.as_str();
            if text.eq_ignore_ascii_case("t") {
                self.calendar_ui.go_today(true);
            } else if text == "1" {
                self.calendar_ui.set_view(CalendarViewMode::Month, true);
            } else if text == "2" {
                self.calendar_ui.set_view(CalendarViewMode::Week, true);
            } else if text == "3" {
                self.calendar_ui.set_view(CalendarViewMode::Day, true);
            } else if text == "4" {
                self.calendar_ui.set_view(CalendarViewMode::Agenda, true);
            }
        }
    }

    /// 在 `main_window` 中渲染日历主区与所有日历弹窗。
    pub(super) fn render_calendar_pane(&mut self, ui: &mut Ui<'_>) {
        self.calendar_ui.ensure_occurrences_loaded(&self.store);
        let any_syncing = self.any_calendar_syncing();
        let action = crate::calendar_ui::views::render_calendar_workspace(
            ui,
            &mut self.calendar_ui,
            self.reduced_motion,
            any_syncing,
        );
        self.handle_calendar_ui_action(ui, action);
    }

    /// 在 `main_window` 统一挂载日历弹窗（邮件模式点击「转为日程」也能正常弹出）。
    pub(super) fn render_all_calendar_dialogs(&mut self, ui: &mut Ui<'_>) {
        let action = crate::calendar_ui::dialogs::render_calendar_dialogs(
            ui,
            &mut self.calendar_ui,
            &self.accounts,
            &self.data_dir,
            self.demo_mode,
            self.waker.clone(),
            self.reduced_motion,
        );
        self.handle_calendar_ui_action(ui, action);
        self.poll_calendar_file_dialogs(ui);
    }
}
