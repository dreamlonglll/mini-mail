//! 日历工作区 UI 状态、动作契约与日期/排版辅助。
//!
//! 动效严格遵循 `motion` 令牌与 `/animate` 门控：
//! - 键盘快捷键切换视图/翻页（`Ctrl+1/2`, `T`, `←/→`, `1/2/3/4`）：零动画即时落位；
//! - 指针点击切换月/周/日/列表分段器：复用 `motion::glide_span`（240ms `EASE_IN_OUT`）；
//! - 指针翻月/翻周/翻日：180ms `EASE_OUT` 方向感知 `±12px` 微滑入（减弱动效折叠为纯淡入）；
//! - 右侧日程详情面板：240ms `motion::drawer()` 滑入 + 淡入；
//! - 按钮按压与状态切换：复用 `motion::animated_action`（140ms 按压沉降 + 160ms 状态色彩过渡）。

pub mod dialogs;
pub mod invite_card;
pub mod views;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;

use chrono::{Datelike, Days, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use cpui::{Color, Date, Time};
use mail_core::calendar::caldav::DiscoveredCalDavCalendar;
use mail_core::calendar::google::GoogleCalendarInfo;
use mail_core::calendar::microsoft::MicrosoftCalendarInfo;
use mail_core::calendar::model::{
    Calendar, CalendarEvent, CalendarEventId, CalendarId, CalendarKind, EventOccurrence,
};
use mail_core::calendar::sync::CalendarSyncState;
use mail_core::calendar::tz::local_naive_to_utc_ts;
use mail_core::model::{AccountId, MessageId, OAuthProvider};
use mail_core::oauth::OAuthCancel;
use mail_core::vault::Credential;

pub const EVENT_EDITOR_DIALOG: &str = "calendar-event-editor";
pub const ADD_CALENDAR_DIALOG: &str = "calendar-add-source";
pub const DELETE_EVENT_DIALOG: &str = "calendar-delete-event";
pub const DELETE_CALENDAR_DIALOG: &str = "calendar-delete-calendar";
pub const IMPORT_ICS_DIALOG: &str = "calendar-import-ics";
pub const EXPORT_ICS_DIALOG: &str = "calendar-export-ics";

/// 日历主工作区的四种视图模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CalendarViewMode {
    #[default]
    Month,
    Week,
    Day,
    Agenda,
}

impl CalendarViewMode {
    pub const ALL: [CalendarViewMode; 4] = [
        CalendarViewMode::Month,
        CalendarViewMode::Week,
        CalendarViewMode::Day,
        CalendarViewMode::Agenda,
    ];

    pub fn index(self) -> usize {
        match self {
            CalendarViewMode::Month => 0,
            CalendarViewMode::Week => 1,
            CalendarViewMode::Day => 2,
            CalendarViewMode::Agenda => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CalendarViewMode::Month => "月",
            CalendarViewMode::Week => "周",
            CalendarViewMode::Day => "日",
            CalendarViewMode::Agenda => "日程",
        }
    }
}

/// 添加日历向导的 4 个来源分页。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AddCalendarTab {
    #[default]
    Local,
    IcsSubscription,
    CalDav,
    CloudOAuth,
}

impl AddCalendarTab {
    pub fn index(self) -> usize {
        match self {
            AddCalendarTab::Local => 0,
            AddCalendarTab::IcsSubscription => 1,
            AddCalendarTab::CalDav => 2,
            AddCalendarTab::CloudOAuth => 3,
        }
    }
}

/// 异步探测远端日历的结果。
pub enum ProbeResult {
    IcsSub(Result<(Option<String>, usize), String>),
    CalDav(Result<Vec<DiscoveredCalDavCalendar>, String>),
    Google(Result<Vec<GoogleCalendarInfo>, String>),
    Microsoft(Result<Vec<MicrosoftCalendarInfo>, String>),
    OAuthReauth(AccountId, Result<Credential, String>),
}

