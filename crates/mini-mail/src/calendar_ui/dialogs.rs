//! 日历弹窗：新建/编辑日程弹窗、添加/同步日历向导（本地 / ICS / CalDAV / Google & Outlook OAuth）、删除确认框。

use std::path::Path;
use std::sync::mpsc;

use chrono::{NaiveDateTime, NaiveTime, Utc};
use cpui::{Color, IconName, Ui, Waker};
use mail_core::calendar::caldav::CalDavAuth;
use mail_core::calendar::ics::detect_meeting_url;
use mail_core::calendar::ics_sub::normalize_subscription_url;
use mail_core::calendar::model::{
    Attendee, CALDAV_PRESETS, CALENDAR_PALETTE, Calendar, CalendarEvent, CalendarKind, EventStatus,
    ParticipationStatus, guess_caldav_url_for_email,
};
use mail_core::calendar::rrule::RECURRENCE_PRESETS;
use mail_core::calendar::sync::{
    discover_caldav_blocking, discover_google_calendars_blocking,
    discover_microsoft_calendars_blocking, probe_ics_subscription_blocking,
};
use mail_core::calendar::tz::local_naive_to_utc_ts;
use mail_core::model::{Account, AuthMethod, OAuthProvider};
use mail_core::oauth::{OAuthConfig, authorize_loopback_blocking, cancel_pair};
use mail_core::smtp::parse_recipient_input;
use mail_core::vault::{Credential, Vault};

use crate::motion;

use super::{
    ADD_CALENDAR_DIALOG, AddCalendarTab, CalendarUiAction, CalendarUiState, DELETE_CALENDAR_DIALOG,
    DELETE_EVENT_DIALOG, EVENT_EDITOR_DIALOG, ProbeResult, REMINDER_OPTIONS, add_days_signed,
    cpui_to_naive_date, event_color, oauth_provider_label,
};

/// 渲染所有日历相关模态弹窗与确认对话框。
#[allow(clippy::too_many_arguments)]
pub fn render_calendar_dialogs(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    accounts: &[Account],
    data_dir: &Path,
    demo_mode: bool,
    waker: Option<Waker>,
    reduced_motion: bool,
) -> CalendarUiAction {
    let mut action = CalendarUiAction::None;

    poll_probe_channel(state, &mut action);
    render_event_editor_dialog(ui, state, reduced_motion, &mut action);
    render_add_calendar_dialog(
        ui,
        state,
        accounts,
        data_dir,
        demo_mode,
        waker,
        reduced_motion,
        &mut action,
    );
    render_delete_event_confirm(ui, state, &mut action);
    render_delete_calendar_confirm(ui, state, &mut action);

    action
}

fn poll_probe_channel(state: &mut CalendarUiState, action: &mut CalendarUiAction) {
    let Some(rx) = &state.add_wizard.probe_rx else {
        return;
    };
    let Ok(res) = rx.try_recv() else {
        return;
    };
    state.add_wizard.probing = false;
    state.add_wizard.probe_rx = None;
    state.add_wizard.oauth_cancel = None;
    match res {
        ProbeResult::IcsSub(Ok((cal_name, count))) => {
            if state.add_wizard.sub_name.trim().is_empty()
                && let Some(n) = cal_name
            {
                state.add_wizard.sub_name = n;
            }
            state.add_wizard.sub_probe_info = Some(format!("验证通过，共解析到 {count} 条日程"));
            state.add_wizard.error = None;
        }
        ProbeResult::IcsSub(Err(err)) => {
            state.add_wizard.sub_probe_info = None;
            state.add_wizard.error = Some(err);
        }
        ProbeResult::CalDav(Ok(list)) => {
            state.add_wizard.status_hint =
                Some(format!("已发现 {} 本 CalDAV 日历，请勾选导入", list.len()));
            state.add_wizard.caldav_discovered = list.into_iter().map(|c| (c, true)).collect();
            state.add_wizard.error = None;
        }
        ProbeResult::CalDav(Err(err)) => {
            state.add_wizard.error = Some(err);
        }
        ProbeResult::Google(Ok(list)) => {
            state.add_wizard.cloud_needs_reauth = false;
            state.add_wizard.status_hint =
                Some(format!("已发现 {} 本 Google 日历，请勾选同步", list.len()));
            state.add_wizard.google_discovered = list
                .into_iter()
                .map(|c| {
                    let pick = c.primary;
                    (c, pick)
                })
                .collect();
            state.add_wizard.error = None;
        }
        ProbeResult::Google(Err(err)) => {
            state.add_wizard.cloud_needs_reauth =
                err.contains("授权") || err.contains("401") || err.contains("403");
            state.add_wizard.error = Some(err);
        }
        ProbeResult::Microsoft(Ok(list)) => {
            state.add_wizard.cloud_needs_reauth = false;
            state.add_wizard.status_hint =
                Some(format!("已发现 {} 本 Outlook 日历，请勾选同步", list.len()));
            state.add_wizard.ms_discovered = list
                .into_iter()
                .map(|c| {
                    let pick = c.is_default;
                    (c, pick)
                })
                .collect();
            state.add_wizard.error = None;
        }
        ProbeResult::Microsoft(Err(err)) => {
            state.add_wizard.cloud_needs_reauth =
                err.contains("授权") || err.contains("401") || err.contains("403");
            state.add_wizard.error = Some(err);
        }
        ProbeResult::OAuthReauth(acc_id, Ok(cred)) => {
            state.add_wizard.cloud_needs_reauth = false;
            state.add_wizard.error = None;
            state.add_wizard.status_hint =
                Some("日历授权成功！请点击「拉取云端日历」选择要同步的日历本。".into());
            *action = CalendarUiAction::OAuthReauthCompleted(acc_id, cred);
        }
        ProbeResult::OAuthReauth(_, Err(err)) => {
            state.add_wizard.error = Some(err);
        }
    }
}

