//! 失败限流：统计滑动窗口内的失败次数，达到上限后拒绝，直到最早的失败滑出窗口。
//!
//! - 按来源 IP：[`FailureLimiter`]，配对码错误和令牌错误各用一个。IPv6 按 /64 前缀计数（一台机器
//!   通常拿到整个 /64，按单个地址计数等于不设防）；IPv4 映射的 IPv6 地址按 IPv4 计。
//! - 全局：[`FailureBudget`]，不分来源，配对失败用它兜底（换着 IP 猜也绕不过）。
//!
//! 配对这类「先查库才知道对错」的请求，用 `try_begin` 原子地「检查并预占」一个名额：进行中的请求
//! 也占名额，所以同一来源并发发出再多请求，同时真正去查库的也不会超过上限。查完库再结算：
//! 失败记一次（[`Attempt::fail`]），成功或被别的限流拒绝时退还（[`Attempt::refund`]）；
//! 名额没结算就被丢弃（例如处理途中出了意外）时按失败计，宁可多算不少算。

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// 默认：每个来源每分钟最多失败 5 次。
pub const DEFAULT_MAX_FAILURES: usize = 5;
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(60);

/// 同时记录的来源数上限。满了先清理过期记录；仍然满（大量来源同时在失败）时，新来源直接按超限处理：
/// 宁可多拒几个错误请求，也不让内存被撑大。
const MAX_TRACKED_KEYS: usize = 65_536;
/// 名额全被进行中的请求占着（还没有失败记录）时，建议客户端等这么久再试。
const PENDING_RETRY_AFTER: Duration = Duration::from_secs(1);

/// 一个计数桶：窗口内的失败时间，以及已预占、还没结算的请求数。
#[derive(Debug, Default)]
struct Bucket {
    failures: VecDeque<Instant>,
    pending: usize,
}

impl Bucket {
    fn is_idle(&self) -> bool {
        self.failures.is_empty() && self.pending == 0
    }
}

#[derive(Debug)]
struct Shared<K> {
    max: usize,
    window: Duration,
    buckets: Mutex<HashMap<K, Bucket>>,
}

/// 按任意键分桶的失败计数器，[`FailureLimiter`] 与 [`FailureBudget`] 的共同实现。
#[derive(Debug)]
struct Limiter<K> {
    shared: Arc<Shared<K>>,
}

