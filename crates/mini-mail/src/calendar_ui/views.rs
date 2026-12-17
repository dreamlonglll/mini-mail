//! 日历主工作区视图：顶部工具栏、月视图、周视图、日视图、日程列表与右侧详情抽屉。

use chrono::{Datelike, Local, NaiveDate, TimeZone, Timelike, Utc};
use cpui::accesskit::Role;
use cpui::{CursorIcon, IconName, Motion, Rect, Response, Ui};
use mail_core::calendar::model::{EventOccurrence, ParticipationStatus};
use mail_core::calendar::rrule::RecurrenceRule;

/// 将自定义绘制的可点击区域包装为 `cpui::Widget`，以便绑定 `aria_role(Role::Button)` 与无障碍名称。
struct AriaClickBox<F>(F);

impl<F: FnOnce(&mut Ui<'_>) -> Response> cpui::Widget for AriaClickBox<F> {
    fn show(self, ui: &mut Ui<'_>) -> Response {
        (self.0)(ui)
    }
}

use crate::motion;

use super::{
    CalendarUiAction, CalendarUiState, CalendarViewMode, EVENT_EDITOR_DIALOG, EventEditorDraft,
    add_days_signed, event_color, format_event_time_range, format_reminder_label,
    format_short_clock_range, layout_day_timed_events, month_grid_start, occurrence_intersects_day,
    week_monday, weekday_short_zh,
};

const PANE_HEADER_H: f32 = 52.0;
const HOUR_ROW_H: f32 = 56.0;
const TIME_GUTTER_W: f32 = 54.0;
const DETAIL_DRAWER_W: f32 = 304.0;
/// 详情抽屉正文的内边距，以及「图标 + 文字」行的图标边长与间距。
const DETAIL_PAD: f32 = 14.0;
const DETAIL_ICON: f32 = 14.0;
const DETAIL_ICON_GAP: f32 = 8.0;

fn v_divider(ui: &mut Ui<'_>) {
    let border = ui.theme().border;
    ui.column().w(1).h_fill().bg(border).children(|_| {});
}

/// 渲染完整日历主区（顶栏 + 主视图 + 可收起右侧详情抽屉）。
pub fn render_calendar_workspace(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    reduced_motion: bool,
    any_syncing: bool,
) -> CalendarUiAction {
    let mut action = CalendarUiAction::None;
    let t = ui.theme();

    ui.column().fill().bg(t.background).children(|ui| {
        render_toolbar(ui, state, reduced_motion, any_syncing, &mut action);
        ui.separator();

        // 主体区：左侧当前日历视图 + 右侧可滑入的日程详情抽屉。
        let show_detail = state.selected_event_detail.is_some();
        let detail_t = if reduced_motion {
            ui.animate_with(
                "cal-detail-drawer-t",
                if show_detail { 1.0 } else { 0.0 },
                Motion::new(0.0),
            )
        } else {
            ui.animate_with(
                "cal-detail-drawer-t",
                if show_detail { 1.0 } else { 0.0 },
                motion::drawer(),
            )
        };

        ui.row().fill().overflow_hidden().children(|ui| {
            // 翻页/切视图入场动效：键盘触发时 nav_instant == true 零动效；
            // 指针触发时 180ms 强 EASE_OUT 方向感知微滑入（±12px → 0）；减弱动效仅淡入。
            let page_p = if state.nav_instant {
                let _ = motion::enter_on_change(
                    ui,
                    "cal-page-enter",
                    (state.view, state.nav_epoch),
                    0.99,
                    Motion::new(0.0),
                    true,
                );
                1.0
            } else {
                motion::enter_on_change(
                    ui,
                    "cal-page-enter",
                    (state.view, state.nav_epoch),
                    0.0,
                    motion::popover_in(),
                    reduced_motion,
                )
            };
            let page_dx = if state.nav_instant || reduced_motion {
                0.0
            } else {
                f32::from(state.nav_direction) * motion::settle_offset(12.0, page_p, false)
            };

            ui.column()
                .fill()
                .overflow_hidden()
                .opacity(page_p.clamp(0.15, 1.0))
                .offset(page_dx, 0.0)
                .children(|ui| match state.view {
                    CalendarViewMode::Month => {
                        render_month_view(ui, state, reduced_motion);
                    }
                    CalendarViewMode::Week => {
                        render_timegrid_view(ui, state, 7, reduced_motion);
                    }
                    CalendarViewMode::Day => {
                        render_timegrid_view(ui, state, 1, reduced_motion);
                    }
                    CalendarViewMode::Agenda => {
                        render_agenda_view(ui, state, reduced_motion, &mut action);
                    }
                });

            if detail_t > 0.01
                && let Some(detail) = state.selected_event_detail.clone()
            {
                let drawer_w = (DETAIL_DRAWER_W * detail_t).max(1.0);
                let drawer_dx = motion::settle_offset(18.0, detail_t, reduced_motion);
                let drawer_alpha = if reduced_motion {
                    motion::enter_on_change(
                        ui,
                        "cal-detail-reduced",
                        detail.id,
                        0.0,
                        motion::fast(),
                        true,
                    )
                } else {
                    detail_t
                };
                v_divider(ui);
                ui.column()
                    .w(drawer_w)
                    .h_fill()
                    .overflow_hidden()
                    .bg(t.surface)
                    .opacity(drawer_alpha)
                    .offset(drawer_dx, 0.0)
                    .children(|ui| {
                        render_event_detail_drawer(ui, state, &detail, reduced_motion, &mut action);
                    });
            }
        });
    });

    action
}

