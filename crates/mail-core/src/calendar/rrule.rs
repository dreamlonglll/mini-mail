//! RFC 5545 `RRULE` 重复规则解析、中文摘要生成与时间区间实例展开引擎。
//!
//! 支持：
//! - `FREQ=DAILY | WEEKLY | MONTHLY | YEARLY`
//! - `INTERVAL`, `COUNT`, `UNTIL`
//! - `BYDAY`（支持星期与月内序数，如 `MO,WE,FR`、`2TU`、`-1FR`）
//! - `BYMONTHDAY`（支持正负数，如 `15`、`-1`）
//! - `BYMONTH`
//! - `EXDATE` 排除时间戳集合
//! - 严格迭代步数与输出上限，防止恶意或畸形 `RRULE` 引发 CPU 死循环。

use std::collections::HashSet;

use chrono::{Datelike, Days, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc, Weekday};

use super::tz::local_naive_to_utc_ts;

const MAX_OCCURRENCES_PER_QUERY: usize = 2048;
const MAX_STEP_ITERATIONS: usize = 20_000;

/// 重复频率。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frequency {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

/// 带可选序数的星期规则（如 `MO`、`2MO`、`-1FR`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByDay {
    pub nth: Option<i8>,
    pub weekday: Weekday,
}

/// 解析后的 RFC 5545 重复规则。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecurrenceRule {
    pub freq: Frequency,
    pub interval: u32,
    pub count: Option<u32>,
    /// 截止时间（UTC Unix 秒）。
    pub until: Option<i64>,
    pub by_day: Vec<ByDay>,
    pub by_month_day: Vec<i8>,
    pub by_month: Vec<u8>,
}

impl RecurrenceRule {
    /// 解析 `RRULE` 值（自动兼容可选的 `RRULE:` 前缀）。
    pub fn parse(raw: &str) -> Option<Self> {
        let body = raw
            .trim()
            .strip_prefix("RRULE:")
            .or_else(|| raw.trim().strip_prefix("rrule:"))
            .unwrap_or(raw.trim());
        if body.is_empty() {
            return None;
        }
        let mut freq: Option<Frequency> = None;
        let mut interval: u32 = 1;
        let mut count: Option<u32> = None;
        let mut until: Option<i64> = None;
        let mut by_day = Vec::new();
        let mut by_month_day = Vec::new();
        let mut by_month = Vec::new();

        for part in body.split(';') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_uppercase();
            let val = v.trim();
            match key.as_str() {
                "FREQ" => {
                    freq = match val.to_ascii_uppercase().as_str() {
                        "DAILY" => Some(Frequency::Daily),
                        "WEEKLY" => Some(Frequency::Weekly),
                        "MONTHLY" => Some(Frequency::Monthly),
                        "YEARLY" => Some(Frequency::Yearly),
                        _ => None,
                    };
                }
                "INTERVAL" => {
                    if let Ok(n) = val.parse::<u32>() {
                        interval = n.clamp(1, 999);
                    }
                }
                "COUNT" => {
                    if let Ok(n) = val.parse::<u32>()
                        && n > 0
                    {
                        count = Some(n.min(10_000));
                    }
                }
                "UNTIL" => {
                    until = parse_until_ts(val);
                }
                "BYDAY" => {
                    for token in val.split(',') {
                        if let Some(bd) = parse_by_day(token.trim()) {
                            by_day.push(bd);
                        }
                    }
                }
                "BYMONTHDAY" => {
                    for token in val.split(',') {
                        if let Ok(d) = token.trim().parse::<i8>()
                            && d != 0
                            && (-31..=31).contains(&d)
                        {
                            by_month_day.push(d);
                        }
                    }
                }
                "BYMONTH" => {
                    for token in val.split(',') {
                        if let Ok(m) = token.trim().parse::<u8>()
                            && (1..=12).contains(&m)
                        {
                            by_month.push(m);
                        }
                    }
                }
                _ => {}
            }
        }

