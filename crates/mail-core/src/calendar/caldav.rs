//! CalDAV (RFC 4791 / RFC 6578) 服务发现与双向同步客户端。
//!
//! 兼容 QQ 邮箱（`dav.qq.com`）、网易 163/126（`caldav.163.com` / `caldav.126.com`）、
//! iCloud、Fastmail、Nextcloud、Radicale、Baïkal 等主流 CalDAV 服务。

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use url::Url;

use crate::http_client::{self, HttpRequest};

use super::ics::{parse_ics, serialize_event_ics};
use super::model::CalendarEvent;
use super::xml::{escape_xml, parse_xml};

/// CalDAV 认证方式。
#[derive(Clone, Debug)]
pub enum CalDavAuth {
    Basic { username: String, password: String },
    Bearer(String),
}

impl CalDavAuth {
    fn header_value(&self) -> String {
        match self {
            CalDavAuth::Basic { username, password } => {
                let raw = format!("{username}:{password}");
                format!("Basic {}", STANDARD.encode(raw.as_bytes()))
            }
            CalDavAuth::Bearer(token) => format!("Bearer {token}"),
        }
    }
}

/// 服务发现得到的一本远端 CalDAV 日历集合。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredCalDavCalendar {
    pub url: String,
    pub name: String,
    pub color: Option<u32>,
    pub ctag: Option<String>,
    pub read_only: bool,
}

/// 单次 CalDAV 同步拉取结果。
#[derive(Clone, Debug)]
pub struct CalDavSyncBatch {
    /// 新增或更新的日程（含 `remote_href` 与 `remote_etag`）。
    pub upserted: Vec<CalendarEvent>,
    /// 已在远端删除的资源 href 列表（当服务端支持 `sync-collection` 时返回）；
    /// 若 `full_snapshot == true`，调用方应将不在 `present_hrefs` 中的本地事件清理。
    pub deleted_hrefs: Vec<String>,
    pub present_hrefs: Vec<String>,
    pub full_snapshot: bool,
    pub new_ctag: Option<String>,
    pub new_sync_token: Option<String>,
}

