//! 自定义桌面右下角新邮件通知弹窗（可选替代系统原生通知）。
//!
//! - 以 CPUI 无边框透明置顶小窗渲染（`decorations(false)` + `transparent(true)` +
//!   `always_on_top(true)` + `focused(false)` + `skip_taskbar(true)`），弹出时不抢占当前应用键盘焦点；
//! - 识别到验证码时醒目展示验证码并提供「复制」一键复制按钮；
//! - 普通新邮件展示发件人、主题与正文预览，支持「查看邮件」与「标为已读」；
//! - 鼠标悬停卡片期间自动暂停倒计时，避免刚准备点击时弹窗消失。

use std::time::{Duration, Instant};

use cpui::{Color, CursorIcon, IconName, Options, Rect, Theme, Ui, Window};
use mail_core::calendar::model::{CalendarEventId, DueReminder};
use mail_core::model::MessageId;
use mail_core::otp::DetectedOtp;

use crate::app::{avatar_hue, avatar_initial};
use crate::motion;

/// 自定义通知弹窗的逻辑宽度（不含阴影留白）。
pub const CARD_W: f32 = 356.0;
/// 透明窗口四周留白，用于完整容纳柔和卡片投影而不被裁切。
pub const SHADOW_PAD: f32 = 12.0;
/// 多张通知卡片之间的垂直间距。
const CARD_GAP: f32 = 10.0;
/// 窗口外缘距离屏幕工作区右下角的额外边距（加上 SHADOW_PAD 合计 16px）。
const SCREEN_MARGIN: f32 = 4.0;
/// 同时展示的最大卡片数，避免突发大量新邮件把屏幕堆满。
const MAX_VISIBLE_CARDS: usize = 3;
/// 含验证码通知的停留时长（给足切回页面粘贴的时间）。
pub const OTP_CARD_TTL: Duration = Duration::from_secs(30);
/// 日程提醒卡片的停留时长（留足点击入会或稍后提醒的时间）。
pub const REMINDER_CARD_TTL: Duration = Duration::from_secs(30);
/// 普通新邮件通知的停留时长。
pub const NORMAL_CARD_TTL: Duration = Duration::from_secs(10);
/// 点击「复制」后保留「已复制」反馈的收尾时长。
pub const COPIED_DISMISS_DELAY: Duration = Duration::from_millis(1200);
/// 卡片关闭/到期时的滑出淡出收尾时长（180ms 强 ease-out，绝不突兀瞬消）。
const CARD_EXIT_DURATION: Duration = Duration::from_millis(180);

/// 自定义通知弹窗的固定窗口标识。
pub fn popup_window() -> Window {
    Window::named("notify-popup")
}

/// 构造自定义通知弹窗的窗口选项：无边框、透明、置顶、不抢焦点、不占任务栏。
pub fn popup_options(size: (f32, f32)) -> Options {
    Options::new("mini-mail 通知")
        .size(size.0, size.1)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .focused(false)
        .skip_taskbar(true)
}

/// 推入弹窗的一封新邮件摘要。
#[derive(Clone, Debug)]
pub struct IncomingNotice {
    pub message_id: MessageId,
    pub sender: String,
    pub sender_email: String,
    pub subject: String,
    pub preview: String,
    pub otp: Option<DetectedOtp>,
    pub unread: bool,
}

/// 弹窗单帧交互产出的动作，由 [`MailApp`](crate::app::MailApp) 处理。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PopupAction {
    /// 打开主窗口并定位到指定邮件（`None` 表示批量汇总卡，仅唤醒主窗口）。
    OpenMessage(Option<MessageId>),
    /// 已将验证码写入剪贴板（用于触发可选的“复制后自动标为已读”）。
    CopiedOtp {
        message_id: Option<MessageId>,
        code: String,
    },
    /// 用户主动点击「标为已读」。
    MarkRead(MessageId),
    /// 打开主窗口并跳转到日历视图中对应日程。
    OpenCalendarEvent {
        event_id: CalendarEventId,
        occurrence_start: i64,
    },
    /// 将某次日程提醒推迟 5 分钟。
    SnoozeReminder {
        event_id: CalendarEventId,
        occurrence_start: i64,
    },
    /// 从日程提醒卡片打开在线会议链接（经主窗口二次确认后才打开）。
    OpenMeetingLink(String),
}

/// 日程提醒卡片附加元数据。
#[derive(Clone, Debug)]
pub struct ReminderCardMeta {
    pub event_id: CalendarEventId,
    pub occurrence_start: i64,
    pub color: u32,
    pub meeting_url: Option<String>,
}

