//! A byte-rate limit for model transfers. A download or a seed passes each block it moves through a
//! token bucket that refills at the rate and holds at most one second of burst. A block that
//! overdraws the bucket waits until the debt is paid, so the average rate stays at the limit.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Bytes that refill at a fixed rate, up to one second of burst. A reservation may take the bucket
/// below zero; the caller then waits for the debt to be paid.
#[derive(Debug)]
pub(crate) struct TokenBucket {
    bytes_per_sec: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub(crate) fn new(bytes_per_sec: u64, now: Instant) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        Self {
            bytes_per_sec: rate,
            tokens: rate,
            last: now,
        }
    }

    /// Takes `bytes` at time `now`, and returns how long the caller waits before it may send them.
    pub(crate) fn reserve(&mut self, bytes: u64, now: Instant) -> Duration {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.bytes_per_sec).min(self.bytes_per_sec);
        self.last = now;
        self.tokens -= bytes as f64;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.bytes_per_sec)
        }
    }
}

/// A limit on one direction of a transfer. `Throttle::new(None)` has no limit.
#[derive(Debug)]
pub(crate) struct Throttle {
    bucket: Option<Mutex<TokenBucket>>,
}

impl Throttle {
    pub(crate) fn new(bytes_per_sec: Option<u64>) -> Self {
        Self {
            bucket: bytes_per_sec.map(|rate| Mutex::new(TokenBucket::new(rate, Instant::now()))),
        }
    }

    /// Waits until `bytes` may pass at the limit. Returns at once when there is no limit.
    pub(crate) async fn pass(&self, bytes: usize) {
        let Some(bucket) = &self.bucket else {
            return;
        };
        // The lock is released before the wait, so other blocks are not held up while this one sleeps.
        let wait = bucket
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reserve(bytes as u64, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_bucket_lets_one_second_of_burst_through_without_waiting() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(1000, start);
        assert_eq!(bucket.reserve(1000, start), Duration::ZERO);
    }

    #[test]
    fn the_wait_is_the_shortfall_at_the_rate() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(1000, start);
        bucket.reserve(1000, start);
        assert_eq!(bucket.reserve(500, start), Duration::from_millis(500));
    }

    #[test]
    fn queued_reservations_wait_one_behind_another() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(1000, start);
        assert_eq!(bucket.reserve(1000, start), Duration::ZERO);
        assert_eq!(bucket.reserve(1000, start), Duration::from_secs(1));
        assert_eq!(bucket.reserve(1000, start), Duration::from_secs(2));
    }

    #[test]
    fn time_refills_the_bucket_but_a_long_idle_banks_at_most_one_second() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(1000, start);
        bucket.reserve(1000, start);
        let later = start + Duration::from_secs(10);
        assert_eq!(bucket.reserve(1000, later), Duration::ZERO);
        // Empty again: one more byte costs 1 ms at 1000 bytes a second.
        assert_eq!(bucket.reserve(1, later), Duration::from_millis(1));
    }

    #[tokio::test]
    async fn no_limit_never_waits() {
        let throttle = Throttle::new(None);
        let started = Instant::now();
        throttle.pass(10_000_000).await;
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