/// 新建 / 编辑日程弹窗草稿。
#[derive(Clone, Debug)]
pub struct EventEditorDraft {
    pub editing_id: Option<CalendarEventId>,
    pub uid: String,
    pub remote_href: Option<String>,
    pub remote_etag: Option<String>,
    pub sequence: u32,
    pub calendar_id: CalendarId,
    pub title: String,
    pub all_day: bool,
    pub start_date: Option<Date>,
    pub start_time: Option<Time>,
    pub end_date: Option<Date>,
    pub end_time: Option<Time>,
    pub rrule_preset: String,
    pub custom_rrule: String,
    /// `None` = 不提醒，`Some(m)` = 提前 m 分钟。
    pub reminder_mins: Option<u32>,
    pub location: String,
    pub meeting_url: String,
    pub attendees_raw: String,
    pub send_invite_email: bool,
    pub description: String,
    pub source_message_id: Option<MessageId>,
    pub error: Option<String>,
    pub focus_title: bool,
}

impl EventEditorDraft {
    pub fn new_at(calendar_id: CalendarId, date: NaiveDate, start_hour: u32) -> Self {
        let end_hour = (start_hour + 1).min(23);
        let end_min = if start_hour >= 23 { 59 } else { 0 };
        Self {
            editing_id: None,
            uid: CalendarEvent::generate_uid(),
            remote_href: None,
            remote_etag: None,
            sequence: 0,
            calendar_id,
            title: String::new(),
            all_day: false,
            start_date: Some(naive_to_cpui_date(date)),
            start_time: Time::new(start_hour as u8, 0),
            end_date: Some(naive_to_cpui_date(date)),
            end_time: Time::new(end_hour as u8, end_min),
            rrule_preset: String::new(),
            custom_rrule: String::new(),
            reminder_mins: Some(15),
            location: String::new(),
            meeting_url: String::new(),
            attendees_raw: String::new(),
            send_invite_email: false,
            description: String::new(),
            source_message_id: None,
            error: None,
            focus_title: true,
        }
    }

    pub fn from_event(ev: &CalendarEvent) -> Self {
        let start_local = Utc
            .timestamp_opt(ev.start_ts, 0)
            .single()
            .map(|dt| dt.with_timezone(&Local))
            .unwrap_or_else(Local::now);
        let end_local = Utc
            .timestamp_opt(ev.end_ts.max(ev.start_ts), 0)
            .single()
            .map(|dt| dt.with_timezone(&Local))
            .unwrap_or(start_local);
        let end_date_adj = if ev.all_day && end_local.date_naive() > start_local.date_naive() {
            end_local
                .date_naive()
                .pred_opt()
                .unwrap_or(start_local.date_naive())
        } else {
            end_local.date_naive()
        };
        let raw_rrule = ev.rrule.clone().unwrap_or_default();
        let is_preset = mail_core::calendar::rrule::RECURRENCE_PRESETS
            .iter()
            .any(|(code, _)| *code == raw_rrule.as_str());
        let (rrule_preset, custom_rrule) = if is_preset {
            (raw_rrule, String::new())
        } else {
            ("__custom__".into(), raw_rrule)
        };
        let attendees_raw = ev
            .attendees
            .iter()
            .map(|a| a.display_label())
            .collect::<Vec<_>>()
            .join(", ");
        Self {
            editing_id: Some(ev.id),
            uid: ev.uid.clone(),
            remote_href: ev.remote_href.clone(),
            remote_etag: ev.remote_etag.clone(),
            sequence: ev.sequence.saturating_add(1),
            calendar_id: ev.calendar_id,
            title: ev.title.clone(),
            all_day: ev.all_day,
            start_date: Some(naive_to_cpui_date(start_local.date_naive())),
            start_time: Time::new(start_local.hour() as u8, start_local.minute() as u8),
            end_date: Some(naive_to_cpui_date(end_date_adj)),
            end_time: Time::new(end_local.hour() as u8, end_local.minute() as u8),
            rrule_preset,
            custom_rrule,
            reminder_mins: ev.reminder_mins,
            location: ev.location.clone(),
            meeting_url: ev.meeting_url.clone().unwrap_or_default(),
            attendees_raw,
            send_invite_email: false,
            description: ev.description.clone(),
            source_message_id: ev.source_message_id,
            error: None,
            focus_title: true,
        }
    }
}