/// 从用户输入的根地址或日历集合 URL 发现全部 `VEVENT` 日历集合。
///
/// 流程：
/// 1. 直接对输入 URL 发 `PROPFIND Depth: 0`：
///    - 如果本身就是 `calendar` 集合，直接返回它；
///    - 否则提取 `current-user-principal`，若无则再探测 `/.well-known/caldav`；
/// 2. 对 Principal 发 `PROPFIND Depth: 0` 取 `calendar-home-set`；
/// 3. 对 `calendar-home-set` 发 `PROPFIND Depth: 1` 列出所有含 `calendar` resourcetype 的集合。
pub async fn discover_calendars(
    base_url: &str,
    auth: &CalDavAuth,
) -> Result<Vec<DiscoveredCalDavCalendar>> {
    let normalized = normalize_caldav_url(base_url)?;

    let probe_body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:cs="http://calendarserver.org/ns/" xmlns:ic="http://apple.com/ns/ical/">
  <d:prop>
    <d:resourcetype/>
    <d:displayname/>
    <d:current-user-principal/>
    <c:calendar-home-set/>
    <cs:getctag/>
    <ic:calendar-color/>
  </d:prop>
</d:propfind>"#;

    let mut resp = send_dav("PROPFIND", &normalized, "0", probe_body, auth).await?;
    if resp.status == 401 || resp.status == 403 {
        bail!(
            "CalDAV 认证失败（HTTP {}），请检查用户名与授权码/密码",
            resp.status
        );
    }
    if resp.status == 404 || resp.status == 405 {
        let base = Url::parse(&normalized)?;
        if let Ok(wk) = base.join("/.well-known/caldav") {
            let alt = send_dav("PROPFIND", wk.as_str(), "0", probe_body, auth).await?;
            if alt.status == 401 || alt.status == 403 {
                bail!(
                    "CalDAV 认证失败（HTTP {}），请检查用户名与授权码/密码",
                    alt.status
                );
            }
            resp = alt;
        }
    }
    if !(200..300).contains(&resp.status) {
        bail!("CalDAV 探测失败（HTTP {}）", resp.status);
    }

    let root = parse_xml(&resp.text());
    let base_parsed = Url::parse(&resp.final_url).or_else(|_| Url::parse(&normalized))?;

    // 情况 1：用户直接填了日历集合 URL。
    if let Some(first) = root.find_descendant("response")
        && is_calendar_collection(first)
    {
        return Ok(vec![parse_collection_node(first, &base_parsed)]);
    }

    // 情况 2：从响应中找到 calendar-home-set 或 current-user-principal。
    let mut home_href = root
        .find_descendant("calendar-home-set")
        .and_then(|n| n.find_descendant("href"))
        .map(|n| n.text_trimmed().to_owned())
        .filter(|s| !s.is_empty());

    if home_href.is_none()
        && let Some(principal_href) = root
            .find_descendant("current-user-principal")
            .and_then(|n| n.find_descendant("href"))
            .map(|n| n.text_trimmed().to_owned())
            .filter(|s| !s.is_empty())
    {
        let principal_url = resolve_href(&base_parsed, &principal_href)?;
        let home_body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <c:calendar-home-set/>
  </d:prop>
</d:propfind>"#;
        let hresp = send_dav("PROPFIND", &principal_url, "0", home_body, auth).await?;
        if (200..300).contains(&hresp.status) {
            let hroot = parse_xml(&hresp.text());
            home_href = hroot
                .find_descendant("calendar-home-set")
                .and_then(|n| n.find_descendant("href"))
                .map(|n| n.text_trimmed().to_owned())
                .filter(|s| !s.is_empty());
        }
    }

    let list_url = match home_href {
        Some(h) => resolve_href(&base_parsed, &h)?,
        None => resp.final_url.clone(),
    };
    let list_body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:cs="http://calendarserver.org/ns/" xmlns:ic="http://apple.com/ns/ical/">
  <d:prop>
    <d:resourcetype/>
    <d:displayname/>
    <c:supported-calendar-component-set/>
    <cs:getctag/>
    <ic:calendar-color/>
    <d:current-user-privilege-set/>
  </d:prop>
</d:propfind>"#;
    let lresp = send_dav("PROPFIND", &list_url, "1", list_body, auth).await?;
    if lresp.status == 401 || lresp.status == 403 {
        bail!("CalDAV 认证失败（HTTP {}）", lresp.status);
    }
    if !(200..300).contains(&lresp.status) {
        bail!("获取 CalDAV 日历列表失败（HTTP {}）", lresp.status);
    }

    let lbase = Url::parse(&lresp.final_url).or_else(|_| Url::parse(&list_url))?;
    let lroot = parse_xml(&lresp.text());
    let mut calendars = Vec::new();
    for node in lroot.find_all_descendants("response") {
        if !is_calendar_collection(node) {
            continue;
        }
        // 跳过明确不支持 VEVENT 的纯待办（VTODO）集合。
        if let Some(comp_set) = node.find_descendant("supported-calendar-component-set") {
            let comps = comp_set.find_all_descendants("comp");
            if !comps.is_empty() && !lresp.text().to_ascii_uppercase().contains("VEVENT") {
                continue;
            }
        }
        calendars.push(parse_collection_node(node, &lbase));
    }
    if calendars.is_empty() {
        bail!("未在服务器上发现支持日程（VEVENT）的 CalDAV 日历集合");
    }
    Ok(calendars)
}

