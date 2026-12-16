//! 只读网络日历订阅（`.ics` / `webcal://` / `https://`）拉取客户端。

use anyhow::{Context, Result, bail};
use url::Url;

use crate::http_client::{self, HttpRequest};

use super::ics::parse_ics;
use super::model::CalendarEvent;

/// 单次网络日历订阅拉取结果。
#[derive(Clone, Debug)]
pub struct IcsSubscriptionResult {
    /// 服务端返回 304 Not Modified 时为 `true`，保留本地数据即可。
    pub not_modified: bool,
    pub events: Vec<CalendarEvent>,
    pub new_etag: Option<String>,
    pub calendar_name: Option<String>,
}

/// 规范化订阅链接（自动把 `webcal://` 转换为 `https://`）。
pub fn normalize_subscription_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("请输入日历订阅链接");
    }
    let normalized = if let Some(rest) = trimmed
        .strip_prefix("webcal://")
        .or_else(|| trimmed.strip_prefix("WEBCAL://"))
    {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed
        .strip_prefix("webcals://")
        .or_else(|| trimmed.strip_prefix("WEBCALS://"))
    {
        format!("https://{rest}")
    } else {
        trimmed.to_owned()
    };
    let parsed = Url::parse(&normalized).context("订阅链接格式无效")?;
    if !matches!(parsed.scheme(), "https" | "http") {
        bail!("仅支持 https://、http:// 或 webcal:// 订阅链接");
    }
    Ok(parsed.to_string())
}

/// 拉取远程 `.ics` 订阅源（支持 `If-None-Match` 条件请求，减少流量与重复写入）。
pub async fn fetch_subscription(
    raw_url: &str,
    prev_etag: Option<&str>,
) -> Result<IcsSubscriptionResult> {
    let url = normalize_subscription_url(raw_url)?;
    let mut req = HttpRequest::new("GET", &url).header("Accept", "text/calendar, text/plain, */*");
    if let Some(etag) = prev_etag.filter(|s| !s.is_empty()) {
        req = req.header("If-None-Match", etag);
    }
    let resp = http_client::send(req).await?;
    if resp.status == 304 {
        return Ok(IcsSubscriptionResult {
            not_modified: true,
            events: Vec::new(),
            new_etag: prev_etag.map(str::to_owned),
            calendar_name: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        bail!("拉取订阅日历失败（HTTP {}）", resp.status);
    }
    let body = resp.text();
    let calendar_name = extract_x_wr_calname(&body);
    let (_, events) = parse_ics(&body);
    Ok(IcsSubscriptionResult {
        not_modified: false,
        events,
        new_etag: resp.header("etag").map(str::to_owned),
        calendar_name,
    })
}

fn extract_x_wr_calname(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some((lhs, val)) = trimmed.split_once(':')
            && lhs
                .split(';')
                .next()
                .unwrap_or("")
                .eq_ignore_ascii_case("X-WR-CALNAME")
        {
            let name = val.trim();
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_webcal_to_https() {
        assert_eq!(
            normalize_subscription_url("webcal://example.com/holidays.ics").unwrap(),
            "https://example.com/holidays.ics"
        );
    }
}