        Some(Self {
            freq: freq?,
            interval,
            count,
            until,
            by_day,
            by_month_day,
            by_month,
        })
    }

    /// 转换为人类可读的中文重复规则描述。
    pub fn describe_zh(&self) -> String {
        let base = match self.freq {
            Frequency::Daily => {
                if self.interval == 1 {
                    "每天".to_owned()
                } else {
                    format!("每 {} 天", self.interval)
                }
            }
            Frequency::Weekly => {
                if self.interval == 1 && is_weekdays_only(&self.by_day) {
                    "每个工作日（周一至周五）".to_owned()
                } else {
                    let prefix = if self.interval == 1 {
                        "每周".to_owned()
                    } else {
                        format!("每 {} 周", self.interval)
                    };
                    if self.by_day.is_empty() {
                        prefix
                    } else {
                        let days: Vec<&str> =
                            self.by_day.iter().map(|d| weekday_zh(d.weekday)).collect();
                        format!("{prefix}（{}）", days.join("、"))
                    }
                }
            }
            Frequency::Monthly => {
                let prefix = if self.interval == 1 {
                    "每月".to_owned()
                } else {
                    format!("每 {} 个月", self.interval)
                };
                if let Some(bd) = self.by_day.first() {
                    let ord = match bd.nth {
                        Some(n) if n > 0 => format!("第 {n} 个"),
                        Some(-1) => "最后一个".to_owned(),
                        Some(n) => format!("倒数第 {} 个", -n),
                        None => String::new(),
                    };
                    format!("{prefix}{ord}{}", weekday_zh(bd.weekday))
                } else if !self.by_month_day.is_empty() {
                    let days: Vec<String> = self
                        .by_month_day
                        .iter()
                        .map(|&d| {
                            if d > 0 {
                                format!("{d}日")
                            } else {
                                format!("倒数第{}天", -d)
                            }
                        })
                        .collect();
                    format!("{prefix} {}", days.join("、"))
                } else {
                    prefix
                }
            }
            Frequency::Yearly => {
                if self.interval == 1 {
                    "每年".to_owned()
                } else {
                    format!("每 {} 年", self.interval)
                }
            }
        };

        let mut parts = vec![format!("{base}重复")];
        if let Some(c) = self.count {
            parts.push(format!("共 {c} 次"));
        } else if let Some(u) = self.until
            && let Some(dt) = Utc.timestamp_opt(u, 0).single()
        {
            let local = dt.with_timezone(&Local);
            parts.push(format!("至 {}", local.format("%Y-%m-%d")));
        }
        parts.join("，")
    }
}

