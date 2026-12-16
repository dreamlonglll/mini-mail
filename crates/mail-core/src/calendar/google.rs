//! Google Calendar REST API v3 双向同步客户端。
//!
//! 支持：
//! - 列出用户日历（`GET /calendar/v3/users/me/calendarList`）；
//! - 增量与全量拉取事件（`syncToken` + 分页 `nextPageToken` + HTTP 410 自动重置全量）；
//! - 双向创建 / 更新 / 删除日程（`POST` / `PATCH` / `DELETE`）；
//! - 允许覆盖 `base_url` 供本地回环 Mock 服务器端到端集成测试。

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use crate::http_client::{self, HttpRequest};

use super::ics::{detect_meeting_url, format_local_ymd, format_rfc3339_utc, parse_ymd_local_ts};
use super::model::{Attendee, CalendarEvent, EventStatus, ParticipationStatus};

pub const DEFAULT_GOOGLE_CALENDAR_API: &str = "https://www.googleapis.com/calendar/v3";

/// 需要用户重新完成包含日历权限的 OAuth2 授权。
#[derive(Debug, thiserror::Error)]
#[error("Google 日历授权不足或已失效，请重新授权：{0}")]
pub struct GoogleCalendarAuthError(pub String);

/// 发现的一本 Google 日历。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoogleCalendarInfo {
    pub remote_id: String,
    pub name: String,
    pub color: Option<u32>,
    pub primary: bool,
    pub read_only: bool,
}

/// 单次 Google Calendar 增量/全量同步结果。
#[derive(Clone, Debug)]
pub struct GoogleSyncBatch {
    pub upserted: Vec<CalendarEvent>,
    /// 远端标记为 `cancelled` 的事件（`remote_href` 即 Google event id）。
    pub deleted_remote_ids: Vec<String>,
    pub full_snapshot: bool,
    pub next_sync_token: Option<String>,
}

/// 列出当前 Google 账户的全部日历。
pub async fn list_calendars(
    access_token: &str,
    base_url: Option<&str>,
) -> Result<Vec<GoogleCalendarInfo>> {
    let api = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_GOOGLE_CALENDAR_API)
        .trim_end_matches('/');
    let url = format!("{api}/users/me/calendarList");
    let resp = http_client::send(
        HttpRequest::new("GET", &url)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("Accept", "application/json"),
    )
    .await?;
    check_google_status(&resp)?;
    let parsed: Value = serde_json::from_slice(&resp.body).context("解析 Google 日历列表失败")?;
    let mut out = Vec::new();
    if let Some(items) = parsed.get("items").and_then(Value::as_array) {
        for item in items {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let name = item
                .get("summaryOverride")
                .or_else(|| item.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned();
            let color = item
                .get("backgroundColor")
                .and_then(Value::as_str)
                .and_then(|s| u32::from_str_radix(s.trim_start_matches('#'), 16).ok());
            let primary = item
                .get("primary")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let role = item
                .get("accessRole")
                .and_then(Value::as_str)
                .unwrap_or("reader");
            let read_only = !matches!(role, "owner" | "writer");
            out.push(GoogleCalendarInfo {
                remote_id: id.to_owned(),
                name,
                color,
                primary,
                read_only,
            });
        }
    }
    Ok(out)
}

/// 增量或全量同步一本 Google 日历的事件。
pub async fn sync_events(
    access_token: &str,
    calendar_remote_id: &str,
    sync_token: Option<&str>,
    base_url: Option<&str>,
) -> Result<GoogleSyncBatch> {
    let api = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_GOOGLE_CALENDAR_API)
        .trim_end_matches('/');
    let encoded_cal = url_encode_segment(calendar_remote_id);

    let res = sync_events_once(api, &encoded_cal, access_token, sync_token).await;
    match res {
        Ok(batch) => Ok(batch),
        Err(err) if sync_token.is_some() && err.to_string().contains("410") => {
            // Google 规定 syncToken 失效返回 HTTP 410 Gone：清空游标自动全量同步一次。
            sync_events_once(api, &encoded_cal, access_token, None).await
        }
        Err(err) => Err(err),
    }
}