/// 新建 / 编辑日程弹窗。
fn render_event_editor_dialog(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    reduced_motion: bool,
    action: &mut CalendarUiAction,
) {
    let Some(mut draft) = state.editor.take() else {
        return;
    };
    let writable_cals: Vec<(i64, String)> = state
        .calendars
        .iter()
        .filter(|c| !c.read_only)
        .map(|c| (c.id, c.name.clone()))
        .collect();
    if writable_cals.is_empty() {
        ui.close_dialog(EVENT_EDITOR_DIALOG);
        return;
    }
    if !writable_cals.iter().any(|(id, _)| *id == draft.calendar_id) {
        draft.calendar_id = writable_cals[0].0;
    }

    let is_edit = draft.editing_id.is_some();
    let title_str = if is_edit {
        "编辑日程"
    } else {
        "新建日程"
    };
    let mut keep_open = true;
    let mut submit = false;

    ui.dialog(EVENT_EDITOR_DIALOG)
        .title(title_str)
        .children(|ui| {
            let t = ui.theme();
            ui.column().w_fill().gap(10).children(|ui| {
                ui.scroll()
                    .w_fill()
                    .max_h(440)
                    .pr(4)
                    .gap(10)
                    .children(|ui| {
                        // 标题
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.text("日程标题").text_size(12).font_medium().muted();
                            let inp = ui
                                .text_input(&mut draft.title)
                                .placeholder("例如：Q4 产品路线图评审")
                                .aria_label("日程标题")
                                .w_fill()
                                .response();
                            if draft.focus_title {
                                draft.focus_title = false;
                                ui.focus(&inp);
                            }
                        });

                        // 所属日历 + 全天开关
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            ui.column().fill().gap(4).children(|ui| {
                                ui.text("日历").text_size(12).font_medium().muted();
                                ui.select(&mut draft.calendar_id, &writable_cals).w_fill();
                            });
                            ui.column().pt(18).children(|ui| {
                                ui.checkbox(&mut draft.all_day, "全天日程");
                            });
                        });

                        // 起止时间（分两行排列，确保 date_picker 与带步进按钮的 time_input 始终完整露出）
                        ui.column().w_fill().gap(8).children(|ui| {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.row().w(34).children(|ui| {
                                    ui.text("开始").text_size(12).font_medium().muted();
                                });
                                ui.date_picker(&mut draft.start_date)
                                    .placeholder("开始日期")
                                    .w(146);
                                if !draft.all_day {
                                    ui.time_input(&mut draft.start_time).step(15);
                                }
                            });
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.row().w(34).children(|ui| {
                                    ui.text("结束").text_size(12).font_medium().muted();
                                });
                                ui.date_picker(&mut draft.end_date)
                                    .placeholder("结束日期")
                                    .w(146);
                                if !draft.all_day {
                                    ui.time_input(&mut draft.end_time).step(15);
                                }
                            });
                        });

                        // 重复规则 & 提前提醒
                        let mut rrule_opts: Vec<(String, &'static str)> = RECURRENCE_PRESETS
                            .iter()
                            .map(|(k, v)| ((*k).to_owned(), *v))
                            .collect();
                        rrule_opts.push(("__custom__".into(), "自定义 RRULE…"));

                        ui.row().w_fill().gap(10).children(|ui| {
                            ui.column().fill().gap(4).children(|ui| {
                                ui.text("重复").text_size(12).font_medium().muted();
                                ui.select(&mut draft.rrule_preset, &rrule_opts).w_fill();
                            });
                            ui.column().fill().gap(4).children(|ui| {
                                ui.text("提醒").text_size(12).font_medium().muted();
                                ui.select(&mut draft.reminder_mins, REMINDER_OPTIONS)
                                    .w_fill();
                            });
                        });

                        if draft.rrule_preset == "__custom__" {
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.text("自定义 RFC 5545 RRULE")
                                    .text_size(12)
                                    .font_medium()
                                    .muted();
                                ui.text_input(&mut draft.custom_rrule)
                                    .placeholder("例如：FREQ=WEEKLY;BYDAY=TU,TH;COUNT=8")
                                    .w_fill();
                            });
                        }

                        // 地点与会议链接
                        ui.row().w_fill().gap(10).children(|ui| {
                            ui.column().fill().gap(4).children(|ui| {
                                ui.text("地点").text_size(12).font_medium().muted();
                                ui.text_input(&mut draft.location)
                                    .placeholder("会议室或线上")
                                    .aria_label("日程地点")
                                    .icon(IconName::MapPin)
                                    .w_fill();
                            });
                            ui.column().fill().gap(4).children(|ui| {
                                ui.text("在线会议链接（可选）")
                                    .text_size(12)
                                    .font_medium()
                                    .muted();
                                ui.text_input(&mut draft.meeting_url)
                                    .placeholder("https://meeting.tencent.com/...")
                                    .aria_label("在线会议链接")
                                    .icon(IconName::Video)
                                    .w_fill();
                            });
                        });

                        // 参会人 + 发送会议邀请开关
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.text("参会人邮箱（逗号或分号分隔，可选）")
                                .text_size(12)
                                .font_medium()
                                .muted();
                            ui.text_input(&mut draft.attendees_raw)
                                .placeholder("alice@example.com, 张三 <zhang@example.com>")
                                .aria_label("参会人邮箱")
                                .icon(IconName::Users)
                                .w_fill();
                            if !draft.attendees_raw.trim().is_empty() {
                                ui.checkbox(
                                    &mut draft.send_invite_email,
                                    "保存后向参会人发送会议邀请邮件（iMIP .ics）",
                                );
                            }
                        });

                        // 备注
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.text("备注 / 议程").text_size(12).font_medium().muted();
                            ui.textarea(&mut draft.description)
                                .placeholder("填写议程、会议要点或相关资料…")
                                .aria_label("日程备注")
                                .w_fill()
                                .h(76);
                        });
                    });

                if let Some(err) = &draft.error {
                    ui.row()
                        .w_fill()
                        .p(8)
                        .rounded(6)
                        .bg(t.danger.alpha(0.12))
                        .border(1, t.danger.alpha(0.35))
                        .children(|ui| {
                            ui.text(err).text_sm().text_color(t.danger);
                        });
                }

                ui.separator();

                // 固定底部按钮栏（始终完整露出，不随表单滚动裁切）
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button("取消").ghost().clicked() {
                        keep_open = false;
                    }
                    if motion::animated_action(ui, "cal-ed-save", false, reduced_motion, |ui| {
                        ui.button(if is_edit {
                            "保存修改"
                        } else {
                            "创建日程"
                        })
                        .icon(IconName::Check)
                        .primary()
                        .response()
                    })
                    .clicked()
                    {
                        submit = true;
                    }
                });
            });
        });

    if ui.dialog_dismissed(EVENT_EDITOR_DIALOG) {
        keep_open = false;
    }

    if submit {
        match build_event_from_draft(&draft) {
            Ok(ev) => {
                let send_invite = draft.send_invite_email && !ev.attendees.is_empty();
                *action = CalendarUiAction::SaveEvent {
                    event: Box::new(ev),
                    send_invite_email: send_invite,
                };
                ui.close_dialog(EVENT_EDITOR_DIALOG);
                keep_open = false;
            }
            Err(err) => {
                draft.error = Some(err);
            }
        }
    }

    if keep_open {
        state.editor = Some(draft);
    } else {
        ui.close_dialog(EVENT_EDITOR_DIALOG);
    }
}

