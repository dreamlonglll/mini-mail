//! 日历与日程领域模型（无界面依赖）。

use serde::{Deserialize, Serialize};

use crate::model::{AccountId, MessageId};

/// 本地数据库里日历本的主键。
pub type CalendarId = i64;
/// 本地数据库里日程事件的主键。
pub type CalendarEventId = i64;

/// 预置柔和日历调色板（RGB hex，浅深色主题均有良好对比度）。
pub const CALENDAR_PALETTE: &[u32] = &[
    0x2563EB, // 晴空蓝
    0x059669, // 翡翠绿
    0xD97706, // 琥珀橙
    0x7C3AED, // 薰衣紫
    0xDC2626, // 珊瑚红
    0x0891B2, // 青碧蓝
    0xDB2777, // 玫瑰粉
    0x4F46E5, // 靛蓝
];

/// 日历来源类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CalendarKind {
    /// 纯本地日历（存于本地 SQLite，可导入导出 `.ics`）。
    #[default]
    Local,
    /// CalDAV 双向同步（QQ 邮箱、网易 163/126、iCloud、Nextcloud、Fastmail 等）。
    CalDav,
    /// Google Calendar REST API v3 双向同步。
    Google,
    /// Microsoft Graph Calendar API 双向同步（Outlook / Microsoft 365）。
    Microsoft,
    /// 只读 `.ics` / `webcal://` 网络日历订阅。
    IcsSubscription,
}

impl CalendarKind {
    pub fn as_db_str(self) -> &'static str {
        match self {
            CalendarKind::Local => "local",
            CalendarKind::CalDav => "caldav",
            CalendarKind::Google => "google",
            CalendarKind::Microsoft => "microsoft",
            CalendarKind::IcsSubscription => "ics_sub",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "caldav" => CalendarKind::CalDav,
            "google" => CalendarKind::Google,
            "microsoft" => CalendarKind::Microsoft,
            "ics_sub" => CalendarKind::IcsSubscription,
            _ => CalendarKind::Local,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CalendarKind::Local => "本地日历",
            CalendarKind::CalDav => "CalDAV",
            CalendarKind::Google => "Google 日历",
            CalendarKind::Microsoft => "Outlook 日历",
            CalendarKind::IcsSubscription => "网络订阅",
        }
    }

    pub fn supports_remote_sync(self) -> bool {
        !matches!(self, CalendarKind::Local)
    }

    pub fn supports_remote_write(self) -> bool {
        matches!(
            self,
            CalendarKind::CalDav | CalendarKind::Google | CalendarKind::Microsoft
        )
    }
}

/// 一本日历（本地、订阅或远端云日历集合）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calendar {
    pub id: CalendarId,
    /// 关联的邮箱账户（复用于 OAuth2 / 邮箱授权码认证）；本地日历或独立 CalDAV 可为 `None`。
    pub account_id: Option<AccountId>,
    pub kind: CalendarKind,
    pub name: String,
    /// RGB 24 位颜色值（如 `0x2563EB`）。
    pub color: u32,
    /// 是否在日历视图中勾选可见。
    pub visible: bool,
    /// 是否只读（如 ICS 订阅或远端共享只读日历）。
    pub read_only: bool,
    /// CalDAV 集合 URL 或 ICS 订阅地址；Google/Microsoft 可存自定义 API base 覆盖或留空。
    pub remote_url: Option<String>,
    /// Google / Microsoft 远端日历 ID。
    pub remote_id: Option<String>,
    /// CalDAV `sync-token` / Google `syncToken` / Microsoft `deltaLink` 增量同步游标。
    pub sync_token: Option<String>,
    /// CalDAV `getctag` 或 ICS 订阅 `ETag`。
    pub ctag: Option<String>,
    /// 独立 CalDAV 登录用户名（未关联邮箱账户或与邮箱登录名不同时填写）。
    pub username: Option<String>,
    /// 排序序号。
    pub sort_order: i64,
    /// 最近一次成功同步的 Unix 秒。
    pub last_synced_at: Option<i64>,
    /// 最近一次同步错误信息。
    pub last_error: Option<String>,
}

impl Default for Calendar {
    fn default() -> Self {
        Self {
            id: 0,
            account_id: None,
            kind: CalendarKind::Local,
            name: "我的日程".into(),
            color: CALENDAR_PALETTE[0],
            visible: true,
            read_only: false,
            remote_url: None,
            remote_id: None,
            sync_token: None,
            ctag: None,
            username: None,
            sort_order: 0,
            last_synced_at: None,
            last_error: None,
        }
    }
}

/// 日程状态（RFC 5545 `STATUS`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum EventStatus {
    #[default]
    Confirmed,
    Tentative,
    Cancelled,
}

impl EventStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            EventStatus::Confirmed => "CONFIRMED",
            EventStatus::Tentative => "TENTATIVE",
            EventStatus::Cancelled => "CANCELLED",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "TENTATIVE" => EventStatus::Tentative,
            "CANCELLED" => EventStatus::Cancelled,
            _ => EventStatus::Confirmed,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            EventStatus::Confirmed => "已确认",
            EventStatus::Tentative => "暂定",
            EventStatus::Cancelled => "已取消",
        }
    }
}