async fn sync_events_once(
    api: &str,
    encoded_cal: &str,
    access_token: &str,
    sync_token: Option<&str>,
) -> Result<GoogleSyncBatch> {
    let mut upserted = Vec::new();
    let mut deleted_remote_ids = Vec::new();
    let mut page_token: Option<String> = None;
    let mut next_sync_token: Option<String> = None;
    let full_snapshot = sync_token.is_none();

    for _ in 0..50 {
        let mut query = vec!["maxResults=250".to_owned(), "showDeleted=true".to_owned()];
        if let Some(st) = sync_token {
            query.push(format!("syncToken={}", url_encode_segment(st)));
        } else {
            // 首次全量同步拉取过去 180 天至今后的所有日程（含重复事件主定义）。
            let since = (Utc::now() - Duration::days(180)).to_rfc3339();
            query.push(format!("timeMin={}", url_encode_segment(&since)));
        }
        if let Some(pt) = &page_token {
            query.push(format!("pageToken={}", url_encode_segment(pt)));
        }
        let url = format!("{api}/calendars/{encoded_cal}/events?{}", query.join("&"));
        let resp = http_client::send(
            HttpRequest::new("GET", &url)
                .header("Authorization", format!("Bearer {access_token}"))
                .header("Accept", "application/json"),
        )
        .await?;
        if resp.status == 410 {
            bail!("HTTP 410 syncToken expired");
        }
        check_google_status(&resp)?;

        let parsed: Value =
            serde_json::from_slice(&resp.body).context("解析 Google 日程响应失败")?;
        if let Some(items) = parsed.get("items").and_then(Value::as_array) {
            for item in items {
                let Some(remote_id) = item.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if item.get("status").and_then(Value::as_str) == Some("cancelled") {
                    deleted_remote_ids.push(remote_id.to_owned());
                    continue;
                }
                if let Some(ev) = parse_google_event(item) {
                    upserted.push(ev);
                }
            }
        }
        if let Some(nst) = parsed.get("nextSyncToken").and_then(Value::as_str) {
            next_sync_token = Some(nst.to_owned());
        }
        page_token = parsed
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if page_token.is_none() {
            break;
        }
    }

    Ok(GoogleSyncBatch {
        upserted,
        deleted_remote_ids,
        full_snapshot,
        next_sync_token,
    })
}

/// 向 Google Calendar 创建或更新一条日程，返回 `(remote_id, etag)`。
pub async fn upsert_event(
    access_token: &str,
    calendar_remote_id: &str,
    event: &CalendarEvent,
    base_url: Option<&str>,
) -> Result<(String, Option<String>)> {
    let api = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_GOOGLE_CALENDAR_API)
        .trim_end_matches('/');
    let encoded_cal = url_encode_segment(calendar_remote_id);

    let payload = build_google_event_json(event);
    let body = serde_json::to_vec(&payload)?;
    let (method, url) =
        if let Some(remote_id) = event.remote_href.as_deref().filter(|s| !s.is_empty()) {
            (
                "PATCH",
                format!(
                    "{api}/calendars/{encoded_cal}/events/{}",
                    url_encode_segment(remote_id)
                ),
            )
        } else {
            ("POST", format!("{api}/calendars/{encoded_cal}/events"))
        };

    let resp = http_client::send(
        HttpRequest::new(method, &url)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("Content-Type", "application/json; charset=utf-8")
            .header("Accept", "application/json")
            .body(body),
    )
    .await?;
    check_google_status(&resp)?;
    let parsed: Value =
        serde_json::from_slice(&resp.body).context("解析 Google 日程写入响应失败")?;
    let id = parsed
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Google 响应缺少事件 id"))?
        .to_owned();
    let etag = parsed
        .get("etag")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok((id, etag))
}

