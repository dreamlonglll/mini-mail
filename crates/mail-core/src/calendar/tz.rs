//! 时区名称映射与偏移解析（零外部重依赖，覆盖 IANA 与 Outlook Windows TZID）。
//!
//! Outlook / Exchange 发出的 `.ics` 常携带 Windows 时区名（如 `China Standard Time`、
//! `Pacific Standard Time`），Google / Apple / 飞书 / 钉钉则使用 IANA 时区名（如 `Asia/Shanghai`）。
//! 本模块提供：
//! - Windows TZID → IANA 规范名称映射；
//! - IANA / Windows / UTC±HH:MM 偏移解析（常见欧美时区按标准美欧夏令时规则动态计算 DST）；
//! - 搭配 `.ics` 中 `VTIMEZONE` 解析出的自定义偏移表，确保冷门时区也能准确还原到 UTC 时间戳。

use std::collections::HashMap;

use chrono::{Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone, Utc, Weekday};

/// 将 Windows 时区名（不区分大小写）规范化为 IANA 名称；若已是 IANA 名则原样返回。
pub fn normalize_tzid(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .trim_matches('"')
        .trim_start_matches("/mozilla.org/20050126_1/")
        .trim_start_matches("/freeassociation.sourceforge.net/");
    if cleaned.is_empty() {
        return "UTC".into();
    }
    let lower = cleaned.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "utc" | "gmt" | "z" | "etc/utc" | "etc/gmt" | "coordinated universal time" => "UTC",
        "china standard time" | "beijing" | "cst" | "prc" | "asia/chongqing" | "asia/harbin" => {
            "Asia/Shanghai"
        }
        "taipei standard time" => "Asia/Taipei",
        "hong kong standard time" => "Asia/Hong_Kong",
        "singapore standard time" | "malay peninsula standard time" => "Asia/Singapore",
        "tokyo standard time" | "jst" => "Asia/Tokyo",
        "korea standard time" | "kst" => "Asia/Seoul",
        "india standard time" | "ist" => "Asia/Kolkata",
        "se asia standard time" => "Asia/Bangkok",
        "arabian standard time" => "Asia/Dubai",
        "russian standard time" => "Europe/Moscow",
        "gmt standard time" | "greenwich standard time" => "Europe/London",
        "w. europe standard time"
        | "central europe standard time"
        | "romance standard time"
        | "central european standard time" => "Europe/Berlin",
        "e. europe standard time" | "fle standard time" | "gtb standard time" => "Europe/Athens",
        "eastern standard time" | "us eastern standard time" | "est" | "edt" | "us/eastern" => {
            "America/New_York"
        }
        "central standard time" | "us/central" => "America/Chicago",
        "mountain standard time" | "us/mountain" => "America/Denver",
        "pacific standard time" | "pst" | "pdt" | "us/pacific" => "America/Los_Angeles",
        "alaskan standard time" => "America/Anchorage",
        "hawaiian standard time" => "Pacific/Honolulu",
        "aus eastern standard time" => "Australia/Sydney",
        "new zealand standard time" => "Pacific/Auckland",
        "e. south america standard time" => "America/Sao_Paulo",
        _ => return cleaned.to_owned(),
    };
    mapped.to_owned()
}