/// 将单条日程（可含 `rrule` 与 `exdates`）展开到 `[range_start, range_end)` 时间窗内，
/// 返回所有与该区间相交的 `(occ_start_ts, occ_end_ts)` 列表。
pub fn expand_event_occurrences(
    start_ts: i64,
    end_ts: i64,
    all_day: bool,
    rrule_str: Option<&str>,
    exdates: &[i64],
    range_start: i64,
    range_end: i64,
) -> Vec<(i64, i64)> {
    let duration = (end_ts - start_ts).max(if all_day { 86_400 } else { 0 });
    let Some(rule) = rrule_str.and_then(RecurrenceRule::parse) else {
        let eff_end = start_ts + duration.max(1);
        if eff_end > range_start && start_ts < range_end {
            return vec![(start_ts, start_ts + duration)];
        }
        return Vec::new();
    };

    if start_ts >= range_end {
        return Vec::new();
    }

    let ex_set: HashSet<i64> = exdates.iter().copied().collect();
    let ex_days: HashSet<NaiveDate> = if all_day {
        exdates
            .iter()
            .filter_map(|&ts| Utc.timestamp_opt(ts, 0).single())
            .map(|dt| dt.with_timezone(&Local).date_naive())
            .collect()
    } else {
        HashSet::new()
    };

    let Some(base_utc) = Utc.timestamp_opt(start_ts, 0).single() else {
        return Vec::new();
    };
    let base_local = base_utc.with_timezone(&Local);
    let base_date = base_local.date_naive();
    let base_time = base_local.time();
    let effective_until = match rule.until {
        Some(u) => u.min(range_end),
        None => range_end,
    };

    let mut out = Vec::new();
    let mut emitted_total: u32 = 0;

    let mut try_emit = |cand_date: NaiveDate| -> bool {
        let naive = NaiveDateTime::new(cand_date, base_time);
        let occ_start = local_naive_to_utc_ts(naive);
        if occ_start < start_ts {
            return true;
        }
        if let Some(u) = rule.until
            && occ_start > u
        {
            return false;
        }
        if occ_start >= range_end {
            return false;
        }
        if let Some(limit) = rule.count
            && emitted_total >= limit
        {
            return false;
        }
        emitted_total += 1;

        let excluded = ex_set.contains(&occ_start)
            || (all_day && ex_days.contains(&cand_date))
            || ex_set.iter().any(|&ex| (ex - occ_start).abs() <= 60);
        if !excluded {
            let occ_end = occ_start + duration;
            if occ_end.max(occ_start + 1) > range_start && occ_start < range_end {
                out.push((occ_start, occ_end));
                if out.len() >= MAX_OCCURRENCES_PER_QUERY {
                    return false;
                }
            }
        }
        true
    };

    match rule.freq {
        Frequency::Daily => {
            let step = i64::from(rule.interval.max(1));
            // 无 COUNT 时可直接快进到 range_start 附近，大幅节省长跨度展开开销。
            let start_k: i64 = if rule.count.is_none() && start_ts + duration < range_start {
                let delta_days = ((range_start - duration - start_ts) / 86_400).max(0);
                (delta_days / step).saturating_sub(1)
            } else {
                0
            };
            for k in (start_k..).take(MAX_STEP_ITERATIONS) {
                let offset_days = k.saturating_mul(step);
                let Some(d) = base_date.checked_add_days(Days::new(offset_days as u64)) else {
                    break;
                };
                if !try_emit(d) {
                    break;
                }
                if local_naive_to_utc_ts(NaiveDateTime::new(d, base_time)) > effective_until {
                    break;
                }
            }
        }
        Frequency::Weekly => {
            let step_weeks = i64::from(rule.interval.max(1));
            let weekdays: Vec<Weekday> = if rule.by_day.is_empty() {
                vec![base_date.weekday()]
            } else {
                let mut ws: Vec<Weekday> = rule.by_day.iter().map(|b| b.weekday).collect();
                ws.sort_by_key(|w| w.num_days_from_monday());
                ws.dedup();
                ws
            };
            let week_monday = base_date
                .checked_sub_days(Days::new(u64::from(
                    base_date.weekday().num_days_from_monday(),
                )))
                .unwrap_or(base_date);

            let mut week_idx: i64 = if rule.count.is_none() && start_ts + duration < range_start {
                let delta_weeks = ((range_start - duration - start_ts) / (7 * 86_400)).max(0);
                (delta_weeks / step_weeks).saturating_sub(1)
            } else {
                0
            };

            'outer: for _ in 0..MAX_STEP_ITERATIONS {
                let add_days = week_idx.saturating_mul(step_weeks).saturating_mul(7);
                let Some(cur_mon) = week_monday.checked_add_days(Days::new(add_days as u64)) else {
                    break;
                };
                for &wd in &weekdays {
                    let Some(d) =
                        cur_mon.checked_add_days(Days::new(u64::from(wd.num_days_from_monday())))
                    else {
                        break 'outer;
                    };
                    if d < base_date {
                        continue;
                    }
                    if !try_emit(d) {
                        break 'outer;
                    }
                }
                if local_naive_to_utc_ts(NaiveDateTime::new(cur_mon, base_time)) > effective_until {
                    break;
                }
                week_idx += 1;
            }
        }
        Frequency::Monthly => {
            let step_months = i32::try_from(rule.interval.max(1)).unwrap_or(1);
            let mut m_idx: i32 = 0;
            'monthly: for _ in 0..MAX_STEP_ITERATIONS {
                let total_months = (base_date.year() * 12 + (base_date.month() as i32 - 1))
                    .saturating_add(m_idx.saturating_mul(step_months));
                let year = total_months.div_euclid(12);
                let month = (total_months.rem_euclid(12) + 1) as u32;
                let days = monthly_candidate_dates(year, month, base_date.day(), &rule);
                for d in days {
                    if d < base_date {
                        continue;
                    }
                    if !try_emit(d) {
                        break 'monthly;
                    }
                }
                if let Some(first) = NaiveDate::from_ymd_opt(year, month, 1)
                    && local_naive_to_utc_ts(NaiveDateTime::new(first, base_time)) > effective_until
                {
                    break;
                }
                m_idx += 1;
            }
        }
        Frequency::Yearly => {
            let step_years = i32::try_from(rule.interval.max(1)).unwrap_or(1);
            let months: Vec<u32> = if rule.by_month.is_empty() {
                vec![base_date.month()]
            } else {
                let mut ms: Vec<u32> = rule.by_month.iter().map(|&m| u32::from(m)).collect();
                ms.sort_unstable();
                ms.dedup();
                ms
            };
            let mut y_idx: i32 = 0;
            'yearly: for _ in 0..MAX_STEP_ITERATIONS {
                let year = base_date
                    .year()
                    .saturating_add(y_idx.saturating_mul(step_years));
                if year > 9999 {
                    break;
                }
                for &month in &months {
                    let days = monthly_candidate_dates(year, month, base_date.day(), &rule);
                    for d in days {
                        if d < base_date {
                            continue;
                        }
                        if !try_emit(d) {
                            break 'yearly;
                        }
                    }
                }
                if let Some(first) = NaiveDate::from_ymd_opt(year, 1, 1)
                    && local_naive_to_utc_ts(NaiveDateTime::new(first, base_time)) > effective_until
                {
                    break;
                }
                y_idx += 1;
            }
        }
    }

    let _ = base_time.hour();
    out
}