/// 顶部 52px 工具栏（与侧栏首行底边严格对齐）。
fn render_toolbar(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    reduced_motion: bool,
    any_syncing: bool,
    action: &mut CalendarUiAction,
) {
    let t = ui.theme();
    let heading = period_heading(state.view, state.anchor_date);

    ui.row()
        .w_fill()
        .h(PANE_HEADER_H)
        .px(16)
        .gap(8)
        .items_center()
        .children(|ui| {
            if motion::animated_action(ui, "cal-today-btn", false, reduced_motion, |ui| {
                ui.button("今天")
                    .small()
                    .outline()
                    .tooltip("回到今天 (T)")
                    .response()
            })
            .clicked()
            {
                state.go_today(false);
            }

            ui.row().gap(2).items_center().children(|ui| {
                if motion::animated_action(ui, "cal-prev-btn", false, reduced_motion, |ui| {
                    ui.button("上一周期")
                        .icon(IconName::ChevronLeft)
                        .small()
                        .ghost()
                        .icon_only()
                        .tooltip("上一周期 (←)")
                        .response()
                })
                .clicked()
                {
                    state.step_period(-1, false);
                }
                if motion::animated_action(ui, "cal-next-btn", false, reduced_motion, |ui| {
                    ui.button("下一周期")
                        .icon(IconName::ChevronRight)
                        .small()
                        .ghost()
                        .icon_only()
                        .tooltip("下一周期 (→)")
                        .response()
                })
                .clicked()
                {
                    state.step_period(1, false);
                }
            });

            ui.text(&heading)
                .text_size(15)
                .font_semibold()
                .tabular_nums(true)
                .truncate();

            ui.spacer();

            // 轻量日程搜索框
            ui.row().w(176).items_center().children(|ui| {
                let s_resp = ui
                    .text_input(&mut state.search_query)
                    .placeholder("搜索日程…")
                    .aria_label("搜索日程")
                    .icon(IconName::Search)
                    .clearable()
                    .small()
                    .w_fill()
                    .response();
                state.search_focused = s_resp.focused();
            });

            // 视图模式滑动胶囊分段器（240ms EASE_IN_OUT glide_span）
            render_view_mode_switcher(ui, state, reduced_motion);

            if motion::animated_action(ui, "cal-sync-btn", any_syncing, reduced_motion, |ui| {
                ui.button("同步日历")
                    .icon(IconName::Refresh)
                    .small()
                    .ghost()
                    .icon_only()
                    .tooltip(if any_syncing {
                        "正在同步远端日历…"
                    } else {
                        "立即同步全部远端日历"
                    })
                    .response()
            })
            .clicked()
            {
                *action = CalendarUiAction::SyncCalendar(None);
            }
        });
    let _ = t;
}