/// 删除一条 Google Calendar 日程。
pub async fn delete_event(
    access_token: &str,
    calendar_remote_id: &str,
    remote_event_id: &str,
    base_url: Option<&str>,
) -> Result<()> {
    let api = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_GOOGLE_CALENDAR_API)
        .trim_end_matches('/');
    let url = format!(
        "{api}/calendars/{}/events/{}",
        url_encode_segment(calendar_remote_id),
        url_encode_segment(remote_event_id)
    );
    let resp = http_client::send(
        HttpRequest::new("DELETE", &url).header("Authorization", format!("Bearer {access_token}")),
    )
    .await?;
    if matches!(resp.status, 200 | 204 | 404 | 410) {
        return Ok(());
    }
    check_google_status(&resp)?;
    Ok(())
}

fn check_google_status(resp: &http_client::HttpResponse) -> Result<()> {
    if (200..300).contains(&resp.status) {
        return Ok(());
    }
    if resp.status == 401 || resp.status == 403 {
        return Err(GoogleCalendarAuthError(format!(
            "HTTP {}：{}",
            resp.status,
            resp.text().chars().take(240).collect::<String>()
        ))
        .into());
    }
    bail!(
        "Google Calendar API 请求失败（HTTP {}）：{}",
        resp.status,
        resp.text().chars().take(240).collect::<String>()
    )
}

fn parse_google_event(item: &Value) -> Option<CalendarEvent> {
    let remote_id = item.get("id").and_then(Value::as_str)?.to_owned();
    let uid = item
        .get("iCalUID")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&remote_id)
        .to_owned();
    let start_obj = item.get("start")?;
    let (start_ts, all_day, tzid) = parse_google_time(start_obj)?;
    let end_ts = item
        .get("end")
        .and_then(parse_google_time)
        .map(|(ts, _, _)| ts)
        .unwrap_or_else(|| start_ts + if all_day { 86_400 } else { 3600 });

    let title = item
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("（无标题日程）")
        .to_owned();
    let description = item
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let location = item
        .get("location")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let hangout = item.get("hangoutLink").and_then(Value::as_str);
    let meeting_url = detect_meeting_url(hangout, &location, &description);

    let rrule = item
        .get("recurrence")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .find(|s| s.to_ascii_uppercase().starts_with("RRULE:"))
                .map(|s| s[6..].to_owned())
        });

    let organizer = item.get("organizer").and_then(|o| {
        let email = o.get("email").and_then(Value::as_str)?;
        let name = o
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some(Attendee::new(name, email))
    });

    let mut my_status = ParticipationStatus::Accepted;
    let mut attendees = Vec::new();
    if let Some(arr) = item.get("attendees").and_then(Value::as_array) {
        for a in arr {
            let Some(email) = a.get("email").and_then(Value::as_str) else {
                continue;
            };
            let status = match a
                .get("responseStatus")
                .and_then(Value::as_str)
                .unwrap_or("needsAction")
            {
                "accepted" => ParticipationStatus::Accepted,
                "tentative" => ParticipationStatus::Tentative,
                "declined" => ParticipationStatus::Declined,
                _ => ParticipationStatus::NeedsAction,
            };
            if a.get("self").and_then(Value::as_bool).unwrap_or(false) {
                my_status = status;
            }
            attendees.push(Attendee {
                name: a
                    .get("displayName")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                email: email.to_owned(),
                status,
                optional: a.get("optional").and_then(Value::as_bool).unwrap_or(false),
            });
        }
    }

    let reminder_mins = item
        .get("reminders")
        .and_then(|r| r.get("overrides"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|o| o.get("minutes"))
        .and_then(Value::as_u64)
        .map(|m| m as u32);

    Some(CalendarEvent {
        id: 0,
        calendar_id: 0,
        uid,
        remote_href: Some(remote_id),
        remote_etag: item.get("etag").and_then(Value::as_str).map(str::to_owned),
        title,
        description,
        location,
        meeting_url,
        start_ts,
        end_ts: end_ts.max(start_ts),
        all_day,
        tzid,
        rrule,
        exdates: Vec::new(),
        status: EventStatus::from_str_lossy(
            item.get("status")
                .and_then(Value::as_str)
                .unwrap_or("confirmed"),
        ),
        organizer,
        attendees,
        my_status,
        reminder_mins,
        source_message_id: None,
        sequence: item.get("sequence").and_then(Value::as_u64).unwrap_or(0) as u32,
        raw_ics: None,
        updated_at: Utc::now().timestamp(),
    })
}