/// 添加 / 同步日历向导状态。
#[derive(Default)]
pub struct AddCalendarWizardState {
    pub open: bool,
    pub tab: AddCalendarTab,
    pub tab_dir: i8,
    // 本地日历
    pub local_name: String,
    pub local_color: u32,
    // ICS 订阅
    pub sub_url: String,
    pub sub_name: String,
    pub sub_color: u32,
    pub sub_probe_info: Option<String>,
    // CalDAV
    pub caldav_preset: String,
    pub caldav_url: String,
    pub caldav_account_id: Option<AccountId>,
    pub caldav_username: String,
    pub caldav_password: String,
    pub caldav_discovered: Vec<(DiscoveredCalDavCalendar, bool)>,
    // Google / Microsoft OAuth 云端日历
    pub cloud_account_id: Option<AccountId>,
    pub google_discovered: Vec<(GoogleCalendarInfo, bool)>,
    pub ms_discovered: Vec<(MicrosoftCalendarInfo, bool)>,
    pub cloud_needs_reauth: bool,
    // 异步探测通道
    pub probing: bool,
    pub probe_rx: Option<mpsc::Receiver<ProbeResult>>,
    pub oauth_cancel: Option<OAuthCancel>,
    pub error: Option<String>,
    pub status_hint: Option<String>,
}

impl AddCalendarWizardState {
    pub fn reset_for_open(&mut self, default_color: u32, first_oauth_account: Option<AccountId>) {
        self.open = true;
        self.tab = AddCalendarTab::Local;
        self.tab_dir = 0;
        self.local_name.clear();
        self.local_color = default_color;
        self.sub_url.clear();
        self.sub_name.clear();
        self.sub_color = 0x059669;
        self.sub_probe_info = None;
        self.caldav_preset = "qq".into();
        self.caldav_url = "https://dav.qq.com/".into();
        self.caldav_account_id = None;
        self.caldav_username.clear();
        self.caldav_password.clear();
        self.caldav_discovered.clear();
        self.cloud_account_id = first_oauth_account;
        self.google_discovered.clear();
        self.ms_discovered.clear();
        self.cloud_needs_reauth = false;
        self.probing = false;
        self.probe_rx = None;
        if let Some(cancel) = self.oauth_cancel.take() {
            cancel.cancel();
        }
        self.error = None;
        self.status_hint = None;
    }
}

/// 日历视图单帧产生的动作，由 [`MailApp`](crate::app::MailApp) 统一执行。
pub enum CalendarUiAction {
    None,
    /// 创建或更新日程（并可选发送 iMIP 会议邀请邮件）。
    SaveEvent {
        event: Box<CalendarEvent>,
        send_invite_email: bool,
    },
    /// 删除单条日程。
    DeleteEvent(CalendarEventId),
    /// 新建本地或网络订阅或云端日历集合（附可选独立 CalDAV 密码）。
    AddCalendars {
        items: Vec<(Calendar, Option<String>)>,
    },
    /// 切换日历显隐。
    ToggleCalendarVisible(CalendarId, bool),
    /// 删除日历本。
    DeleteCalendar(CalendarId),
    /// 立即同步某本日历或全部远端日历。
    SyncCalendar(Option<CalendarId>),
    /// 触发单条日程或整本日历 `.ics` 导出。
    RequestExportEvent(CalendarEventId),
    RequestExportCalendar(CalendarId),
    /// 触发导入 `.ics` 文件对话框。
    RequestImportIcs(CalendarId),
    /// 打开在线会议链接（走主窗口安全确认弹窗）。
    OpenMeetingUrl(String),
    /// 从日程跳转回关联的原始邮件。
    JumpToMessage(MessageId),
    /// 云端日历 OAuth 增量重新授权完成。
    OAuthReauthCompleted(AccountId, Credential),
    /// 打开浏览器授权 URL。
    OpenUrl(String),
}

