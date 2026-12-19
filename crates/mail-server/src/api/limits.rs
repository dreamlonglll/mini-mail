//! 已鉴权接口的并发上限：变更流长轮询、发信、下载原文。
//!
//! 这几类请求要么在服务器上挂很久（长轮询最多 60 秒，发信要等 SMTP），要么占大块内存（发信请求体
//! 最大 64 MiB，原文整封读进内存）。持有效令牌的设备（令牌泄露、客户端出 bug）不加限制地并发，
//! 就能耗尽服务器的连接和内存。每类接口各有「每台设备」和「全服务器」两道上限，
//! [`ConcurrencyLimit::try_acquire`] 不等待地占名额：占不到直接回 429 + `Retry-After`，不排队
//! （排着队的请求照样占着连接和内存）。名额随 [`ConcurrencyPermit`] 丢弃而归还。
//!
//! 客户端正常的用法：每台设备同时只挂 1 个长轮询（切换网络时旧连接可能还没断开，留些余量），
//! 正文一封一封下载，邮件一封一封发；全服务器按 5～10 台设备留足余量。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::{ApiError, ServiceOptions};

/// 被并发上限拒绝时，建议客户端等多久再试。
pub const BUSY_RETRY_AFTER: Duration = Duration::from_secs(5);

/// 一类接口同时进行的请求数上限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConcurrencyCaps {
    /// 每台设备。
    pub per_device: usize,
    /// 全服务器。
    pub total: usize,
}

impl ConcurrencyCaps {
    /// 变更流长轮询。
    pub const LONG_POLL: ConcurrencyCaps = ConcurrencyCaps {
        per_device: 4,
        total: 64,
    };
    /// 发信：请求体读进内存后还要解析、投递、记「已发送」，同时进行的份数要压低。
    pub const SEND: ConcurrencyCaps = ConcurrencyCaps {
        per_device: 2,
        total: 4,
    };
    /// 下载原文：整封读进内存，可能再压缩一份。
    pub const RAW_DOWNLOAD: ConcurrencyCaps = ConcurrencyCaps {
        per_device: 4,
        total: 16,
    };
}

#[derive(Debug, Default)]
struct Usage {
    total: usize,
    per_device: HashMap<String, usize>,
}

#[derive(Debug)]
struct Shared {
    /// 接口的中文名，用在错误提示和日志里。
    what: &'static str,
    caps: ConcurrencyCaps,
    usage: Mutex<Usage>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Usage> {
        self.usage.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 一类接口的并发上限。
#[derive(Debug)]
pub struct ConcurrencyLimit {
    shared: Arc<Shared>,
}

impl ConcurrencyLimit {
    /// `what` 是接口的中文名（如「发信」）。上限至少为 1。
    pub fn new(what: &'static str, caps: ConcurrencyCaps) -> ConcurrencyLimit {
        ConcurrencyLimit {
            shared: Arc::new(Shared {
                what,
                caps: ConcurrencyCaps {
                    per_device: caps.per_device.max(1),
                    total: caps.total.max(1),
                },
                usage: Mutex::new(Usage::default()),
            }),
        }
    }

    /// 不等待地为设备 `device_id` 占一个名额。这台设备或全服务器已达上限时返回 429（带 `Retry-After`）。
    pub fn try_acquire(&self, device_id: &str) -> Result<ConcurrencyPermit, ApiError> {
        let shared = &self.shared;
        let mut usage = shared.lock();
        let mine = usage.per_device.get(device_id).copied().unwrap_or(0);
        if mine >= shared.caps.per_device {
            drop(usage);
            log::info!(
                "设备 {device_id} 同时进行的{}请求已达上限（{} 个），回复 429",
                shared.what,
                shared.caps.per_device
            );
            return Err(ApiError::busy(
                format!("这台设备同时进行的{}请求太多", shared.what),
                BUSY_RETRY_AFTER,
            ));
        }
        if usage.total >= shared.caps.total {
            drop(usage);
            log::warn!(
                "全服务器同时进行的{}请求已达上限（{} 个），拒绝设备 {device_id} 的请求",
                shared.what,
                shared.caps.total
            );
            return Err(ApiError::busy(
                format!("服务器同时处理的{}请求太多", shared.what),
                BUSY_RETRY_AFTER,
            ));
        }
        usage.total += 1;
        *usage.per_device.entry(device_id.to_owned()).or_default() += 1;
        Ok(ConcurrencyPermit {
            shared: Arc::clone(shared),
            device_id: device_id.to_owned(),
        })
    }

    /// 全服务器正在进行的请求数。
    pub fn in_use(&self) -> usize {
        self.shared.lock().total
    }

    /// 设备 `device_id` 正在进行的请求数。
    pub fn in_use_by(&self, device_id: &str) -> usize {
        self.shared
            .lock()
            .per_device
            .get(device_id)
            .copied()
            .unwrap_or(0)
    }

    #[cfg(test)]
    fn tracked_devices(&self) -> usize {
        self.shared.lock().per_device.len()
    }
}

/// 占着的一个名额，丢弃时归还。
#[must_use = "名额在丢弃时归还，要一直持有到请求处理完"]
#[derive(Debug)]
pub struct ConcurrencyPermit {
    shared: Arc<Shared>,
    device_id: String,
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        let mut usage = self.shared.lock();
        usage.total = usage.total.saturating_sub(1);
        let remaining = match usage.per_device.get_mut(&self.device_id) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count
            }
            None => return,
        };
        if remaining == 0 {
            usage.per_device.remove(&self.device_id);
        }
    }
}

