//! Global request pacing and client-side counters.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// One global pacer that spaces request starts by the configured QPS.
///
/// The limiter reserves a slot for every caller while holding a short-lived
/// async mutex, releases the mutex and then sleeps until that slot. Because the
/// sleep happens after the reservation, concurrent callers are serialized
/// without holding a lock across an await point, and the pacing does not
/// degrade when requests overlap.
pub(crate) struct RateLimiter {
    interval: Duration,
    next: Mutex<Instant>,
}

impl RateLimiter {
    /// Build a limiter for `qps` requests per second.
    ///
    /// A non-positive (or non-finite, filtered by the caller) rate disables
    /// pacing. The interval is capped at one hour to keep the duration math
    /// well-defined.
    pub(crate) fn from_qps(qps: f64) -> Self {
        let interval = if qps > 0.0 {
            Duration::from_secs_f64((1.0 / qps).min(3_600.0))
        } else {
            Duration::ZERO
        };
        Self {
            interval,
            next: Mutex::new(Instant::now()),
        }
    }

    /// Reserve the next slot, returning how long the caller had to wait.
    pub(crate) async fn acquire(&self) -> Duration {
        if self.interval.is_zero() {
            return Duration::ZERO;
        }
        let wait = {
            let mut next = self.next.lock().await;
            let now = Instant::now();
            let slot = (*next).max(now);
            *next = slot + self.interval;
            slot.saturating_duration_since(now)
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        wait
    }

    /// The configured minimum interval between request starts.
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }
}

/// A snapshot of the client counters.
///
/// The numbers are process-local and monotonic. `waits`/`waited` describe QPS
/// pacing; `rate_limit_waits`/`rate_limit_waited` describe backoff sleeps
/// triggered by a 429 or a 403 carrying `Retry-After`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GiteeMetrics {
    /// HTTP attempts performed, including retries.
    pub requests: u64,
    /// Retries performed after a transient failure.
    pub retries: u64,
    /// Number of `acquire` calls that had to wait for a QPS slot.
    pub waits: u64,
    /// Total time spent waiting for QPS slots.
    pub waited: Duration,
    /// Number of backoff sleeps caused by rate-limit responses.
    pub rate_limit_waits: u64,
    /// Total time spent in rate-limit backoff.
    pub rate_limit_waited: Duration,
}

/// Interior-mutability counters backing [`GiteeMetrics`].
#[derive(Debug, Default)]
pub(crate) struct Metrics {
    requests: AtomicU64,
    retries: AtomicU64,
    waits: AtomicU64,
    waited_nanos: AtomicU64,
    rate_limit_waits: AtomicU64,
    rate_limit_waited_nanos: AtomicU64,
}

impl Metrics {
    pub(crate) fn record_request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one QPS wait; zero waits are not counted.
    pub(crate) fn record_wait(&self, waited: Duration) {
        if waited.is_zero() {
            return;
        }
        self.waits.fetch_add(1, Ordering::Relaxed);
        self.waited_nanos
            .fetch_add(as_nanos(waited), Ordering::Relaxed);
    }

    /// Record one rate-limit backoff sleep; zero sleeps are not counted.
    pub(crate) fn record_rate_limit_wait(&self, waited: Duration) {
        if waited.is_zero() {
            return;
        }
        self.rate_limit_waits.fetch_add(1, Ordering::Relaxed);
        self.rate_limit_waited_nanos
            .fetch_add(as_nanos(waited), Ordering::Relaxed);
    }

    /// Take a consistent-enough snapshot for reporting and tests.
    pub(crate) fn snapshot(&self) -> GiteeMetrics {
        GiteeMetrics {
            requests: self.requests.load(Ordering::Relaxed),
            retries: self.retries.load(Ordering::Relaxed),
            waits: self.waits.load(Ordering::Relaxed),
            waited: Duration::from_nanos(self.waited_nanos.load(Ordering::Relaxed)),
            rate_limit_waits: self.rate_limit_waits.load(Ordering::Relaxed),
            rate_limit_waited: Duration::from_nanos(
                self.rate_limit_waited_nanos.load(Ordering::Relaxed),
            ),
        }
    }
}

fn as_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_snapshot_reflects_records() {
        let metrics = Metrics::default();
        metrics.record_request();
        metrics.record_retry();
        metrics.record_wait(Duration::from_millis(20));
        metrics.record_wait(Duration::ZERO);
        metrics.record_rate_limit_wait(Duration::from_millis(5));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.requests, 1);
        assert_eq!(snapshot.retries, 1);
        assert_eq!(snapshot.waits, 1);
        assert_eq!(snapshot.waited, Duration::from_millis(20));
        assert_eq!(snapshot.rate_limit_waits, 1);
        assert_eq!(snapshot.rate_limit_waited, Duration::from_millis(5));
    }

    #[tokio::test]
    async fn disabled_limiter_never_waits() {
        let limiter = RateLimiter::from_qps(0.0);
        assert_eq!(limiter.acquire().await, Duration::ZERO);
        assert!(limiter.interval().is_zero());
    }
}