/// 日历工作区完整前端状态（挂载在 `MailApp` 上）。
pub struct CalendarUiState {
    pub view: CalendarViewMode,
    /// 当前视图锚定日期（月视图决定展示哪个月，周/日视图决定哪一周/哪一天）。
    pub anchor_date: NaiveDate,
    /// 当前选中日期（与侧栏迷你月历双向同步）。
    pub selected_date: NaiveDate,
    /// 翻页动画代际号 + 方向（`-1` 向前 / `+1` 向后 / `0` 静止）。
    pub nav_epoch: u64,
    pub nav_direction: i8,
    /// 本次导航是否由键盘快捷键触发（遵循 `/animate`：键盘触发绝不做位移动画）。
    pub nav_instant: bool,
    /// 当前展开查看的日程 ID。
    pub selected_event_id: Option<CalendarEventId>,
    /// 当前展开查看的日程详情快照（避免每帧查库）。
    pub selected_event_detail: Option<CalendarEvent>,
    /// 日程顶部搜索框文本与聚焦标记。
    pub search_query: String,
    pub search_focused: bool,
    /// 日历列表与事件缓存。
    pub calendars: Vec<Calendar>,
    pub sync_states: HashMap<CalendarId, CalendarSyncState>,
    pub revision: u64,
    cached_window: Option<(i64, i64, u64, String)>,
    pub occurrences: Vec<EventOccurrence>,
    /// 弹窗与确认状态。
    pub editor: Option<EventEditorDraft>,
    pub add_wizard: AddCalendarWizardState,
    pub pending_delete_event: Option<(CalendarEventId, String)>,
    pub pending_delete_calendar: Option<(CalendarId, String)>,
    pub pending_import_target: Option<CalendarId>,
    pub pending_export_ics: Option<(String, String)>,
    /// 周/日视图首次切入时自动滚到 08:00 位置。
    pub timegrid_scrolled_once: bool,
}

impl Default for CalendarUiState {
    fn default() -> Self {
        let today = Local::now().date_naive();
        Self {
            view: CalendarViewMode::Month,
            anchor_date: today,
            selected_date: today,
            nav_epoch: 0,
            nav_direction: 0,
            nav_instant: true,
            selected_event_id: None,
            selected_event_detail: None,
            search_query: String::new(),
            search_focused: false,
            calendars: Vec::new(),
            sync_states: HashMap::new(),
            revision: 0,
            cached_window: None,
            occurrences: Vec::new(),
            editor: None,
            add_wizard: AddCalendarWizardState::default(),
            pending_delete_event: None,
            pending_delete_calendar: None,
            pending_import_target: None,
            pending_export_ics: None,
            timegrid_scrolled_once: false,
        }
    }
}

