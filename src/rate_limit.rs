//! Per-address token buckets: a burst of `capacity` requests, then one more every
//! `period`. Up to `queue` requests over the limit wait for their token; past that, 429 `TooManyRequests` with the
//! time until a request would be let in at once as `Retry-After`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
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
    queue: i64,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    rate: Rate,
    buckets: HashMap<IpAddr, Bucket>,
}

#[derive(Debug, Clone, Copy)]
struct Rate {
    capacity: i64,
    /// One token comes back every `period`.
    period: Duration,
}

impl Rate {
    fn new(capacity: u32, period: Duration) -> Self {
        assert!(capacity > 0 && !period.is_zero(), "a rate limit lets requests in");
        Self {
            capacity: capacity.into(),
            period,
        }
    }

    fn per_minute(requests: u32) -> Self {
        Self::new(requests, Duration::from_secs(60) / requests)
    }
}

/// `tokens` below zero counts the requests waiting for theirs.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: i64,
    refilled: Instant,
}

impl RateLimiter {
    pub fn new(capacity: u32, period: Duration, queue: u32) -> Self {
        Self::with_rate(Rate::new(capacity, period), queue)
    }

    fn with_rate(rate: Rate, queue: u32) -> Self {
        Self {
            queue: queue.into(),
            state: Mutex::new(State {
                rate,
                buckets: HashMap::new(),
            }),
        }
    }

    /// The chapter pages: `per_minute` per address, given back one at a time, 100 more waiting.
    pub fn pages(per_minute: u32) -> Self {
        Self::with_rate(Rate::per_minute(per_minute), 100)
    }

    /// Changes the rate of a running limiter; an address keeps no more than the new one gives.
    pub fn set_per_minute(&self, requests: u32) {
        let mut state = self.state();
        let rate = Rate::per_minute(requests);
        state.rate = rate;
        for bucket in state.buckets.values_mut() {
            bucket.tokens = bucket.tokens.min(rate.capacity);
        }
    }

    pub fn admit(&self, address: IpAddr, now: Instant) -> Admission {
        let mut state = self.state();
        let rate = state.rate;
        let bucket = state.buckets.entry(address).or_insert(Bucket {
            tokens: rate.capacity,
            refilled: now,
        });
        rate.refill(bucket, now);
        if bucket.tokens > 0 {
            bucket.tokens -= 1;
            return Admission::Now;
        }
        if bucket.tokens > -self.queue {
            bucket.tokens -= 1;
            return Admission::After(rate.due(bucket, -bucket.tokens, now));
        }
        Admission::Refused(rate.due(bucket, 1 - bucket.tokens, now))
    }

    /// Forgets the addresses whose bucket is full again: they are as new.
    pub fn sweep(&self, now: Instant) {
        let mut state = self.state();
        let rate = state.rate;
        state.buckets.retain(|_, bucket| {
            rate.refill(bucket, now);
            bucket.tokens < rate.capacity
        });
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Rate {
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
        let left: Vec<IpAddr> = limiter.state().buckets.keys().copied().collect();
        assert_eq!(left, [address(2)]);
    }

    #[test]
    fn a_lowered_rate_applies_to_the_addresses_already_counted() {
        let limiter = RateLimiter::new(10, 100 * MS, 0);
        let address = IpAddr::from([10, 0, 0, 1]);
        let now = Instant::now();
        assert!(matches!(limiter.admit(address, now), Admission::Now));
        limiter.set_per_minute(2);
        for _ in 0..2 {
            assert!(matches!(limiter.admit(address, now), Admission::Now));
        }
        assert!(!matches!(limiter.admit(address, now), Admission::Now));
    }
}
