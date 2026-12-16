//! Microsoft Graph Calendar REST API v1.0 双向同步客户端（Outlook / Microsoft 365）。
//!
//! 微软不支持 CalDAV，且单次 Access Token 仅对应一个资源受众（Audience）：
//! 调用方通过 `oauth::refresh_microsoft_graph_token` 获取面向 `https://graph.microsoft.com`
//! 的专属 Access Token 后调用本模块接口。

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use serde_json::{Value, json};

use crate::http_client::{self, HttpRequest};

use super::ics::{detect_meeting_url, format_local_ymd, parse_ymd_local_ts};
use super::model::{Attendee, CalendarEvent, EventStatus, ParticipationStatus};

pub const DEFAULT_MS_GRAPH_API: &str = "https://graph.microsoft.com/v1.0";

/// 需要用户重新完成包含 Microsoft Graph 日历权限的 OAuth2 授权。
#[derive(Debug, thiserror::Error)]
#[error("Outlook 日历授权不足或已失效，请重新授权：{0}")]
pub struct MicrosoftCalendarAuthError(pub String);

/// 发现的一本 Outlook / Microsoft 365 日历。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicrosoftCalendarInfo {
    pub remote_id: String,
    pub name: String,
    pub color: Option<u32>,
    pub is_default: bool,
    pub read_only: bool,
}

/// 单次 Microsoft Graph 增量/全量同步批次。
#[derive(Clone, Debug)]
pub struct MicrosoftSyncBatch {
    pub upserted: Vec<CalendarEvent>,
    pub deleted_remote_ids: Vec<String>,
    pub full_snapshot: bool,
    pub next_delta_link: Option<String>,
}

/// 列出当前 Microsoft 账户下的全部日历。
pub async fn list_calendars(
    graph_access_token: &str,
    base_url: Option<&str>,
) -> Result<Vec<MicrosoftCalendarInfo>> {
    let api = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_MS_GRAPH_API)
        .trim_end_matches('/');
    let url = format!("{api}/me/calendars");
    let resp = http_client::send(
        HttpRequest::new("GET", &url)
            .header("Authorization", format!("Bearer {graph_access_token}"))
            .header("Accept", "application/json"),
    )
    .await?;
    check_graph_status(&resp)?;
    let parsed: Value = serde_json::from_slice(&resp.body).context("解析 Outlook 日历列表失败")?;
    let mut out = Vec::new();
    if let Some(arr) = parsed.get("value").and_then(Value::as_array) {
        for item in arr {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Outlook 日历")
                .to_owned();
            let color = item
                .get("hexColor")
                .and_then(Value::as_str)
                .and_then(|s| u32::from_str_radix(s.trim_start_matches('#'), 16).ok());
            let is_default = item
                .get("isDefaultCalendar")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let can_edit = item.get("canEdit").and_then(Value::as_bool).unwrap_or(true);
            out.push(MicrosoftCalendarInfo {
                remote_id: id.to_owned(),
                name,
                color,
                is_default,
                read_only: !can_edit,
            });
        }
    }
    Ok(out)
}

/// 使用 `calendarView/delta` 增量（或首次全量）拉取 Outlook 日历事件。
pub async fn sync_events(
    graph_access_token: &str,
    calendar_remote_id: &str,
    delta_link: Option<&str>,
    base_url: Option<&str>,
) -> Result<MicrosoftSyncBatch> {
    let api = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_MS_GRAPH_API)
        .trim_end_matches('/');

    let res = sync_events_once(api, calendar_remote_id, graph_access_token, delta_link).await;
    match res {
        Ok(batch) => Ok(batch),
        Err(err) if delta_link.is_some() && err.to_string().contains("410") => {
            sync_events_once(api, calendar_remote_id, graph_access_token, None).await
        }
        Err(err) => Err(err),
    }
}