impl CalendarUiState {
    pub fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.cached_window = None;
    }

    /// 导航到今天（`instant = true` 时无动画，供键盘 `T` 使用）。
    pub fn go_today(&mut self, instant: bool) {
        let today = Local::now().date_naive();
        let dir = if today > self.anchor_date {
            1
        } else if today < self.anchor_date {
            -1
        } else {
            0
        };
        self.anchor_date = today;
        self.selected_date = today;
        self.nav_direction = dir;
        self.nav_instant = instant;
        self.nav_epoch = self.nav_epoch.wrapping_add(1);
    }

    /// 向前或向后翻动一个视图周期（月 / 周 / 日 / 30 天）。
    pub fn step_period(&mut self, delta: i32, instant: bool) {
        let next = match self.view {
            CalendarViewMode::Month => add_months(self.anchor_date, delta),
            CalendarViewMode::Week => add_days_signed(self.anchor_date, i64::from(delta) * 7),
            CalendarViewMode::Day => add_days_signed(self.anchor_date, i64::from(delta)),
            CalendarViewMode::Agenda => add_days_signed(self.anchor_date, i64::from(delta) * 14),
        };
        self.anchor_date = next;
        self.selected_date = next;
        self.nav_direction = delta.signum() as i8;
        self.nav_instant = instant;
        self.nav_epoch = self.nav_epoch.wrapping_add(1);
    }

    /// 切换日历视图模式。
    pub fn set_view(&mut self, view: CalendarViewMode, instant: bool) {
        if self.view == view {
            return;
        }
        self.view = view;
        self.nav_direction = 0;
        self.nav_instant = instant;
        self.nav_epoch = self.nav_epoch.wrapping_add(1);
        if matches!(view, CalendarViewMode::Week | CalendarViewMode::Day) {
            self.timegrid_scrolled_once = false;
        }
    }

    /// 计算当前视图需要查询的时间窗口 `[start_ts, end_ts)`（UTC 秒）。
    pub fn visible_time_window(&self) -> (i64, i64) {
        let (start_day, end_day) = match self.view {
            CalendarViewMode::Month => {
                let first = month_grid_start(self.anchor_date);
                (first, add_days_signed(first, 42))
            }
            CalendarViewMode::Week => {
                let mon = week_monday(self.anchor_date);
                (mon, add_days_signed(mon, 7))
            }
            CalendarViewMode::Day => (self.anchor_date, add_days_signed(self.anchor_date, 1)),
            CalendarViewMode::Agenda => {
                let start = add_days_signed(self.anchor_date, -1);
                (start, add_days_signed(start, 62))
            }
        };
        let s = local_naive_to_utc_ts(NaiveDateTime::new(start_day, NaiveTime::MIN));
        let e = local_naive_to_utc_ts(NaiveDateTime::new(end_day, NaiveTime::MIN));
        (s, e)
    }

    /// 当视图窗口、修订号或搜索词变化时，从 `Store` 刷新展开后的日程缓存。
    pub fn ensure_occurrences_loaded(&mut self, store: &mail_core::store::Store) {
        let (start_ts, end_ts) = self.visible_time_window();
        let query_norm = self.search_query.trim().to_ascii_lowercase();
        if self.cached_window.as_ref().is_some_and(|(s, e, rev, q)| {
            *s == start_ts && *e == end_ts && *rev == self.revision && *q == query_norm
        }) {
            return;
        }
        let mut list = store
            .query_calendar_occurrences(start_ts, end_ts, true, None)
            .unwrap_or_default();
        if !query_norm.is_empty() {
            list.retain(|o| {
                o.title.to_ascii_lowercase().contains(&query_norm)
                    || o.location.to_ascii_lowercase().contains(&query_norm)
                    || o.calendar_name.to_ascii_lowercase().contains(&query_norm)
            });
        }
        self.occurrences = list;
        self.cached_window = Some((start_ts, end_ts, self.revision, query_norm));

        if let Some(eid) = self.selected_event_id {
            self.selected_event_detail = store.calendar_event(eid).ok().flatten();
            if self.selected_event_detail.is_none() {
                self.selected_event_id = None;
            }
        }
    }

    /// 返回第一本可写日历 ID。
    pub fn default_writable_calendar_id(&self) -> Option<CalendarId> {
        self.calendars
            .iter()
            .find(|c| !c.read_only && c.kind == CalendarKind::Local)
            .or_else(|| self.calendars.iter().find(|c| !c.read_only))
            .map(|c| c.id)
    }

    pub fn any_dialog_open(&self, ui: &cpui::Ui<'_>) -> bool {
        self.editor.is_some()
            || self.add_wizard.open
            || self.pending_delete_event.is_some()
            || self.pending_delete_calendar.is_some()
            || ui.is_dialog_open(EVENT_EDITOR_DIALOG)
            || ui.is_dialog_open(ADD_CALENDAR_DIALOG)
    }
}

/// 时间轴里一个日程块至少占多少分钟的高度，再短就放不下标题。
const MIN_BLOCK_MINS: f32 = 24.0;
const DAY_MINS: f32 = 1440.0;

/// 一条在时间轴里完成并发分列排版的日程块。
#[derive(Clone, Debug)]
pub struct LaidOutEvent {
    pub occ: EventOccurrence,
    pub start_mins: f32,
    pub end_mins: f32,
    pub col: usize,
    pub total_cols: usize,
}