/// 将指定时区下的本地墙钟时间 [`NaiveDateTime`] 转换为 UTC Unix 秒。
///
/// 优先级：
/// 1. 显式 `VTIMEZONE` 表里记录的偏移秒数（来自当前 `.ics` 文件）；
/// 2. 固定 `UTC±HH:MM` / `GMT±HH:MM` 偏移写法；
/// 3. 内置 IANA / Windows 时区表（含北美/欧洲/英国夏令时规则）；
/// 4. 无法识别时回退到系统本地时区。
pub fn naive_to_utc_ts(
    naive: NaiveDateTime,
    tzid: Option<&str>,
    vtz_offsets: &HashMap<String, i32>,
) -> i64 {
    let Some(raw_tz) = tzid.map(str::trim).filter(|s| !s.is_empty()) else {
        return local_naive_to_utc_ts(naive);
    };
    if let Some(&secs) = vtz_offsets
        .get(raw_tz)
        .or_else(|| vtz_offsets.get(&normalize_tzid(raw_tz)))
        && let Some(off) = FixedOffset::east_opt(secs)
        && let Some(dt) = off.from_local_datetime(&naive).earliest()
    {
        return dt.with_timezone(&Utc).timestamp();
    }
    if let Some(secs) = parse_fixed_offset_secs(raw_tz)
        && let Some(off) = FixedOffset::east_opt(secs)
        && let Some(dt) = off.from_local_datetime(&naive).earliest()
    {
        return dt.with_timezone(&Utc).timestamp();
    }
    let norm = normalize_tzid(raw_tz);
    if let Some(secs) = offset_secs_for_iana(&norm, naive)
        && let Some(off) = FixedOffset::east_opt(secs)
        && let Some(dt) = off.from_local_datetime(&naive).earliest()
    {
        return dt.with_timezone(&Utc).timestamp();
    }
    local_naive_to_utc_ts(naive)
}

/// 将系统本地时区的 [`NaiveDateTime`] 安全转为 UTC 秒（处理夏令时模糊/空洞）。
pub fn local_naive_to_utc_ts(naive: NaiveDateTime) -> i64 {
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt.with_timezone(&Utc).timestamp(),
        chrono::LocalResult::Ambiguous(a, _) => a.with_timezone(&Utc).timestamp(),
        chrono::LocalResult::None => {
            // 遇夏令时跳变空洞时向后推 1 小时再尝试。
            let shifted = naive + chrono::Duration::hours(1);
            Local.from_local_datetime(&shifted).earliest().map_or_else(
                || naive.and_utc().timestamp(),
                |dt| dt.with_timezone(&Utc).timestamp(),
            )
        }
    }
}

/// 把 `±HHMM` / `±HH:MM` / `UTC+8` / `GMT-05:00` 解析成东偏秒数。
pub fn parse_fixed_offset_secs(raw: &str) -> Option<i32> {
    let s = raw.trim();
    let rest = s
        .strip_prefix("UTC")
        .or_else(|| s.strip_prefix("utc"))
        .or_else(|| s.strip_prefix("GMT"))
        .or_else(|| s.strip_prefix("gmt"))
        .unwrap_or(s)
        .trim();
    if rest.is_empty() {
        return (s.eq_ignore_ascii_case("UTC") || s.eq_ignore_ascii_case("GMT")).then_some(0);
    }
    let (sign, digits) = if let Some(r) = rest.strip_prefix('+') {
        (1, r)
    } else {
        let r = rest.strip_prefix('-')?;
        (-1, r)
    };
    let (h, m) = if let Some((hs, ms)) = digits.split_once(':') {
        (hs.parse::<i32>().ok()?, ms.parse::<i32>().ok()?)
    } else if digits.len() == 4 {
        (
            digits.get(0..2)?.parse::<i32>().ok()?,
            digits.get(2..4)?.parse::<i32>().ok()?,
        )
    } else if digits.len() == 6 {
        // ±HHMMSS（VTIMEZONE TZOFFSETTO 允许带秒）
        let h = digits.get(0..2)?.parse::<i32>().ok()?;
        let m = digits.get(2..4)?.parse::<i32>().ok()?;
        let sec = digits.get(4..6)?.parse::<i32>().ok()?;
        if h > 14 || m >= 60 || sec >= 60 {
            return None;
        }
        return Some(sign * (h * 3600 + m * 60 + sec));
    } else if digits.len() <= 2 {
        (digits.parse::<i32>().ok()?, 0)
    } else {
        return None;
    };
    if h > 14 || m >= 60 {
        return None;
    }
    Some(sign * (h * 3600 + m * 60))
}

