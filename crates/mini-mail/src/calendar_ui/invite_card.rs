//! 邮件阅读区嵌入式「会议邀请卡片」（RFC 5545 / RFC 6047 iMIP）。
//!
//! 展示会议主题、时间（含本地换算与原始时区）、重复规则、地点、会议链接、组织者、
//! 与本地已有日程的时间冲突提醒，以及一键「接受 / 暂定 / 拒绝 / 加入我的日历」操作。

use cpui::{IconName, Ui};
use mail_core::calendar::model::{
    CalendarEventId, CalendarInvite, EventOccurrence, InviteMethod, ParticipationStatus,
};
use mail_core::calendar::rrule::RecurrenceRule;

use crate::motion;

use super::{format_event_time_range, format_short_clock_range};

/// 会议邀请卡片本帧交互动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InviteCardAction {
    None,
    /// 回复并写入本地日历（接受 / 暂定 / 拒绝）。
    Respond(ParticipationStatus),
    /// 已应答后重新展开「接受 / 暂定 / 拒绝」。
    ChangeResponse,
    /// 不发回复邮件，仅静默导入到本地日历。
    SaveToCalendarOnly,
    /// 直接在日历视图中打开已保存的该场日程。
    OpenInCalendar(CalendarEventId),
    /// 打开会议链接（经主窗口安全确认）。
    OpenMeetingUrl(String),
}

fn rsvp_icon(status: ParticipationStatus) -> IconName {
    match status {
        ParticipationStatus::Accepted => IconName::Check,
        ParticipationStatus::Tentative | ParticipationStatus::NeedsAction => IconName::Help,
        ParticipationStatus::Declined => IconName::Close,
    }
}