/// 参会人响应状态（RFC 5545 `PARTSTAT`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ParticipationStatus {
    #[default]
    NeedsAction,
    Accepted,
    Tentative,
    Declined,
}

impl ParticipationStatus {
    pub fn as_ical(self) -> &'static str {
        match self {
            ParticipationStatus::NeedsAction => "NEEDS-ACTION",
            ParticipationStatus::Accepted => "ACCEPTED",
            ParticipationStatus::Tentative => "TENTATIVE",
            ParticipationStatus::Declined => "DECLINED",
        }
    }

    pub fn from_ical(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "ACCEPTED" => ParticipationStatus::Accepted,
            "TENTATIVE" => ParticipationStatus::Tentative,
            "DECLINED" => ParticipationStatus::Declined,
            _ => ParticipationStatus::NeedsAction,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ParticipationStatus::NeedsAction => "待回复",
            ParticipationStatus::Accepted => "已接受",
            ParticipationStatus::Tentative => "暂定",
            ParticipationStatus::Declined => "已拒绝",
        }
    }
}

/// 组织者或参会人信息。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attendee {
    pub name: Option<String>,
    pub email: String,
    #[serde(default)]
    pub status: ParticipationStatus,
    #[serde(default)]
    pub optional: bool,
}

impl Attendee {
    pub fn new(name: Option<String>, email: impl Into<String>) -> Self {
        Self {
            name: name.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            }),
            email: email.into().trim().to_owned(),
            status: ParticipationStatus::NeedsAction,
            optional: false,
        }
    }

    pub fn display_label(&self) -> String {
        match &self.name {
            Some(n) if !n.is_empty() => format!("{n} <{}>", self.email),
            _ => self.email.clone(),
        }
    }

    pub fn short_label(&self) -> &str {
        if let Some(n) = self.name.as_deref()
            && !n.is_empty()
        {
            return n;
        }
        self.email.split('@').next().unwrap_or(&self.email)
    }
}

/// 一条持久化日程记录（对应一个 `VEVENT` 主定义，重复日程由 `rrule` + `exdates` 描述）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: CalendarEventId,
    pub calendar_id: CalendarId,
    /// iCalendar 全局唯一 `UID`（跨邮件邀请更新与云端同步去重依据）。
    pub uid: String,
    /// 远端资源路径（CalDAV href）或远端事件 ID（Google / Microsoft）。
    pub remote_href: Option<String>,
    /// 远端版本校验标记（ETag / changeKey）。
    pub remote_etag: Option<String>,
    pub title: String,
    pub description: String,
    pub location: String,
    /// 解析或填写的在线会议链接（腾讯会议 / 飞书 / 钉钉 / Zoom / Teams / Meet 等）。
    pub meeting_url: Option<String>,
    /// 开始时间（Unix 秒，UTC；全天事件按本地/指定时区当天 00:00:00 对应时间戳存储）。
    pub start_ts: i64,
    /// 结束时间（Unix 秒，UTC，严格大于等于 `start_ts`）。
    pub end_ts: i64,
    pub all_day: bool,
    /// 原始或指定时区标识（如 `Asia/Shanghai`、`UTC`）。
    pub tzid: Option<String>,
    /// RFC 5545 重复规则（不含 `RRULE:` 前缀，如 `FREQ=WEEKLY;BYDAY=MO,WE,FR`）。
    pub rrule: Option<String>,
    /// 被排除的重复实例起始时间戳（UTC 秒）。
    #[serde(default)]
    pub exdates: Vec<i64>,
    pub status: EventStatus,
    pub organizer: Option<Attendee>,
    #[serde(default)]
    pub attendees: Vec<Attendee>,
    /// 当前用户在会议邀请中的响应状态。
    pub my_status: ParticipationStatus,
    /// 提前提醒分钟数（`Some(0)` 表示准时，`None` 表示不提醒）。
    pub reminder_mins: Option<u32>,
    /// 若该日程由邮件邀请或「邮件转日程」创建，记录来源邮件本地 ID。
    pub source_message_id: Option<MessageId>,
    /// RFC 5545 `SEQUENCE` 修订号。
    pub sequence: u32,
    /// 可选保留原始 `.ics` 文本，便于高保真导出与回写。
    pub raw_ics: Option<String>,
    pub updated_at: i64,
}

impl CalendarEvent {
    /// 生成不依赖网络的全局唯一 iCalendar UID。
    pub fn generate_uid() -> String {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut bytes = [0u8; 12];
        let _ = SystemRandom::new().fill(&mut bytes);
        let mut hex = String::with_capacity(24);
        for b in bytes {
            hex.push_str(&format!("{b:02x}"));
        }
        format!("{hex}@mini-mail.local")
    }

    pub fn duration_secs(&self) -> i64 {
        (self.end_ts - self.start_ts).max(if self.all_day { 86_400 } else { 0 })
    }
}

