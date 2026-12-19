//! 按来源 IP 的失败限流：窗口内失败次数达到上限后，该来源的请求一律拒绝，直到最早的失败滑出窗口。
//!
//! 配对码错误和令牌错误各用一个 [`FailureLimiter`]。IPv6 按 /64 前缀计数（一台机器通常拿到整个 /64，
//! 按单个地址计数等于不设防）；IPv4 映射的 IPv6 地址按 IPv4 计。

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 默认：每个来源每分钟最多失败 5 次。
pub const DEFAULT_MAX_FAILURES: usize = 5;
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(60);

/// 记录的来源超过这个数时，顺手清理已过窗口的记录，避免被大量来源撑大内存。
const PRUNE_THRESHOLD: usize = 4096;

/// 失败计数器。
#[derive(Debug)]
pub struct FailureLimiter {
    max_failures: usize,
    window: Duration,
    failures: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl Default for FailureLimiter {
    fn default() -> FailureLimiter {
        FailureLimiter::new(DEFAULT_MAX_FAILURES, DEFAULT_WINDOW)
    }
}

impl FailureLimiter {
    pub fn new(max_failures: usize, window: Duration) -> FailureLimiter {
        FailureLimiter {
            max_failures: max_failures.max(1),
            window,
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// 该来源是否已被限流；是则返回还要等多久。
    pub fn check(&self, ip: IpAddr) -> Option<Duration> {
        self.check_at(ip, Instant::now())
    }

    /// 记一次失败。
    pub fn record_failure(&self, ip: IpAddr) {
        self.record_failure_at(ip, Instant::now());
    }

    /// 清理所有已过窗口的记录（后台定期调用）。
    pub fn prune(&self) {
        let now = Instant::now();
        let mut failures = self.lock();
        failures.retain(|_, times| {
            expire(times, now, self.window);
            !times.is_empty()
        });
    }

    fn check_at(&self, ip: IpAddr, now: Instant) -> Option<Duration> {
        let key = bucket(ip);
        let mut failures = self.lock();
        let times = failures.get_mut(&key)?;
        expire(times, now, self.window);
        if times.len() < self.max_failures {
            if times.is_empty() {
                failures.remove(&key);
            }
            return None;
        }
        let oldest = *times.front()?;
        Some(
            (oldest + self.window)
                .saturating_duration_since(now)
                .max(Duration::from_secs(1)),
        )
    }

    fn record_failure_at(&self, ip: IpAddr, now: Instant) {
        let mut failures = self.lock();
        if failures.len() >= PRUNE_THRESHOLD {
            failures.retain(|_, times| {
                expire(times, now, self.window);
                !times.is_empty()
            });
        }
        let times = failures.entry(bucket(ip)).or_default();
        expire(times, now, self.window);
        times.push_back(now);
        // 只需保留够判断是否超限的条数。
        while times.len() > self.max_failures {
            times.pop_front();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, VecDeque<Instant>>> {
        self.failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn expire(times: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while times
        .front()
        .is_some_and(|t| now.saturating_duration_since(*t) >= window)
    {
        times.pop_front();
    }
}

/// 计数用的来源：IPv4 原样，IPv6 取 /64 前缀。
fn bucket(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let mut segments = v6.segments();
            segments[4..].fill(0);
            IpAddr::from(segments)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn blocks_after_max_failures_until_window_passes() {
        let limiter = FailureLimiter::new(3, Duration::from_secs(60));
        let start = Instant::now();
        let a = ip("203.0.113.7");
        for i in 0..3 {
            assert_eq!(limiter.check_at(a, start), None, "第 {i} 次前不应限流");
            limiter.record_failure_at(a, start + Duration::from_secs(i));
        }
        let wait = limiter
            .check_at(a, start + Duration::from_secs(10))
            .unwrap();
        assert_eq!(wait, Duration::from_secs(50));
        // 其他来源不受影响。
        assert_eq!(limiter.check_at(ip("203.0.113.8"), start), None);
        // 最早的一次失败滑出窗口后放行。
        assert_eq!(limiter.check_at(a, start + Duration::from_secs(60)), None);
    }

    #[test]
    fn ipv6_counts_per_64_prefix_and_mapped_ipv4_as_ipv4() {
        let limiter = FailureLimiter::new(2, Duration::from_secs(60));
        let now = Instant::now();
        limiter.record_failure_at(ip("2001:db8:1:2::1"), now);
        limiter.record_failure_at(ip("2001:db8:1:2:ffff::9"), now);
        assert!(limiter.check_at(ip("2001:db8:1:2::abcd"), now).is_some());
        assert_eq!(limiter.check_at(ip("2001:db8:1:3::1"), now), None);

        limiter.record_failure_at(ip("::ffff:198.51.100.1"), now);
        limiter.record_failure_at(ip("198.51.100.1"), now);
        assert!(limiter.check_at(ip("198.51.100.1"), now).is_some());
    }

    #[test]
    fn prune_drops_expired_sources() {
        let limiter = FailureLimiter::new(2, Duration::from_millis(1));
        limiter.record_failure(ip("192.0.2.1"));
        std::thread::sleep(Duration::from_millis(5));
        limiter.prune();
        assert!(limiter.lock().is_empty());
    }
}