/// 弹窗里展示的单张通知卡片。
#[derive(Clone, Debug)]
pub struct PopupCard {
    pub key: u64,
    pub message_id: Option<MessageId>,
    pub reminder: Option<ReminderCardMeta>,
    pub sender: String,
    pub sender_email: String,
    pub subject: String,
    pub preview: String,
    pub otp: Option<DetectedOtp>,
    pub unread: bool,
    pub copied: bool,
    pub ttl: Duration,
    pub remaining: Duration,
    last_tick: Instant,
    hovered: bool,
    /// 进入退场动画的起始时刻（`Some` 时卡片禁止交互并平滑右滑淡出，播完后移除）。
    closing_at: Option<Instant>,
}

impl PopupCard {
    fn from_incoming(key: u64, notice: IncomingNotice, now: Instant) -> Self {
        let ttl = if notice.otp.is_some() {
            OTP_CARD_TTL
        } else {
            NORMAL_CARD_TTL
        };
        Self {
            key,
            message_id: Some(notice.message_id),
            reminder: None,
            sender: notice.sender,
            sender_email: notice.sender_email,
            subject: notice.subject,
            preview: notice.preview,
            otp: notice.otp,
            unread: notice.unread,
            copied: false,
            ttl,
            remaining: ttl,
            last_tick: now,
            hovered: false,
            closing_at: None,
        }
    }

    fn from_reminder(key: u64, reminder: &DueReminder, time_hint: String, now: Instant) -> Self {
        let mut preview = time_hint;
        if !reminder.location.trim().is_empty() {
            preview.push_str(" · ");
            preview.push_str(reminder.location.trim());
        }
        Self {
            key,
            message_id: None,
            reminder: Some(ReminderCardMeta {
                event_id: reminder.event_id,
                occurrence_start: reminder.occurrence_start,
                color: reminder.color,
                meeting_url: reminder.meeting_url.clone(),
            }),
            sender: reminder.calendar_name.clone(),
            sender_email: String::new(),
            subject: reminder.title.clone(),
            preview,
            otp: None,
            unread: false,
            copied: false,
            ttl: REMINDER_CARD_TTL,
            remaining: REMINDER_CARD_TTL,
            last_tick: now,
            hovered: false,
            closing_at: None,
        }
    }

    fn batch_summary(key: u64, count: usize, now: Instant) -> Self {
        Self {
            key,
            message_id: None,
            reminder: None,
            sender: "mini-mail".to_owned(),
            sender_email: String::new(),
            subject: format!("收到 {count} 封新邮件"),
            preview: "点击打开收件箱查看全部未读邮件".to_owned(),
            otp: None,
            unread: false,
            copied: false,
            ttl: NORMAL_CARD_TTL,
            remaining: NORMAL_CARD_TTL,
            last_tick: now,
            hovered: false,
            closing_at: None,
        }
    }

    fn exit_progress(&self, now: Instant) -> f32 {
        let Some(start) = self.closing_at else {
            return 0.0;
        };
        let total = CARD_EXIT_DURATION.as_secs_f32().max(0.001);
        let raw = (now.saturating_duration_since(start).as_secs_f32() / total).clamp(0.0, 1.0);
        motion::EASE_OUT.at(raw)
    }

    /// 倒计时剩余比例（`0.0..=1.0`）。
    pub fn progress(&self) -> f32 {
        let total = self.ttl.as_secs_f32().max(0.001);
        (self.remaining.as_secs_f32() / total).clamp(0.0, 1.0)
    }

    fn estimated_height(&self, text_scale: f32) -> f32 {
        let scale = text_scale.max(1.0);
        if self.otp.is_some() {
            (164.0 * scale).ceil()
        } else if self.reminder.is_some() {
            (146.0 * scale).ceil()
        } else if self.preview.trim().is_empty() {
            (118.0 * scale).ceil()
        } else {
            (138.0 * scale).ceil()
        }
    }
}

/// 右下角自定义通知弹窗状态容器。
#[derive(Default)]
pub struct NotifyPopupState {
    next_key: u64,
    cards: Vec<PopupCard>,
    last_window_size: Option<(f32, f32)>,
    last_window_pos: Option<(f32, f32)>,
    /// 上一帧测量到的内容区总高度（含上下 `SHADOW_PAD`）。
    measured_height: Option<f32>,
}

impl NotifyPopupState {
    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    #[cfg(test)]
    pub fn cards(&self) -> &[PopupCard] {
        &self.cards
    }

    /// 窗口关闭时重置几何记忆，保证下次弹出重新贴合当前屏幕工作区。
    pub fn reset_geometry(&mut self) {
        self.last_window_size = None;
        self.last_window_pos = None;
        self.measured_height = None;
    }

    /// 清空全部卡片。
    pub fn clear(&mut self) {
        self.cards.clear();
        self.reset_geometry();
    }

