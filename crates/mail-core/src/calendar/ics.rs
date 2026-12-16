//! RFC 5545 iCalendar (`.ics`) 解析/序列化与 RFC 6047 iMIP 会议邀请/回复构造。
//!
//! - 正确处理 RFC 5545 折行展开（`CRLF + SP/HTAB`）、文本转义（`\n`, `\,`, `\;`, `\\`）
//!   以及带引号的参数值（`CN="张三, 研发";PARTSTAT=ACCEPTED`）；
//! - 解析 `VTIMEZONE` 自定义偏移、`VEVENT`、`VALARM`（`-PT15M` / `-P1D`）、`RRULE`、`EXDATE`；
//! - 自动从 `URL`、`LOCATION` 或 `DESCRIPTION` 嗅探在线会议链接（腾讯会议 / 飞书 / 钉钉 / Zoom / Teams / Meet）；
//! - 生成标准 75-octet 折行的 `.ics` 文本，可用于导出、CalDAV `PUT` 以及通过 SMTP 发送标准 iMIP `REQUEST`/`REPLY`/`CANCEL`。

use std::collections::HashMap;

use chrono::{Duration, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};

use super::model::{
    Attendee, CalendarEvent, CalendarInvite, EventStatus, InviteMethod, ParticipationStatus,
};
use super::tz::{local_naive_to_utc_ts, naive_to_utc_ts, normalize_tzid, parse_fixed_offset_secs};

/// `DURATION` 的上限（约 10 年）。该值由发件人控制，过大时换算本地时间会超出可表示范围。
const MAX_DURATION_SECS: i64 = 10 * 366 * 86_400;

/// 解析一份完整的 `.ics` 文件，返回 `(METHOD, 解析到的 VEVENT 列表)`。
pub fn parse_ics(raw: &str) -> (InviteMethod, Vec<CalendarEvent>) {
    let lines = unfold_ical_lines(raw);
    let mut method = InviteMethod::Publish;
    let mut vtz_offsets: HashMap<String, i32> = HashMap::new();
    let mut events = Vec::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Root,
        VTimezone,
        VTimezoneSub,
        VEvent,
        VAlarm,
        Other,
    }

    let mut stack: Vec<Section> = vec![Section::Root];
    let mut cur_tzid: Option<String> = None;
    let mut cur_event: Option<EventBuilder> = None;
    let mut alarm_trigger_mins: Option<u32> = None;

    for line in &lines {
        let Some((name_upper, params, value)) = parse_content_line(line) else {
            continue;
        };
        let top = *stack.last().unwrap_or(&Section::Root);

        if name_upper == "BEGIN" {
            let block = value.trim().to_ascii_uppercase();
            match block.as_str() {
                "VCALENDAR" => stack.push(Section::Root),
                "VTIMEZONE" => {
                    cur_tzid = None;
                    stack.push(Section::VTimezone);
                }
                "STANDARD" | "DAYLIGHT" if top == Section::VTimezone => {
                    stack.push(Section::VTimezoneSub);
                }
                "VEVENT" => {
                    cur_event = Some(EventBuilder::default());
                    stack.push(Section::VEvent);
                }
                "VALARM" if top == Section::VEvent => {
                    alarm_trigger_mins = None;
                    stack.push(Section::VAlarm);
                }
                _ => stack.push(Section::Other),
            }
            continue;
        }
        if name_upper == "END" {
            let block = value.trim().to_ascii_uppercase();
            if block == "VALARM"
                && top == Section::VAlarm
                && let (Some(ev), Some(mins)) = (&mut cur_event, alarm_trigger_mins.take())
                && ev.reminder_mins.is_none()
            {
                ev.reminder_mins = Some(mins);
            } else if block == "VEVENT"
                && top == Section::VEvent
                && let Some(builder) = cur_event.take()
                && let Some(ev) = builder.finish(&vtz_offsets, raw)
            {
                events.push(ev);
            } else if block == "VTIMEZONE" && top == Section::VTimezone {
                cur_tzid = None;
            }
            if stack.len() > 1 {
                stack.pop();
            }
            continue;
        }

        match top {
            Section::Root => {
                if name_upper == "METHOD" {
                    method = InviteMethod::from_ical(value);
                }
            }
            Section::VTimezone => {
                if name_upper == "TZID" {
                    cur_tzid = Some(value.trim().trim_matches('"').to_owned());
                }
            }
            Section::VTimezoneSub => {
                if name_upper == "TZOFFSETTO"
                    && let Some(tz) = &cur_tzid
                    && let Some(secs) = parse_fixed_offset_secs(value)
                {
                    vtz_offsets.entry(tz.clone()).or_insert(secs);
                    vtz_offsets.entry(normalize_tzid(tz)).or_insert(secs);
                }
            }
            Section::VEvent => {
                if let Some(ev) = &mut cur_event {
                    ev.apply(&name_upper, &params, value);
                }
            }
            Section::VAlarm => {
                if name_upper == "TRIGGER"
                    && let Some(mins) = parse_alarm_trigger_mins(value)
                {
                    alarm_trigger_mins = Some(mins);
                }
            }
            Section::Other => {}
        }
    }

    (method, events)
}