fn monthly_candidate_dates(
    year: i32,
    month: u32,
    default_day: u32,
    rule: &RecurrenceRule,
) -> Vec<NaiveDate> {
    let mut dates = Vec::new();
    let max_day = days_in_month(year, month);
    if !rule.by_day.is_empty() {
        for bd in &rule.by_day {
            let matching: Vec<NaiveDate> = (1..=max_day)
                .filter_map(|day| NaiveDate::from_ymd_opt(year, month, day))
                .filter(|d| d.weekday() == bd.weekday)
                .collect();
            match bd.nth {
                Some(n) if n > 0 => {
                    if let Some(&d) = matching.get((n - 1) as usize) {
                        dates.push(d);
                    }
                }
                Some(n) if n < 0 => {
                    let idx_from_end = (-n) as usize;
                    if idx_from_end <= matching.len() {
                        dates.push(matching[matching.len() - idx_from_end]);
                    }
                }
                _ => dates.extend(matching),
            }
        }
    } else if !rule.by_month_day.is_empty() {
        for &md in &rule.by_month_day {
            let resolved = if md > 0 {
                md as u32
            } else {
                let back = (-md) as u32;
                if back > max_day {
                    continue;
                }
                max_day + 1 - back
            };
            if let Some(d) = NaiveDate::from_ymd_opt(year, month, resolved) {
                dates.push(d);
            }
        }
    } else if let Some(d) = NaiveDate::from_ymd_opt(year, month, default_day.min(max_day)) {
        // 按严格 RFC 5545：原日期为 31 日时，仅在有 31 日的月份触发，不静默提前到 30 日。
        if default_day <= max_day {
            dates.push(d);
        }
    }
    dates.sort();
    dates.dedup();
    dates
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map_or(28, |d| d.day())
}

fn parse_by_day(token: &str) -> Option<ByDay> {
    let t = token.trim().to_ascii_uppercase();
    let (prefix, code) = t.split_at_checked(t.len().checked_sub(2)?)?;
    let weekday = match code {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    };
    let nth = if prefix.is_empty() {
        None
    } else {
        let n = prefix.parse::<i8>().ok()?;
        if n == 0 || !(-5..=5).contains(&n) {
            return None;
        }
        Some(n)
    };
    Some(ByDay { nth, weekday })
}