fn build_event_from_draft(draft: &super::EventEditorDraft) -> Result<CalendarEvent, String> {
    let title = draft.title.trim();
    if title.is_empty() {
        return Err("请填写日程标题".into());
    }
    let start_d = cpui_to_naive_date(draft.start_date.ok_or("请选择开始日期")?);
    let end_d = cpui_to_naive_date(
        draft
            .end_date
            .unwrap_or_else(|| draft.start_date.unwrap_or_else(cpui::Date::today)),
    );

    let (start_ts, end_ts) = if draft.all_day {
        if end_d < start_d {
            return Err("结束日期不能早于开始日期".into());
        }
        let s = local_naive_to_utc_ts(NaiveDateTime::new(start_d, NaiveTime::MIN));
        // RFC 5545 全天事件的 DTEND 是排他的下一天 00:00
        let e = local_naive_to_utc_ts(NaiveDateTime::new(
            add_days_signed(end_d, 1),
            NaiveTime::MIN,
        ));
        (s, e)
    } else {
        let st = draft.start_time.ok_or("请选择开始时间")?;
        let et = draft.end_time.ok_or("请选择结束时间")?;
        let s_naive = NaiveDateTime::new(
            start_d,
            NaiveTime::from_hms_opt(u32::from(st.hour()), u32::from(st.minute()), 0)
                .ok_or("开始时间无效")?,
        );
        let e_naive = NaiveDateTime::new(
            end_d,
            NaiveTime::from_hms_opt(u32::from(et.hour()), u32::from(et.minute()), 0)
                .ok_or("结束时间无效")?,
        );
        let s = local_naive_to_utc_ts(s_naive);
        let e = local_naive_to_utc_ts(e_naive);
        if e <= s {
            return Err("结束时间必须晚于开始时间".into());
        }
        (s, e)
    };

    let rrule = if draft.rrule_preset == "__custom__" {
        let raw = draft.custom_rrule.trim();
        if raw.is_empty() {
            None
        } else {
            if mail_core::calendar::rrule::RecurrenceRule::parse(raw).is_none() {
                return Err("自定义 RRULE 格式无效（示例：FREQ=WEEKLY;BYDAY=MO,WE）".into());
            }
            Some(raw.strip_prefix("RRULE:").unwrap_or(raw).to_owned())
        }
    } else if draft.rrule_preset.is_empty() {
        None
    } else {
        Some(draft.rrule_preset.clone())
    };

    let attendees: Vec<Attendee> = if draft.attendees_raw.trim().is_empty() {
        Vec::new()
    } else {
        parse_recipient_input(&draft.attendees_raw)
            .map_err(|e| format!("参会人邮箱格式无效：{e}"))?
            .into_iter()
            .map(|a| Attendee::new(a.name, a.email))
            .collect()
    };

    let meeting_url = detect_meeting_url(
        (!draft.meeting_url.trim().is_empty()).then_some(draft.meeting_url.trim()),
        &draft.location,
        &draft.description,
    );

    Ok(CalendarEvent {
        id: draft.editing_id.unwrap_or(0),
        calendar_id: draft.calendar_id,
        uid: draft.uid.clone(),
        remote_href: draft.remote_href.clone(),
        remote_etag: draft.remote_etag.clone(),
        title: title.to_owned(),
        description: draft.description.clone(),
        location: draft.location.trim().to_owned(),
        meeting_url,
        start_ts,
        end_ts,
        all_day: draft.all_day,
        tzid: None,
        rrule,
        exdates: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: None,
        attendees,
        my_status: ParticipationStatus::Accepted,
        reminder_mins: draft.reminder_mins,
        source_message_id: draft.source_message_id,
        sequence: draft.sequence,
        raw_ics: None,
        updated_at: Utc::now().timestamp(),
    })
}