/// 区间贪心并排算法：将同一天内时间重叠的日程分到多列，防止卡片互相覆盖。
pub fn layout_day_timed_events(day: NaiveDate, events: &[EventOccurrence]) -> Vec<LaidOutEvent> {
    let day_start = local_naive_to_utc_ts(NaiveDateTime::new(day, NaiveTime::MIN));
    let day_end =
        local_naive_to_utc_ts(NaiveDateTime::new(add_days_signed(day, 1), NaiveTime::MIN));

    let mut items: Vec<(EventOccurrence, f32, f32)> = events
        .iter()
        .filter(|o| !o.all_day && o.start_ts < day_end && o.end_ts.max(o.start_ts + 1) > day_start)
        .map(|o| {
            // 临近午夜才开始的日程整块往上挪：起点留在原处的话，下限会超过一天的末尾
            // （`clamp` 直接 panic），块也几乎全被裁在时间轴外面。
            let s = ((o.start_ts.max(day_start) - day_start) as f32 / 60.0)
                .clamp(0.0, DAY_MINS - MIN_BLOCK_MINS);
            let e = ((o.end_ts.min(day_end) - day_start) as f32 / 60.0)
                .clamp(s + MIN_BLOCK_MINS, DAY_MINS);
            (o.clone(), s, e)
        })
        .collect();
    items.sort_by(|a, b| {
        a.1.total_cmp(&b.1)
            .then_with(|| b.2.total_cmp(&a.2))
            .then_with(|| a.0.event_id.cmp(&b.0.event_id))
    });

    // 先划分连通重叠簇，再为每簇贪心分配最小可用列号。
    let mut out = Vec::with_capacity(items.len());
    let mut i = 0;
    while i < items.len() {
        let mut cluster_end = items[i].2;
        let mut j = i + 1;
        while j < items.len() && items[j].1 < cluster_end {
            cluster_end = cluster_end.max(items[j].2);
            j += 1;
        }
        let mut col_ends: Vec<f32> = Vec::new();
        let mut assigned: Vec<(usize, usize)> = Vec::with_capacity(j - i);
        for (k, item) in items[i..j].iter().enumerate() {
            let col = col_ends
                .iter()
                .position(|&ce| ce <= item.1)
                .unwrap_or_else(|| {
                    col_ends.push(0.0);
                    col_ends.len() - 1
                });
            col_ends[col] = item.2;
            assigned.push((i + k, col));
        }
        let total_cols = col_ends.len().max(1);
        for (idx, col) in assigned {
            let (occ, s, e) = &items[idx];
            out.push(LaidOutEvent {
                occ: occ.clone(),
                start_mins: *s,
                end_mins: *e,
                col,
                total_cols,
            });
        }
        i = j;
    }
    out
}

pub fn naive_to_cpui_date(d: NaiveDate) -> Date {
    Date::new(d.year(), d.month() as u8, d.day() as u8).unwrap_or_else(Date::today)
}

pub fn cpui_to_naive_date(d: Date) -> NaiveDate {
    NaiveDate::from_ymd_opt(d.year(), u32::from(d.month()), u32::from(d.day()))
        .unwrap_or_else(|| Local::now().date_naive())
}

pub fn week_monday(d: NaiveDate) -> NaiveDate {
    let offset = u64::from(d.weekday().num_days_from_monday());
    d.checked_sub_days(Days::new(offset)).unwrap_or(d)
}

pub fn month_grid_start(d: NaiveDate) -> NaiveDate {
    let first = NaiveDate::from_ymd_opt(d.year(), d.month(), 1).unwrap_or(d);
    week_monday(first)
}

pub fn add_days_signed(d: NaiveDate, days: i64) -> NaiveDate {
    if days >= 0 {
        d.checked_add_days(Days::new(days as u64)).unwrap_or(d)
    } else {
        d.checked_sub_days(Days::new((-days) as u64)).unwrap_or(d)
    }
}

pub fn add_months(d: NaiveDate, delta: i32) -> NaiveDate {
    let total = d.year() * 12 + (d.month() as i32 - 1) + delta;
    let year = total.div_euclid(12).clamp(1970, 9999);
    let month = (total.rem_euclid(12) + 1) as u32;
    let mut day = d.day();
    while day > 1 && NaiveDate::from_ymd_opt(year, month, day).is_none() {
        day -= 1;
    }
    NaiveDate::from_ymd_opt(year, month, day).unwrap_or(d)
}