/// 视图切换分段胶囊（月 / 周 / 日 / 日程），滑块使用 `motion::glide_span` 240ms `EASE_IN_OUT`，原生按钮完整支持键盘与 UIA。
fn render_view_mode_switcher(ui: &mut Ui<'_>, state: &mut CalendarUiState, reduced_motion: bool) {
    let t = ui.theme();
    let dark = t.is_dark();
    let inset = 2.0f32;
    let pill_h = 24.0f32;
    let track_bg = t.background.mix(t.muted, if dark { 0.85 } else { 0.90 });
    let pill_bg = if dark {
        t.surface.mix(t.accent, 0.20)
    } else {
        t.surface
    };
    let pill_border = t.accent.alpha(if dark { 0.35 } else { 0.22 });

    let prev_slots = ui.local("cal-seg-slots", || [(0.0f32, 0.0f32); 4]);
    let slots_ready = prev_slots.iter().all(|&(_, w)| w > 0.0);
    let cur_idx = state.view.index();
    let (target_x, target_w) = prev_slots[cur_idx];
    let snap_pill = reduced_motion || state.nav_instant;

    let mut next_view = state.view;
    let mut rects = [Rect::default(); 4];

    let mut btn_th = t;
    btn_th.control_height_sm = pill_h;
    btn_th.font_size_sm = 12.0;

    ui.with_theme(btn_th, |ui| {
        ui.stack()
            .p(inset)
            .rounded(8)
            .bg(track_bg)
            .border(1, t.border)
            .children(|ui| {
                ui.key("cal-seg-pill-layer", |ui| {
                    if slots_ready {
                        let (gx, gw) = motion::glide_span(
                            ui,
                            "cal-view-seg-pill",
                            (state.view, target_x, target_w),
                            state.view,
                            target_x,
                            target_w,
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

                ui.key("cal-seg-btns", |ui| {
                    ui.row().gap(2).items_center().children(|ui| {
                        for mode in CalendarViewMode::ALL {
                            let active = state.view == mode;
                            let aria = format!("{}视图", mode.label());
                            let resp = if slots_ready {
                                let mut item_th = ui.theme();
                                item_th.foreground =
                                    if active { t.accent } else { t.muted_foreground };
                                item_th.muted = if active {
                                    t.background.alpha(0.0)
                                } else {
                                    t.foreground.alpha(if dark { 0.06 } else { 0.05 })
                                };
                                ui.with_theme(item_th, |ui| {
                                    ui.button(mode.label())
                                        .aria_label(&aria)
                                        .small()
                                        .ghost()
                                        .response()
                                })
                            } else if active {
                                let mut act_th = ui.theme();
                                act_th.secondary = pill_bg;
                                act_th.secondary_foreground = t.accent;
                                ui.with_theme(act_th, |ui| {
                                    ui.button(mode.label()).aria_label(&aria).small().response()
                                })
                            } else {
                                let mut item_th = ui.theme();
                                item_th.foreground = t.muted_foreground;
                                ui.with_theme(item_th, |ui| {
                                    ui.button(mode.label())
                                        .aria_label(&aria)
                                        .small()
                                        .ghost()
                                        .response()
                                })
                            };
                            if resp.clicked() {
                                next_view = mode;
                            }
                            rects[mode.index()] = resp.rect();
                        }
                    });
                });
            });
    });

    if rects.iter().all(|r| r.w > 0.0) {
        let origin_x = rects[0].x;
        let mut slots = [(0.0f32, 0.0f32); 4];
        for i in 0..4 {
            slots[i] = (rects[i].x - origin_x, rects[i].w);
        }
        ui.local_mut(
            "cal-seg-slots",
            || [(0.0f32, 0.0f32); 4],
            |v| {
                *v = slots;
            },
        );
        if !slots_ready {
            ui.request_repaint();
        }
    }

    if next_view != state.view {
        state.set_view(next_view, false);
    }
}

/// 月视图：7 列 × 6 行满屏网格，支持点击选中日期、点日程开详情、点 `+` 或双击日期新建。
fn render_month_view(ui: &mut Ui<'_>, state: &mut CalendarUiState, reduced_motion: bool) {
    let t = ui.theme();
    let dark = t.is_dark();
    let today = Local::now().date_naive();
    let grid_start = month_grid_start(state.anchor_date);
    let cur_month = state.anchor_date.month();
    let occurrences = state.occurrences.clone();
    let selected_event_id = state.selected_event_id;
    let selected_date = state.selected_date;

    let mut pick_date: Option<NaiveDate> = None;
    let mut create_on_date: Option<NaiveDate> = None;
    let mut open_event: Option<i64> = None;
    let mut jump_day_view: Option<NaiveDate> = None;

    ui.column().fill().children(|ui| {
        // 星期表头行（周一 ~ 周日）
        ui.row()
            .w_fill()
            .h(30)
            .bg(t.surface.mix(t.muted, if dark { 0.35 } else { 0.40 }))
            .children(|ui| {
                for wd in 0..7 {
                    let is_weekend = wd >= 5;
                    ui.row().fill().center().children(|ui| {
                        let txt = ui.text(weekday_short_zh(wd)).text_size(12).font_medium();
                        if is_weekend {
                            txt.text_color(t.muted_foreground.alpha(0.75));
                        } else {
                            txt.muted();
                        }
                    });
                }
            });
        ui.separator();

        // 6 周等高网格
        ui.column().fill().children(|ui| {
            for week in 0..6 {
                if week > 0 {
                    ui.separator();
                }
                ui.row().fill().children(|ui| {
                    for wd in 0..7 {
                        if wd > 0 {
                            v_divider(ui);
                        }
                        let day = add_days_signed(grid_start, week * 7 + wd);
                        let is_today = day == today;
                        let is_selected = day == selected_date;
                        let in_month = day.month() == cur_month;
                        let is_weekend = wd >= 5;

                        let cell_bg = if is_selected {
                            t.background.mix(t.accent, if dark { 0.14 } else { 0.06 })
                        } else if !in_month {
                            t.background.mix(t.muted, if dark { 0.32 } else { 0.42 })
                        } else if is_weekend {
                            t.background.mix(t.muted, if dark { 0.14 } else { 0.20 })
                        } else {
                            t.background
                        };

                        let day_events: Vec<&EventOccurrence> = occurrences
                            .iter()
                            .filter(|o| occurrence_intersects_day(o, day))
                            .collect();

                        ui.key(("cal-cell", day.num_days_from_ce()), |ui| {
                            let (_, cell_resp) = ui
                                .column()
                                .fill()
                                .p(5)
                                .gap(3)
                                .bg(cell_bg)
                                .overflow_hidden()
                                .children_with_response(|ui| {
                                    // 单元格顶栏：日期数字 + 悬停快捷新建按钮
                                    ui.row().w_fill().items_center().children(|ui| {
                                        let num_str = if day.day() == 1 {
                                            format!("{}月1日", day.month())
                                        } else {
                                            format!("{}", day.day())
                                        };
                                        if is_today {
                                            ui.row()
                                                .px(6)
                                                .h(20)
                                                .center()
                                                .rounded(10)
                                                .bg(t.accent)
                                                .children(|ui| {
                                                    ui.text(num_str)
                                                        .text_size(11)
                                                        .font_semibold()
                                                        .text_color(t.accent_foreground)
                                                        .tabular_nums(true);
                                                });
                                        } else {
                                            let num =
                                                ui.text(num_str).text_size(12).tabular_nums(true);
                                            if !in_month {
                                                num.text_color(t.muted_foreground.alpha(0.55));
                                            } else if is_selected {
                                                num.font_semibold().text_color(t.accent);
                                            }
                                        }
                                        ui.spacer();
                                        if is_selected
                                            && ui
                                                .button("新建日程")
                                                .icon(IconName::Plus)
                                                .small()
                                                .ghost()
                                                .icon_only()
                                                .tooltip(format!(
                                                    "在 {} 新建日程",
                                                    day.format("%m-%d")
                                                ))
                                                .clicked()
                                        {
                                            create_on_date = Some(day);
                                        }
                                    });

                                    // 最多展示 3 条日程胶囊，超出显示 `+N 项`
                                    let max_pills = 3usize;
                                    for ev in day_events.iter().take(max_pills) {
                                        let c = event_color(ev.color);
                                        let is_ev_sel = selected_event_id == Some(ev.event_id);
                                        let pill_bg = if is_ev_sel {
                                            c.alpha(if dark { 0.42 } else { 0.28 })
                                        } else if ev.all_day {
                                            c.alpha(if dark { 0.30 } else { 0.18 })
                                        } else {
                                            c.alpha(if dark { 0.20 } else { 0.12 })
                                        };
                                        let time_prefix = if ev.all_day {
                                            String::new()
                                        } else if let Some(dt) =
                                            Utc.timestamp_opt(ev.start_ts, 0).single()
                                        {
                                            format!("{} ", dt.with_timezone(&Local).format("%H:%M"))
                                        } else {
                                            String::new()
                                        };
                                        let ev_aria = format!("日程 {time_prefix}{}", ev.title);
                                        let ev_resp = ui
                                            .add(AriaClickBox(|ui: &mut Ui<'_>| {
                                                let (_, r) = ui
                                                    .row()
                                                    .w_fill()
                                                    .px(5)
                                                    .py(2)
                                                    .gap(4)
                                                    .items_center()
                                                    .rounded(4)
                                                    .bg(pill_bg)
                                                    .border(
                                                        1,
                                                        if is_ev_sel { c } else { c.alpha(0.28) },
                                                    )
                                                    .children_with_response(|ui| {
                                                        ui.row()
                                                            .size(5, 5)
                                                            .rounded(3)
                                                            .bg(c)
                                                            .children(|_| {});
                                                        let title_txt = ui
                                                            .text(format!(
                                                                "{time_prefix}{}",
                                                                ev.title
                                                            ))
                                                            .text_size(11)
                                                            .truncate();
                                                        if ev.my_status
                                                            == ParticipationStatus::Declined
                                                        {
                                                            title_txt.muted();
                                                        } else if is_ev_sel {
                                                            title_txt.font_semibold();
                                                        }
                                                    });
                                                r
                                            }))
                                            .aria_role(Role::Button)
                                            .aria_label(ev_aria)
                                            .response();
                                        if ev_resp.hovered() {
                                            ui.set_cursor(CursorIcon::Pointer);
                                        }
                                        if ev_resp.clicked() {
                                            open_event = Some(ev.event_id);
                                            pick_date = Some(day);
                                        }
                                    }

                                    if day_events.len() > max_pills {
                                        let more = day_events.len() - max_pills;
                                        let (_, more_resp) = ui
                                            .row()
                                            .px(4)
                                            .py(1)
                                            .rounded(4)
                                            .hover(|s| s.bg(t.muted))
                                            .children_with_response(|ui| {
                                                ui.text(format!("+{more} 项"))
                                                    .text_size(11)
                                                    .font_medium()
                                                    .text_color(t.accent);
                                            });
                                        if more_resp.hovered() {
                                            ui.set_cursor(CursorIcon::Pointer);
                                        }
                                        if more_resp.clicked() {
                                            jump_day_view = Some(day);
                                        }
                                    }
                                });

                            if cell_resp.clicked()
                                && open_event.is_none()
                                && jump_day_view.is_none()
                            {
                                pick_date = Some(day);
                            }
                            if cell_resp.double_clicked() && open_event.is_none() {
                                create_on_date = Some(day);
                            }
                        });
                    }
                });
            }
        });
    });

    if let Some(d) = jump_day_view {
        state.anchor_date = d;
        state.selected_date = d;
        state.set_view(CalendarViewMode::Day, false);
    } else if let Some(d) = create_on_date {
        state.selected_date = d;
        if let Some(cal_id) = state.default_writable_calendar_id() {
            state.editor = Some(EventEditorDraft::new_at(cal_id, d, 9));
            ui.open_dialog(EVENT_EDITOR_DIALOG);
        }
    } else {
        if let Some(d) = pick_date {
            state.selected_date = d;
        }
        if let Some(eid) = open_event {
            state.selected_event_id = Some(eid);
            state.cached_window = None;
        }
    }
    let _ = reduced_motion;
}

/// 周视图（`days_count = 7`）与日视图（`days_count = 1`）：
/// 顶部全天日程条 + 可滚动 24 小时时间轴 + 重叠分列排布 + 当前时间实时红线。
fn render_timegrid_view(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    days_count: usize,
    _reduced_motion: bool,
) {
    let t = ui.theme();
    let dark = t.is_dark();
    let now_local = Local::now();
    let today = now_local.date_naive();
    let now_mins = now_local.hour() as f32 * 60.0 + now_local.minute() as f32;
    let first_day = if days_count == 7 {
        week_monday(state.anchor_date)
    } else {
        state.anchor_date
    };
    let days: Vec<NaiveDate> = (0..days_count)
        .map(|i| add_days_signed(first_day, i as i64))
        .collect();
    let occurrences = state.occurrences.clone();
    let selected_event_id = state.selected_event_id;

    let mut open_event: Option<i64> = None;
    let mut create_slot: Option<(NaiveDate, u32)> = None;
    let mut pick_date: Option<NaiveDate> = None;

    ui.column().fill().children(|ui| {
        // 1. 顶部日期列头
        ui.row()
            .w_fill()
            .h(48)
            .bg(t.surface.mix(t.muted, if dark { 0.30 } else { 0.35 }))
            .children(|ui| {
                ui.row().w(TIME_GUTTER_W).h_fill().center().children(|ui| {
                    ui.text(mail_core::calendar::tz::local_tz_label())
                        .text_size(10)
                        .muted()
                        .tabular_nums(true);
                });
                for &day in &days {
                    v_divider(ui);
                    let is_today = day == today;
                    let wd_idx = day.weekday().num_days_from_monday() as usize;
                    ui.column().fill().center().gap(2).children(|ui| {
                        let wd = ui.text(weekday_short_zh(wd_idx)).text_size(11);
                        if is_today {
                            wd.font_semibold().text_color(t.accent);
                        } else {
                            wd.muted();
                        }
                        if is_today {
                            ui.row()
                                .px(7)
                                .h(20)
                                .center()
                                .rounded(10)
                                .bg(t.accent)
                                .children(|ui| {
                                    ui.text(format!("{}", day.day()))
                                        .text_size(12)
                                        .font_semibold()
                                        .text_color(t.accent_foreground)
                                        .tabular_nums(true);
                                });
                        } else {
                            ui.text(format!("{}月{}日", day.month(), day.day()))
                                .text_size(12)
                                .font_medium()
                                .tabular_nums(true);
                        }
                    });
                }
            });

        // 2. 全天日程行（若有全天日程时展示）
        let has_any_all_day = days.iter().any(|&d| {
            occurrences
                .iter()
                .any(|o| o.all_day && occurrence_intersects_day(o, d))
        });
        if has_any_all_day {
            ui.separator();
            ui.row().w_fill().bg(t.surface).children(|ui| {
                ui.row().w(TIME_GUTTER_W).py(6).center().children(|ui| {
                    ui.text("全天").text_size(11).muted();
                });
                for &day in &days {
                    v_divider(ui);
                    ui.column().fill().p(4).gap(3).children(|ui| {
                        for ev in occurrences
                            .iter()
                            .filter(|o| o.all_day && occurrence_intersects_day(o, day))
                        {
                            let c = event_color(ev.color);
                            let is_sel = selected_event_id == Some(ev.event_id);
                            let (_, r) = ui
                                .row()
                                .w_fill()
                                .px(6)
                                .py(2)
                                .rounded(4)
                                .bg(c.alpha(if is_sel { 0.36 } else { 0.20 }))
                                .border(1, if is_sel { c } else { c.alpha(0.35) })
                                .children_with_response(|ui| {
                                    ui.text(&ev.title).text_size(11).font_medium().truncate();
                                });
                            if r.hovered() {
                                ui.set_cursor(CursorIcon::Pointer);
                            }
                            if r.clicked() {
                                open_event = Some(ev.event_id);
                                pick_date = Some(day);
                            }
                        }
                    });
                }
            });
        }
        ui.separator();

        // 3. 24 小时滚动时间轴
        let total_h = 24.0 * HOUR_ROW_H;
        let (_, scroll) = ui.scroll().fill().children_with_response(|ui| {
            ui.row().w_fill().h(total_h).children(|ui| {
                // 左侧小时刻度列（每小时标签顶对齐并跨在整点分隔线上，与事件色块精确对齐）
                ui.column().w(TIME_GUTTER_W).h(total_h).children(|ui| {
                    for h in 0..24u32 {
                        let y_off = if h == 0 { 0.0 } else { -7.0 };
                        ui.row()
                            .w_fill()
                            .h(HOUR_ROW_H)
                            .pr(8)
                            .pt(if h == 0 { 2 } else { 0 })
                            .items_start()
                            .justify_end()
                            .offset(0.0, y_off)
                            .children(|ui| {
                                ui.text(format!("{h:02}:00"))
                                    .text_size(11)
                                    .muted()
                                    .tabular_nums(true);
                            });
                    }
                });

                // 每日时间列
                for &day in &days {
                    v_divider(ui);
                    let laid = layout_day_timed_events(day, &occurrences);
                    let is_today = day == today;
                    let col_w_key = ("cal-tg-col-w", days_count, day.num_days_from_ce());
                    let prev_col_w = ui.local(col_w_key, || 160.0f32).max(40.0);

                    let (_, col_resp) = ui
                        .stack()
                        .fill()
                        .h(total_h)
                        .overflow_hidden()
                        .children_with_response(|ui| {
                            // 背景 24 小时格子（点击空白时段直接在该小时新建日程）
                            ui.column().w_fill().h(total_h).children(|ui| {
                                for h in 0..24u32 {
                                    let is_work = (9..18).contains(&h);
                                    let slot_bg = if is_today && is_work {
                                        t.background.mix(t.accent, if dark { 0.05 } else { 0.025 })
                                    } else if !is_work {
                                        t.background.mix(t.muted, if dark { 0.22 } else { 0.26 })
                                    } else {
                                        t.background
                                    };
                                    let (_, slot_resp) = ui
                                        .column()
                                        .w_fill()
                                        .h(HOUR_ROW_H)
                                        .bg(slot_bg)
                                        .hover(|s| {
                                            s.bg(t.accent.alpha(if dark { 0.09 } else { 0.05 }))
                                        })
                                        .children_with_response(|ui| {
                                            ui.separator();
                                        });
                                    if slot_resp.clicked() && open_event.is_none() {
                                        create_slot = Some((day, h));
                                    }
                                }
                            });

                            // 绝对定位的日程色块（支持重叠分列）
                            for item in &laid {
                                let top = (item.start_mins / 60.0) * HOUR_ROW_H + 1.0;
                                let height =
                                    (((item.end_mins - item.start_mins) / 60.0) * HOUR_ROW_H - 2.0)
                                        .max(22.0);
                                let col_w = ((prev_col_w - 6.0) / item.total_cols as f32).max(28.0);
                                let left = 3.0 + item.col as f32 * col_w;
                                let w = (col_w - 2.0).max(24.0);
                                let c = event_color(item.occ.color);
                                let is_sel = selected_event_id == Some(item.occ.event_id);
                                let block_bg = if is_sel {
                                    t.surface.mix(c, if dark { 0.42 } else { 0.26 })
                                } else {
                                    t.surface.mix(c, if dark { 0.26 } else { 0.14 })
                                };

                                let (_, block_resp) = ui
                                    .row()
                                    .absolute()
                                    .left(left)
                                    .top(top)
                                    .w(w)
                                    .h(height)
                                    .rounded(6)
                                    .bg(block_bg)
                                    .border(1, if is_sel { c } else { c.alpha(0.42) })
                                    .overflow_hidden()
                                    .children_with_response(|ui| {
                                        // 左侧 3px 彩色竖边
                                        ui.column().w(3).h_fill().bg(c).children(|_| {});
                                        ui.column()
                                            .fill()
                                            .px(6)
                                            .py(3)
                                            .gap(2)
                                            .overflow_hidden()
                                            .children(|ui| {
                                                ui.text(&item.occ.title)
                                                    .text_size(11)
                                                    .font_semibold()
                                                    .truncate();
                                                if height >= 36.0 {
                                                    ui.text(format_short_clock_range(
                                                        item.occ.start_ts,
                                                        item.occ.end_ts,
                                                        false,
                                                    ))
                                                    .text_size(10)
                                                    .muted()
                                                    .tabular_nums(true)
                                                    .truncate();
                                                }
                                                if height >= 54.0
                                                    && !item.occ.location.trim().is_empty()
                                                {
                                                    ui.text(item.occ.location.trim())
                                                        .text_size(10)
                                                        .muted()
                                                        .truncate();
                                                }
                                            });
                                    });
                                if block_resp.hovered() {
                                    ui.set_cursor(CursorIcon::Pointer);
                                }
                                if block_resp.clicked() {
                                    open_event = Some(item.occ.event_id);
                                    pick_date = Some(day);
                                }
                            }

                            // 今日当前时间实时指示红线
                            if is_today {
                                let line_y = (now_mins / 60.0) * HOUR_ROW_H;
                                ui.row()
                                    .absolute()
                                    .left(0.0)
                                    .top((line_y - 3.5).max(0.0))
                                    .w_fill()
                                    .items_center()
                                    .children(|ui| {
                                        ui.row()
                                            .size(7, 7)
                                            .rounded(4)
                                            .bg(t.danger)
                                            .children(|_| {});
                                        ui.row().fill().h(1.5).bg(t.danger).children(|_| {});
                                    });
                            }
                        });
                    if col_resp.rect().w > 10.0 {
                        let w_now = col_resp.rect().w;
                        if (w_now - prev_col_w).abs() > 1.0 {
                            ui.local_mut(col_w_key, || 160.0f32, |v| *v = w_now);
                            ui.request_repaint();
                        }
                    }
                }
            });
        });

        // 首次切入周/日视图自动滚至 07:30，确保 08:00 整点刻度完整露出且首屏聚焦工作时段。
        if !state.timegrid_scrolled_once {
            state.timegrid_scrolled_once = true;
            ui.set_scroll_offset(&scroll, 7.5 * HOUR_ROW_H);
        }
    });

    if let Some(eid) = open_event {
        state.selected_event_id = Some(eid);
        if let Some(d) = pick_date {
            state.selected_date = d;
        }
        state.cached_window = None;
    } else if let Some((day, hour)) = create_slot {
        state.selected_date = day;
        if let Some(cal_id) = state.default_writable_calendar_id() {
            state.editor = Some(EventEditorDraft::new_at(cal_id, day, hour));
            ui.open_dialog(EVENT_EDITOR_DIALOG);
        }
    }
}

/// 日程列表（Agenda）视图：按日期分组呈现即将到来的所有日程。
fn render_agenda_view(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    reduced_motion: bool,
    action: &mut CalendarUiAction,
) {
    let t = ui.theme();
    let dark = t.is_dark();
    let today = Local::now().date_naive();
    let occurrences = state.occurrences.clone();
    let selected_event_id = state.selected_event_id;

    if occurrences.is_empty() {
        ui.column().fill().center().gap(10).px(24).children(|ui| {
            ui.row()
                .size(48, 48)
                .center()
                .rounded(12)
                .bg(t.accent.alpha(if dark { 0.16 } else { 0.08 }))
                .children(|ui| {
                    ui.icon(IconName::Calendar).size(22).text_color(t.accent);
                });
            ui.text("当前时间范围内没有日程")
                .text_size(15)
                .font_semibold();
            ui.text("点击右上角「新建日程」，或把邮件一键转为日程提醒")
                .text_sm()
                .muted();
        });
        return;
    }

    // 按起始本地日期分组
    let mut groups: Vec<(NaiveDate, Vec<EventOccurrence>)> = Vec::new();
    for occ in occurrences {
        let day = Utc
            .timestamp_opt(occ.start_ts, 0)
            .single()
            .map(|dt| dt.with_timezone(&Local).date_naive())
            .unwrap_or(today);
        if let Some(last) = groups.last_mut()
            && last.0 == day
        {
            last.1.push(occ);
        } else {
            groups.push((day, vec![occ]));
        }
    }

    let mut open_event: Option<(i64, NaiveDate)> = None;

    ui.scroll().fill().px(20).py(16).gap(16).children(|ui| {
        for (day, list) in &groups {
            let wd = weekday_short_zh(day.weekday().num_days_from_monday() as usize);
            let rel = if *day == today {
                "今天 · "
            } else if *day == add_days_signed(today, 1) {
                "明天 · "
            } else {
                ""
            };
            ui.column().w_fill().gap(6).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let hdr = ui
                        .text(format!("{rel}{} {wd}", day.format("%Y年%m月%d日")))
                        .text_size(13)
                        .font_semibold();
                    if *day == today {
                        hdr.text_color(t.accent);
                    } else {
                        hdr.muted();
                    }
                    ui.separator();
                });

                for ev in list {
                    let c = event_color(ev.color);
                    let is_sel = selected_event_id == Some(ev.event_id);
                    let row_bg = if is_sel {
                        t.surface.mix(t.accent, if dark { 0.18 } else { 0.08 })
                    } else {
                        t.surface
                    };
                    let ev_aria = format!(
                        "日程 {} {}",
                        ev.title,
                        format_short_clock_range(ev.start_ts, ev.end_ts, ev.all_day)
                    );
                    let resp = ui
                        .add(AriaClickBox(|ui: &mut Ui<'_>| {
                            let (_, r) = ui
                                .row()
                                .w_fill()
                                .px(12)
                                .py(10)
                                .gap(12)
                                .items_center()
                                .rounded(10)
                                .bg(row_bg)
                                .border(
                                    1,
                                    if is_sel {
                                        t.accent.alpha(0.55)
                                    } else {
                                        t.border
                                    },
                                )
                                .hover(|s| s.bg(t.surface.mix(t.muted, 0.45)))
                                .children_with_response(|ui| {
                                    ui.column().w(4).h(34).rounded(2).bg(c).children(|_| {});
                                    ui.column().w(96).gap(2).children(|ui| {
                                        ui.text(format_short_clock_range(
                                            ev.start_ts,
                                            ev.end_ts,
                                            ev.all_day,
                                        ))
                                        .text_size(12)
                                        .font_medium()
                                        .tabular_nums(true);
                                        ui.text(&ev.calendar_name).text_size(11).muted().truncate();
                                    });
                                    ui.column().fill().gap(3).children(|ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.text(&ev.title).text_sm().font_semibold().truncate();
                                            if ev.is_recurring {
                                                ui.icon(IconName::Repeat)
                                                    .size(12)
                                                    .text_color(t.muted_foreground);
                                            }
                                        });
                                        if !ev.location.trim().is_empty() {
                                            ui.row().gap(4).items_center().children(|ui| {
                                                ui.icon(IconName::MapPin)
                                                    .size(11)
                                                    .text_color(t.muted_foreground);
                                                ui.text(ev.location.trim())
                                                    .text_size(11)
                                                    .muted()
                                                    .truncate();
                                            });
                                        }
                                    });
                                    if let Some(url) = &ev.meeting_url
                                        && motion::animated_action(
                                            ui,
                                            ("agenda-join", ev.event_id, ev.start_ts),
                                            false,
                                            reduced_motion,
                                            |ui| {
                                                ui.button("入会")
                                                    .icon(IconName::Video)
                                                    .small()
                                                    .outline()
                                                    .response()
                                            },
                                        )
                                        .clicked()
                                    {
                                        *action = CalendarUiAction::OpenMeetingUrl(url.clone());
                                    }
                                });
                            r
                        }))
                        .aria_role(Role::Button)
                        .aria_label(ev_aria)
                        .response();
                    if resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    if resp.clicked() && matches!(action, CalendarUiAction::None) {
                        open_event = Some((ev.event_id, *day));
                    }
                }
            });
        }
    });

    if let Some((eid, day)) = open_event {
        state.selected_event_id = Some(eid);
        state.selected_date = day;
        state.cached_window = None;
    }
}