/// 添加 / 同步日历向导弹窗（本地 / ICS 订阅 / CalDAV / Google & Outlook 云端日历）。
#[allow(clippy::too_many_arguments)]
fn render_add_calendar_dialog(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    accounts: &[Account],
    data_dir: &Path,
    demo_mode: bool,
    waker: Option<Waker>,
    reduced_motion: bool,
    action: &mut CalendarUiAction,
) {
    if !state.add_wizard.open {
        return;
    }

    let mut close_now = false;
    let wiz = &mut state.add_wizard;
    let tabs = [
        (AddCalendarTab::Local, "本地日历", IconName::Calendar),
        (AddCalendarTab::IcsSubscription, "网络订阅", IconName::Rss),
        (AddCalendarTab::CalDav, "CalDAV", IconName::Sync),
        (
            AddCalendarTab::CloudOAuth,
            "Google / Outlook",
            IconName::Cloud,
        ),
    ];

    ui.dialog(ADD_CALENDAR_DIALOG)
        .title("添加或同步日历")
        .children(|ui| {
            let t = ui.theme();
            // 顶部 4 分页切换栏
            ui.row().w_fill().gap(6).pb(10).children(|ui| {
                for (tab, label, icon) in tabs {
                    let active = wiz.tab == tab;
                    if motion::animated_action(
                        ui,
                        ("add-cal-tab", tab.index()),
                        active,
                        reduced_motion,
                        |ui| {
                            let b = ui.button(label).icon(icon).small();
                            if active {
                                b.primary().response()
                            } else {
                                b.outline().response()
                            }
                        },
                    )
                    .clicked()
                    {
                        wiz.tab_dir = if tab.index() > wiz.tab.index() { 1 } else { -1 };
                        wiz.tab = tab;
                        wiz.error = None;
                        wiz.status_hint = None;
                    }
                }
            });
            ui.separator();

            let p = motion::enter_on_change(
                ui,
                "add-cal-tab-body",
                wiz.tab,
                0.0,
                motion::slide(),
                reduced_motion,
            );
            let dx = f32::from(wiz.tab_dir) * motion::settle_offset(12.0, p, reduced_motion);

            ui.scroll()
                .w_fill()
                .max_h(440)
                .pt(12)
                .pr(6)
                .gap(12)
                .opacity(p.clamp(0.15, 1.0))
                .offset(dx, 0.0)
                .children(|ui| match wiz.tab {
                    AddCalendarTab::Local => {
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.text("日历名称").text_size(12).font_medium().muted();
                            ui.text_input(&mut wiz.local_name)
                                .placeholder("例如：工作安排 / 家庭与纪念日")
                                .aria_label("本地日历名称")
                                .w_fill();
                        });
                        render_color_swatches(ui, &mut wiz.local_color);
                        ui.row().w_fill().pt(8).gap(8).justify_end().children(|ui| {
                            if ui.button("取消").ghost().clicked() {
                                close_now = true;
                            }
                            if ui.button("创建本地日历").icon(IconName::Plus).primary().clicked() {
                                let name = wiz.local_name.trim();
                                if name.is_empty() {
                                    wiz.error = Some("请输入日历名称".into());
                                } else {
                                    *action = CalendarUiAction::AddCalendars {
                                        items: vec![(
                                            Calendar {
                                                name: name.to_owned(),
                                                color: wiz.local_color,
                                                kind: CalendarKind::Local,
                                                ..Calendar::default()
                                            },
                                            None,
                                        )],
                                    };
                                    close_now = true;
                                }
                            }
                        });
                    }

                    AddCalendarTab::IcsSubscription => {
                        ui.text("订阅公开的 `.ics` 或 `webcal://` 日历链接（如中国法定节假日、团队发布计划），后台将自动定时拉取更新。")
                            .text_size(12)
                            .muted();
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.text("订阅链接（https:// 或 webcal://）")
                                .text_size(12)
                                .font_medium()
                                .muted();
                            ui.row().w_fill().gap(6).children(|ui| {
                                ui.text_input(&mut wiz.sub_url)
                                    .placeholder("https://example.com/holidays.ics")
                                    .aria_label("订阅链接")
                                    .w_fill();
                                if ui
                                    .button(if wiz.probing { "验证中…" } else { "验证链接" })
                                    .outline()
                                    .disabled(wiz.probing || wiz.sub_url.trim().is_empty())
                                    .clicked()
                                {
                                    start_ics_probe(wiz, waker.clone());
                                }
                            });
                        });
                        if let Some(info) = &wiz.sub_probe_info {
                            ui.text(info).text_size(12).text_color(t.success);
                        }
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.text("日历名称").text_size(12).font_medium().muted();
                            ui.text_input(&mut wiz.sub_name)
                                .placeholder("留空时自动尝试读取日历自带名称")
                                .aria_label("订阅日历名称")
                                .w_fill();
                        });
                        render_color_swatches(ui, &mut wiz.sub_color);
                        ui.row().w_fill().pt(8).gap(8).justify_end().children(|ui| {
                            if ui.button("取消").ghost().clicked() {
                                close_now = true;
                            }
                            if ui.button("添加订阅").icon(IconName::Check).primary().clicked() {
                                match normalize_subscription_url(&wiz.sub_url) {
                                    Ok(url) => {
                                        let name = if wiz.sub_name.trim().is_empty() {
                                            "网络订阅日历".to_owned()
                                        } else {
                                            wiz.sub_name.trim().to_owned()
                                        };
                                        *action = CalendarUiAction::AddCalendars {
                                            items: vec![(
                                                Calendar {
                                                    kind: CalendarKind::IcsSubscription,
                                                    name,
                                                    color: wiz.sub_color,
                                                    read_only: true,
                                                    remote_url: Some(url),
                                                    ..Calendar::default()
                                                },
                                                None,
                                            )],
                                        };
                                        close_now = true;
                                    }
                                    Err(err) => wiz.error = Some(format!("{err:#}")),
                                }
                            }
                        });
                    }

                    AddCalendarTab::CalDav => {
                        // 服务商快捷预设
                        ui.flow().w_fill().gap(6).children(|ui| {
                            for p in CALDAV_PRESETS {
                                let sel = wiz.caldav_preset == p.id;
                                let btn = ui.button(p.name).small();
                                if (if sel { btn.primary() } else { btn.outline() }).clicked() {
                                    wiz.caldav_preset = p.id.to_owned();
                                    if !p.url.is_empty() {
                                        wiz.caldav_url = p.url.to_owned();
                                    }
                                    wiz.caldav_discovered.clear();
                                }
                            }
                        });
                        if let Some(preset) =
                            CALDAV_PRESETS.iter().find(|p| p.id == wiz.caldav_preset)
                        {
                            ui.text(preset.hint).text_size(12).muted();
                        }

                        // 快捷复用已有密码/授权码邮箱账户
                        let pw_accounts: Vec<(Option<i64>, String)> = std::iter::once((
                            None,
                            "手动输入用户名与授权码 / 密码".to_owned(),
                        ))
                        .chain(
                            // 经邮件服务器收发的账户在本机没有邮箱凭据，不能复用。
                            accounts
                                .iter()
                                .filter(|a| {
                                    a.source.is_direct() && matches!(a.auth, AuthMethod::Password)
                                })
                                .map(|a| (Some(a.id), format!("复用邮箱凭据：{}", a.title_label()))),
                        )
                        .collect();
                        if pw_accounts.len() > 1 {
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.text("凭据来源").text_size(12).font_medium().muted();
                                if ui
                                    .select(&mut wiz.caldav_account_id, &pw_accounts)
                                    .w_fill()
                                    .changed()
                                    && let Some(aid) = wiz.caldav_account_id
                                    && let Some(acc) = accounts.iter().find(|a| a.id == aid)
                                {
                                    wiz.caldav_username = acc.login.clone();
                                    if let Some(url) = guess_caldav_url_for_email(&acc.email) {
                                        wiz.caldav_url = url.to_owned();
                                    }
                                }
                            });
                        }

                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.text("CalDAV 服务器地址").text_size(12).font_medium().muted();
                            ui.text_input(&mut wiz.caldav_url)
                                .placeholder("https://dav.qq.com/ 或自定义集合 URL")
                                .aria_label("CalDAV 服务器地址")
                                .w_fill();
                        });

                        if wiz.caldav_account_id.is_none() {
                            ui.row().w_fill().gap(8).children(|ui| {
                                ui.column().fill().gap(4).children(|ui| {
                                    ui.text("用户名 / 邮箱").text_size(12).font_medium().muted();
                                    ui.text_input(&mut wiz.caldav_username)
                                        .placeholder("user@qq.com")
                                        .aria_label("CalDAV 用户名")
                                        .w_fill();
                                });
                                ui.column().fill().gap(4).children(|ui| {
                                    ui.text("授权码 / 密码").text_size(12).font_medium().muted();
                                    ui.text_input(&mut wiz.caldav_password)
                                        .password()
                                        .placeholder("填写授权码或专用密码")
                                        .aria_label("CalDAV 密码")
                                        .w_fill();
                                });
                            });
                        }

                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            if ui
                                .button(if wiz.probing {
                                    "正在发现日历…"
                                } else {
                                    "连接并发现日历"
                                })
                                .icon(IconName::Search)
                                .outline()
                                .disabled(wiz.probing || demo_mode)
                                .clicked()
                            {
                                start_caldav_discover(wiz, accounts, data_dir, waker.clone());
                            }
                            if demo_mode {
                                ui.text("演示模式下不发起外网 CalDAV 连接")
                                    .text_size(11)
                                    .muted();
                            }
                        });

                        if !wiz.caldav_discovered.is_empty() {
                            ui.column()
                                .w_fill()
                                .p(10)
                                .gap(6)
                                .rounded(8)
                                .bg(t.muted.alpha(0.45))
                                .children(|ui| {
                                    for (cal, checked) in &mut wiz.caldav_discovered {
                                        let label = if cal.read_only {
                                            format!("{}（只读）", cal.name)
                                        } else {
                                            cal.name.clone()
                                        };
                                        ui.checkbox(checked, label);
                                    }
                                });
                        }

                        ui.row().w_fill().pt(8).gap(8).justify_end().children(|ui| {
                            if ui.button("取消").ghost().clicked() {
                                close_now = true;
                            }
                            let selected_count =
                                wiz.caldav_discovered.iter().filter(|(_, c)| *c).count();
                            if ui
                                .button(format!("导入已选日历（{selected_count}）"))
                                .icon(IconName::Check)
                                .primary()
                                .disabled(selected_count == 0)
                                .clicked()
                            {
                                let standalone_pw = wiz
                                    .caldav_account_id
                                    .is_none()
                                    .then(|| wiz.caldav_password.clone())
                                    .filter(|s| !s.is_empty());
                                let items: Vec<(Calendar, Option<String>)> = wiz
                                    .caldav_discovered
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, (_, ok))| *ok)
                                    .map(|(i, (d, _))| {
                                        (
                                            Calendar {
                                                account_id: wiz.caldav_account_id,
                                                kind: CalendarKind::CalDav,
                                                name: d.name.clone(),
                                                color: d.color.unwrap_or(
                                                    CALENDAR_PALETTE[i % CALENDAR_PALETTE.len()],
                                                ),
                                                read_only: d.read_only,
                                                remote_url: Some(d.url.clone()),
                                                ctag: d.ctag.clone(),
                                                username: (!wiz.caldav_username.trim().is_empty())
                                                    .then(|| wiz.caldav_username.trim().to_owned()),
                                                ..Calendar::default()
                                            },
                                            standalone_pw.clone(),
                                        )
                                    })
                                    .collect();
                                *action = CalendarUiAction::AddCalendars { items };
                                close_now = true;
                            }
                        });
                    }

                    AddCalendarTab::CloudOAuth => {
                        // 经邮件服务器收发的账户在本机没有 OAuth2 令牌，不能用来同步云端日历。
                        let oauth_accounts: Vec<&Account> = accounts
                            .iter()
                            .filter(|a| {
                                a.source.is_direct() && matches!(a.auth, AuthMethod::OAuth2(_))
                            })
                            .collect();
                        let relay_oauth = accounts.iter().any(|a| {
                            !a.source.is_direct() && matches!(a.auth, AuthMethod::OAuth2(_))
                        });
                        if oauth_accounts.is_empty() {
                            ui.column().w_fill().p(16).gap(6).rounded(8).bg(t.muted.alpha(0.4)).children(|ui| {
                                ui.text("尚未添加使用浏览器 OAuth2 登录的 Gmail 或 Outlook 账户。")
                                    .text_sm()
                                    .font_medium();
                                ui.text("请先在主界面的「添加账户」向导里使用浏览器 OAuth2 登录 Gmail 或 Outlook / Microsoft 365，即可在此直接双向同步云端日历。")
                                    .text_size(12)
                                    .muted();
                                if relay_oauth {
                                    ui.text("经邮件服务器收发的账户在本机没有登录凭据，不能用来同步云端日历。")
                                        .text_size(12)
                                        .muted();
                                }
                            });
                        } else {
                            let acc_opts: Vec<(Option<i64>, String)> = oauth_accounts
                                .iter()
                                .map(|a| {
                                    let kind_tag = match a.auth {
                                        AuthMethod::OAuth2(p) => oauth_provider_label(p),
                                        _ => "",
                                    };
                                    (Some(a.id), format!("{} · {kind_tag}", a.title_label()))
                                })
                                .collect();
                            if wiz.cloud_account_id.is_none()
                                || !oauth_accounts
                                    .iter()
                                    .any(|a| Some(a.id) == wiz.cloud_account_id)
                            {
                                wiz.cloud_account_id = Some(oauth_accounts[0].id);
                            }
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.text("选择已登录的 OAuth2 邮箱账户")
                                    .text_size(12)
                                    .font_medium()
                                    .muted();
                                if ui.select(&mut wiz.cloud_account_id, &acc_opts).w_fill().changed()
                                {
                                    wiz.google_discovered.clear();
                                    wiz.ms_discovered.clear();
                                    wiz.cloud_needs_reauth = false;
                                }
                            });

                            let selected_acc = wiz
                                .cloud_account_id
                                .and_then(|aid| oauth_accounts.iter().copied().find(|a| a.id == aid));
                            if let Some(acc) = selected_acc
                                && let AuthMethod::OAuth2(provider) = acc.auth
                            {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    if ui
                                        .button(if wiz.probing {
                                            "正在拉取云端日历…"
                                        } else {
                                            "拉取云端日历列表"
                                        })
                                        .icon(IconName::Cloud)
                                        .outline()
                                        .disabled(wiz.probing || demo_mode)
                                        .clicked()
                                    {
                                        start_cloud_discover(
                                            wiz,
                                            acc.id,
                                            provider,
                                            data_dir,
                                            waker.clone(),
                                        );
                                    }
                                    if wiz.cloud_needs_reauth
                                        && ui
                                            .button("浏览器增量授权日历权限")
                                            .icon(IconName::ExternalLink)
                                            .primary()
                                            .disabled(wiz.probing || demo_mode)
                                            .clicked()
                                    {
                                        start_cloud_reauth(
                                            wiz,
                                            acc,
                                            provider,
                                            data_dir,
                                            waker.clone(),
                                            action,
                                        );
                                    }
                                });

                                if provider == OAuthProvider::Google && !wiz.google_discovered.is_empty()
                                {
                                    ui.column()
                                        .w_fill()
                                        .p(10)
                                        .gap(6)
                                        .rounded(8)
                                        .bg(t.muted.alpha(0.45))
                                        .children(|ui| {
                                            for (g, checked) in &mut wiz.google_discovered {
                                                let lbl = if g.primary {
                                                    format!("{}（主日历）", g.name)
                                                } else {
                                                    g.name.clone()
                                                };
                                                ui.checkbox(checked, lbl);
                                            }
                                        });
                                }
                                if provider == OAuthProvider::Microsoft
                                    && !wiz.ms_discovered.is_empty()
                                {
                                    ui.column()
                                        .w_fill()
                                        .p(10)
                                        .gap(6)
                                        .rounded(8)
                                        .bg(t.muted.alpha(0.45))
                                        .children(|ui| {
                                            for (m, checked) in &mut wiz.ms_discovered {
                                                let lbl = if m.is_default {
                                                    format!("{}（默认日历）", m.name)
                                                } else {
                                                    m.name.clone()
                                                };
                                                ui.checkbox(checked, lbl);
                                            }
                                        });
                                }

                                let sel_n = match provider {
                                    OAuthProvider::Google => {
                                        wiz.google_discovered.iter().filter(|(_, c)| *c).count()
                                    }
                                    OAuthProvider::Microsoft => {
                                        wiz.ms_discovered.iter().filter(|(_, c)| *c).count()
                                    }
                                };
                                ui.row().w_fill().pt(8).gap(8).justify_end().children(|ui| {
                                    if ui.button("取消").ghost().clicked() {
                                        close_now = true;
                                    }
                                    if ui
                                        .button(format!("绑定已选云端日历（{sel_n}）"))
                                        .icon(IconName::Check)
                                        .primary()
                                        .disabled(sel_n == 0)
                                        .clicked()
                                    {
                                        let items: Vec<(Calendar, Option<String>)> = match provider {
                                            OAuthProvider::Google => wiz
                                                .google_discovered
                                                .iter()
                                                .enumerate()
                                                .filter(|(_, (_, ok))| *ok)
                                                .map(|(i, (g, _))| {
                                                    (
                                                        Calendar {
                                                            account_id: Some(acc.id),
                                                            kind: CalendarKind::Google,
                                                            name: g.name.clone(),
                                                            color: g.color.unwrap_or(
                                                                CALENDAR_PALETTE
                                                                    [i % CALENDAR_PALETTE.len()],
                                                            ),
                                                            read_only: g.read_only,
                                                            remote_id: Some(g.remote_id.clone()),
                                                            ..Calendar::default()
                                                        },
                                                        None,
                                                    )
                                                })
                                                .collect(),
                                            OAuthProvider::Microsoft => wiz
                                                .ms_discovered
                                                .iter()
                                                .enumerate()
                                                .filter(|(_, (_, ok))| *ok)
                                                .map(|(i, (m, _))| {
                                                    (
                                                        Calendar {
                                                            account_id: Some(acc.id),
                                                            kind: CalendarKind::Microsoft,
                                                            name: m.name.clone(),
                                                            color: m.color.unwrap_or(
                                                                CALENDAR_PALETTE
                                                                    [i % CALENDAR_PALETTE.len()],
                                                            ),
                                                            read_only: m.read_only,
                                                            remote_id: Some(m.remote_id.clone()),
                                                            ..Calendar::default()
                                                        },
                                                        None,
                                                    )
                                                })
                                                .collect(),
                                        };
                                        *action = CalendarUiAction::AddCalendars { items };
                                        close_now = true;
                                    }
                                });
                            }
                        }
                    }
                });

            if let Some(hint) = &wiz.status_hint {
                ui.text(hint).text_size(12).text_color(t.accent);
            }
            if let Some(err) = &wiz.error {
                ui.row()
                    .w_fill()
                    .p(8)
                    .mt(6)
                    .rounded(6)
                    .bg(t.danger.alpha(0.12))
                    .border(1, t.danger.alpha(0.35))
                    .children(|ui| {
                        ui.text(err).text_size(12).text_color(t.danger);
                    });
            }
        });

    if ui.dialog_dismissed(ADD_CALENDAR_DIALOG) {
        close_now = true;
    }
    if close_now {
        if let Some(cancel) = state.add_wizard.oauth_cancel.take() {
            cancel.cancel();
        }
        state.add_wizard.open = false;
        ui.close_dialog(ADD_CALENDAR_DIALOG);
    }
}

