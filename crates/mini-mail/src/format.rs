//! 时间等显示格式。

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone};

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

/// 列表时间分组标签：今天 / 昨天 / 本周（当前自然周，以周一为起点） / 更早。
pub fn date_group(ts: i64) -> &'static str {
    let Some(date) = local(ts) else {
        return "更早";
    };
    date_group_at(date.date_naive(), Local::now().date_naive())
}

/// 按指定“今天”日期计算自然周分组标签，便于精确测试周一/周末边界。
pub fn date_group_at(date: NaiveDate, today: NaiveDate) -> &'static str {
    let days = (today - date).num_days();
    if days <= 0 {
        return "今天";
    }
    if days == 1 {
        return "昨天";
    }
    let week_start = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
    if date >= week_start {
        "本周"
    } else {
        "更早"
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn date_group_follows_calendar_week_from_monday() {
        // 2026-12-14 是周一：昨天（12-13 周日）归「昨天」，上周六（12-12）和上周四（12-10）归「更早」，绝不误算进「本周」。
        let mon = ymd(2026, 12, 14);
        assert_eq!(date_group_at(ymd(2026, 12, 14), mon), "今天");
        assert_eq!(date_group_at(ymd(2026, 12, 13), mon), "昨天");
        assert_eq!(date_group_at(ymd(2026, 12, 12), mon), "更早");
        assert_eq!(date_group_at(ymd(2026, 12, 10), mon), "更早");

        // 2026-12-16 是周三：周一（12-14）归「本周」，上周日（12-13）归「更早」。
        let wed = ymd(2026, 12, 16);
        assert_eq!(date_group_at(ymd(2026, 12, 16), wed), "今天");
        assert_eq!(date_group_at(ymd(2026, 12, 15), wed), "昨天");
        assert_eq!(date_group_at(ymd(2026, 12, 14), wed), "本周");
        assert_eq!(date_group_at(ymd(2026, 12, 13), wed), "更早");

        // 2026-12-20 是周日：周一到周五归「本周」，周六归「昨天」，上周日归「更早」。
        let sun = ymd(2026, 12, 20);
        assert_eq!(date_group_at(ymd(2026, 12, 19), sun), "昨天");
        assert_eq!(date_group_at(ymd(2026, 12, 14), sun), "本周");
        assert_eq!(date_group_at(ymd(2026, 12, 13), sun), "更早");
    }
}