/// 返回常见 IANA 时区在给定本地日期时间下的东偏秒数。
fn offset_secs_for_iana(iana: &str, naive: NaiveDateTime) -> Option<i32> {
    let h = |hours: i32| hours * 3600;
    let hm = |hours: i32, mins: i32| hours * 3600 + mins * 60;
    let us_dst = is_us_dst(naive.date());
    let eu_dst = is_eu_dst(naive.date());
    match iana {
        "UTC" | "Etc/UTC" | "Etc/GMT" => Some(0),
        "Asia/Shanghai" | "Asia/Taipei" | "Asia/Hong_Kong" | "Asia/Singapore" | "Asia/Macau"
        | "Asia/Kuala_Lumpur" | "Asia/Manila" | "Australia/Perth" => Some(h(8)),
        "Asia/Tokyo" | "Asia/Seoul" => Some(h(9)),
        "Asia/Bangkok" | "Asia/Jakarta" | "Asia/Ho_Chi_Minh" => Some(h(7)),
        "Asia/Kolkata" | "Asia/Calcutta" => Some(hm(5, 30)),
        "Asia/Dubai" | "Asia/Muscat" => Some(h(4)),
        "Asia/Riyadh" | "Europe/Moscow" | "Europe/Istanbul" => Some(h(3)),
        "Asia/Jerusalem" => Some(h(if eu_dst { 3 } else { 2 })),
        "Europe/London" | "Europe/Dublin" | "Europe/Lisbon" => Some(h(if eu_dst { 1 } else { 0 })),
        "Europe/Berlin" | "Europe/Paris" | "Europe/Amsterdam" | "Europe/Madrid" | "Europe/Rome"
        | "Europe/Zurich" | "Europe/Vienna" | "Europe/Warsaw" | "Europe/Stockholm"
        | "Europe/Brussels" | "Europe/Prague" => Some(h(if eu_dst { 2 } else { 1 })),
        "Europe/Athens" | "Europe/Helsinki" | "Europe/Bucharest" | "Europe/Kyiv" => {
            Some(h(if eu_dst { 3 } else { 2 }))
        }
        "America/New_York" | "America/Toronto" | "America/Detroit" => {
            Some(h(if us_dst { -4 } else { -5 }))
        }
        "America/Chicago" | "America/Winnipeg" | "America/Mexico_City" => {
            Some(h(if us_dst { -5 } else { -6 }))
        }
        "America/Denver" | "America/Edmonton" => Some(h(if us_dst { -6 } else { -7 })),
        "America/Phoenix" => Some(h(-7)),
        "America/Los_Angeles" | "America/Vancouver" => Some(h(if us_dst { -7 } else { -8 })),
        "America/Anchorage" => Some(h(if us_dst { -8 } else { -9 })),
        "Pacific/Honolulu" => Some(h(-10)),
        "America/Sao_Paulo" | "America/Argentina/Buenos_Aires" => Some(h(-3)),
        "Australia/Sydney" | "Australia/Melbourne" => {
            // 南半球夏令时约 10 月第一周日到次年 4 月第一周日。
            let au_dst = is_au_dst(naive.date());
            Some(h(if au_dst { 11 } else { 10 }))
        }
        "Pacific/Auckland" => {
            let au_dst = is_au_dst(naive.date());
            Some(h(if au_dst { 13 } else { 12 }))
        }
        _ => None,
    }
}

/// 美国/加拿大夏令时：3 月第 2 个周日 ~ 11 月第 1 个周日。
fn is_us_dst(date: NaiveDate) -> bool {
    let year = date.year();
    let Some(start) = nth_weekday_of_month(year, 3, Weekday::Sun, 2) else {
        return false;
    };
    let Some(end) = nth_weekday_of_month(year, 11, Weekday::Sun, 1) else {
        return false;
    };
    date >= start && date < end
}