/// 拉取指定 CalDAV 日历集合的增量或全量变更。
pub async fn sync_collection(
    collection_url: &str,
    auth: &CalDavAuth,
    prev_ctag: Option<&str>,
    prev_sync_token: Option<&str>,
) -> Result<CalDavSyncBatch> {
    let base = Url::parse(collection_url).context("无效的 CalDAV 日历地址")?;

    // 1. 先查一次 ctag / sync-token，若 ctag 未变化直接快速跳过，节省流量与解析。
    let meta_body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/">
  <d:prop>
    <cs:getctag/>
    <d:sync-token/>
  </d:prop>
</d:propfind>"#;
    let mut new_ctag = prev_ctag.map(str::to_owned);
    let mut new_sync_token = prev_sync_token.map(str::to_owned);

    if let Ok(mresp) = send_dav("PROPFIND", collection_url, "0", meta_body, auth).await {
        if mresp.status == 401 || mresp.status == 403 {
            bail!("CalDAV 认证失效（HTTP {}）", mresp.status);
        }
        if (200..300).contains(&mresp.status) {
            let mroot = parse_xml(&mresp.text());
            if let Some(ct) = mroot
                .find_descendant("getctag")
                .map(|n| n.text_trimmed().to_owned())
                .filter(|s| !s.is_empty())
            {
                if prev_ctag == Some(ct.as_str()) {
                    return Ok(CalDavSyncBatch {
                        upserted: Vec::new(),
                        deleted_hrefs: Vec::new(),
                        present_hrefs: Vec::new(),
                        full_snapshot: false,
                        new_ctag: Some(ct),
                        new_sync_token,
                    });
                }
                new_ctag = Some(ct);
            }
            if let Some(st) = mroot
                .find_descendant("sync-token")
                .map(|n| n.text_trimmed().to_owned())
                .filter(|s| !s.is_empty())
            {
                new_sync_token = Some(st);
            }
        }
    }

    // 2. 若有上次的 sync-token，优先尝试 RFC 6578 sync-collection 增量拉取。
    if let Some(token) = prev_sync_token.filter(|s| !s.is_empty()) {
        let sync_body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:sync-collection xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:sync-token>{}</d:sync-token>
  <d:sync-level>1</d:sync-level>
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
</d:sync-collection>"#,
            escape_xml(token)
        );
        if let Ok(sresp) = send_dav("REPORT", collection_url, "1", &sync_body, auth).await
            && (200..300).contains(&sresp.status)
        {
            return parse_sync_report(&sresp.text(), &base, false, new_ctag, new_sync_token);
        }
    }

    // 3. 回退标准 CalDAV calendar-query REPORT 拉取全部 VEVENT（全量快照）。
    let query_body = r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT"/>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#;
    let qresp = send_dav("REPORT", collection_url, "1", query_body, auth).await?;
    if qresp.status == 401 || qresp.status == 403 {
        bail!("CalDAV 认证失效（HTTP {}）", qresp.status);
    }
    if !(200..300).contains(&qresp.status) {
        bail!("拉取 CalDAV 日程失败（HTTP {}）", qresp.status);
    }
    parse_sync_report(&qresp.text(), &base, true, new_ctag, new_sync_token)
}

/// 将本地日程通过 HTTP `PUT` 写入 CalDAV 服务器，返回 `(remote_href, new_etag)`。
pub async fn put_event(
    collection_url: &str,
    auth: &CalDavAuth,
    event: &CalendarEvent,
) -> Result<(String, Option<String>)> {
    let target_url = if let Some(href) = event.remote_href.as_deref().filter(|s| !s.is_empty()) {
        let base = Url::parse(collection_url)?;
        resolve_href(&base, href)?
    } else {
        let base = if collection_url.ends_with('/') {
            collection_url.to_owned()
        } else {
            format!("{collection_url}/")
        };
        let safe_uid: String = event
            .uid
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!("{base}{safe_uid}.ics")
    };

    let ics = serialize_event_ics(event, None);
    let mut req = HttpRequest::new("PUT", &target_url)
        .header("Authorization", auth.header_value())
        .header("Content-Type", "text/calendar; charset=utf-8")
        .body(ics.into_bytes());
    if let Some(etag) = event.remote_etag.as_deref().filter(|s| !s.is_empty()) {
        req = req.header("If-Match", etag);
    }
    let resp = http_client::send(req).await?;
    if resp.status == 401 || resp.status == 403 {
        bail!("CalDAV 写入被拒绝（HTTP {}）", resp.status);
    }
    if !(200..300).contains(&resp.status) {
        bail!("CalDAV 保存日程失败（HTTP {}）", resp.status);
    }
    let new_etag = resp.header("etag").map(str::to_owned);
    Ok((target_url, new_etag))
}