/// 从邮件内容里提取单条会议邀请（取首个有效 `VEVENT`）。
pub fn parse_invite(
    raw_ics: &str,
    header_method: Option<&str>,
    attachment_index: Option<usize>,
) -> Option<CalendarInvite> {
    let (ics_method, mut events) = parse_ics(raw_ics);
    let event = events.drain(..).next()?;
    let method = if let Some(hm) = header_method.map(str::trim).filter(|s| !s.is_empty()) {
        InviteMethod::from_ical(hm)
    } else if raw_ics.to_ascii_uppercase().contains("METHOD:") {
        ics_method
    } else {
        InviteMethod::Request
    };
    Some(CalendarInvite {
        method,
        event,
        raw_ics: raw_ics.to_owned(),
        attachment_index,
    })
}

/// 将单条日程序列化为标准 RFC 5545 `.ics` 文本（适用于 CalDAV `PUT`、单日程导出）。
pub fn serialize_event_ics(event: &CalendarEvent, method: Option<InviteMethod>) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(32);
    lines.push("BEGIN:VCALENDAR".into());
    lines.push("VERSION:2.0".into());
    lines.push("PRODID:-//Mini-Mail//Calendar//ZH".into());
    lines.push("CALSCALE:GREGORIAN".into());
    if let Some(m) = method {
        lines.push(format!("METHOD:{}", m.as_ical()));
    }
    push_vevent_lines(&mut lines, event);
    lines.push("END:VCALENDAR".into());
    fold_ical_lines(&lines)
}

/// 将整本日历的多个日程序列化为一个 `.ics` 文件（适用于整本导出）。
pub fn serialize_calendar_ics(calendar_name: &str, events: &[CalendarEvent]) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(16 + events.len() * 20);
    lines.push("BEGIN:VCALENDAR".into());
    lines.push("VERSION:2.0".into());
    lines.push("PRODID:-//Mini-Mail//Calendar//ZH".into());
    lines.push("CALSCALE:GREGORIAN".into());
    lines.push(format!("X-WR-CALNAME:{}", escape_ical_text(calendar_name)));
    for ev in events {
        push_vevent_lines(&mut lines, ev);
    }
    lines.push("END:VCALENDAR".into());
    fold_ical_lines(&lines)
}

/// 构造 RFC 6047 iMIP `METHOD:REPLY` 的 `.ics` 回复体，用于向会议组织者发送接受/暂定/拒绝响应。
pub fn build_rsvp_reply_ics(
    event: &CalendarEvent,
    responder_name: Option<&str>,
    responder_email: &str,
    response: ParticipationStatus,
) -> String {
    let mut reply = event.clone();
    reply.attendees = vec![Attendee {
        name: responder_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        email: responder_email.trim().to_owned(),
        status: response,
        optional: false,
    }];
    reply.reminder_mins = None;
    serialize_event_ics(&reply, Some(InviteMethod::Reply))
}