fn parse_until_ts(val: &str) -> Option<i64> {
    let s = val.trim();
    if s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()) {
        let y: i32 = s[0..4].parse().ok()?;
        let m: u32 = s[4..6].parse().ok()?;
        let d: u32 = s[6..8].parse().ok()?;
        let dt = NaiveDate::from_ymd_opt(y, m, d)?.and_hms_opt(23, 59, 59)?;
        return Some(dt.and_utc().timestamp());
    }
    let utc = s.ends_with('Z') || s.ends_with('z');
    let clean = s.trim_end_matches(['Z', 'z']);
    if clean.len() == 15 && clean.as_bytes()[8] == b'T' {
        let y: i32 = clean.get(0..4)?.parse().ok()?;
        let m: u32 = clean.get(4..6)?.parse().ok()?;
        let d: u32 = clean.get(6..8)?.parse().ok()?;
        let hh: u32 = clean.get(9..11)?.parse().ok()?;
        let mm: u32 = clean.get(11..13)?.parse().ok()?;
        let ss: u32 = clean.get(13..15)?.parse().ok()?;
        let dt = NaiveDate::from_ymd_opt(y, m, d)?.and_hms_opt(hh, mm, ss)?;
        return Some(if utc {
            dt.and_utc().timestamp()
        } else {
            local_naive_to_utc_ts(dt)
        });
    }
    None
}

fn is_weekdays_only(by_day: &[ByDay]) -> bool {
    if by_day.len() != 5 || by_day.iter().any(|b| b.nth.is_some()) {
        return false;
    }
    let set: HashSet<Weekday> = by_day.iter().map(|b| b.weekday).collect();
    set.contains(&Weekday::Mon)
        && set.contains(&Weekday::Tue)
        && set.contains(&Weekday::Wed)
        && set.contains(&Weekday::Thu)
        && set.contains(&Weekday::Fri)
}

fn weekday_zh(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

/// 预设的常用重复选项（用于 UI 下拉选择）。
pub const RECURRENCE_PRESETS: &[(&str, &str)] = &[
    ("", "不重复"),
    ("FREQ=DAILY", "每天"),
    (
        "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR",
        "每个工作日（周一至周五）",
    ),
    ("FREQ=WEEKLY", "每周"),
    ("FREQ=WEEKLY;INTERVAL=2", "每两周"),
    ("FREQ=MONTHLY", "每月"),
    ("FREQ=YEARLY", "每年"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_weekly_with_byday_and_exdate() {
        // 2026-12-14 是周一
        let start = local_naive_to_utc_ts(
            NaiveDate::from_ymd_opt(2026, 12, 14)
                .unwrap()
                .and_hms_opt(10, 0, 0)
                .unwrap(),
        );
        let end = start + 3600;
        let wed = local_naive_to_utc_ts(
            NaiveDate::from_ymd_opt(2026, 12, 16)
                .unwrap()
                .and_hms_opt(10, 0, 0)
                .unwrap(),
        );
        let range_start = start - 86_400;
        let range_end = start + 14 * 86_400;

        let occs = expand_event_occurrences(
            start,
            end,
            false,
            Some("FREQ=WEEKLY;BYDAY=MO,WE,FR;COUNT=5"),
            &[wed],
            range_start,
            range_end,
        );
        // 5 次分别是 12-14(一), 12-16(三,排除), 12-18(五), 12-21(一), 12-23(三) => 剩 4 次
        assert_eq!(occs.len(), 4);
        assert!(occs.iter().all(|(s, _)| *s != wed));
    }

    #[test]
    fn expands_monthly_nth_weekday_and_describes_in_chinese() {
        let rule = RecurrenceRule::parse("FREQ=MONTHLY;BYDAY=2FR;COUNT=3").unwrap();
        assert_eq!(rule.describe_zh(), "每月第 2 个周五重复，共 3 次");

        let start = local_naive_to_utc_ts(
            NaiveDate::from_ymd_opt(2026, 1, 9)
                .unwrap()
                .and_hms_opt(14, 0, 0)
                .unwrap(),
        );
        let range_end = start + 120 * 86_400;
        let occs = expand_event_occurrences(
            start,
            start + 3600,
            false,
            Some("FREQ=MONTHLY;BYDAY=2FR;COUNT=3"),
            &[],
            start - 3600,
            range_end,
        );
        assert_eq!(occs.len(), 3);
    }

    #[test]
    fn describes_weekdays_preset_cleanly() {
        let rule = RecurrenceRule::parse("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR").unwrap();
        assert_eq!(rule.describe_zh(), "每个工作日（周一至周五）重复");
    }
}