/// 通过 HTTP `DELETE` 从 CalDAV 服务器删除指定日程资源。
pub async fn delete_event(
    collection_url: &str,
    auth: &CalDavAuth,
    remote_href: &str,
    remote_etag: Option<&str>,
) -> Result<()> {
    let base = Url::parse(collection_url)?;
    let target_url = resolve_href(&base, remote_href)?;
    let mut req =
        HttpRequest::new("DELETE", &target_url).header("Authorization", auth.header_value());
    if let Some(etag) = remote_etag.filter(|s| !s.is_empty()) {
        req = req.header("If-Match", etag);
    }
    let resp = http_client::send(req).await?;
    // 404/410 视为远端已删除，幂等成功。
    if matches!(resp.status, 200 | 202 | 204 | 404 | 410) {
        return Ok(());
    }
    bail!("CalDAV 删除日程失败（HTTP {}）", resp.status)
}

fn parse_sync_report(
    xml_body: &str,
    base: &Url,
    full_snapshot: bool,
    new_ctag: Option<String>,
    mut new_sync_token: Option<String>,
) -> Result<CalDavSyncBatch> {
    let root = parse_xml(xml_body);
    if let Some(st) = root
        .find_descendant("sync-token")
        .map(|n| n.text_trimmed().to_owned())
        .filter(|s| !s.is_empty())
    {
        new_sync_token = Some(st);
    }

    let mut upserted = Vec::new();
    let mut deleted_hrefs = Vec::new();
    let mut present_hrefs = Vec::new();

    for resp in root.find_all_descendants("response") {
        let Some(href_raw) = resp
            .find_descendant("href")
            .map(|n| n.text_trimmed())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let href = resolve_href(base, href_raw).unwrap_or_else(|_| href_raw.to_owned());

        // sync-collection 中删除项直接带 404 status 且无 calendar-data。
        let top_status = resp.child("status").map(|n| n.text_trimmed()).unwrap_or("");
        if top_status.contains(" 404 ") {
            deleted_hrefs.push(href);
            continue;
        }

        let etag = resp
            .find_descendant("getetag")
            .map(|n| n.text_trimmed().to_owned())
            .filter(|s| !s.is_empty());
        let Some(ics_data) = resp
            .find_descendant("calendar-data")
            .map(|n| n.text_trimmed())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        present_hrefs.push(href.clone());
        let (_, events) = parse_ics(ics_data);
        for mut ev in events {
            ev.remote_href = Some(href.clone());
            ev.remote_etag = etag.clone();
            upserted.push(ev);
        }
    }

    Ok(CalDavSyncBatch {
        upserted,
        deleted_hrefs,
        present_hrefs,
        full_snapshot,
        new_ctag,
        new_sync_token,
    })
}

async fn send_dav(
    method: &str,
    url: &str,
    depth: &str,
    xml_body: &str,
    auth: &CalDavAuth,
) -> Result<http_client::HttpResponse> {
    let req = HttpRequest::new(method, url)
        .header("Authorization", auth.header_value())
        .header("Depth", depth)
        .header("Content-Type", "application/xml; charset=utf-8")
        .header("Accept", "application/xml, text/xml")
        .body(xml_body.as_bytes().to_vec());
    http_client::send(req).await
}

fn is_calendar_collection(response_node: &super::xml::XmlNode) -> bool {
    response_node
        .find_descendant("resourcetype")
        .is_some_and(|rt| rt.find_descendant("calendar").is_some())
}

fn parse_collection_node(node: &super::xml::XmlNode, base: &Url) -> DiscoveredCalDavCalendar {
    let href = node
        .find_descendant("href")
        .map(|n| n.text_trimmed())
        .unwrap_or("");
    let url = resolve_href(base, href).unwrap_or_else(|_| base.to_string());
    let name = node
        .find_descendant("displayname")
        .map(|n| n.text_trimmed().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "CalDAV 日历".into());
    let color = node
        .find_descendant("calendar-color")
        .and_then(|n| parse_hex_color(n.text_trimmed()));
    let ctag = node
        .find_descendant("getctag")
        .map(|n| n.text_trimmed().to_owned())
        .filter(|s| !s.is_empty());
    let read_only = node
        .find_descendant("current-user-privilege-set")
        .is_some_and(|privs| {
            privs.find_descendant("write").is_none()
                && privs.find_descendant("write-content").is_none()
                && privs.find_descendant("all").is_none()
        });
    DiscoveredCalDavCalendar {
        url,
        name,
        color,
        ctag,
        read_only,
    }
}

