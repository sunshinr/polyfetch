//! Rate limiting: two-level token buckets.
//!
//! Level 1 — per-task [`TokenBucket`]: one bucket per task, shared by all of
//! the task's workers (every disk-write block acquires its byte count first).
//! Level 2 — [`GlobalLimiter`]: a second bucket shared by **every** task of an
//! [`crate::EngineHandle`]; a block is written only after passing both levels
//! (task bucket × global bucket), so the effective rate is
//! `min(task_limit, global_limit)`.
//!
//! Implementation: **reservation-style token bucket** (no busy-wait, no
//! notify storms). `acquire` runs under a short async mutex: lazily refill the
//! balance (`rate × elapsed`, capped at burst), then deduct `n` immediately —
//! the balance may go **negative**, which encodes outstanding reservations —
//! and return how long the caller must sleep until its reservation is funded.
//! Because refill only ever adds `rate × elapsed`, the aggregate outflow can
//! never exceed `rate` regardless of how many workers contend. The bucket
//! starts **empty** (no free burst), which keeps wall-clock estimates exact:
//! `n` bytes at `rate` B/s take `≈ n / rate` seconds.
//!
//! Time source is [`tokio::time::Instant`], so unit tests can use
//! `#[tokio::test(start_paused = true)]` for deterministic, jitter-free
//! assertions while production runs on the same wall clock.

use std::sync::RwLock;
use std::time::Duration;
use tokio::sync::Mutex;

/// Default burst capacity of a bucket (1 MiB). A single `acquire` is capped at
/// this size; the worker acquires per network block (≈64 KiB), far below it.
pub const DEFAULT_BURST_BYTES: u64 = 1024 * 1024;

struct BucketState {
    /// Token balance in bytes. May be negative: the deficit encodes
    /// reservations already handed out but not yet funded by refill.
    tokens: f64,
    last: tokio::time::Instant,
}

/// Token bucket with a fixed refill rate (`limit_bps` bytes/s) and burst
/// capacity. Clonable handle via `Arc`; one instance is shared by all workers
/// that must collectively respect the limit.
pub struct TokenBucket {
    rate_bps: f64,
    capacity: f64,
    state: Mutex<BucketState>,
}

impl TokenBucket {
    /// A bucket refilling at `limit_bps` bytes/s with the default 1 MiB burst.
    /// Starts **empty**. `limit_bps` must be > 0 (callers normalize 0 to
    /// "no bucket" before constructing).
    pub fn new(limit_bps: u64) -> Self {
        Self::with_burst(limit_bps, DEFAULT_BURST_BYTES)
    }

    /// Same as [`Self::new`] with an explicit burst capacity.
    pub fn with_burst(limit_bps: u64, burst_bytes: u64) -> Self {
        assert!(limit_bps > 0, "rate limit must be positive; use None instead of 0");
        Self {
            rate_bps: limit_bps as f64,
            capacity: burst_bytes.max(1) as f64,
            state: Mutex::new(BucketState {
                tokens: 0.0,
                last: tokio::time::Instant::now(),
            }),
        }
    }

    /// Reserve `n` bytes and wait (asynchronously, never busy-spinning) until
    /// the reservation is funded. `n` is capped at the burst capacity, so
    /// callers must keep single acquisitions ≤ burst (worker blocks are ≪ it).
    pub async fn acquire(&self, n: u64) {
        let n = (n as f64).min(self.capacity) as u64;
        if n == 0 {
            return;
        }
        let wait = {
            let mut st = self.state.lock().await;
            let now = tokio::time::Instant::now();
            let elapsed = now.duration_since(st.last).as_secs_f64();
            st.tokens = (st.tokens + elapsed * self.rate_bps).min(self.capacity);
            st.last = now;
            st.tokens -= n as f64;
            if st.tokens >= 0.0 {
                Duration::ZERO
            } else {
                Duration::from_secs_f64(-st.tokens / self.rate_bps)
            }
        };
        if wait > Duration::ZERO {
            tokio::time::sleep(wait).await;
        }
    }
}