async fn sync_events_once(
    api: &str,
    calendar_remote_id: &str,
    graph_access_token: &str,
    delta_link: Option<&str>,
) -> Result<MicrosoftSyncBatch> {
    let full_snapshot = delta_link.is_none();
    let mut next_url = if let Some(dl) = delta_link.filter(|s| !s.is_empty()) {
        dl.to_owned()
    } else {
        let start = (Utc::now() - Duration::days(90)).format("%Y-%m-%dT%H:%M:%SZ");
        let end = (Utc::now() + Duration::days(365)).format("%Y-%m-%dT%H:%M:%SZ");
        format!(
            "{api}/me/calendars/{}/calendarView/delta?startDateTime={start}&endDateTime={end}",
            url_encode_segment(calendar_remote_id)
        )
    };

    let mut upserted = Vec::new();
    let mut deleted_remote_ids = Vec::new();
    let mut next_delta_link = None;

    for _ in 0..50 {
        let resp = http_client::send(
            HttpRequest::new("GET", &next_url)
                .header("Authorization", format!("Bearer {graph_access_token}"))
                .header("Accept", "application/json")
                .header("Prefer", "outlook.timezone=\"UTC\""),
        )
        .await?;
        if resp.status == 410 {
            bail!("HTTP 410 deltaLink expired");
        }
        check_graph_status(&resp)?;
        let parsed: Value =
            serde_json::from_slice(&resp.body).context("解析 Outlook 日程响应失败")?;
        if let Some(arr) = parsed.get("value").and_then(Value::as_array) {
            for item in arr {
                let Some(remote_id) = item.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if item.get("@removed").is_some()
                    || item
                        .get("isCancelled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    deleted_remote_ids.push(remote_id.to_owned());
                    continue;
                }
                if let Some(ev) = parse_ms_event(item) {
                    upserted.push(ev);
                }
            }
        }
        if let Some(dl) = parsed.get("@odata.deltaLink").and_then(Value::as_str) {
            next_delta_link = Some(dl.to_owned());
        }
        if let Some(nl) = parsed.get("@odata.nextLink").and_then(Value::as_str) {
            next_url = nl.to_owned();
        } else {
            break;
        }
    }

    Ok(MicrosoftSyncBatch {
        upserted,
        deleted_remote_ids,
        full_snapshot,
        next_delta_link,
    })
}

/// 创建或更新一条 Outlook 日程，返回 `(remote_id, change_key)`。
pub async fn upsert_event(
    graph_access_token: &str,
    calendar_remote_id: &str,
    event: &CalendarEvent,
    base_url: Option<&str>,
) -> Result<(String, Option<String>)> {
    let api = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_MS_GRAPH_API)
        .trim_end_matches('/');

    let payload = build_ms_event_json(event);
    let body = serde_json::to_vec(&payload)?;
    let (method, url) =
        if let Some(remote_id) = event.remote_href.as_deref().filter(|s| !s.is_empty()) {
            (
                "PATCH",
                format!("{api}/me/events/{}", url_encode_segment(remote_id)),
            )
        } else {
            (
                "POST",
                format!(
                    "{api}/me/calendars/{}/events",
                    url_encode_segment(calendar_remote_id)
                ),
            )
        };

    let resp = http_client::send(
        HttpRequest::new(method, &url)
            .header("Authorization", format!("Bearer {graph_access_token}"))
            .header("Content-Type", "application/json; charset=utf-8")
            .header("Accept", "application/json")
            .body(body),
    )
    .await?;
    check_graph_status(&resp)?;
    let parsed: Value = serde_json::from_slice(&resp.body).context("解析 Outlook 写入响应失败")?;
    let id = parsed
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Outlook 响应缺少事件 id"))?
        .to_owned();
    let change_key = parsed
        .get("changeKey")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok((id, change_key))
}

/// 删除一条 Outlook 日程。
pub async fn delete_event(
    graph_access_token: &str,
    remote_event_id: &str,
    base_url: Option<&str>,
) -> Result<()> {
    let api = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_MS_GRAPH_API)
        .trim_end_matches('/');
    let url = format!("{api}/me/events/{}", url_encode_segment(remote_event_id));
    let resp = http_client::send(
        HttpRequest::new("DELETE", &url)
            .header("Authorization", format!("Bearer {graph_access_token}")),
    )
    .await?;
    if matches!(resp.status, 200 | 204 | 404 | 410) {
        return Ok(());
    }
    check_graph_status(&resp)?;
    Ok(())
}

fn check_graph_status(resp: &http_client::HttpResponse) -> Result<()> {
    if (200..300).contains(&resp.status) {
        return Ok(());
    }
    if resp.status == 401 || resp.status == 403 {
        return Err(MicrosoftCalendarAuthError(format!(
            "HTTP {}：{}",
            resp.status,
            resp.text().chars().take(240).collect::<String>()
        ))
        .into());
    }
    bail!(
        "Microsoft Graph API 请求失败（HTTP {}）：{}",
        resp.status,
        resp.text().chars().take(240).collect::<String>()
    )
}