/// 重复规则展开后的单次具体日程实例（供月/周/日/列表渲染与提醒调度使用）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventOccurrence {
    pub event_id: CalendarEventId,
    pub calendar_id: CalendarId,
    pub uid: String,
    pub title: String,
    pub location: String,
    pub meeting_url: Option<String>,
    pub start_ts: i64,
    pub end_ts: i64,
    pub all_day: bool,
    pub is_recurring: bool,
    pub color: u32,
    pub calendar_name: String,
    pub status: EventStatus,
    pub my_status: ParticipationStatus,
    pub reminder_mins: Option<u32>,
    pub source_message_id: Option<MessageId>,
}

/// 邮件内 iMIP / `.ics` 方法类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum InviteMethod {
    #[default]
    Request,
    Reply,
    Cancel,
    Publish,
    Counter,
}

impl InviteMethod {
    pub fn from_ical(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "REPLY" => InviteMethod::Reply,
            "CANCEL" => InviteMethod::Cancel,
            "PUBLISH" => InviteMethod::Publish,
            "COUNTER" => InviteMethod::Counter,
            _ => InviteMethod::Request,
        }
    }

    pub fn as_ical(self) -> &'static str {
        match self {
            InviteMethod::Request => "REQUEST",
            InviteMethod::Reply => "REPLY",
            InviteMethod::Cancel => "CANCEL",
            InviteMethod::Publish => "PUBLISH",
            InviteMethod::Counter => "COUNTER",
        }
    }

    pub fn badge_label(self) -> &'static str {
        match self {
            InviteMethod::Request => "会议邀请",
            InviteMethod::Reply => "会议回复",
            InviteMethod::Cancel => "会议已取消",
            InviteMethod::Publish => "日程分享",
            InviteMethod::Counter => "时间变更建议",
        }
    }
}

/// 从邮件正文/附件中识别出的日历邀请结构。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarInvite {
    pub method: InviteMethod,
    pub event: CalendarEvent,
    pub raw_ics: String,
    /// 来源附件序号（若来自附件表）。
    pub attachment_index: Option<usize>,
}

/// 持久化在本地 `calendar_pending_ops` 中的远端日历待回写操作。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CalendarPendingOpKind {
    UpsertEvent {
        event_id: CalendarEventId,
    },
    DeleteEvent {
        uid: String,
        remote_href: Option<String>,
        remote_etag: Option<String>,
    },
}

/// 一条待回写的远端日历变更。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarPendingOp {
    pub id: i64,
    pub calendar_id: CalendarId,
    pub kind: CalendarPendingOpKind,
}

/// 即将触发或到点的日程提醒快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueReminder {
    pub event_id: CalendarEventId,
    pub calendar_id: CalendarId,
    pub occurrence_start: i64,
    pub occurrence_end: i64,
    pub fire_at: i64,
    pub title: String,
    pub location: String,
    pub meeting_url: Option<String>,
    pub calendar_name: String,
    pub color: u32,
    pub all_day: bool,
    pub reminder_mins: u32,
}

/// CalDAV 常见服务商预设（帮助用户一键填入服务器地址）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalDavPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub url: &'static str,
    pub hint: &'static str,
}

pub const CALDAV_PRESETS: &[CalDavPreset] = &[
    CalDavPreset {
        id: "qq",
        name: "QQ 邮箱日历",
        url: "https://dav.qq.com/",
        hint: "使用 QQ 邮箱地址与 16 位授权码（可自动复用已添加的 QQ 邮箱凭据）。",
    },
    CalDavPreset {
        id: "163",
        name: "网易 163 日历",
        url: "https://caldav.163.com/",
        hint: "使用 163 邮箱地址与客户端授权密码。",
    },
    CalDavPreset {
        id: "126",
        name: "网易 126 日历",
        url: "https://caldav.126.com/",
        hint: "使用 126 邮箱地址与客户端授权密码。",
    },
    CalDavPreset {
        id: "icloud",
        name: "iCloud 日历",
        url: "https://caldav.icloud.com/",
        hint: "填写 Apple ID 与在 appleid.apple.com 生成的 App 专用密码。",
    },
    CalDavPreset {
        id: "fastmail",
        name: "Fastmail",
        url: "https://caldav.fastmail.com/",
        hint: "填写 Fastmail 邮箱与支持 CalDAV 的应用密码。",
    },
    CalDavPreset {
        id: "custom",
        name: "自定义 CalDAV",
        url: "",
        hint: "填写 Nextcloud / Radicale / Baïkal / 飞书等服务器的 CalDAV 根地址或日历集合 URL。",
    },
];

/// 按邮箱域名猜测默认 CalDAV 服务器地址。
pub fn guess_caldav_url_for_email(email: &str) -> Option<&'static str> {
    let domain = email.trim().rsplit_once('@')?.1.to_ascii_lowercase();
    match domain.as_str() {
        "qq.com" | "foxmail.com" => Some("https://dav.qq.com/"),
        "163.com" => Some("https://caldav.163.com/"),
        "126.com" => Some("https://caldav.126.com/"),
        "icloud.com" | "me.com" | "mac.com" => Some("https://caldav.icloud.com/"),
        "fastmail.com" | "fastmail.fm" => Some("https://caldav.fastmail.com/"),
        _ => None,
    }
}