/// The engine-wide second-level limiter. Holds the *current* shared bucket
/// behind a `RwLock` so a runtime config change (new global limit) swaps the
/// bucket that **all** tasks — running and future — acquire through.
pub(crate) struct GlobalLimiter {
    bucket: RwLock<Option<std::sync::Arc<TokenBucket>>>,
}

impl GlobalLimiter {
    pub(crate) fn new(limit_bps: Option<u64>) -> Self {
        Self {
            bucket: RwLock::new(
                limit_bps
                    .filter(|b| *b > 0)
                    .map(|b| std::sync::Arc::new(TokenBucket::new(b))),
            ),
        }
    }

    /// Replace the shared bucket (`None`/`0` = unlimited).
    pub(crate) fn set(&self, limit_bps: Option<u64>) {
        *self.bucket.write().unwrap() = limit_bps
            .filter(|b| *b > 0)
            .map(|b| std::sync::Arc::new(TokenBucket::new(b)));
    }

    /// Snapshot of the current shared bucket, if any.
    pub(crate) fn current(&self) -> Option<std::sync::Arc<TokenBucket>> {
        self.bucket.read().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MIB: u64 = 1024 * 1024;

    #[tokio::test(start_paused = true)]
    async fn acquire_n_bytes_takes_n_over_limit() {
        // 2 MiB at 1 MiB/s → ≈2 s (spec: rate math acquire n ≈ n/limit).
        let bucket = TokenBucket::new(MIB);
        let t0 = tokio::time::Instant::now();
        for _ in 0..8 {
            bucket.acquire(MIB / 4).await;
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(1999) && elapsed <= Duration::from_millis(2100),
            "2 MiB @ 1 MiB/s must take ≈2 s, got {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn first_byte_is_not_free_bucket_starts_empty() {
        // No free burst: even 1 byte waits 1/rate.
        let bucket = TokenBucket::new(1_000_000);
        let t0 = tokio::time::Instant::now();
        bucket.acquire(1).await;
        assert!(t0.elapsed() >= Duration::from_micros(999));
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_workers_share_one_bucket() {
        // 4 workers × 256 KiB at 1 MiB/s → all reservations stack on the same
        // balance; the last one finishes at ≈1 s, proving the aggregate cap.
        let bucket = std::sync::Arc::new(TokenBucket::new(MIB));
        let t0 = tokio::time::Instant::now();
        let mut joins = Vec::new();
        for _ in 0..4 {
            let b = bucket.clone();
            joins.push(tokio::spawn(async move { b.acquire(MIB / 4).await }));
        }
        for j in joins {
            j.await.unwrap();
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(999) && elapsed <= Duration::from_millis(1200),
            "4×256 KiB @ 1 MiB/s must serialize to ≈1 s, got {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn reservations_keep_exact_rate_under_idle_gap() {
        // Back-to-back acquisitions of varying sizes keep the average rate.
        let bucket = TokenBucket::new(MIB);
        let t0 = tokio::time::Instant::now();
        bucket.acquire(MIB / 2).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        bucket.acquire(MIB / 2).await;
        bucket.acquire(MIB / 2).await;
        // 1.5 MiB total @ 1 MiB/s → 1.5 s (the 250 ms idle pause funds part of it).
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(1499) && elapsed <= Duration::from_millis(1700),
            "expected ≈1.5 s, got {elapsed:?}"
        );
    }

    #[test]
    fn global_limiter_normalizes_zero_and_none() {
        let g = GlobalLimiter::new(Some(MIB));
        assert!(g.current().is_some());
        g.set(Some(0));
        assert!(g.current().is_none(), "0 must mean unlimited");
        g.set(Some(1234));
        assert!(g.current().is_some());
        g.set(None);
        assert!(g.current().is_none());
    }
}