pub fn weekday_short_zh(idx_mon0: usize) -> &'static str {
    match idx_mon0 % 7 {
        0 => "周一",
        1 => "周二",
        2 => "周三",
        3 => "周四",
        4 => "周五",
        5 => "周六",
        _ => "周日",
    }
}

/// 将事件起止时间格式化为简洁自然的中文描述（自动处理全天、同日与跨日）。
pub fn format_event_time_range(start_ts: i64, end_ts: i64, all_day: bool) -> String {
    let Some(s_utc) = Utc.timestamp_opt(start_ts, 0).single() else {
        return "未知时间".into();
    };
    let s = s_utc.with_timezone(&Local);
    let e = Utc
        .timestamp_opt(end_ts.max(start_ts), 0)
        .single()
        .map(|dt| dt.with_timezone(&Local))
        .unwrap_or(s);
    if all_day {
        let last_day = if e.date_naive() > s.date_naive() {
            e.date_naive().pred_opt().unwrap_or(s.date_naive())
        } else {
            s.date_naive()
        };
        if last_day == s.date_naive() {
            format!("{} · 全天", s.format("%Y-%m-%d"))
        } else {
            format!(
                "{} 至 {} · 全天",
                s.format("%Y-%m-%d"),
                last_day.format("%Y-%m-%d")
            )
        }
    } else if s.date_naive() == e.date_naive() {
        format!(
            "{} {} – {}",
            s.format("%Y-%m-%d"),
            s.format("%H:%M"),
            e.format("%H:%M")
        )
    } else {
        format!(
            "{} – {}",
            s.format("%Y-%m-%d %H:%M"),
            e.format("%Y-%m-%d %H:%M")
        )
    }
}

/// 仅格式化当天起止钟点（如 `14:00 – 15:00` 或 `全天`）。
pub fn format_short_clock_range(start_ts: i64, end_ts: i64, all_day: bool) -> String {
    if all_day {
        return "全天".into();
    }
    let Some(s_utc) = Utc.timestamp_opt(start_ts, 0).single() else {
        return String::new();
    };
    let s = s_utc.with_timezone(&Local);
    let e = Utc
        .timestamp_opt(end_ts.max(start_ts), 0)
        .single()
        .map(|dt| dt.with_timezone(&Local))
        .unwrap_or(s);
    format!("{} – {}", s.format("%H:%M"), e.format("%H:%M"))
}

pub fn format_reminder_label(mins: Option<u32>) -> String {
    match mins {
        None => "不提醒".into(),
        Some(0) => "日程开始时提醒".into(),
        Some(m) if m < 60 => format!("提前 {m} 分钟提醒"),
        Some(m) if m % 1440 == 0 => format!("提前 {} 天提醒", m / 1440),
        Some(m) if m % 60 == 0 => format!("提前 {} 小时提醒", m / 60),
        Some(m) => format!("提前 {m} 分钟提醒"),
    }
}

pub fn event_color(hex: u32) -> Color {
    Color::hex(hex & 0x00ff_ffff)
}

/// 提醒选项常量（用于日程编辑器下拉框）。
pub const REMINDER_OPTIONS: &[(Option<u32>, &str)] = &[
    (None, "不提醒"),
    (Some(0), "日程开始时"),
    (Some(5), "提前 5 分钟"),
    (Some(10), "提前 10 分钟"),
    (Some(15), "提前 15 分钟"),
    (Some(30), "提前 30 分钟"),
    (Some(60), "提前 1 小时"),
    (Some(1440), "提前 1 天"),
];

/// 判断指定事件是否落在本地某一天 `day` 内。
pub fn occurrence_intersects_day(occ: &EventOccurrence, day: NaiveDate) -> bool {
    let day_start = local_naive_to_utc_ts(NaiveDateTime::new(day, NaiveTime::MIN));
    let day_end =
        local_naive_to_utc_ts(NaiveDateTime::new(add_days_signed(day, 1), NaiveTime::MIN));
    occ.start_ts < day_end && occ.end_ts.max(occ.start_ts + 1) > day_start
}