fn push_vevent_lines(lines: &mut Vec<String>, event: &CalendarEvent) {
    lines.push("BEGIN:VEVENT".into());
    let uid = if event.uid.trim().is_empty() {
        CalendarEvent::generate_uid()
    } else {
        event.uid.trim().to_owned()
    };
    lines.push(format!("UID:{uid}"));
    lines.push(format!(
        "DTSTAMP:{}",
        format_utc_datetime(Utc::now().timestamp())
    ));
    if event.all_day {
        let start_d = ts_to_local_date(event.start_ts);
        let end_d = ts_to_local_date(event.end_ts.max(event.start_ts + 86_400));
        let end_d = if end_d <= start_d {
            start_d.succ_opt().unwrap_or(start_d)
        } else {
            end_d
        };
        lines.push(format!("DTSTART;VALUE=DATE:{}", start_d.format("%Y%m%d")));
        lines.push(format!("DTEND;VALUE=DATE:{}", end_d.format("%Y%m%d")));
    } else {
        lines.push(format!("DTSTART:{}", format_utc_datetime(event.start_ts)));
        lines.push(format!(
            "DTEND:{}",
            format_utc_datetime(event.end_ts.max(event.start_ts))
        ));
    }
    lines.push(format!("SUMMARY:{}", escape_ical_text(&event.title)));
    if !event.description.trim().is_empty() {
        lines.push(format!(
            "DESCRIPTION:{}",
            escape_ical_text(&event.description)
        ));
    }
    if !event.location.trim().is_empty() {
        lines.push(format!("LOCATION:{}", escape_ical_text(&event.location)));
    }
    if let Some(url) = event
        .meeting_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("URL:{url}"));
    }
    if let Some(rrule) = event
        .rrule
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let clean = rrule
            .strip_prefix("RRULE:")
            .or_else(|| rrule.strip_prefix("rrule:"))
            .unwrap_or(rrule);
        lines.push(format!("RRULE:{clean}"));
    }
    for &ex in &event.exdates {
        if event.all_day {
            lines.push(format!(
                "EXDATE;VALUE=DATE:{}",
                ts_to_local_date(ex).format("%Y%m%d")
            ));
        } else {
            lines.push(format!("EXDATE:{}", format_utc_datetime(ex)));
        }
    }
    lines.push(format!("STATUS:{}", event.status.as_str()));
    lines.push(format!("SEQUENCE:{}", event.sequence));
    if let Some(org) = &event.organizer
        && !org.email.trim().is_empty()
    {
        if let Some(name) = org.name.as_deref().filter(|s| !s.is_empty()) {
            lines.push(format!(
                "ORGANIZER;CN=\"{}\":mailto:{}",
                sanitize_param(name),
                org.email.trim()
            ));
        } else {
            lines.push(format!("ORGANIZER:mailto:{}", org.email.trim()));
        }
    }
    for att in &event.attendees {
        if att.email.trim().is_empty() {
            continue;
        }
        let mut params = Vec::new();
        if let Some(name) = att.name.as_deref().filter(|s| !s.is_empty()) {
            params.push(format!("CN=\"{}\"", sanitize_param(name)));
        }
        if att.optional {
            params.push("ROLE=OPT-PARTICIPANT".into());
        } else {
            params.push("ROLE=REQ-PARTICIPANT".into());
        }
        params.push(format!("PARTSTAT={}", att.status.as_ical()));
        params.push("RSVP=TRUE".into());
        lines.push(format!(
            "ATTENDEE;{}:mailto:{}",
            params.join(";"),
            att.email.trim()
        ));
    }
    if let Some(mins) = event.reminder_mins {
        lines.push("BEGIN:VALARM".into());
        lines.push("ACTION:DISPLAY".into());
        lines.push(format!("DESCRIPTION:{}", escape_ical_text(&event.title)));
        if mins == 0 {
            lines.push("TRIGGER:PT0S".into());
        } else {
            lines.push(format!("TRIGGER:-PT{mins}M"));
        }
        lines.push("END:VALARM".into());
    }
    lines.push("END:VEVENT".into());
}

/// 从地点、URL 或正文中自动嗅探常见的视频会议链接。
pub fn detect_meeting_url(
    explicit_url: Option<&str>,
    location: &str,
    description: &str,
) -> Option<String> {
    if let Some(u) = explicit_url.and_then(first_https_url) {
        return Some(u);
    }
    for text in [location, description] {
        for cand in extract_urls(text) {
            if is_known_meeting_url(&cand) {
                return Some(cand);
            }
        }
    }
    // 若地点本身就是纯 https 链接也提取出来。
    first_https_url(location)
}