/// 渲染阅读区会议邀请卡片。
///
/// 已应答时动作栏只显示结果与「更改回复」；`rsvp_reopened` 为真时重新展开三个应答按钮。
#[allow(clippy::too_many_arguments)]
pub fn render_invite_card(
    ui: &mut Ui<'_>,
    invite: &CalendarInvite,
    saved_event_id: Option<CalendarEventId>,
    saved_status: Option<ParticipationStatus>,
    rsvp_reopened: bool,
    conflicts: &[EventOccurrence],
    reduced_motion: bool,
) -> InviteCardAction {
    let mut action = InviteCardAction::None;
    let t = ui.theme();
    let dark = t.is_dark();
    let ev = &invite.event;

    let is_cancel = invite.method == InviteMethod::Cancel;
    let accent = if is_cancel { t.danger } else { t.accent };
    let card_bg = t.background.mix(accent, if dark { 0.14 } else { 0.055 });
    let border_col = accent.alpha(if dark { 0.36 } else { 0.24 });
    let responded = saved_status.and_then(|st| {
        let col = match st {
            ParticipationStatus::Accepted => t.success,
            ParticipationStatus::Tentative => t.warning,
            ParticipationStatus::Declined => t.danger,
            ParticipationStatus::NeedsAction => return None,
        };
        Some((st, col))
    });

    ui.row().w_fill().px(24).pt(12).children(|ui| {
        ui.column()
            .w_fill()
            .p(14)
            .gap(10)
            .rounded(10)
            .bg(card_bg)
            .border(1, border_col)
            .children(|ui| {
                // 标题行 + 方法徽标 + 当前响应态徽标
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.row()
                        .size(28, 28)
                        .center()
                        .rounded(7)
                        .bg(accent.alpha(if dark { 0.24 } else { 0.14 }))
                        .children(|ui| {
                            ui.icon(IconName::CalendarCheck).size(15).text_color(accent);
                        });
                    ui.column().fill().gap(2).children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.row()
                                .px(6)
                                .py(1)
                                .rounded(4)
                                .bg(accent.alpha(if dark { 0.22 } else { 0.12 }))
                                .children(|ui| {
                                    ui.text(invite.method.badge_label())
                                        .text_size(11)
                                        .font_semibold()
                                        .text_color(accent);
                                });
                            if let Some((st, badge_col)) = responded {
                                ui.row()
                                    .px(6)
                                    .py(1)
                                    .rounded(4)
                                    .bg(badge_col.alpha(if dark { 0.22 } else { 0.12 }))
                                    .children(|ui| {
                                        ui.text(st.label())
                                            .text_size(11)
                                            .font_medium()
                                            .text_color(badge_col);
                                    });
                            }
                        });
                        ui.text(&ev.title).text_size(14).font_semibold().truncate();
                    });
                    if let Some(eid) = saved_event_id
                        && motion::animated_action(
                            ui,
                            ("invite-open-cal", eid),
                            false,
                            reduced_motion,
                            |ui| {
                                ui.button("在日历中查看")
                                    .icon(IconName::Calendar)
                                    .small()
                                    .ghost()
                                    .response()
                            },
                        )
                        .clicked()
                    {
                        action = InviteCardAction::OpenInCalendar(eid);
                    }
                });

                // 时间、重复、地点、组织者元数据
                ui.column().w_fill().gap(5).children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Clock)
                            .size(13)
                            .text_color(t.muted_foreground);
                        ui.text(format_event_time_range(ev.start_ts, ev.end_ts, ev.all_day))
                            .text_sm()
                            .tabular_nums(true);
                        if let Some(tz) = ev.tzid.as_deref() {
                            ui.text(format!("（原始时区：{tz}）")).text_size(11).muted();
                        }
                    });
                    if let Some(rr) = ev.rrule.as_deref().filter(|s| !s.trim().is_empty()) {
                        let desc = RecurrenceRule::parse(rr)
                            .map(|r| r.describe_zh())
                            .unwrap_or_else(|| rr.to_owned());
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Repeat).size(13).text_color(t.accent);
                            ui.text(desc).text_size(12).text_color(t.accent);
                        });
                    }
                    if !ev.location.trim().is_empty() {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::MapPin)
                                .size(13)
                                .text_color(t.muted_foreground);
                            ui.text(ev.location.trim()).text_size(12).muted().truncate();
                        });
                    }
                    if let Some(org) = &ev.organizer {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::User)
                                .size(13)
                                .text_color(t.muted_foreground);
                            ui.text(format!("组织者：{}", org.display_label()))
                                .text_size(12)
                                .muted()
                                .truncate();
                        });
                    }
                });

                // 本地时间冲突预警条
                if !conflicts.is_empty() && !is_cancel {
                    let first = &conflicts[0];
                    let extra = if conflicts.len() > 1 {
                        format!(" 等 {} 项日程", conflicts.len())
                    } else {
                        String::new()
                    };
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(6)
                        .gap(6)
                        .items_center()
                        .rounded(6)
                        .bg(t.warning.alpha(if dark { 0.18 } else { 0.12 }))
                        .border(1, t.warning.alpha(0.38))
                        .children(|ui| {
                            ui.icon(IconName::Warning).size(13).text_color(t.warning);
                            ui.text(format!(
                                "与本地日程「{}」（{}）{extra}时间冲突",
                                first.title,
                                format_short_clock_range(
                                    first.start_ts,
                                    first.end_ts,
                                    first.all_day
                                )
                            ))
                            .text_size(12)
                            .text_color(t.warning)
                            .truncate();
                        });
                }

                // RSVP 动作栏
                ui.flow().w_fill().gap(8).items_center().children(|ui| {
                    if !is_cancel
                        && matches!(invite.method, InviteMethod::Request | InviteMethod::Counter)
                    {
                        if let Some((st, col)) = responded.filter(|_| !rsvp_reopened) {
                            // 已应答：收起三个按钮，只留结果与「更改回复」。结果放在最左，
                            // 双击「接受」时第二下落在静态文字上，不会误触其他按钮。
                            ui.row().h(28).px(4).gap(5).items_center().children(|ui| {
                                ui.icon(rsvp_icon(st)).size(14).text_color(col);
                                ui.text(st.label()).text_sm().font_medium().text_color(col);
                            });
                            if motion::animated_action(
                                ui,
                                "invite-rsvp-change",
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button("更改回复")
                                        .icon(IconName::Edit)
                                        .small()
                                        .ghost()
                                        .tooltip("重新选择并再次回复组织者")
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                action = InviteCardAction::ChangeResponse;
                            }
                        } else {
                            for (st, label) in [
                                (ParticipationStatus::Accepted, "接受"),
                                (ParticipationStatus::Tentative, "暂定"),
                                (ParticipationStatus::Declined, "拒绝"),
                            ] {
                                if motion::animated_action(
                                    ui,
                                    ("invite-rsvp", st as u8),
                                    false,
                                    reduced_motion,
                                    |ui| {
                                        ui.button(label)
                                            .icon(rsvp_icon(st))
                                            .small()
                                            .outline()
                                            .response()
                                    },
                                )
                                .clicked()
                                {
                                    action = InviteCardAction::Respond(st);
                                }
                            }
                        }
                    }

                    if saved_event_id.is_none()
                        && !is_cancel
                        && motion::animated_action(
                            ui,
                            "invite-save-only",
                            false,
                            reduced_motion,
                            |ui| {
                                ui.button("仅加入日历")
                                    .icon(IconName::Calendar)
                                    .small()
                                    .ghost()
                                    .response()
                            },
                        )
                        .clicked()
                    {
                        action = InviteCardAction::SaveToCalendarOnly;
                    }

                    if let Some(url) = &ev.meeting_url
                        && motion::animated_action(
                            ui,
                            "invite-open-meeting",
                            false,
                            reduced_motion,
                            |ui| {
                                ui.button("打开会议链接")
                                    .icon(IconName::Video)
                                    .small()
                                    .ghost()
                                    .tooltip(url.as_str())
                                    .response()
                            },
                        )
                        .clicked()
                    {
                        action = InviteCardAction::OpenMeetingUrl(url.clone());
                    }
                });
            });
    });

    action
}