impl<K: Copy + Eq + Hash> Limiter<K> {
    fn new(max: usize, window: Duration) -> Limiter<K> {
        Limiter {
            shared: Arc::new(Shared {
                max: max.max(1),
                window,
                buckets: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn try_begin_at(&self, key: K, now: Instant) -> Result<Attempt<K>, Duration> {
        let shared = &self.shared;
        let mut buckets = shared.lock();
        if !buckets.contains_key(&key) && !shared.make_room(&mut buckets, now) {
            return Err(shared.window);
        }
        let bucket = buckets.entry(key).or_default();
        expire(&mut bucket.failures, now, shared.window);
        if bucket.failures.len() + bucket.pending >= shared.max {
            return Err(shared.retry_after(bucket, now));
        }
        bucket.pending += 1;
        Ok(Attempt {
            shared: Arc::clone(shared),
            key,
            settled: false,
        })
    }

    fn check_at(&self, key: K, now: Instant) -> Option<Duration> {
        let shared = &self.shared;
        let mut buckets = shared.lock();
        let bucket = buckets.get_mut(&key)?;
        expire(&mut bucket.failures, now, shared.window);
        if bucket.failures.len() + bucket.pending < shared.max {
            if bucket.is_idle() {
                buckets.remove(&key);
            }
            return None;
        }
        Some(shared.retry_after(bucket, now))
    }

    fn record_failure_at(&self, key: K, now: Instant) -> Option<Duration> {
        let shared = &self.shared;
        let mut buckets = shared.lock();
        if !buckets.contains_key(&key) && !shared.make_room(&mut buckets, now) {
            return Some(shared.window);
        }
        let bucket = buckets.entry(key).or_default();
        expire(&mut bucket.failures, now, shared.window);
        // 记这次失败之前就已用满：超限。
        let limited = bucket.failures.len() + bucket.pending >= shared.max;
        push_failure(bucket, now, shared.max);
        limited.then(|| shared.retry_after(bucket, now))
    }

    fn prune_at(&self, now: Instant) {
        let shared = &self.shared;
        let mut buckets = shared.lock();
        shared.prune_locked(&mut buckets, now);
    }

    #[cfg(test)]
    fn tracked_keys(&self) -> usize {
        self.shared.lock().len()
    }
}

impl<K: Copy + Eq + Hash> Shared<K> {
    fn lock(&self) -> MutexGuard<'_, HashMap<K, Bucket>> {
        self.buckets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 为一个新键腾位置：满了先清理过期记录，仍然满返回 `false`。
    fn make_room(&self, buckets: &mut HashMap<K, Bucket>, now: Instant) -> bool {
        if buckets.len() < MAX_TRACKED_KEYS {
            return true;
        }
        self.prune_locked(buckets, now);
        buckets.len() < MAX_TRACKED_KEYS
    }

    fn prune_locked(&self, buckets: &mut HashMap<K, Bucket>, now: Instant) {
        buckets.retain(|_, bucket| {
            expire(&mut bucket.failures, now, self.window);
            !bucket.is_idle()
        });
    }

    /// 被拒绝时建议等多久：失败已满就等最早的失败滑出窗口，否则（名额被进行中的请求占着）稍等片刻。
    fn retry_after(&self, bucket: &Bucket, now: Instant) -> Duration {
        match bucket.failures.front() {
            Some(oldest) if bucket.failures.len() >= self.max => (*oldest + self.window)
                .saturating_duration_since(now)
                .max(Duration::from_secs(1)),
            _ => PENDING_RETRY_AFTER,
        }
    }

    /// 结算一个预占的名额，返回这次失败是否让窗口内的失败数达到了上限。
    fn settle(&self, key: K, failed: bool, now: Instant) -> bool {
        let mut buckets = self.lock();
        let Some(bucket) = buckets.get_mut(&key) else {
            return false;
        };
        bucket.pending = bucket.pending.saturating_sub(1);
        expire(&mut bucket.failures, now, self.window);
        let mut exhausted = false;
        if failed {
            push_failure(bucket, now, self.max);
            exhausted = bucket.failures.len() >= self.max;
        }
        if bucket.is_idle() {
            buckets.remove(&key);
        }
        exhausted
    }
}

/// 记一次失败；只保留够判断是否超限的条数（上限 + 1）。
fn push_failure(bucket: &mut Bucket, now: Instant, max: usize) {
    bucket.failures.push_back(now);
    while bucket.failures.len() > max + 1 {
        bucket.failures.pop_front();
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

/// 一个预占的名额，见模块说明。必须结算：[`Attempt::fail`] 或 [`Attempt::refund`]；
/// 没结算就被丢弃时按失败计。
#[must_use = "预占的名额要用 fail() 或 refund() 结算，直接丢弃按失败计"]
#[derive(Debug)]
pub struct Attempt<K: Copy + Eq + Hash = IpAddr> {
    shared: Arc<Shared<K>>,
    key: K,
    settled: bool,
}

impl<K: Copy + Eq + Hash> Attempt<K> {
    /// 记为一次失败。返回这次失败是否让窗口内的失败数达到了上限（只在刚好达到的那一次返回 `true`）。
    pub fn fail(self) -> bool {
        self.finish(true, Instant::now())
    }

    /// 退还名额：请求成功，或被别的限流拒绝、没有真正去比对。
    pub fn refund(self) {
        self.finish(false, Instant::now());
    }

    fn finish(mut self, failed: bool, now: Instant) -> bool {
        self.settled = true;
        self.shared.settle(self.key, failed, now)
    }
}

impl<K: Copy + Eq + Hash> Drop for Attempt<K> {
    fn drop(&mut self) {
        if !self.settled {
            self.shared.settle(self.key, true, Instant::now());
        }
    }
}

/// 按来源 IP 的失败计数器。
#[derive(Debug)]
pub struct FailureLimiter {
    inner: Limiter<IpAddr>,
}

impl Default for FailureLimiter {
    fn default() -> FailureLimiter {
        FailureLimiter::new(DEFAULT_MAX_FAILURES, DEFAULT_WINDOW)
    }
}

impl FailureLimiter {
    pub fn new(max_failures: usize, window: Duration) -> FailureLimiter {
        FailureLimiter {
            inner: Limiter::new(max_failures, window),
        }
    }

    /// 原子地「检查并预占」一个名额：该来源窗口内的失败数加上进行中的请求数已达上限时拒绝，
    /// 返回建议等待的时间。
    pub fn try_begin(&self, ip: IpAddr) -> Result<Attempt, Duration> {
        self.inner.try_begin_at(bucket(ip), Instant::now())
    }

    /// 该来源现在是否已被限流（只看不占）；是则返回还要等多久。
    pub fn check(&self, ip: IpAddr) -> Option<Duration> {
        self.inner.check_at(bucket(ip), Instant::now())
    }

    /// 直接记一次失败（不经过预占）。记之前窗口内的失败就已用满时返回建议等待的时间，
    /// 调用方据此回 429。
    pub fn record_failure(&self, ip: IpAddr) -> Option<Duration> {
        self.inner.record_failure_at(bucket(ip), Instant::now())
    }

    /// 清理所有已过窗口的记录（后台定期调用）。
    pub fn prune(&self) {
        self.inner.prune_at(Instant::now());
    }
}

/// 不分来源的失败预算：窗口内全部来源合计的失败次数。
#[derive(Debug)]
pub struct FailureBudget {
    inner: Limiter<()>,
}

impl FailureBudget {
    pub fn new(max_failures: usize, window: Duration) -> FailureBudget {
        FailureBudget {
            inner: Limiter::new(max_failures, window),
        }
    }

    /// 原子地「检查并预占」一个名额；预算已用完时返回还要等多久。
    pub fn try_begin(&self) -> Result<Attempt<()>, Duration> {
        self.inner.try_begin_at((), Instant::now())
    }

    /// 预算现在是否已用完（只看不占）；是则返回还要等多久。
    pub fn check(&self) -> Option<Duration> {
        self.inner.check_at((), Instant::now())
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

    fn fail_at(limiter: &Limiter<IpAddr>, key: IpAddr, now: Instant) {
        let attempt = limiter.try_begin_at(key, now).expect("应能预占");
        let _ = attempt.finish(true, now);
    }

    #[test]
    fn blocks_after_max_failures_until_window_passes() {
        let limiter = Limiter::new(3, Duration::from_secs(60));
        let start = Instant::now();
        let a = ip("203.0.113.7");
        for i in 0..3 {
            assert_eq!(limiter.check_at(a, start), None, "第 {i} 次前不应限流");
            fail_at(&limiter, a, start + Duration::from_secs(i));
        }
        let wait = limiter
            .check_at(a, start + Duration::from_secs(10))
            .unwrap();
        assert_eq!(wait, Duration::from_secs(50));
        assert_eq!(
            limiter
                .try_begin_at(a, start + Duration::from_secs(10))
                .unwrap_err(),
            Duration::from_secs(50)
        );
        // 其他来源不受影响。
        assert_eq!(limiter.check_at(ip("203.0.113.8"), start), None);
        // 最早的一次失败滑出窗口后放行。
        assert_eq!(limiter.check_at(a, start + Duration::from_secs(60)), None);
    }

    /// 回归：并发的请求先预占名额，同一来源同时在比对的请求数不超过上限；
    /// 退还的名额可以再用，没结算就丢弃的名额按失败计。
    #[test]
    fn concurrent_attempts_reserve_quota_atomically() {
        let limiter = FailureLimiter::new(5, Duration::from_secs(60));
        let a = ip("203.0.113.7");
        let held: Vec<Attempt> = (0..5).map(|_| limiter.try_begin(a).unwrap()).collect();
        // 名额全被进行中的请求占着：拒绝，建议稍等。
        assert_eq!(limiter.try_begin(a).unwrap_err(), PENDING_RETRY_AFTER);
        assert!(limiter.check(a).is_some());

        let mut held = held.into_iter();
        held.next().unwrap().refund();
        // 退还一个，就能再占一个。
        let again = limiter.try_begin(a).unwrap();
        assert!(limiter.try_begin(a).is_err());
        again.refund();

        // 两个记失败、一个直接丢弃（按失败计），剩下的退还：窗口内 3 次失败。
        assert!(!held.next().unwrap().fail());
        assert!(!held.next().unwrap().fail());
        drop(held.next().unwrap());
        held.next().unwrap().refund();
        let extra: Vec<Attempt> = (0..2).map(|_| limiter.try_begin(a).unwrap()).collect();
        assert!(
            limiter.try_begin(a).is_err(),
            "3 次失败 + 2 个进行中 = 上限"
        );
        let mut extra = extra.into_iter();
        assert!(!extra.next().unwrap().fail());
        // 第 5 次失败刚好用满上限。
        assert!(extra.next().unwrap().fail());
        let wait = limiter.try_begin(a).unwrap_err();
        assert!(wait > Duration::from_secs(50), "{wait:?}");
    }

    /// 多线程同时抢名额：成功预占的总数正好是上限。
    #[test]
    fn reservations_are_atomic_across_threads() {
        let limiter = Arc::new(FailureLimiter::new(5, Duration::from_secs(60)));
        let a = ip("198.51.100.9");
        let barrier = Arc::new(std::sync::Barrier::new(32));
        let handles: Vec<_> = (0..32)
            .map(|_| {
                let limiter = Arc::clone(&limiter);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    limiter.try_begin(a).ok()
                })
            })
            .collect();
        let granted: Vec<Attempt> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect();
        assert_eq!(granted.len(), 5);
        for attempt in granted {
            let _ = attempt.fail();
        }
        assert!(limiter.try_begin(a).is_err());
    }

    #[test]
    fn budget_reports_exhaustion_once() {
        let budget = FailureBudget::new(3, Duration::from_secs(3600));
        assert!(!budget.try_begin().unwrap().fail());
        assert!(!budget.try_begin().unwrap().fail());
        budget.try_begin().unwrap().refund();
        assert!(budget.check().is_none(), "还差一次才用满");
        let last = budget.try_begin().unwrap();
        assert!(budget.check().is_some(), "进行中的请求也占名额");
        assert!(last.fail(), "第 3 次失败用满预算");
        let wait = budget.try_begin().unwrap_err();
        assert!(wait > Duration::from_secs(3500), "{wait:?}");
        assert!(budget.check().is_some());
    }

    #[test]
    fn record_failure_reports_limit_after_max() {
        let limiter = FailureLimiter::new(2, Duration::from_secs(60));
        let a = ip("192.0.2.10");
        assert_eq!(limiter.record_failure(a), None);
        assert_eq!(limiter.record_failure(a), None);
        let wait = limiter.record_failure(a).expect("第 3 次失败应超限");
        assert!(wait > Duration::from_secs(50), "{wait:?}");
        assert!(limiter.record_failure(a).is_some());
        // 只记失败的计数器不影响别的来源。
        assert_eq!(limiter.record_failure(ip("192.0.2.11")), None);
    }

    #[test]
    fn ipv6_counts_per_64_prefix_and_mapped_ipv4_as_ipv4() {
        let limiter = FailureLimiter::new(2, Duration::from_secs(60));
        limiter.record_failure(ip("2001:db8:1:2::1"));
        limiter.record_failure(ip("2001:db8:1:2:ffff::9"));
        assert!(limiter.check(ip("2001:db8:1:2::abcd")).is_some());
        assert!(limiter.try_begin(ip("2001:db8:1:2::abcd")).is_err());
        assert_eq!(limiter.check(ip("2001:db8:1:3::1")), None);

        limiter.record_failure(ip("::ffff:198.51.100.1"));
        limiter.record_failure(ip("198.51.100.1"));
        assert!(limiter.check(ip("198.51.100.1")).is_some());
    }

    #[test]
    fn prune_drops_expired_sources_but_keeps_pending() {
        let limiter = Limiter::new(2, Duration::from_millis(1));
        let now = Instant::now();
        fail_at(&limiter, ip("192.0.2.1"), now);
        let pending = limiter.try_begin_at(ip("192.0.2.2"), now).unwrap();
        limiter.prune_at(now + Duration::from_millis(5));
        assert_eq!(limiter.tracked_keys(), 1, "进行中的预占不能被清掉");
        pending.refund();
        assert_eq!(limiter.tracked_keys(), 0);
    }
}
