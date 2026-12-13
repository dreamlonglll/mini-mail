//! 时间等显示格式。

use chrono::{DateTime, Datelike, Local, TimeZone};

const WEEKDAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];

fn local(ts: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(ts, 0).single()
}

/// 列表里的短时间：今天显示时刻，昨天显示“昨天”，一周内显示星期，今年显示月日，更早显示年月日。
pub fn list_date(ts: i64) -> String {
    let Some(date) = local(ts) else {
        return String::new();
    };
    let now = Local::now();
    let days = (now.date_naive() - date.date_naive()).num_days();
    match days {
        0 => date.format("%H:%M").to_string(),
        1 => "昨天".to_owned(),
        2..=6 => WEEKDAYS[date.weekday().num_days_from_monday() as usize].to_owned(),
        _ if date.year() == now.year() => format!("{}月{}日", date.month(), date.day()),
        _ => format!("{}/{}/{}", date.year(), date.month(), date.day()),
    }
}

/// 阅读区里的完整时间：`2026年12月12日 周六 14:32`。
pub fn full_date(ts: i64) -> String {
    let Some(date) = local(ts) else {
        return String::new();
    };
    format!(
        "{}年{}月{}日 {} {}",
        date.year(),
        date.month(),
        date.day(),
        WEEKDAYS[date.weekday().num_days_from_monday() as usize],
        date.format("%H:%M"),
    )
}

/// 窄阅读区使用的紧凑时间：今年显示 `12/12 14:32`，跨年显示 `2025/12/12 14:32`。
pub fn compact_date(ts: i64) -> String {
    let Some(date) = local(ts) else {
        return String::new();
    };
    let now = Local::now();
    if date.year() == now.year() {
        format!("{}/{} {}", date.month(), date.day(), date.format("%H:%M"))
    } else {
        format!(
            "{}/{}/{} {}",
            date.year(),
            date.month(),
            date.day(),
            date.format("%H:%M")
        )
    }
}

/// 列表时间分组标签：今天 / 昨天 / 本周 / 更早。
pub fn date_group(ts: i64) -> &'static str {
    let Some(date) = local(ts) else {
        return "更早";
    };
    let now = Local::now();
    let days = (now.date_naive() - date.date_naive()).num_days();
    match days {
        ..=0 => "今天",
        1 => "昨天",
        2..=6 => "本周",
        _ => "更早",
    }
}

/// 字节数：`512 B`、`12.3 KB`、`4.5 MB`。
pub fn size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / KB / KB)
    }
}