fn render_color_swatches(ui: &mut Ui<'_>, selected: &mut u32) {
    let t = ui.theme();
    ui.column().w_fill().gap(6).children(|ui| {
        ui.text("日历配色").text_size(12).font_medium().muted();
        ui.row().gap(8).items_center().children(|ui| {
            for &hex in CALENDAR_PALETTE {
                let active = (*selected & 0x00ff_ffff) == hex;
                let c = event_color(hex);
                let (_, resp) = ui
                    .row()
                    .size(24, 24)
                    .center()
                    .rounded(12)
                    .bg(c)
                    .border(
                        if active { 2 } else { 0 },
                        if active {
                            t.foreground
                        } else {
                            Color::hex(0x000000).alpha(0.0)
                        },
                    )
                    .children_with_response(|ui| {
                        if active {
                            ui.icon(IconName::Check)
                                .size(12)
                                .text_color(Color::hex(0xffffff));
                        }
                    });
                if resp.clicked() {
                    *selected = hex;
                }
            }
        });
    });
}

fn start_ics_probe(wiz: &mut super::AddCalendarWizardState, waker: Option<Waker>) {
    let url = wiz.sub_url.clone();
    let (tx, rx) = mpsc::channel();
    wiz.probing = true;
    wiz.probe_rx = Some(rx);
    wiz.error = None;
    wiz.sub_probe_info = None;
    std::thread::spawn(move || {
        let res = probe_ics_subscription_blocking(&url)
            .map(|r| (r.calendar_name, r.events.len()))
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(ProbeResult::IcsSub(res));
        if let Some(w) = waker {
            w.wake();
        }
    });
}