/// 右侧可收起日程详情面板。
fn render_event_detail_drawer(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    ev: &mail_core::calendar::model::CalendarEvent,
    reduced_motion: bool,
    action: &mut CalendarUiAction,
) {
    let t = ui.theme();
    let cal_opt = state.calendars.iter().find(|c| c.id == ev.calendar_id);
    let cal_name = cal_opt.map_or("我的日程", |c| c.name.as_str());
    let cal_color = cal_opt.map_or(0x2563EB, |c| c.color);
    let read_only = cal_opt.is_some_and(|c| c.read_only);
    let c = event_color(cal_color);

    let mut close_clicked = false;
    let mut edit_clicked = false;
    let mut delete_clicked = false;

    ui.column().w(DETAIL_DRAWER_W).h_fill().children(|ui| {
        // 顶部操作栏
        ui.row()
            .w_fill()
            .h(46)
            .px(12)
            .gap(4)
            .items_center()
            .children(|ui| {
                ui.row().size(10, 10).rounded(5).bg(c).children(|_| {});
                ui.text(cal_name).text_size(12).muted().truncate();
                ui.spacer();
                if !read_only
                    && motion::animated_action(ui, "cal-det-edit", false, reduced_motion, |ui| {
                        ui.button("编辑日程")
                            .icon(IconName::Edit)
                            .small()
                            .ghost()
                            .icon_only()
                            .tooltip("编辑日程")
                            .response()
                    })
                    .clicked()
                {
                    edit_clicked = true;
                }
                if motion::animated_action(ui, "cal-det-export", false, reduced_motion, |ui| {
                    ui.button("导出 .ics")
                        .icon(IconName::Download)
                        .small()
                        .ghost()
                        .icon_only()
                        .tooltip("导出为 .ics 日历文件")
                        .response()
                })
                .clicked()
                {
                    *action = CalendarUiAction::RequestExportEvent(ev.id);
                }
                if !read_only
                    && motion::animated_action(ui, "cal-det-del", false, reduced_motion, |ui| {
                        ui.button("删除日程")
                            .icon(IconName::Trash)
                            .small()
                            .ghost()
                            .icon_only()
                            .tooltip("删除日程")
                            .response()
                    })
                    .clicked()
                {
                    delete_clicked = true;
                }
                if ui
                    .button("关闭详情")
                    .icon(IconName::Close)
                    .small()
                    .ghost()
                    .icon_only()
                    .tooltip("收起详情")
                    .clicked()
                {
                    close_clicked = true;
                }
            });
        ui.separator();

        // 详情正文。来自邮件的文字常带整行下划线或超长链接，而文本默认不会窄于其中最长的
        // 不可断片段，会把整段撑出抽屉；`w_fill` 让它按抽屉宽度折行。
        ui.scroll().fill().p(DETAIL_PAD).gap(12).children(|ui| {
            ui.text(&ev.title).text_size(16).font_semibold().w_fill();

            // 时间与重复规则
            ui.row().w_fill().gap(8).items_start().children(|ui| {
                ui.icon(IconName::Clock)
                    .size(14)
                    .text_color(t.muted_foreground);
                ui.column().fill().gap(3).children(|ui| {
                    ui.text(format_event_time_range(ev.start_ts, ev.end_ts, ev.all_day))
                        .text_sm()
                        .tabular_nums(true);
                    if let Some(rr) = ev.rrule.as_deref().filter(|s| !s.trim().is_empty()) {
                        let desc = RecurrenceRule::parse(rr)
                            .map(|r| r.describe_zh())
                            .unwrap_or_else(|| rr.to_owned());
                        ui.row().gap(4).items_center().children(|ui| {
                            ui.icon(IconName::Repeat).size(12).text_color(t.accent);
                            ui.text(desc).text_size(12).text_color(t.accent);
                        });
                    }
                });
            });

            // 提醒
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(IconName::Bell)
                    .size(14)
                    .text_color(t.muted_foreground);
                ui.text(format_reminder_label(ev.reminder_mins))
                    .text_sm()
                    .muted();
            });

            // 地点
            if !ev.location.trim().is_empty() {
                ui.row()
                    .w_fill()
                    .gap(DETAIL_ICON_GAP)
                    .items_start()
                    .children(|ui| {
                        ui.icon(IconName::MapPin)
                            .size(DETAIL_ICON)
                            .text_color(t.muted_foreground);
                        // 横向排列时 `w_fill` 仍受最长片段限制，需由外层列封顶宽度。
                        let text_w =
                            DETAIL_DRAWER_W - DETAIL_PAD * 2.0 - DETAIL_ICON - DETAIL_ICON_GAP;
                        ui.column().fill().max_w(text_w).children(|ui| {
                            ui.text(ev.location.trim()).text_sm().selectable().w_fill();
                        });
                    });
            }

            // 在线会议链接
            if let Some(url) = &ev.meeting_url {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Video).size(14).text_color(t.accent);
                    if motion::animated_action(ui, "cal-det-join", false, reduced_motion, |ui| {
                        ui.button("加入在线会议")
                            .icon(IconName::ExternalLink)
                            .small()
                            .primary()
                            .tooltip(url.as_str())
                            .response()
                    })
                    .clicked()
                    {
                        *action = CalendarUiAction::OpenMeetingUrl(url.clone());
                    }
                });
            }

            // 来源邮件跳转
            if let Some(mid) = ev.source_message_id {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Mail).size(14).text_color(t.accent);
                    if motion::animated_action(ui, "cal-det-msg", false, reduced_motion, |ui| {
                        ui.button("查看关联邮件")
                            .icon(IconName::ArrowUpRight)
                            .small()
                            .outline()
                            .response()
                    })
                    .clicked()
                    {
                        *action = CalendarUiAction::JumpToMessage(mid);
                    }
                });
            }

            // 组织者与参会人
            if ev.organizer.is_some() || !ev.attendees.is_empty() {
                ui.separator();
                ui.column().w_fill().gap(6).children(|ui| {
                    if let Some(org) = &ev.organizer {
                        ui.text(format!("组织者：{}", org.display_label()))
                            .text_size(12)
                            .muted()
                            .w_fill();
                    }
                    if !ev.attendees.is_empty() {
                        ui.text(format!("参会人（{}）", ev.attendees.len()))
                            .text_size(12)
                            .font_semibold();
                        for att in &ev.attendees {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text(att.short_label()).text_size(12).truncate();
                                ui.spacer();
                                ui.text(att.status.label()).text_size(11).muted();
                            });
                        }
                    }
                });
            }

            // 备注正文
            if !ev.description.trim().is_empty() {
                ui.separator();
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.text("备注").text_size(12).font_semibold().muted();
                    ui.text(ev.description.trim())
                        .text_sm()
                        .selectable()
                        .w_fill();
                });
            }
        });
    });

    if close_clicked {
        state.selected_event_id = None;
        state.selected_event_detail = None;
    } else if edit_clicked {
        state.editor = Some(EventEditorDraft::from_event(ev));
        ui.open_dialog(EVENT_EDITOR_DIALOG);
    } else if delete_clicked {
        state.pending_delete_event = Some((ev.id, ev.title.clone()));
        ui.open_dialog(super::DELETE_EVENT_DIALOG);
    }
}

fn period_heading(view: CalendarViewMode, anchor: NaiveDate) -> String {
    match view {
        CalendarViewMode::Month => format!("{} 年 {} 月", anchor.year(), anchor.month()),
        CalendarViewMode::Week => {
            let mon = week_monday(anchor);
            let sun = add_days_signed(mon, 6);
            if mon.year() == sun.year() && mon.month() == sun.month() {
                format!(
                    "{} 年 {} 月 {} 日 – {} 日",
                    mon.year(),
                    mon.month(),
                    mon.day(),
                    sun.day()
                )
            } else {
                format!(
                    "{} – {}",
                    mon.format("%Y年%m月%d日"),
                    sun.format("%m月%d日")
                )
            }
        }
        CalendarViewMode::Day => {
            let wd = weekday_short_zh(anchor.weekday().num_days_from_monday() as usize);
            format!(
                "{} 年 {} 月 {} 日 · {wd}",
                anchor.year(),
                anchor.month(),
                anchor.day()
            )
        }
        CalendarViewMode::Agenda => format!("日程清单（{} 起）", anchor.format("%Y-%m-%d")),
    }
}