    /// 将指定邮件在弹窗中的未读态同步更新（例如主窗口里已经读过）。
    pub fn mark_message_read(&mut self, message_id: MessageId) {
        for card in &mut self.cards {
            if card.message_id == Some(message_id) {
                card.unread = false;
            }
        }
    }

    /// 批量推入新到达邮件：
    /// - 少于等于 3 封时逐封展示；
    /// - 超过 3 封时优先保留所有含验证码的邮件（最多 2 张），其余普通邮件合并为一条汇总卡，
    ///   绝不让验证码被“收到 N 封新邮件”埋没。
    pub fn push_batch(&mut self, incoming: Vec<IncomingNotice>) {
        self.push_batch_at(incoming, Instant::now());
    }

    pub fn push_batch_at(&mut self, incoming: Vec<IncomingNotice>, now: Instant) {
        if incoming.is_empty() {
            return;
        }
        if incoming.len() <= MAX_VISIBLE_CARDS {
            for item in incoming {
                self.push_single(item, now);
            }
        } else {
            let mut otp_items = Vec::new();
            let mut normal_count = 0usize;
            for item in incoming {
                if item.otp.is_some() {
                    otp_items.push(item);
                } else {
                    normal_count += 1;
                }
            }
            if normal_count > 0 {
                // 若还有额外验证码溢出也计入汇总提示。
                let extra_otp = otp_items.len().saturating_sub(2);
                let total_summary = normal_count + extra_otp;
                self.next_key = self.next_key.wrapping_add(1);
                let key = self.next_key;
                // 替换旧的批量汇总卡，避免叠出多张汇总。
                self.cards.retain(|c| c.message_id.is_some());
                self.cards
                    .push(PopupCard::batch_summary(key, total_summary, now));
            }
            for item in otp_items.into_iter().take(2) {
                self.push_single(item, now);
            }
        }
        self.trim_overflow();
        self.measured_height = None;
    }

    fn push_single(&mut self, item: IncomingNotice, now: Instant) {
        if let Some(existing) = self
            .cards
            .iter_mut()
            .find(|c| c.message_id == Some(item.message_id))
        {
            existing.sender = item.sender;
            existing.sender_email = item.sender_email;
            existing.subject = item.subject;
            existing.preview = item.preview;
            existing.otp = item.otp;
            existing.unread = item.unread;
            existing.copied = false;
            existing.ttl = if existing.otp.is_some() {
                OTP_CARD_TTL
            } else {
                NORMAL_CARD_TTL
            };
            existing.remaining = existing.ttl;
            existing.last_tick = now;
            existing.closing_at = None;
            return;
        }
        self.next_key = self.next_key.wrapping_add(1);
        self.cards
            .push(PopupCard::from_incoming(self.next_key, item, now));
    }

    /// 推入一条到点的日程提醒卡片。
    pub fn push_reminder(&mut self, reminder: &DueReminder, time_hint: String) {
        let now = Instant::now();
        if self.cards.iter().any(|c| {
            c.reminder.as_ref().is_some_and(|r| {
                r.event_id == reminder.event_id && r.occurrence_start == reminder.occurrence_start
            })
        }) {
            return;
        }
        self.next_key = self.next_key.wrapping_add(1);
        self.cards.push(PopupCard::from_reminder(
            self.next_key,
            reminder,
            time_hint,
            now,
        ));
        self.trim_overflow();
        self.measured_height = None;
    }

    /// 超过上限时优先淘汰最早的普通邮件卡片，保住验证码与日程提醒卡片。
    fn trim_overflow(&mut self) {
        while self.cards.len() > MAX_VISIBLE_CARDS {
            if let Some(idx) = self
                .cards
                .iter()
                .position(|c| c.otp.is_none() && c.reminder.is_none())
            {
                self.cards.remove(idx);
            } else {
                self.cards.remove(0);
            }
        }
    }

    /// 推进所有卡片的倒计时与退场动画，移除已播完退场的卡片。返回是否仍有活跃或退场中的卡片。
    pub fn tick(&mut self, now: Instant) -> bool {
        let before = self.cards.len();
        for card in &mut self.cards {
            let prev_tick = card.last_tick;
            let elapsed = now.saturating_duration_since(prev_tick);
            card.last_tick = now;
            if card.closing_at.is_none() && !card.hovered {
                let prev_rem = card.remaining;
                card.remaining = prev_rem.saturating_sub(elapsed);
                if card.remaining.is_zero() {
                    let expired_at = prev_tick.checked_add(prev_rem).unwrap_or(now).min(now);
                    card.closing_at = Some(expired_at);
                }
            }
        }
        self.cards.retain(|c| match c.closing_at {
            Some(start) => now.saturating_duration_since(start) < CARD_EXIT_DURATION,
            None => true,
        });
        if self.cards.len() != before {
            self.measured_height = None;
        }
        !self.cards.is_empty()
    }