fn is_known_meeting_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    [
        "meeting.tencent.com",
        "voovmeeting.com",
        "vc.feishu.cn",
        "vc.larksuite.com",
        "meeting.dingtalk.com",
        "zoom.us/",
        "zoom.com/",
        "teams.microsoft.com/l/meetup-join",
        "teams.live.com/meet",
        "meet.google.com/",
        "webex.com/",
        "meeting.huaweicloud.com",
        "meeting.weixin.qq.com",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn first_https_url(text: &str) -> Option<String> {
    extract_urls(text).into_iter().next()
}

fn extract_urls(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(idx) = rest.find("https://").or_else(|| rest.find("http://")) {
        let slice = &rest[idx..];
        let end = slice
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | ')' | ']' | '）' | '】')
            })
            .unwrap_or(slice.len());
        let cand = slice[..end].trim_end_matches([',', '.', ';', '!', '?', '，', '。']);
        if cand.len() > 10 {
            out.push(cand.to_owned());
        }
        rest = &slice[end..];
    }
    out
}

#[derive(Default)]
struct EventBuilder {
    uid: Option<String>,
    title: Option<String>,
    description: Option<String>,
    location: Option<String>,
    url: Option<String>,
    dtstart_raw: Option<(String, Option<String>, bool)>,
    dtend_raw: Option<(String, Option<String>, bool)>,
    duration_secs: Option<i64>,
    rrule: Option<String>,
    exdates_raw: Vec<(String, Option<String>, bool)>,
    status: EventStatus,
    organizer: Option<Attendee>,
    attendees: Vec<Attendee>,
    reminder_mins: Option<u32>,
    sequence: u32,
}

impl EventBuilder {
    fn apply(&mut self, name: &str, params: &[(String, String)], value: &str) {
        let tzid = param_value(params, "TZID").map(str::to_owned);
        let is_date = param_value(params, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
        match name {
            "UID" => self.uid = Some(value.trim().to_owned()),
            "SUMMARY" => self.title = Some(unescape_ical_text(value)),
            "DESCRIPTION" => self.description = Some(unescape_ical_text(value)),
            "LOCATION" => self.location = Some(unescape_ical_text(value)),
            "URL" | "X-GOOGLE-CONFERENCE" => {
                if self.url.is_none() && !value.trim().is_empty() {
                    self.url = Some(value.trim().to_owned());
                }
            }
            "DTSTART" => {
                self.dtstart_raw = Some((value.trim().to_owned(), tzid, is_date));
            }
            "DTEND" => {
                self.dtend_raw = Some((value.trim().to_owned(), tzid, is_date));
            }
            "DURATION" => {
                self.duration_secs = parse_iso_duration_secs(value);
            }
            "RRULE" => {
                let v = value.trim();
                if !v.is_empty() {
                    self.rrule = Some(v.to_owned());
                }
            }
            "EXDATE" => {
                for part in value.split(',') {
                    let p = part.trim();
                    if !p.is_empty() {
                        self.exdates_raw.push((p.to_owned(), tzid.clone(), is_date));
                    }
                }
            }
            "STATUS" => {
                self.status = EventStatus::from_str_lossy(value);
            }
            "SEQUENCE" => {
                if let Ok(n) = value.trim().parse::<u32>() {
                    self.sequence = n;
                }
            }
            "ORGANIZER" => {
                let email = strip_mailto(value);
                if !email.is_empty() {
                    let name = param_value(params, "CN").map(unescape_ical_text);
                    self.organizer = Some(Attendee::new(name, email));
                }
            }
            "ATTENDEE" => {
                let email = strip_mailto(value);
                if !email.is_empty() {
                    let name = param_value(params, "CN").map(unescape_ical_text);
                    let status = param_value(params, "PARTSTAT")
                        .map(ParticipationStatus::from_ical)
                        .unwrap_or_default();
                    let optional = param_value(params, "ROLE")
                        .is_some_and(|r| r.eq_ignore_ascii_case("OPT-PARTICIPANT"));
                    self.attendees.push(Attendee {
                        name: name.filter(|s| !s.is_empty()),
                        email,
                        status,
                        optional,
                    });
                }
            }
            _ => {}
        }
    }

    fn finish(self, vtz_offsets: &HashMap<String, i32>, raw_ics: &str) -> Option<CalendarEvent> {
        let (start_val, start_tz, start_is_date) = self.dtstart_raw?;
        let (start_ts, all_day) =
            parse_ical_datetime(&start_val, start_tz.as_deref(), start_is_date, vtz_offsets)?;

        let end_ts = if let Some((end_val, end_tz, end_is_date)) = self.dtend_raw {
            parse_ical_datetime(
                &end_val,
                end_tz.as_deref().or(start_tz.as_deref()),
                end_is_date || all_day,
                vtz_offsets,
            )
            .map(|(ts, _)| ts)
            .unwrap_or_else(|| start_ts + if all_day { 86_400 } else { 3600 })
        } else if let Some(dur) = self.duration_secs {
            start_ts + dur.clamp(0, MAX_DURATION_SECS)
        } else {
            start_ts + if all_day { 86_400 } else { 3600 }
        };

        let exdates: Vec<i64> = self
            .exdates_raw
            .into_iter()
            .filter_map(|(v, tz, d)| {
                parse_ical_datetime(&v, tz.as_deref().or(start_tz.as_deref()), d, vtz_offsets)
                    .map(|(ts, _)| ts)
            })
            .collect();

        let location = self.location.unwrap_or_default();
        let description = self.description.unwrap_or_default();
        let meeting_url = detect_meeting_url(self.url.as_deref(), &location, &description);

        Some(CalendarEvent {
            id: 0,
            calendar_id: 0,
            uid: self
                .uid
                .filter(|s| !s.is_empty())
                .unwrap_or_else(CalendarEvent::generate_uid),
            remote_href: None,
            remote_etag: None,
            title: self
                .title
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "（无标题日程）".into()),
            description,
            location,
            meeting_url,
            start_ts,
            end_ts: end_ts.max(start_ts),
            all_day,
            tzid: start_tz.map(|t| normalize_tzid(&t)),
            rrule: self.rrule,
            exdates,
            status: self.status,
            organizer: self.organizer,
            attendees: self.attendees,
            my_status: ParticipationStatus::NeedsAction,
            reminder_mins: self.reminder_mins,
            source_message_id: None,
            sequence: self.sequence,
            raw_ics: Some(raw_ics.to_owned()),
            updated_at: Utc::now().timestamp(),
        })
    }
}