/// 返回用户导入/导出文件的建议默认文件名。
pub fn safe_ics_filename(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let base = if cleaned.is_empty() {
        "calendar".to_owned()
    } else {
        cleaned
    };
    if base.to_ascii_lowercase().ends_with(".ics") {
        base
    } else {
        format!("{base}.ics")
    }
}

/// 预留给向导的账号 OAuth provider 判断。
pub fn oauth_provider_label(provider: OAuthProvider) -> &'static str {
    match provider {
        OAuthProvider::Google => "Google 日历",
        OAuthProvider::Microsoft => "Outlook 日历",
    }
}

/// 辅助计算用户选择的文件路径兜底。
pub fn default_export_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let dl = PathBuf::from(&home).join("Downloads");
        if dl.is_dir() {
            return dl;
        }
        return PathBuf::from(home);
    }
    mail_core::store::default_data_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_core::calendar::model::{EventStatus, ParticipationStatus};

    fn occurrence(id: i64, start: NaiveDateTime, end: NaiveDateTime) -> EventOccurrence {
        EventOccurrence {
            event_id: id,
            calendar_id: 1,
            uid: format!("u{id}"),
            title: format!("E{id}"),
            location: String::new(),
            meeting_url: None,
            start_ts: local_naive_to_utc_ts(start),
            end_ts: local_naive_to_utc_ts(end),
            all_day: false,
            is_recurring: false,
            color: 0x2563EB,
            calendar_name: "本地".into(),
            status: EventStatus::Confirmed,
            my_status: ParticipationStatus::Accepted,
            reminder_mins: None,
            source_message_id: None,
        }
    }

    #[test]
    fn lays_out_overlapping_day_events_into_non_colliding_columns() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let mk = |id: i64, sh: u32, eh: u32| {
            occurrence(
                id,
                day.and_hms_opt(sh, 0, 0).unwrap(),
                day.and_hms_opt(eh, 0, 0).unwrap(),
            )
        };
        let laid = layout_day_timed_events(day, &[mk(1, 9, 11), mk(2, 10, 12), mk(3, 14, 15)]);
        assert_eq!(laid.len(), 3);
        assert_eq!(laid[0].total_cols, 2);
        assert_eq!(laid[1].total_cols, 2);
        assert_ne!(laid[0].col, laid[1].col);
        assert_eq!(laid[2].total_cols, 1);
    }

    #[test]
    fn events_starting_just_before_midnight_stay_fully_inside_the_day() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let next = add_days_signed(day, 1);
        for (h, m) in [(23, 30), (23, 36), (23, 37), (23, 45), (23, 59)] {
            for end in [
                day.and_hms_opt(23, 59, 59).unwrap(),
                next.and_hms_opt(0, 0, 0).unwrap(),
                next.and_hms_opt(1, 30, 0).unwrap(),
            ] {
                let event = occurrence(1, day.and_hms_opt(h, m, 0).unwrap(), end);
                let laid = layout_day_timed_events(day, &[event]);
                assert_eq!(laid.len(), 1);
                let (start, stop) = (laid[0].start_mins, laid[0].end_mins);
                assert!(
                    start >= 0.0 && stop <= DAY_MINS && stop - start >= MIN_BLOCK_MINS,
                    "{h}:{m:02} 的日程块越出当天：{start}..{stop}"
                );
            }
        }

        // 挪上来的块与前一条在画面上重叠时要分列，不能互相盖住。
        let laid = layout_day_timed_events(
            day,
            &[
                occurrence(
                    1,
                    day.and_hms_opt(23, 0, 0).unwrap(),
                    day.and_hms_opt(23, 50, 0).unwrap(),
                ),
                occurrence(
                    2,
                    day.and_hms_opt(23, 55, 0).unwrap(),
                    next.and_hms_opt(0, 0, 0).unwrap(),
                ),
            ],
        );
        assert_eq!(laid[0].total_cols, 2);
        assert_ne!(laid[0].col, laid[1].col);
    }
}