    /// 计算下次倒计时到期前最晚需要唤醒的时间间隔（退场动画期间 16ms 刷新，全悬停返回 `None`）。
    pub fn next_wake_delay(&self) -> Option<Duration> {
        if self.cards.iter().any(|c| c.closing_at.is_some()) {
            return Some(Duration::from_millis(16));
        }
        let mut min_rem: Option<Duration> = None;
        for card in &self.cards {
            if card.hovered {
                continue;
            }
            min_rem = Some(match min_rem {
                Some(cur) => cur.min(card.remaining),
                None => card.remaining,
            });
        }
        min_rem.map(|rem| rem.min(Duration::from_millis(200)))
    }

    /// 估算弹窗初始逻辑尺寸（宽 × 高），用于在首帧显示前即可准确落位。
    pub fn estimated_window_size(&self, text_scale: f32) -> (f32, f32) {
        let w = CARD_W + SHADOW_PAD * 2.0;
        let cards_h: f32 = self
            .cards
            .iter()
            .map(|c| c.estimated_height(text_scale))
            .sum();
        let gaps = if self.cards.len() > 1 {
            CARD_GAP * (self.cards.len() - 1) as f32
        } else {
            0.0
        };
        let h = (cards_h + gaps + SHADOW_PAD * 2.0).max(96.0);
        (w, h)
    }

    /// 渲染自定义右下角通知弹窗，并返回本帧产生的用户动作。
    pub fn show(&mut self, ui: &mut Ui<'_>, reduced_motion: bool) -> Vec<PopupAction> {
        let now = Instant::now();
        if !self.tick(now) {
            ui.close_window();
            self.reset_geometry();
            return Vec::new();
        }

        let theme = ui.theme();
        let (est_w, est_h) = self.estimated_window_size(theme.text_scale);
        let desired_w = est_w;
        let desired_h = self.measured_height.unwrap_or(est_h).max(88.0);

        let size_changed = self
            .last_window_size
            .is_none_or(|(lw, lh)| (lw - desired_w).abs() > 1.5 || (lh - desired_h).abs() > 1.5);
        if size_changed {
            ui.set_window_size(desired_w, desired_h);
            self.last_window_size = Some((desired_w, desired_h));
        }

        if let Some(area) = primary_work_area(ui) {
            let x = (area.right() - desired_w - SCREEN_MARGIN).max(area.x);
            let y = (area.bottom() - desired_h - SCREEN_MARGIN).max(area.y);
            let pos_changed = self
                .last_window_pos
                .is_none_or(|(lx, ly)| (lx - x).abs() > 1.0 || (ly - y).abs() > 1.0);
            if pos_changed {
                ui.set_window_position(x, y);
                self.last_window_pos = Some((x, y));
            }
        }

        let pointer = ui.input().pointer;
        let mut actions = Vec::new();
        let mut dismiss_keys = Vec::new();
        let mut copied_key: Option<(u64, Option<MessageId>, String)> = None;
        let mut mark_read_key: Option<(u64, MessageId)> = None;
        let mut open_key: Option<(u64, Option<MessageId>)> = None;
        let mut open_cal_key: Option<(u64, CalendarEventId, i64)> = None;
        let mut snooze_cal_key: Option<(u64, CalendarEventId, i64)> = None;
        let mut open_meeting_key: Option<(u64, String)> = None;

        let (_, stack_res) = ui
            .column()
            .w(desired_w)
            .p(SHADOW_PAD)
            .gap(CARD_GAP)
            .children_with_response(|ui| {
                for card in &mut self.cards {
                    let key = card.key;
                    let enter = motion::enter_on_change(
                        ui,
                        ("notify-card-enter", key),
                        key,
                        0.0,
                        cpui::Motion::new(0.24).easing(motion::EASE_DRAWER),
                        reduced_motion,
                    );
                    let exit = card.exit_progress(now);
                    let opacity = (enter * (1.0 - exit)).clamp(0.0, 1.0);
                    // 从右下角屏幕边缘平滑滑入（+16px → 0），关闭/到期时再沿原方向柔和滑出（0 → +16px）。
                    let enter_dx = motion::settle_offset(16.0, enter, reduced_motion);
                    let exit_dx = if reduced_motion { 0.0 } else { 16.0 * exit };
                    let offset_dx = enter_dx + exit_dx;
                    let closing = card.closing_at.is_some();

                    let card_res = ui.key(("notify-card", key), |ui| {
                        render_card(
                            ui,
                            card,
                            opacity,
                            offset_dx,
                            closing,
                            reduced_motion,
                            &mut dismiss_keys,
                            &mut copied_key,
                            &mut mark_read_key,
                            &mut open_key,
                            &mut open_cal_key,
                            &mut snooze_cal_key,
                            &mut open_meeting_key,
                        )
                    });
                    let rect = card_res.rect();
                    card.hovered = !closing
                        && rect.w > 0.0
                        && pointer.is_some_and(|(px, py)| rect.contains(px, py));
                }
            });

        let measured_rect = stack_res.rect();
        if measured_rect.h > 10.0 {
            let next_h = measured_rect.h.ceil();
            if self
                .measured_height
                .is_none_or(|prev| (prev - next_h).abs() > 1.5)
            {
                self.measured_height = Some(next_h);
            }
        }

        if let Some((key, msg_id, code)) = copied_key {
            ui.copy_text(&code);
            if let Some(card) = self.cards.iter_mut().find(|c| c.key == key) {
                card.copied = true;
                card.ttl = COPIED_DISMISS_DELAY;
                card.remaining = COPIED_DISMISS_DELAY;
                card.last_tick = now;
            }
            actions.push(PopupAction::CopiedOtp {
                message_id: msg_id,
                code,
            });
        }
        if let Some((key, msg_id)) = mark_read_key {
            if let Some(card) = self.cards.iter_mut().find(|c| c.key == key) {
                card.unread = false;
            }
            dismiss_keys.push(key);
            actions.push(PopupAction::MarkRead(msg_id));
        }
        if let Some((key, msg_id)) = open_key {
            dismiss_keys.push(key);
            actions.push(PopupAction::OpenMessage(msg_id));
        }
        if let Some((key, event_id, occurrence_start)) = open_cal_key {
            dismiss_keys.push(key);
            actions.push(PopupAction::OpenCalendarEvent {
                event_id,
                occurrence_start,
            });
        }
        if let Some((key, event_id, occurrence_start)) = snooze_cal_key {
            dismiss_keys.push(key);
            actions.push(PopupAction::SnoozeReminder {
                event_id,
                occurrence_start,
            });
        }
        if let Some((key, url)) = open_meeting_key {
            dismiss_keys.push(key);
            actions.push(PopupAction::OpenMeetingLink(url));
        }
        if !dismiss_keys.is_empty() {
            for card in &mut self.cards {
                if dismiss_keys.contains(&card.key) && card.closing_at.is_none() {
                    card.closing_at = Some(now);
                    card.remaining = Duration::ZERO;
                    card.hovered = false;
                }
            }
            ui.request_repaint();
        }

        if self.cards.is_empty() {
            ui.close_window();
            self.reset_geometry();
        } else if self.cards.iter().any(|c| c.closing_at.is_some()) {
            ui.request_repaint();
        } else if let Some(delay) = self.next_wake_delay() {
            ui.request_repaint_after(delay);
        }

        actions
    }
}