/// 展开 RFC 5545 折行：以空格或制表符开头的续行直接拼接到上一行尾部。
fn unfold_ical_lines(raw: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw_line in raw.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(cont) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some(last) = lines.last_mut() {
                last.push_str(cont);
            }
        } else if !line.is_empty() {
            lines.push(line.to_owned());
        }
    }
    lines
}

/// RFC 5545 输出按 75 字节以内安全 UTF-8 字符边界折行。
fn fold_ical_lines(lines: &[String]) -> String {
    let mut out = String::with_capacity(lines.len() * 48);
    for line in lines {
        if line.len() <= 75 {
            out.push_str(line);
            out.push_str("\r\n");
            continue;
        }
        let mut cur_bytes = 0usize;
        for ch in line.chars() {
            let clen = ch.len_utf8();
            if cur_bytes + clen > 74 && cur_bytes > 0 {
                out.push_str("\r\n ");
                cur_bytes = 1;
            }
            out.push(ch);
            cur_bytes += clen;
        }
        out.push_str("\r\n");
    }
    out
}

type ParsedContentLine<'a> = (String, Vec<(String, String)>, &'a str);

/// 解析单条内容行：`NAME;PARAM1=VAL1;PARAM2="VAL2":VALUE`。
fn parse_content_line(line: &str) -> Option<ParsedContentLine<'_>> {
    let mut in_quotes = false;
    let mut colon_idx = None;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let colon = colon_idx?;
    let lhs = &line[..colon];
    let value = &line[colon + 1..];

    let mut segments = Vec::new();
    let mut start = 0usize;
    in_quotes = false;
    for (idx, ch) in lhs.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                segments.push(&lhs[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    segments.push(&lhs[start..]);

    let name = segments.first()?.trim().to_ascii_uppercase();
    if name.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    for seg in segments.into_iter().skip(1) {
        if let Some((k, v)) = seg.split_once('=') {
            params.push((
                k.trim().to_ascii_uppercase(),
                v.trim().trim_matches('"').to_owned(),
            ));
        }
    }
    Some((name, params, value))
}

fn param_value<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn parse_ical_datetime(
    val: &str,
    tzid: Option<&str>,
    force_date: bool,
    vtz_offsets: &HashMap<String, i32>,
) -> Option<(i64, bool)> {
    let s = val.trim();
    if force_date || (s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit())) {
        let y: i32 = s.get(0..4)?.parse().ok()?;
        let m: u32 = s.get(4..6)?.parse().ok()?;
        let d: u32 = s.get(6..8)?.parse().ok()?;
        let naive = NaiveDate::from_ymd_opt(y, m, d)?.and_hms_opt(0, 0, 0)?;
        return Some((local_naive_to_utc_ts(naive), true));
    }
    let utc = s.ends_with('Z') || s.ends_with('z');
    let clean = s.trim_end_matches(['Z', 'z']);
    if clean.len() >= 15 && clean.as_bytes().get(8) == Some(&b'T') {
        let y: i32 = clean.get(0..4)?.parse().ok()?;
        let m: u32 = clean.get(4..6)?.parse().ok()?;
        let d: u32 = clean.get(6..8)?.parse().ok()?;
        let hh: u32 = clean.get(9..11)?.parse().ok()?;
        let mm: u32 = clean.get(11..13)?.parse().ok()?;
        let ss: u32 = clean.get(13..15)?.parse().ok()?;
        let naive = NaiveDate::from_ymd_opt(y, m, d)?.and_hms_opt(hh, mm, ss)?;
        let ts = if utc {
            naive.and_utc().timestamp()
        } else {
            naive_to_utc_ts(naive, tzid, vtz_offsets)
        };
        return Some((ts, false));
    }
    // 兼容 RFC 3339 变体（如 `2026-12-16T15:00:00Z`）
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some((dt.timestamp(), false));
    }
    None
}