/// 欧洲夏令时：3 月最后一个周日 ~ 10 月最后一个周日。
fn is_eu_dst(date: NaiveDate) -> bool {
    let year = date.year();
    let Some(start) = last_weekday_of_month(year, 3, Weekday::Sun) else {
        return false;
    };
    let Some(end) = last_weekday_of_month(year, 10, Weekday::Sun) else {
        return false;
    };
    date >= start && date < end
}

/// 澳大利亚东部夏令时：10 月第 1 个周日 ~ 次年 4 月第 1 个周日。
fn is_au_dst(date: NaiveDate) -> bool {
    let year = date.year();
    let Some(apr_end) = nth_weekday_of_month(year, 4, Weekday::Sun, 1) else {
        return false;
    };
    let Some(oct_start) = nth_weekday_of_month(year, 10, Weekday::Sun, 1) else {
        return false;
    };
    date < apr_end || date >= oct_start
}

fn nth_weekday_of_month(year: i32, month: u32, weekday: Weekday, nth: u32) -> Option<NaiveDate> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let diff = (weekday.num_days_from_monday() as i32
        - first.weekday().num_days_from_monday() as i32)
        .rem_euclid(7) as u32;
    let day = 1 + diff + (nth.saturating_sub(1)) * 7;
    NaiveDate::from_ymd_opt(year, month, day)
}

fn last_weekday_of_month(year: i32, month: u32, weekday: Weekday) -> Option<NaiveDate> {
    let next_month = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)?
    };
    let last = next_month.pred_opt()?;
    let diff = (last.weekday().num_days_from_monday() as i32
        - weekday.num_days_from_monday() as i32)
        .rem_euclid(7);
    last.checked_sub_days(chrono::Days::new(diff as u64))
}

/// 返回当前机器本地时区的紧凑展示名（例如 `UTC+08:00`）。
pub fn local_tz_label() -> String {
    let offset_secs = Local::now().offset().local_minus_utc();
    let sign = if offset_secs >= 0 { '+' } else { '-' };
    let abs = offset_secs.abs();
    let h = abs / 3600;
    let m = (abs % 3600) / 60;
    format!("UTC{sign}{h:02}:{m:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_windows_and_iana_timezones_accurately() {
        assert_eq!(normalize_tzid("China Standard Time"), "Asia/Shanghai");
        assert_eq!(
            normalize_tzid("Pacific Standard Time"),
            "America/Los_Angeles"
        );
        assert_eq!(
            normalize_tzid("\"Eastern Standard Time\""),
            "America/New_York"
        );

        let dt = NaiveDate::from_ymd_opt(2026, 7, 15)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let empty = HashMap::new();
        // 北京时间 10:00 => UTC 02:00
        let cn = naive_to_utc_ts(dt, Some("China Standard Time"), &empty);
        assert_eq!(
            Utc.timestamp_opt(cn, 0)
                .unwrap()
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2026-07-15 02:00"
        );
        // 纽约夏令时 10:00 (UTC-4) => UTC 14:00
        let ny = naive_to_utc_ts(dt, Some("America/New_York"), &empty);
        assert_eq!(
            Utc.timestamp_opt(ny, 0)
                .unwrap()
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2026-07-15 14:00"
        );
        // VTIMEZONE 显式偏移优先于查表
        let mut custom = HashMap::new();
        custom.insert("Custom/Zone".to_owned(), 5 * 3600 + 45 * 60);
        let cz = naive_to_utc_ts(dt, Some("Custom/Zone"), &custom);
        assert_eq!(
            Utc.timestamp_opt(cz, 0)
                .unwrap()
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2026-07-15 04:15"
        );
    }

    #[test]
    fn parses_fixed_offsets() {
        assert_eq!(parse_fixed_offset_secs("+0800"), Some(8 * 3600));
        assert_eq!(
            parse_fixed_offset_secs("-05:30"),
            Some(-(5 * 3600 + 30 * 60))
        );
        assert_eq!(parse_fixed_offset_secs("UTC+8"), Some(8 * 3600));
        assert_eq!(parse_fixed_offset_secs("UTC"), Some(0));
    }
}