fn parse_ms_event(item: &Value) -> Option<CalendarEvent> {
    let remote_id = item.get("id").and_then(Value::as_str)?.to_owned();
    let uid = item
        .get("iCalUId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&remote_id)
        .to_owned();
    let all_day = item
        .get("isAllDay")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let start_ts = parse_ms_datetime(item.get("start")?, all_day)?;
    let end_ts = item
        .get("end")
        .and_then(|e| parse_ms_datetime(e, all_day))
        .unwrap_or_else(|| start_ts + if all_day { 86_400 } else { 3600 });

    let title = item
        .get("subject")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("（无标题日程）")
        .to_owned();
    let description = item
        .get("bodyPreview")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let location = item
        .get("location")
        .and_then(|l| l.get("displayName"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let join_url = item
        .get("onlineMeeting")
        .and_then(|m| m.get("joinUrl"))
        .and_then(Value::as_str)
        .or_else(|| item.get("onlineMeetingUrl").and_then(Value::as_str));
    let meeting_url = detect_meeting_url(join_url, &location, &description);

    let organizer = item
        .get("organizer")
        .and_then(|o| o.get("emailAddress"))
        .and_then(|ea| {
            let email = ea.get("address").and_then(Value::as_str)?;
            let name = ea.get("name").and_then(Value::as_str).map(str::to_owned);
            Some(Attendee::new(name, email))
        });

    let mut attendees = Vec::new();
    if let Some(arr) = item.get("attendees").and_then(Value::as_array) {
        for a in arr {
            let Some(ea) = a.get("emailAddress") else {
                continue;
            };
            let Some(email) = ea.get("address").and_then(Value::as_str) else {
                continue;
            };
            let status = match a
                .get("status")
                .and_then(|s| s.get("response"))
                .and_then(Value::as_str)
                .unwrap_or("none")
            {
                "accepted" | "organizer" => ParticipationStatus::Accepted,
                "tentativelyAccepted" => ParticipationStatus::Tentative,
                "declined" => ParticipationStatus::Declined,
                _ => ParticipationStatus::NeedsAction,
            };
            attendees.push(Attendee {
                name: ea.get("name").and_then(Value::as_str).map(str::to_owned),
                email: email.to_owned(),
                status,
                optional: a.get("type").and_then(Value::as_str) == Some("optional"),
            });
        }
    }

    let my_status = match item
        .get("responseStatus")
        .and_then(|s| s.get("response"))
        .and_then(Value::as_str)
        .unwrap_or("accepted")
    {
        "accepted" | "organizer" => ParticipationStatus::Accepted,
        "tentativelyAccepted" => ParticipationStatus::Tentative,
        "declined" => ParticipationStatus::Declined,
        _ => ParticipationStatus::NeedsAction,
    };

    let reminder_mins = if item
        .get("isReminderOn")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        item.get("reminderMinutesBeforeStart")
            .and_then(Value::as_u64)
            .map(|m| m as u32)
    } else {
        None
    };

    Some(CalendarEvent {
        id: 0,
        calendar_id: 0,
        uid,
        remote_href: Some(remote_id),
        remote_etag: item
            .get("changeKey")
            .and_then(Value::as_str)
            .map(str::to_owned),
        title,
        description,
        location,
        meeting_url,
        start_ts,
        end_ts: end_ts.max(start_ts),
        all_day,
        tzid: Some("UTC".into()),
        rrule: None,
        exdates: Vec::new(),
        status: EventStatus::Confirmed,
        organizer,
        attendees,
        my_status,
        reminder_mins,
        source_message_id: None,
        sequence: 0,
        raw_ics: None,
        updated_at: Utc::now().timestamp(),
    })
}

fn parse_ms_datetime(obj: &Value, all_day: bool) -> Option<i64> {
    let raw = obj.get("dateTime").and_then(Value::as_str)?;
    if all_day && let Some(ymd) = raw.get(..10) {
        return parse_ymd_local_ts(ymd);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp());
    }
    // Graph 返回如 `2026-12-17T08:00:00.0000000`（配合 Prefer: outlook.timezone="UTC"）。
    let trimmed = raw.split('.').next().unwrap_or(raw);
    let naive = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S").ok()?;
    Some(naive.and_utc().timestamp())
}

fn build_ms_event_json(event: &CalendarEvent) -> Value {
    let (start, end) = if event.all_day {
        (
            json!({ "dateTime": format!("{}T00:00:00", format_local_ymd(event.start_ts)), "timeZone": "UTC" }),
            json!({ "dateTime": format!("{}T00:00:00", format_local_ymd(event.end_ts.max(event.start_ts + 86_400))), "timeZone": "UTC" }),
        )
    } else {
        let s = chrono::TimeZone::timestamp_opt(&Utc, event.start_ts, 0)
            .single()
            .unwrap_or_else(Utc::now)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let e = chrono::TimeZone::timestamp_opt(&Utc, event.end_ts.max(event.start_ts), 0)
            .single()
            .unwrap_or_else(Utc::now)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        (
            json!({ "dateTime": s, "timeZone": "UTC" }),
            json!({ "dateTime": e, "timeZone": "UTC" }),
        )
    };
    let mut map = serde_json::Map::new();
    map.insert("subject".into(), json!(event.title));
    map.insert(
        "body".into(),
        json!({ "contentType": "text", "content": event.description }),
    );
    map.insert("location".into(), json!({ "displayName": event.location }));
    map.insert("start".into(), start);
    map.insert("end".into(), end);
    map.insert("isAllDay".into(), json!(event.all_day));
    if let Some(mins) = event.reminder_mins {
        map.insert("isReminderOn".into(), json!(true));
        map.insert("reminderMinutesBeforeStart".into(), json!(mins));
    } else {
        map.insert("isReminderOn".into(), json!(false));
    }
    if !event.attendees.is_empty() {
        let atts: Vec<Value> = event
            .attendees
            .iter()
            .map(|a| {
                json!({
                    "emailAddress": { "address": a.email, "name": a.name.as_deref().unwrap_or(&a.email) },
                    "type": if a.optional { "optional" } else { "required" }
                })
            })
            .collect();
        map.insert("attendees".into(), Value::Array(atts));
    }
    Value::Object(map)
}

fn url_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn lists_syncs_and_upserts_against_mock_microsoft_graph() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/v1.0");

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let body = if first.starts_with("GET /v1.0/me/calendars ") {
                    r##"{"value":[{"id":"cal-ms-1","name":"Calendar","hexColor":"#2563eb","isDefaultCalendar":true,"canEdit":true}]}"##
                } else if first.starts_with("GET /v1.0/me/calendars/cal-ms-1/calendarView/delta") {
                    r#"{"@odata.deltaLink":"http://next/delta","value":[{"id":"ms-ev-1","iCalUId":"uid-ms-1","subject":"Teams 架构评审","start":{"dateTime":"2026-12-19T06:00:00.0000000","timeZone":"UTC"},"end":{"dateTime":"2026-12-19T07:00:00.0000000","timeZone":"UTC"},"onlineMeeting":{"joinUrl":"https://teams.microsoft.com/l/meetup-join/123"},"isReminderOn":true,"reminderMinutesBeforeStart":15}]}"#
                } else if first.starts_with("POST /v1.0/me/calendars/cal-ms-1/events") {
                    r#"{"id":"ms-ev-2","changeKey":"ck-2"}"#
                } else {
                    "{}"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let cals = list_calendars("ms-tok", Some(&base)).await.unwrap();
        assert_eq!(cals.len(), 1);
        assert!(cals[0].is_default);

        let batch = sync_events("ms-tok", "cal-ms-1", None, Some(&base))
            .await
            .unwrap();
        assert_eq!(batch.next_delta_link.as_deref(), Some("http://next/delta"));
        assert_eq!(batch.upserted.len(), 1);
        assert_eq!(batch.upserted[0].reminder_mins, Some(15));
        assert_eq!(
            batch.upserted[0].meeting_url.as_deref(),
            Some("https://teams.microsoft.com/l/meetup-join/123")
        );

        let mut new_ev = batch.upserted[0].clone();
        new_ev.remote_href = None;
        let (rid, ck) = upsert_event("ms-tok", "cal-ms-1", &new_ev, Some(&base))
            .await
            .unwrap();
        assert_eq!(rid, "ms-ev-2");
        assert_eq!(ck.as_deref(), Some("ck-2"));
        server.await.unwrap();
    }
}