fn parse_alarm_trigger_mins(val: &str) -> Option<u32> {
    let secs = parse_iso_duration_secs(val)?;
    if secs > 0 {
        return None;
    }
    Some(((-secs) / 60).clamp(0, 40_320) as u32)
}

fn parse_iso_duration_secs(raw: &str) -> Option<i64> {
    let s = raw.trim().to_ascii_uppercase();
    let (sign, rest) = if let Some(r) = s.strip_prefix('-') {
        (-1i64, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (1i64, r)
    } else {
        (1i64, s.as_str())
    };
    let rest = rest.strip_prefix('P')?;
    let mut total: i64 = 0;
    let mut num = String::new();
    let mut in_time = false;
    let mut saw_unit = false;
    for ch in rest.chars() {
        if ch == 'T' {
            in_time = true;
            continue;
        }
        if ch.is_ascii_digit() {
            num.push(ch);
            continue;
        }
        let val = num.parse::<i64>().ok()?;
        num.clear();
        saw_unit = true;
        match (in_time, ch) {
            (false, 'W') => total = total.saturating_add(val.saturating_mul(7 * 86_400)),
            (false, 'D') => total = total.saturating_add(val.saturating_mul(86_400)),
            (true, 'H') => total = total.saturating_add(val.saturating_mul(3600)),
            (true, 'M') => total = total.saturating_add(val.saturating_mul(60)),
            (true, 'S') => total = total.saturating_add(val),
            _ => return None,
        }
    }
    saw_unit.then_some(sign.saturating_mul(total))
}

fn strip_mailto(raw: &str) -> String {
    let trimmed = raw.trim();
    // 值可能是不带 `mailto:` 的中文姓名，只能按字符边界取前缀，不能直接按字节切片。
    match trimmed.split_at_checked(7) {
        Some((scheme, addr)) if scheme.eq_ignore_ascii_case("mailto:") => addr.trim().to_owned(),
        _ => trimmed.to_owned(),
    }
}

fn escape_ical_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_ical_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn sanitize_param(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n'))
        .collect()
}

fn format_utc_datetime(ts: i64) -> String {
    Utc.timestamp_opt(ts, 0)
        .single()
        .unwrap_or_else(Utc::now)
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
}

fn ts_to_local_date(ts: i64) -> NaiveDate {
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.with_timezone(&Local).date_naive())
        .unwrap_or_else(|| Local::now().date_naive())
}

/// 便捷构造 RFC 3339 时间字符串（供 Google Calendar / Microsoft Graph API 序列化复用）。
pub fn format_rfc3339_utc(ts: i64) -> String {
    Utc.timestamp_opt(ts, 0)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339()
}