fn start_caldav_discover(
    wiz: &mut super::AddCalendarWizardState,
    accounts: &[Account],
    data_dir: &Path,
    waker: Option<Waker>,
) {
    let url = wiz.caldav_url.trim().to_owned();
    let acc_id = wiz.caldav_account_id;
    let manual_user = wiz.caldav_username.trim().to_owned();
    let manual_pw = wiz.caldav_password.clone();
    let acc_login = acc_id
        .and_then(|id| accounts.iter().find(|a| a.id == id))
        .map(|a| a.login.clone());
    let vault_path = data_dir.join("vault.bin");

    let (tx, rx) = mpsc::channel();
    wiz.probing = true;
    wiz.probe_rx = Some(rx);
    wiz.error = None;
    wiz.caldav_discovered.clear();
    std::thread::spawn(move || {
        let auth_res: Result<CalDavAuth, String> = if let Some(aid) = acc_id {
            match Vault::open(&vault_path) {
                Ok(vault) => match vault.get(aid) {
                    Some(Credential::Password { secret }) => Ok(CalDavAuth::Basic {
                        username: acc_login.unwrap_or(manual_user),
                        password: secret.clone(),
                    }),
                    Some(Credential::OAuth2 { access_token, .. }) => {
                        Ok(CalDavAuth::Bearer(access_token.clone()))
                    }
                    None => Err("未找到所选邮箱账户的保存凭据".into()),
                },
                Err(err) => Err(format!("打开凭据文件失败：{err:#}")),
            }
        } else if manual_user.is_empty() || manual_pw.is_empty() {
            Err("请填写 CalDAV 用户名与授权码/密码".into())
        } else {
            Ok(CalDavAuth::Basic {
                username: manual_user,
                password: manual_pw,
            })
        };
        let res = auth_res
            .and_then(|auth| discover_caldav_blocking(&url, &auth).map_err(|e| format!("{e:#}")));
        let _ = tx.send(ProbeResult::CalDav(res));
        if let Some(w) = waker {
            w.wake();
        }
    });
}