fn primary_work_area(ui: &Ui<'_>) -> Option<Rect> {
    let monitors = ui.monitors();
    monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
        .copied()
        .or_else(|| ui.window_monitor())
        .map(|m| m.work_area)
}

#[allow(clippy::too_many_arguments)]
fn render_card(
    ui: &mut Ui<'_>,
    card: &PopupCard,
    opacity: f32,
    offset_dx: f32,
    closing: bool,
    reduced_motion: bool,
    dismiss_keys: &mut Vec<u64>,
    copied_key: &mut Option<(u64, Option<MessageId>, String)>,
    mark_read_key: &mut Option<(u64, MessageId)>,
    open_key: &mut Option<(u64, Option<MessageId>)>,
    open_cal_key: &mut Option<(u64, CalendarEventId, i64)>,
    snooze_cal_key: &mut Option<(u64, CalendarEventId, i64)>,
    open_meeting_key: &mut Option<(u64, String)>,
) -> cpui::Response {
    let t = ui.theme();
    let dark = t.is_dark();
    let has_otp = card.otp.is_some();
    let is_reminder = card.reminder.is_some();
    let reminder_accent = card
        .reminder
        .as_ref()
        .map(|r| Color::hex(r.color))
        .unwrap_or(t.accent);
    let card_bg = if dark {
        t.surface.mix(Color::hex(0xffffff), 0.03)
    } else {
        t.surface
    };
    let border_color = if card.copied {
        t.success.alpha(0.50)
    } else if is_reminder {
        reminder_accent.alpha(if dark { 0.50 } else { 0.38 })
    } else if has_otp {
        t.accent.alpha(if dark { 0.45 } else { 0.35 })
    } else {
        t.border_strong.alpha(if dark { 0.85 } else { 0.70 })
    };
    let shadow_color = Color::hex(0x000000).alpha(if dark { 0.46 } else { 0.16 });
    let progress = card.progress();
    let progress_color = if card.copied {
        t.success
    } else if is_reminder {
        reminder_accent
    } else if has_otp {
        t.accent
    } else {
        t.muted_foreground.alpha(0.45)
    };
    let track_color = t.muted.alpha(if dark { 0.55 } else { 0.70 });
    let remaining_secs = card.remaining.as_secs().max(1);

    ui.column()
        .w_fill()
        .bg(card_bg)
        .border(1, border_color)
        .rounded(12)
        .shadow(12, 3, shadow_color)
        .opacity(opacity)
        .offset(offset_dx, 0.0)
        .disabled(closing)
        .children_with_response(|ui| {
            // 顶部发件人栏 + 验证码徽标 + 关闭按钮
            ui.row()
                .w_fill()
                .px(12)
                .pt(10)
                .pb(4)
                .gap(8)
                .items_center()
                .children(|ui| {
                    card_avatar(ui, card, &t);
                    ui.text(&card.sender)
                        .text_sm()
                        .font_semibold()
                        .truncate()
                        .layout_priority(1.0);
                    if has_otp {
                        ui.row()
                            .px(6)
                            .py(1)
                            .rounded(4)
                            .bg(t.accent.alpha(if dark { 0.22 } else { 0.12 }))
                            .children(|ui| {
                                ui.text("验证码")
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(t.accent);
                            });
                    } else if is_reminder {
                        ui.row()
                            .px(6)
                            .py(1)
                            .rounded(4)
                            .bg(reminder_accent.alpha(if dark { 0.24 } else { 0.14 }))
                            .children(|ui| {
                                ui.text("日程提醒")
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(reminder_accent);
                            });
                    }
                    ui.spacer();
                    if !card.hovered && !card.copied {
                        ui.text(format!("{remaining_secs}s"))
                            .text_size(11)
                            .muted()
                            .tabular_nums(true);
                    }
                    if ui
                        .button("关闭通知")
                        .icon(IconName::Close)
                        .small()
                        .ghost()
                        .icon_only()
                        .tooltip("关闭")
                        .clicked()
                    {
                        dismiss_keys.push(card.key);
                    }
                });

            // 主内容区
            ui.column().w_fill().px(12).pb(8).gap(8).children(|ui| {
                if let Some(otp) = &card.otp {
                    if !card.subject.trim().is_empty() {
                        ui.text(&card.subject).text_sm().muted().truncate();
                    }
                    let box_bg = if card.copied {
                        t.success.alpha(if dark { 0.18 } else { 0.10 })
                    } else {
                        t.accent.alpha(if dark { 0.16 } else { 0.08 })
                    };
                    let box_border = if card.copied {
                        t.success.alpha(0.40)
                    } else {
                        t.accent.alpha(0.24)
                    };
                    ui.row()
                        .w_fill()
                        .px(12)
                        .py(8)
                        .gap(10)
                        .items_center()
                        .rounded(8)
                        .bg(box_bg)
                        .border(1, box_border)
                        .children(|ui| {
                            ui.text(&otp.code)
                                .text_size(20)
                                .font_semibold()
                                .mono()
                                .tabular_nums(true)
                                .truncate();
                            ui.spacer();
                            if card.copied {
                                let mut ok_theme = t;
                                ok_theme.foreground = t.success;
                                ok_theme.border_strong = t.success.alpha(0.5);
                                if ui.with_theme(ok_theme, |ui| {
                                    ui.button("已复制")
                                        .icon(IconName::Check)
                                        .small()
                                        .outline()
                                        .clicked()
                                }) {
                                    *copied_key =
                                        Some((card.key, card.message_id, otp.code.clone()));
                                }
                            } else if motion::animated_action(
                                ui,
                                ("notify-copy-otp", card.key),
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button("复制")
                                        .icon(IconName::Copy)
                                        .small()
                                        .primary()
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                *copied_key = Some((card.key, card.message_id, otp.code.clone()));
                            }
                        });
                } else {
                    let hover_bg = t.muted.alpha(if dark { 0.45 } else { 0.55 });
                    let (_, body_res) = ui
                        .column()
                        .w_fill()
                        .mx(-6)
                        .px(6)
                        .py(4)
                        .gap(3)
                        .rounded(6)
                        .hover(|s| s.bg(hover_bg))
                        .children_with_response(|ui| {
                            let subject = if card.subject.trim().is_empty() {
                                "（无主题）"
                            } else {
                                card.subject.as_str()
                            };
                            ui.text(subject).text_sm().font_medium().truncate();
                            if !card.preview.trim().is_empty() {
                                ui.text(card.preview.trim())
                                    .text_size(12)
                                    .muted()
                                    .truncate();
                            }
                        });
                    if !closing && body_res.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    if !closing && body_res.clicked() {
                        if let Some(rem) = &card.reminder {
                            *open_cal_key = Some((card.key, rem.event_id, rem.occurrence_start));
                        } else {
                            *open_key = Some((card.key, card.message_id));
                        }
                    }
                }

                // 底部快捷动作栏
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if let Some(rem) = &card.reminder {
                        if motion::animated_action(
                            ui,
                            ("notify-open-cal", card.key),
                            false,
                            reduced_motion,
                            |ui| {
                                ui.button("查看日程")
                                    .icon(IconName::Calendar)
                                    .small()
                                    .ghost()
                                    .response()
                            },
                        )
                        .clicked()
                        {
                            *open_cal_key = Some((card.key, rem.event_id, rem.occurrence_start));
                        }
                        if motion::animated_action(
                            ui,
                            ("notify-snooze-cal", card.key),
                            false,
                            reduced_motion,
                            |ui| {
                                ui.button("稍后 5 分钟")
                                    .icon(IconName::AlarmClock)
                                    .small()
                                    .ghost()
                                    .response()
                            },
                        )
                        .clicked()
                        {
                            *snooze_cal_key = Some((card.key, rem.event_id, rem.occurrence_start));
                        }
                        if let Some(url) = &rem.meeting_url
                            && motion::animated_action(
                                ui,
                                ("notify-join-meeting", card.key),
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button("入会")
                                        .icon(IconName::Video)
                                        .small()
                                        .primary()
                                        .response()
                                },
                            )
                            .clicked()
                        {
                            *open_meeting_key = Some((card.key, url.clone()));
                        }
                    } else {
                        let open_label = if card.message_id.is_some() {
                            "查看邮件"
                        } else {
                            "打开收件箱"
                        };
                        if motion::animated_action(
                            ui,
                            ("notify-open", card.key),
                            false,
                            reduced_motion,
                            |ui| {
                                ui.button(open_label)
                                    .icon(IconName::Mail)
                                    .small()
                                    .ghost()
                                    .response()
                            },
                        )
                        .clicked()
                        {
                            *open_key = Some((card.key, card.message_id));
                        }
                        if card.unread
                            && let Some(msg_id) = card.message_id
                            && motion::animated_action(
                                ui,
                                ("notify-mark-read", card.key),
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button("标为已读")
                                        .icon(IconName::Check)
                                        .small()
                                        .ghost()
                                        .response()
                                },
                            )
                            .clicked()
                        {
                            *mark_read_key = Some((card.key, msg_id));
                        }
                    }
                });
            });

            // 底部倒计时细条（内嵌圆角轨道，避免对卡片外层开启 overflow_hidden 导致 Fit 高度塌缩）
            ui.row().w_fill().px(12).pb(8).children(|ui| {
                ui.canvas(CARD_W - 24.0, 3.0).paint(move |p| {
                    let (w, h) = p.size();
                    p.rounded(Rect::new(0.0, 0.0, w, h), 1.5, track_color);
                    let fill_w = (w * progress).clamp(0.0, w);
                    if fill_w > 0.5 {
                        p.rounded(Rect::new(0.0, 0.0, fill_w, h), 1.5, progress_color);
                    }
                });
            });
        })
        .1
}

