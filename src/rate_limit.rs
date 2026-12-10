//! Per-address token buckets, as the C# server's pages policy: a burst of `capacity` requests, then one more every
//! `period`. Up to `queue` requests over the limit wait for their token; past that, 429 `TooManyRequests` with the
//! time until a request would be let in at once as `Retry-After`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use manax_library::ErrorCode;
use manax_library::logging::LogName;

use crate::address::ClientAddress;
use crate::error::ApiError;
use crate::logging::sanitize;
use crate::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Now,
    /// Queued: let in once this time has passed.
    After(Duration),
    /// Refused: a request would be let in at once after this time.
    Refused(Duration),
}

#[derive(Debug)]
pub struct RateLimiter {
    capacity: i64,
    period: Duration,
    queue: i64,
    buckets: Mutex<HashMap<IpAddr, Bucket>>,
}

/// `tokens` below zero counts the requests waiting for theirs.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: i64,
    refilled: Instant,
}

impl RateLimiter {
    pub fn new(capacity: u32, period: Duration, queue: u32) -> Self {
        assert!(capacity > 0 && !period.is_zero(), "a rate limit lets requests in");
        Self {
            capacity: capacity.into(),
            period,
            queue: queue.into(),
            buckets: Mutex::default(),
        }
    }

    /// The chapter pages: 300 per minute and address, given back one at a time, 100 more waiting.
    pub fn pages() -> Self {
        Self::new(300, Duration::from_millis(200), 100)
    }

    pub fn admit(&self, address: IpAddr, now: Instant) -> Admission {
        let mut buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        let bucket = buckets.entry(address).or_insert(Bucket {
            tokens: self.capacity,
            refilled: now,
        });
        self.refill(bucket, now);
        if bucket.tokens > 0 {
            bucket.tokens -= 1;
            return Admission::Now;
        }
        if bucket.tokens > -self.queue {
            bucket.tokens -= 1;
            return Admission::After(self.due(bucket, -bucket.tokens, now));
        }
        Admission::Refused(self.due(bucket, 1 - bucket.tokens, now))
    }

    /// Forgets the addresses whose bucket is full again: they are as new.
    pub fn sweep(&self, now: Instant) {
        let mut buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        buckets.retain(|_, bucket| {
            self.refill(bucket, now);
            bucket.tokens < self.capacity
        });
    }

    fn refill(&self, bucket: &mut Bucket, now: Instant) {
        let periods = now.saturating_duration_since(bucket.refilled).as_nanos() / self.period.as_nanos();
        let missing = self.capacity - bucket.tokens;
        if periods >= missing as u128 {
            bucket.tokens = self.capacity;
            bucket.refilled = now;
        } else {
            // Below `missing`, which is at most capacity + queue: it fits.
            bucket.tokens += periods as i64;
            bucket.refilled += self.period * periods as u32;
        }
    }

    // When the `tokens`-th token from now comes in.
    fn due(&self, bucket: &Bucket, tokens: i64, now: Instant) -> Duration {
        (bucket.refilled + self.period * tokens as u32).saturating_duration_since(now)
    }
}

/// Taken by the requests for chapter pages, before anything else: waits for its turn or refuses the request.
pub struct PagesPermit;

impl FromRequestParts<AppState> for PagesPermit {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let ClientAddress(address) = ClientAddress::from_request_parts(parts, state).await?;
        match state.pages.admit(address, Instant::now()) {
            Admission::Now => Ok(Self),
            Admission::After(wait) => {
                tokio::time::sleep(wait).await;
                Ok(Self)
            }
            Admission::Refused(wait) => {
                tracing::warn!(
                    "Rate limit reached by {} on {}",
                    LogName::address(address.to_string()),
                    sanitize(parts.uri.path())
                );
                Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyRequests).retry_after(wait))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn address(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, last])
    }

    #[test]
    fn a_burst_then_one_token_per_period() {
        let limiter = RateLimiter::new(3, 200 * MS, 0);
        let start = Instant::now();
        for _ in 0..3 {
            assert_eq!(limiter.admit(address(1), start), Admission::Now);
        }
        assert_eq!(limiter.admit(address(1), start), Admission::Refused(200 * MS));
        assert_eq!(limiter.admit(address(1), start + 150 * MS), Admission::Refused(50 * MS));
        // Another address has its own bucket.
        assert_eq!(limiter.admit(address(2), start), Admission::Now);
        assert_eq!(limiter.admit(address(1), start + 210 * MS), Admission::Now);
        assert_eq!(
            limiter.admit(address(1), start + 210 * MS),
            Admission::Refused(190 * MS)
        );
        // Never more than the capacity, however long the wait.
        let later = start + 3600 * 1000 * MS;
        for _ in 0..3 {
            assert_eq!(limiter.admit(address(1), later), Admission::Now);
        }
        assert!(matches!(limiter.admit(address(1), later), Admission::Refused(_)));
    }

    #[test]
    fn requests_over_the_limit_wait_in_the_queue() {
        let limiter = RateLimiter::new(2, 100 * MS, 2);
        let start = Instant::now();
        assert_eq!(limiter.admit(address(1), start), Admission::Now);
        assert_eq!(limiter.admit(address(1), start), Admission::Now);
        assert_eq!(limiter.admit(address(1), start), Admission::After(100 * MS));
        assert_eq!(limiter.admit(address(1), start + 10 * MS), Admission::After(190 * MS));
        // Let in at once when the two queued ones and itself have their tokens.
        assert_eq!(limiter.admit(address(1), start + 10 * MS), Admission::Refused(290 * MS));
        // The first queued one got its token: a place is free.
        assert_eq!(limiter.admit(address(1), start + 100 * MS), Admission::After(200 * MS));
    }

    #[test]
    fn full_buckets_are_forgotten() {
        let limiter = RateLimiter::new(2, 100 * MS, 0);
        let start = Instant::now();
        limiter.admit(address(1), start);
        limiter.admit(address(2), start);
        limiter.admit(address(2), start);
        limiter.sweep(start + 150 * MS);
        let left: Vec<IpAddr> = limiter.buckets.lock().unwrap().keys().copied().collect();
        assert_eq!(left, [address(2)]);
    }
}