/// 便捷解析 YYYY-MM-DD 本地日期为当天 00:00:00 UTC 时间戳。
pub fn parse_ymd_local_ts(ymd: &str) -> Option<i64> {
    let d = NaiveDate::parse_from_str(ymd.trim(), "%Y-%m-%d").ok()?;
    let naive = NaiveDateTime::new(d, chrono::NaiveTime::from_hms_opt(0, 0, 0)?);
    Some(local_naive_to_utc_ts(naive))
}

/// 便捷计算天数偏移后的结束日期（`YYYY-MM-DD`）。
pub fn format_local_ymd(ts: i64) -> String {
    ts_to_local_date(ts).format("%Y-%m-%d").to_string()
}

/// 辅助计算两个本地日期的时间戳差。
pub fn add_days_ts(ts: i64, days: i64) -> i64 {
    ts.saturating_add(Duration::days(days).num_seconds())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_folded_outlook_ics_with_windows_tz_valarm_and_meeting_link() {
        let sample = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
METHOD:REQUEST\r\n\
BEGIN:VEVENT\r\n\
UID:meeting-2026-001@example.com\r\n\
DTSTART;TZID=\"China Standard Time\":20261217T150000\r\n\
DTEND;TZID=\"China Standard Time\":20261217T160000\r\n\
SUMMARY:Q4 产品路线图评审\\, 第一阶段\r\n\
DESCRIPTION:请提前准备文档\\n腾讯会议链接：\r\n https://meeting.tencent.com/dm/abc123456\r\n\
LOCATION:3楼 星云会议室\r\n\
ORGANIZER;CN=\"韩梅梅\":mailto:han@example.com\r\n\
ATTENDEE;CN=\"李雷\";PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:lilei@qq.com\r\n\
RRULE:FREQ=WEEKLY;BYDAY=TH;COUNT=4\r\n\
BEGIN:VALARM\r\n\
ACTION:DISPLAY\r\n\
TRIGGER:-PT15M\r\n\
END:VALARM\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let invite = parse_invite(sample, None, Some(0)).unwrap();
        assert_eq!(invite.method, InviteMethod::Request);
        assert_eq!(invite.event.uid, "meeting-2026-001@example.com");
        assert_eq!(invite.event.title, "Q4 产品路线图评审, 第一阶段");
        assert_eq!(invite.event.location, "3楼 星云会议室");
        assert_eq!(
            invite.event.meeting_url.as_deref(),
            Some("https://meeting.tencent.com/dm/abc123456")
        );
        assert_eq!(invite.event.reminder_mins, Some(15));
        assert_eq!(
            invite.event.rrule.as_deref(),
            Some("FREQ=WEEKLY;BYDAY=TH;COUNT=4")
        );
        assert_eq!(invite.event.tzid.as_deref(), Some("Asia/Shanghai"));
        assert_eq!(
            Utc.timestamp_opt(invite.event.start_ts, 0)
                .unwrap()
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2026-12-17 07:00"
        );
        assert_eq!(invite.event.attendees.len(), 1);
        assert_eq!(invite.event.attendees[0].email, "lilei@qq.com");
    }

    #[test]
    fn roundtrips_event_and_rsvp_reply_ics() {
        let ev = CalendarEvent {
            id: 1,
            calendar_id: 1,
            uid: "roundtrip-1@mini-mail.local".into(),
            remote_href: None,
            remote_etag: None,
            title: "周会：同步进度, 风险; 排期".into(),
            description: "第一行\n第二行".into(),
            location: "线上".into(),
            meeting_url: Some("https://meet.google.com/abc-defg-hij".into()),
            start_ts: 1_797_400_000,
            end_ts: 1_797_403_600,
            all_day: false,
            tzid: Some("Asia/Shanghai".into()),
            rrule: Some("FREQ=WEEKLY;BYDAY=MO".into()),
            exdates: vec![1_798_004_800],
            status: EventStatus::Confirmed,
            organizer: Some(Attendee::new(Some("Alice".into()), "alice@example.com")),
            attendees: vec![Attendee::new(Some("Bob".into()), "bob@example.com")],
            my_status: ParticipationStatus::NeedsAction,
            reminder_mins: Some(10),
            source_message_id: None,
            sequence: 2,
            raw_ics: None,
            updated_at: 1_797_400_000,
        };

        let ics = serialize_event_ics(&ev, Some(InviteMethod::Request));
        let (method, parsed) = parse_ics(&ics);
        assert_eq!(method, InviteMethod::Request);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].uid, ev.uid);
        assert_eq!(parsed[0].title, ev.title);
        assert_eq!(parsed[0].description, ev.description);
        assert_eq!(parsed[0].meeting_url, ev.meeting_url);
        assert_eq!(parsed[0].reminder_mins, Some(10));
        assert_eq!(parsed[0].exdates, vec![1_798_004_800]);
        assert_eq!(parsed[0].sequence, 2);

        let reply_ics = build_rsvp_reply_ics(
            &ev,
            Some("Bob"),
            "bob@example.com",
            ParticipationStatus::Accepted,
        );
        let (rmethod, rparsed) = parse_ics(&reply_ics);
        assert_eq!(rmethod, InviteMethod::Reply);
        assert_eq!(
            rparsed[0].attendees[0].status,
            ParticipationStatus::Accepted
        );
    }

    #[test]
    fn organizer_without_mailto_keeps_chinese_name_without_panicking() {
        let raw = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:cn-1\r\nDTSTART:20261217T070000Z\r\nORGANIZER:张三丰\r\nATTENDEE:研发中心会议室\r\nATTENDEE:MAILTO:li@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let ev = parse_invite(raw, None, None).unwrap().event;
        assert_eq!(ev.organizer.unwrap().email, "张三丰");
        assert_eq!(ev.attendees[0].email, "研发中心会议室");
        assert_eq!(ev.attendees[1].email, "li@example.com");
    }

    /// `.ics` 内容完全由发件人控制，打开邮件时就会解析：任何位置出现多字节字符或被截断都不能让程序崩溃。
    /// 替换时保持总字节数不变，专门覆盖「长度校验通过、切片却落在字符中间」的情况。
    #[test]
    fn multibyte_or_truncated_invite_never_panics() {
        use super::super::rrule::{RecurrenceRule, expand_event_occurrences};

        let base = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VTIMEZONE\r\nTZID:Custom\r\nBEGIN:STANDARD\r\nTZOFFSETTO:+0800\r\nEND:STANDARD\r\nBEGIN:DAYLIGHT\r\nTZOFFSETTO:+080000\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:fuzz-1\r\nDTSTART;TZID=\"UTC+0800\":20261217T150000\r\nDTEND;TZID=Custom:20261217T160000\r\nDURATION:PT1H30M\r\nRRULE:FREQ=WEEKLY;BYDAY=MO,-1FR;UNTIL=20270101T000000Z\r\nEXDATE:20261224T150000,20261231\r\nORGANIZER;CN=\"Zhang\":mailto:zhang@example.com\r\nATTENDEE;PARTSTAT=ACCEPTED:mailto:li@example.com\r\nURL:https://meeting.tencent.com/dm/abc\r\nBEGIN:VALARM\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert!(base.is_ascii());
        let check = |raw: &str| {
            let Some(invite) = parse_invite(raw, None, None) else {
                return;
            };
            let ev = invite.event;
            if let Some(rule) = ev.rrule.as_deref().and_then(RecurrenceRule::parse) {
                let _ = rule.describe_zh();
            }
            let _ = expand_event_occurrences(
                ev.start_ts,
                ev.end_ts,
                ev.all_day,
                ev.rrule.as_deref(),
                &ev.exdates,
                ev.start_ts,
                ev.start_ts + 30 * 86_400,
            );
        };
        check(base);
        for at in 0..base.len() {
            check(&base[..at]);
            for wide in ["é", "中", "😀"] {
                if let Some(tail) = base.get(at + wide.len()..) {
                    check(&format!("{}{wide}{tail}", &base[..at]));
                }
            }
        }
    }

    #[test]
    fn absurd_duration_is_capped() {
        let raw = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:dur-1\r\nDTSTART:20261217T070000Z\r\nDURATION:P9223372036854775807W\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let ev = parse_invite(raw, None, None).unwrap().event;
        assert_eq!(ev.end_ts - ev.start_ts, MAX_DURATION_SECS);
    }
}