fn parse_google_time(obj: &Value) -> Option<(i64, bool, Option<String>)> {
    if let Some(dt_str) = obj.get("dateTime").and_then(Value::as_str) {
        let dt = DateTime::parse_from_rfc3339(dt_str).ok()?;
        let tz = obj
            .get("timeZone")
            .and_then(Value::as_str)
            .map(str::to_owned);
        return Some((dt.timestamp(), false, tz));
    }
    if let Some(d_str) = obj.get("date").and_then(Value::as_str) {
        let ts = parse_ymd_local_ts(d_str)?;
        return Some((ts, true, None));
    }
    None
}

fn build_google_event_json(event: &CalendarEvent) -> Value {
    let (start, end) = if event.all_day {
        (
            json!({ "date": format_local_ymd(event.start_ts) }),
            json!({ "date": format_local_ymd(event.end_ts.max(event.start_ts + 86_400)) }),
        )
    } else {
        (
            json!({ "dateTime": format_rfc3339_utc(event.start_ts) }),
            json!({ "dateTime": format_rfc3339_utc(event.end_ts.max(event.start_ts)) }),
        )
    };
    let mut map = serde_json::Map::new();
    map.insert("summary".into(), json!(event.title));
    map.insert("description".into(), json!(event.description));
    map.insert("location".into(), json!(event.location));
    map.insert("start".into(), start);
    map.insert("end".into(), end);
    if let Some(rrule) = event.rrule.as_deref().filter(|s| !s.trim().is_empty()) {
        let clean = rrule.strip_prefix("RRULE:").unwrap_or(rrule);
        map.insert("recurrence".into(), json!([format!("RRULE:{clean}")]));
    }
    if let Some(mins) = event.reminder_mins {
        map.insert(
            "reminders".into(),
            json!({
                "useDefault": false,
                "overrides": [{ "method": "popup", "minutes": mins }]
            }),
        );
    }
    if !event.attendees.is_empty() {
        let atts: Vec<Value> = event
            .attendees
            .iter()
            .map(|a| {
                json!({
                    "email": a.email,
                    "displayName": a.name,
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
    async fn lists_syncs_and_upserts_against_mock_google_calendar_api() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/calendar/v3");

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let body = if first.starts_with("GET /calendar/v3/users/me/calendarList") {
                    r##"{"items":[{"id":"primary","summary":"主日历","backgroundColor":"#2563eb","primary":true,"accessRole":"owner"}]}"##
                } else if first.starts_with("GET /calendar/v3/calendars/primary/events") {
                    r#"{"nextSyncToken":"gst-99","items":[{"id":"gev1","iCalUID":"gev1@google.com","summary":"Google评审","start":{"dateTime":"2026-12-18T02:00:00Z"},"end":{"dateTime":"2026-12-18T03:00:00Z"},"hangoutLink":"https://meet.google.com/aaa-bbbb-ccc"}]}"#
                } else if first.starts_with("POST /calendar/v3/calendars/primary/events") {
                    r#"{"id":"gev2","etag":"\"etag-new\""}"#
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

        let cals = list_calendars("ya29.tok", Some(&base)).await.unwrap();
        assert_eq!(cals.len(), 1);
        assert!(cals[0].primary);

        let batch = sync_events("ya29.tok", "primary", None, Some(&base))
            .await
            .unwrap();
        assert_eq!(batch.next_sync_token.as_deref(), Some("gst-99"));
        assert_eq!(batch.upserted.len(), 1);
        assert_eq!(
            batch.upserted[0].meeting_url.as_deref(),
            Some("https://meet.google.com/aaa-bbbb-ccc")
        );

        let mut new_ev = batch.upserted[0].clone();
        new_ev.remote_href = None;
        let (rid, etag) = upsert_event("ya29.tok", "primary", &new_ev, Some(&base))
            .await
            .unwrap();
        assert_eq!(rid, "gev2");
        assert_eq!(etag.as_deref(), Some("\"etag-new\""));
        server.await.unwrap();
    }
}