fn parse_hex_color(raw: &str) -> Option<u32> {
    let s = raw.trim().trim_start_matches('#');
    u32::from_str_radix(s.get(0..6)?, 16).ok()
}

fn normalize_caldav_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("请输入 CalDAV 服务器地址");
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = Url::parse(&with_scheme).map_err(|e| anyhow!("CalDAV 地址格式无效：{e}"))?;
    Ok(parsed.to_string())
}

fn resolve_href(base: &Url, href: &str) -> Result<String> {
    Ok(base.join(href.trim())?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn discovers_syncs_puts_and_deletes_against_local_caldav_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/");

        let server = tokio::spawn(async move {
            for _ in 0..6 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let (status, headers, body) = if first.starts_with("PROPFIND / ") {
                    (
                        "207 Multi-Status",
                        "Content-Type: application/xml",
                        r#"<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
                            <D:response><D:href>/</D:href>
                              <D:propstat><D:prop>
                                <C:calendar-home-set><D:href>/calendars/u/</D:href></C:calendar-home-set>
                              </D:prop></D:propstat>
                            </D:response></D:multistatus>"#,
                    )
                } else if first.starts_with("PROPFIND /calendars/u/ ") {
                    (
                        "207 Multi-Status",
                        "Content-Type: application/xml",
                        r#"<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:CS="http://calendarserver.org/ns/" xmlns:IC="http://apple.com/ns/ical/">
                            <D:response><D:href>/calendars/u/work/</D:href>
                              <D:propstat><D:prop>
                                <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
                                <D:displayname>工作日历</D:displayname>
                                <CS:getctag>ctag-1</CS:getctag>
                                <IC:calendar-color>#059669FF</IC:calendar-color>
                              </D:prop></D:propstat>
                            </D:response></D:multistatus>"#,
                    )
                } else if first.starts_with("PROPFIND /calendars/u/work/ ") {
                    (
                        "207 Multi-Status",
                        "Content-Type: application/xml",
                        r#"<D:multistatus xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
                            <D:response><D:href>/calendars/u/work/</D:href>
                              <D:propstat><D:prop>
                                <CS:getctag>ctag-2</CS:getctag>
                                <D:sync-token>tok-2</D:sync-token>
                              </D:prop></D:propstat>
                            </D:response></D:multistatus>"#,
                    )
                } else if first.starts_with("REPORT /calendars/u/work/ ") {
                    (
                        "207 Multi-Status",
                        "Content-Type: application/xml",
                        r#"<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
                            <D:response>
                              <D:href>/calendars/u/work/e1.ics</D:href>
                              <D:propstat><D:prop>
                                <D:getetag>"et-1"</D:getetag>
                                <C:calendar-data>BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:caldav-e1@test
DTSTART:20261217T020000Z
DTEND:20261217T030000Z
SUMMARY:团队站会
END:VEVENT
END:VCALENDAR</C:calendar-data>
                              </D:prop></D:propstat>
                            </D:response></D:multistatus>"#,
                    )
                } else if first.starts_with("PUT /calendars/u/work/") {
                    ("201 Created", "ETag: \"et-2\"", "")
                } else if first.starts_with("DELETE /calendars/u/work/") {
                    ("204 No Content", "", "")
                } else {
                    ("404 Not Found", "", "")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let auth = CalDavAuth::Basic {
            username: "u@qq.com".into(),
            password: "secret".into(),
        };
        let found = discover_calendars(&base_url, &auth).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "工作日历");
        assert_eq!(found[0].color, Some(0x059669));

        let batch = sync_collection(&found[0].url, &auth, None, None)
            .await
            .unwrap();
        assert!(batch.full_snapshot);
        assert_eq!(batch.upserted.len(), 1);
        assert_eq!(batch.upserted[0].title, "团队站会");
        assert_eq!(batch.new_sync_token.as_deref(), Some("tok-2"));

        let (href, etag) = put_event(&found[0].url, &auth, &batch.upserted[0])
            .await
            .unwrap();
        assert_eq!(etag.as_deref(), Some("\"et-2\""));
        delete_event(&found[0].url, &auth, &href, etag.as_deref())
            .await
            .unwrap();

        server.await.unwrap();
    }
}