fn start_cloud_discover(
    wiz: &mut super::AddCalendarWizardState,
    account_id: i64,
    provider: OAuthProvider,
    data_dir: &Path,
    waker: Option<Waker>,
) {
    let vault_path = data_dir.join("vault.bin");
    let (tx, rx) = mpsc::channel();
    wiz.probing = true;
    wiz.probe_rx = Some(rx);
    wiz.error = None;
    wiz.status_hint = None;
    std::thread::spawn(move || {
        let out = match provider {
            OAuthProvider::Google => ProbeResult::Google(
                discover_google_calendars_blocking(&vault_path, account_id, None)
                    .map_err(|e| format!("{e:#}")),
            ),
            OAuthProvider::Microsoft => ProbeResult::Microsoft(
                discover_microsoft_calendars_blocking(&vault_path, account_id, None)
                    .map_err(|e| format!("{e:#}")),
            ),
        };
        let _ = tx.send(out);
        if let Some(w) = waker {
            w.wake();
        }
    });
}

fn start_cloud_reauth(
    wiz: &mut super::AddCalendarWizardState,
    account: &Account,
    provider: OAuthProvider,
    data_dir: &Path,
    waker: Option<Waker>,
    action: &mut CalendarUiAction,
) {
    let vault_path = data_dir.join("vault.bin");
    let existing = Vault::open(&vault_path)
        .ok()
        .and_then(|v| v.get(account.id).cloned());
    let (cid, csec, old_imap_tok, old_imap_exp) = match existing.as_ref() {
        Some(Credential::OAuth2 {
            client_id,
            client_secret,
            access_token,
            expires_at,
            ..
        }) => (
            if client_id.trim().is_empty() {
                OAuthConfig::env_client_id(provider)
            } else {
                client_id.clone()
            },
            client_secret.clone(),
            access_token.clone(),
            *expires_at,
        ),
        _ => (
            OAuthConfig::env_client_id(provider),
            None,
            String::new(),
            None,
        ),
    };
    if cid.trim().is_empty() {
        wiz.error = Some("缺少该账户对应的 OAuth2 Client ID，请在「更新凭据」中补充。".into());
        return;
    }

    let cfg = OAuthConfig::for_provider_calendar(provider, cid.clone(), csec.as_deref());
    let eff_secret = cfg.client_secret.clone();
    let login_hint = account.email.clone();
    let acc_id = account.id;
    let (cancel, cancel_rx) = cancel_pair();
    let (tx, rx) = mpsc::channel();
    let (url_tx, url_rx) = mpsc::channel::<String>();

    wiz.probing = true;
    wiz.probe_rx = Some(rx);
    wiz.oauth_cancel = Some(cancel);
    wiz.error = None;
    wiz.status_hint = Some("已打开浏览器授权页，请在浏览器中允许日历权限…".into());

    std::thread::spawn(move || {
        let res = authorize_loopback_blocking(
            &cfg,
            Some(&login_hint),
            |url| {
                let _ = url_tx.send(url);
                Ok(())
            },
            cancel_rx,
        )
        .map(|tok| match provider {
            OAuthProvider::Google => tok.into_credential_with_secret(cid, eff_secret),
            OAuthProvider::Microsoft => Credential::OAuth2 {
                provider: OAuthProvider::Microsoft,
                client_id: cid,
                client_secret: eff_secret,
                access_token: old_imap_tok,
                refresh_token: tok.refresh_token,
                expires_at: old_imap_exp,
                graph_access_token: Some(tok.access_token),
                graph_expires_at: Some(tok.expires_at),
            },
        })
        .map_err(|e| format!("{e:#}"));
        let _ = tx.send(ProbeResult::OAuthReauth(acc_id, res));
        if let Some(w) = waker {
            w.wake();
        }
    });

    if let Ok(auth_url) = url_rx.recv_timeout(std::time::Duration::from_secs(2)) {
        *action = CalendarUiAction::OpenUrl(auth_url);
    }
}