fn card_avatar(ui: &mut Ui<'_>, card: &PopupCard, t: &Theme) {
    let size = 24.0;
    if let Some(rem) = &card.reminder {
        let color = Color::hex(rem.color);
        ui.row()
            .size(size, size)
            .center()
            .rounded(size / 2.0)
            .bg(color.alpha(if t.is_dark() { 0.28 } else { 0.16 }))
            .children(|ui| {
                ui.icon(IconName::Calendar).size(13).text_color(color);
            });
        return;
    }
    if card.message_id.is_none() {
        ui.row()
            .size(size, size)
            .center()
            .rounded(size / 2.0)
            .bg(t.accent.alpha(if t.is_dark() { 0.28 } else { 0.14 }))
            .children(|ui| {
                ui.icon(IconName::Bell).size(13).text_color(t.accent);
            });
        return;
    }
    let key = if card.sender_email.is_empty() {
        card.sender.as_str()
    } else {
        card.sender_email.as_str()
    };
    let hue = avatar_hue(key);
    let (bg, fg) = if t.is_dark() {
        (
            t.background.mix(hue, 0.34),
            hue.mix(Color::hex(0xffffff), 0.55),
        )
    } else {
        (
            t.background.mix(hue, 0.15),
            hue.mix(Color::hex(0x000000), 0.10),
        )
    };
    ui.row()
        .size(size, size)
        .center()
        .rounded(size / 2.0)
        .bg(bg)
        .children(|ui| {
            ui.text(avatar_initial(&card.sender))
                .text_size(11.0)
                .font_semibold()
                .text_color(fg);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen};

    fn sample_notice(id: MessageId, otp: Option<&str>) -> IncomingNotice {
        IncomingNotice {
            message_id: id,
            sender: if otp.is_some() { "Link" } else { "韩梅梅" }.into(),
            sender_email: if otp.is_some() {
                "notifications@link.com"
            } else {
                "han@example.com"
            }
            .into(),
            subject: if let Some(code) = otp {
                format!("Your Link verification code: {code}")
            } else {
                format!("普通邮件 #{id}")
            },
            preview: "这是一段正文预览文本".into(),
            otp: otp.map(|c| DetectedOtp { code: c.to_owned() }),
            unread: true,
        }
    }

    #[test]
    fn batch_preserves_otp_cards_and_summarizes_remaining_normal_mails() {
        let mut popup = NotifyPopupState::default();
        let now = Instant::now();
        popup.push_batch_at(
            vec![
                sample_notice(1, None),
                sample_notice(2, Some("041305")),
                sample_notice(3, None),
                sample_notice(4, None),
                sample_notice(5, Some("K7M9P2")),
            ],
            now,
        );
        assert_eq!(popup.cards().len(), 3);
        assert!(
            popup
                .cards()
                .iter()
                .any(|c| { c.otp.as_ref().map(|o| o.code.as_str()) == Some("041305") })
        );
        assert!(
            popup
                .cards()
                .iter()
                .any(|c| { c.otp.as_ref().map(|o| o.code.as_str()) == Some("K7M9P2") })
        );
        assert!(
            popup
                .cards()
                .iter()
                .any(|c| c.message_id.is_none() && c.subject.contains("3 封新邮件"))
        );
    }

    #[test]
    fn countdown_pauses_while_hovered_and_expires_after_ttl() {
        let mut popup = NotifyPopupState::default();
        let t0 = Instant::now();
        popup.push_batch_at(vec![sample_notice(10, None)], t0);
        assert_eq!(popup.cards().len(), 1);

        // 悬停期间倒计时不消耗。
        popup.cards[0].hovered = true;
        assert!(popup.tick(t0 + Duration::from_secs(20)));
        assert_eq!(popup.cards[0].remaining, NORMAL_CARD_TTL);

        // 移开后经过 TTL 先进入 180ms 退场动画，退场播完后彻底移除。
        popup.cards[0].hovered = false;
        assert!(popup.tick(t0 + Duration::from_secs(25)));
        assert_eq!(popup.cards[0].remaining, Duration::from_secs(5));
        assert!(
            popup.tick(t0 + Duration::from_secs(30) + Duration::from_millis(60)),
            "TTL 到期后 60ms 时卡片应处于 180ms 退场滑出动画中，不应瞬消"
        );
        assert!(popup.cards[0].closing_at.is_some());
        assert!(
            popup.cards[0].exit_progress(t0 + Duration::from_secs(30) + Duration::from_millis(90))
                > 0.5
        );
        assert_eq!(popup.next_wake_delay(), Some(Duration::from_millis(16)));
        assert!(!popup.tick(t0 + Duration::from_secs(31)));
        assert!(popup.is_empty());
    }

    #[test]
    fn popup_renders_cleanly_offscreen_in_light_and_dark() {
        struct Harness {
            popup: NotifyPopupState,
        }
        impl App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let _ = self.popup.show(ui, true);
            }
        }
        for theme in [Theme::light(), Theme::dark()] {
            let mut popup = NotifyPopupState::default();
            popup.push_batch(vec![
                sample_notice(1, Some("041305")),
                sample_notice(2, None),
            ]);
            let size = popup.estimated_window_size(theme.text_scale);
            let mut harness = Harness { popup };
            let mut target = Offscreen::new(size.0, size.1, 1.0).unwrap();
            let mut ctx = Context::new(theme);
            for _ in 0..3 {
                ctx.frame(&mut target, &mut harness);
            }
            let snap = target.snapshot();
            let first = snap.pixels[0];
            let diff_pixels = snap.pixels.iter().filter(|&&p| p != first).count();
            assert!(
                diff_pixels > 500,
                "自定义通知弹窗应渲染出非空卡片内容，实际变化像素仅 {diff_pixels}（measured={:?}）",
                harness.popup.measured_height
            );
            assert!(!harness.popup.is_empty());
        }
    }
}