/// 各类接口的并发上限，见模块说明。
#[derive(Debug)]
pub struct Limits {
    /// `GET /v1/changes`（长轮询）。
    pub long_poll: ConcurrencyLimit,
    /// `POST /v1/send`：在读请求体之前占名额，名额跟着发信任务走，客户端断开后做完才归还。
    pub send: ConcurrencyLimit,
    /// `POST /v1/messages/raw`。
    pub raw_download: ConcurrencyLimit,
}

impl Limits {
    pub fn new(options: &ServiceOptions) -> Limits {
        Limits {
            long_poll: ConcurrencyLimit::new("变更流", options.long_poll_caps),
            send: ConcurrencyLimit::new("发信", options.send_caps),
            raw_download: ConcurrencyLimit::new("下载邮件原文", options.raw_download_caps),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;

    fn caps(per_device: usize, total: usize) -> ConcurrencyCaps {
        ConcurrencyCaps { per_device, total }
    }

    #[test]
    fn per_device_cap_rejects_with_retry_after_and_releases_on_drop() {
        let limit = ConcurrencyLimit::new("测试", caps(2, 10));
        let first = limit.try_acquire("phone").unwrap();
        let second = limit.try_acquire("phone").unwrap();
        let err = limit.try_acquire("phone").unwrap_err();
        assert_eq!(err.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(err.code(), "rate_limited");
        assert!(err.message().contains("这台设备"), "{}", err.message());
        assert!(err.message().contains("5 秒"), "{}", err.message());
        // 别的设备不受影响。
        let laptop = limit.try_acquire("laptop").unwrap();
        assert_eq!(limit.in_use(), 3);
        assert_eq!(limit.in_use_by("phone"), 2);

        drop(first);
        assert_eq!(limit.in_use_by("phone"), 1);
        let again = limit.try_acquire("phone").unwrap();
        drop((second, again, laptop));
        assert_eq!(limit.in_use(), 0);
        assert_eq!(limit.tracked_devices(), 0, "归还后不留空记录");
    }

    #[test]
    fn total_cap_applies_across_devices() {
        let limit = ConcurrencyLimit::new("测试", caps(2, 3));
        let held: Vec<ConcurrencyPermit> = ["a", "b", "c"]
            .iter()
            .map(|device| limit.try_acquire(device).unwrap())
            .collect();
        let err = limit.try_acquire("d").unwrap_err();
        assert_eq!(err.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(err.message().contains("服务器"), "{}", err.message());
        // 设备自己的名额还有，但全服务器满了。
        assert!(limit.try_acquire("a").is_err());
        drop(held);
        assert!(limit.try_acquire("d").is_ok());
    }

    #[test]
    fn caps_are_at_least_one() {
        let limit = ConcurrencyLimit::new("测试", caps(0, 0));
        let only = limit.try_acquire("a").unwrap();
        assert!(limit.try_acquire("a").is_err());
        drop(only);
        assert!(limit.try_acquire("b").is_ok());
    }

    #[test]
    fn permits_are_counted_exactly_across_threads() {
        let limit = Arc::new(ConcurrencyLimit::new("测试", caps(3, 100)));
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let limit = Arc::clone(&limit);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    limit.try_acquire("same-device").ok()
                })
            })
            .collect();
        let granted: Vec<ConcurrencyPermit> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect();
        assert_eq!(granted.len(), 3);
        drop(granted);
        assert_eq!(limit.in_use(), 0);
    }
}