fn render_delete_event_confirm(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    action: &mut CalendarUiAction,
) {
    let spec = state
        .pending_delete_event
        .as_ref()
        .map(|(_, title)| motion::AlertDialogSpec {
            title: format!("删除日程「{title}」？"),
            description: "删除后将从本地日历移除；若是云端同步日历，变更也会同步删除远端日程。"
                .into(),
            confirm: "删除".into(),
            cancel: "取消".into(),
            danger: true,
        });
    match motion::retained_alert_dialog(ui, DELETE_EVENT_DIALOG, spec) {
        motion::AlertOutcome::Confirmed => {
            if let Some((eid, _)) = state.pending_delete_event.take() {
                *action = CalendarUiAction::DeleteEvent(eid);
            }
        }
        motion::AlertOutcome::Dismissed => {
            state.pending_delete_event = None;
        }
        motion::AlertOutcome::None => {}
    }
}

fn render_delete_calendar_confirm(
    ui: &mut Ui<'_>,
    state: &mut CalendarUiState,
    action: &mut CalendarUiAction,
) {
    let spec = state
        .pending_delete_calendar
        .as_ref()
        .map(|(_, name)| motion::AlertDialogSpec {
            title: format!("移除日历「{name}」？"),
            description:
                "将移除该日历及其本地缓存的所有日程记录（云端账户服务器上的日历本不会被删除）。"
                    .into(),
            confirm: "移除".into(),
            cancel: "取消".into(),
            danger: true,
        });
    match motion::retained_alert_dialog(ui, DELETE_CALENDAR_DIALOG, spec) {
        motion::AlertOutcome::Confirmed => {
            if let Some((cid, _)) = state.pending_delete_calendar.take() {
                *action = CalendarUiAction::DeleteCalendar(cid);
            }
        }
        motion::AlertOutcome::Dismissed => {
            state.pending_delete_calendar = None;
        }
        motion::AlertOutcome::None => {}
    }
}
