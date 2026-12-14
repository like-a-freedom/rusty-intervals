//! Per-athlete upstream pacing, concurrency limiting, and `429` cooldown.
//!
//! All [`ReqwestIntervalsClient`](crate::http_client::ReqwestIntervalsClient)
//! instances sharing one [`IntervalsTransport`](crate::http_client::IntervalsTransport)
//! share a single [`UpstreamRateLimiter`] so bursts queue smoothly instead of
//! flooding Intervals.icu and triggering `429` cascades.

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};
use tokio::time::Instant;

/// Default maximum number of concurrent in-flight upstream requests per transport.
pub const DEFAULT_UPSTREAM_MAX_CONCURRENT: usize = 3;
/// Default minimum delay between consecutive request dispatches (~8 req/s).
pub const DEFAULT_UPSTREAM_MIN_INTERVAL_MS: u64 = 125;
/// Default number of automatic `429` retries for safe idempotent reads (`GET`/`HEAD`).
pub const DEFAULT_UPSTREAM_MAX_RETRIES_ON_429: u32 = 3;
/// Default base backoff delay when upstream `429` omits `Retry-After`.
pub const DEFAULT_UPSTREAM_BASE_RETRY_DELAY_MS: u64 = 400;
/// Default upper bound on any single `429` wait or `Retry-After` cooldown.
pub const DEFAULT_UPSTREAM_MAX_RETRY_WAIT_SECS: u64 = 5;

const MIN_RETRY_WAIT: Duration = Duration::from_millis(10);

/// Tuning parameters for per-transport upstream rate shaping and `429` recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpstreamRateLimitConfig {
    /// Whether concurrency bounding and dispatch pacing are active.
    pub enabled: bool,
    /// Maximum concurrent in-flight requests per transport.
    pub max_concurrent: usize,
    /// Minimum spacing between consecutive request dispatches.
    pub min_interval: Duration,
    /// Maximum number of automatic retries on `HTTP 429` for `GET`/`HEAD`.
    pub max_retries_on_429: u32,
    /// Initial backoff delay when `Retry-After` is absent or unparseable.
    pub base_retry_delay: Duration,
    /// Maximum wait duration per retry / cooldown step.
    pub max_retry_wait: Duration,
}

impl Default for UpstreamRateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent: DEFAULT_UPSTREAM_MAX_CONCURRENT,
            min_interval: Duration::from_millis(DEFAULT_UPSTREAM_MIN_INTERVAL_MS),
            max_retries_on_429: DEFAULT_UPSTREAM_MAX_RETRIES_ON_429,
            base_retry_delay: Duration::from_millis(DEFAULT_UPSTREAM_BASE_RETRY_DELAY_MS),
            max_retry_wait: Duration::from_secs(DEFAULT_UPSTREAM_MAX_RETRY_WAIT_SECS),
        }
    }
}

impl UpstreamRateLimitConfig {
    /// Disable pacing, concurrency bounding, and `429` retries (useful for isolated tests).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            max_concurrent: usize::MAX,
            min_interval: Duration::ZERO,
            max_retries_on_429: 0,
            base_retry_delay: Duration::ZERO,
            max_retry_wait: Duration::ZERO,
        }
    }
}

#[derive(Debug, Default)]
struct ScheduleState {
    next_allowed_at: Option<Instant>,
    cooldown_until: Option<Instant>,
}

/// Shared per-transport scheduler enforcing concurrency, pacing, and `429` cooldown.
#[derive(Debug)]
pub struct UpstreamRateLimiter {
    config: UpstreamRateLimitConfig,
    semaphore: Arc<Semaphore>,
    schedule: Mutex<ScheduleState>,
}

/// Active concurrency slot held for the duration of one wire request attempt.
#[derive(Debug)]
pub struct UpstreamPermit<'a> {
    _permit: Option<SemaphorePermit<'a>>,
}

impl UpstreamRateLimiter {
    /// Create a limiter with the provided configuration.
    #[must_use]
    pub fn new(config: UpstreamRateLimitConfig) -> Self {
        let permits = if config.enabled {
            config.max_concurrent.max(1)
        } else {
            1
        };
        Self {
            config,
            semaphore: Arc::new(Semaphore::new(permits)),
            schedule: Mutex::new(ScheduleState::default()),
        }
    }

    /// Return the configured policy.
    #[must_use]
    pub const fn config(&self) -> UpstreamRateLimitConfig {
        self.config
    }

    /// Wait for an available concurrency slot, any active `429` cooldown, and pacing spacing.
    pub async fn acquire(&self) -> UpstreamPermit<'_> {
        if !self.config.enabled {
            return UpstreamPermit { _permit: None };
        }

        let permit = self.semaphore.acquire().await.ok();
        loop {
            let sleep_until = {
                let mut state = self.schedule.lock().await;
                let now = Instant::now();
                let mut target = now;
                if let Some(next) = state.next_allowed_at {
                    target = target.max(next);
                }
                if let Some(cooldown) = state.cooldown_until {
                    target = target.max(cooldown);
                }
                if target <= now {
                    state.next_allowed_at = Some(now + self.config.min_interval);
                    None
                } else {
                    Some(target)
                }
            };

            match sleep_until {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => break,
            }
        }

        UpstreamPermit { _permit: permit }
    }

    /// Whether an `HTTP 429` response on `attempt` (0-indexed) should be retried.
    #[must_use]
    pub fn should_retry_429(&self, method: &reqwest::Method, attempt: u32) -> bool {
        matches!(*method, reqwest::Method::GET | reqwest::Method::HEAD)
            && attempt < self.config.max_retries_on_429
    }

    /// Compute the bounded retry delay and advance the transport-wide cooldown deadline.
    pub async fn record_rate_limit(&self, retry_after: Option<&str>, attempt: u32) -> Duration {
        let delay = self.compute_retry_delay(retry_after, attempt);
        if self.config.enabled && !delay.is_zero() {
            let deadline = Instant::now() + delay;
            let mut state = self.schedule.lock().await;
            state.cooldown_until = Some(
                state
                    .cooldown_until
                    .map_or(deadline, |existing| existing.max(deadline)),
            );
            state.next_allowed_at = Some(
                state
                    .next_allowed_at
                    .map_or(deadline, |existing| existing.max(deadline)),
            );
        }
        delay
    }

    #[must_use]
    pub fn compute_retry_delay(&self, retry_after: Option<&str>, attempt: u32) -> Duration {
        let raw_delay = parse_retry_after_header(retry_after).unwrap_or_else(|| {
            let factor = 1u32.checked_shl(attempt.min(10)).unwrap_or(1024);
            self.config.base_retry_delay.saturating_mul(factor)
        });
        let ceiling = self.config.max_retry_wait;
        let floor = MIN_RETRY_WAIT.min(ceiling);
        raw_delay.clamp(floor, ceiling)
    }
}

/// Parse an HTTP `Retry-After` header value (seconds or RFC 2822 HTTP-date).
#[must_use]
pub fn parse_retry_after_header(value: Option<&str>) -> Option<Duration> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<f64>()
        && seconds.is_finite()
        && seconds >= 0.0
    {
        return Some(Duration::from_secs_f64(seconds));
    }
    if let Ok(target) = chrono::DateTime::parse_from_rfc2822(trimmed) {
        let delta = target.signed_duration_since(chrono::Utc::now());
        if delta <= chrono::Duration::zero() {
            return Some(Duration::ZERO);
        }
        return u64::try_from(delta.num_milliseconds())
            .ok()
            .map(Duration::from_millis);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn parse_retry_after_supports_seconds_and_http_date() {
        assert_eq!(
            parse_retry_after_header(Some("3")),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            parse_retry_after_header(Some(" 1.5 ")),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(parse_retry_after_header(Some("")), None);
        assert_eq!(parse_retry_after_header(Some("invalid")), None);

        let future = (chrono::Utc::now() + chrono::Duration::seconds(3)).to_rfc2822();
        let parsed = parse_retry_after_header(Some(&future)).expect("valid RFC 2822 date");
        assert!(parsed >= Duration::from_secs(1) && parsed <= Duration::from_secs(4));
    }

    #[test]
    fn compute_retry_delay_uses_exponential_backoff_and_caps_at_max_wait() {
        let limiter = UpstreamRateLimiter::new(UpstreamRateLimitConfig {
            enabled: true,
            max_concurrent: 3,
            min_interval: Duration::from_millis(10),
            max_retries_on_429: 3,
            base_retry_delay: Duration::from_millis(200),
            max_retry_wait: Duration::from_millis(500),
        });

        assert_eq!(
            limiter.compute_retry_delay(None, 0),
            Duration::from_millis(200)
        );
        assert_eq!(
            limiter.compute_retry_delay(None, 1),
            Duration::from_millis(400)
        );
        assert_eq!(
            limiter.compute_retry_delay(None, 2),
            Duration::from_millis(500)
        );
        assert_eq!(
            limiter.compute_retry_delay(Some("120"), 0),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn only_safe_idempotent_methods_retry_on_429() {
        let limiter = UpstreamRateLimiter::new(UpstreamRateLimitConfig::default());
        assert!(limiter.should_retry_429(&reqwest::Method::GET, 0));
        assert!(limiter.should_retry_429(&reqwest::Method::HEAD, 2));
        assert!(!limiter.should_retry_429(&reqwest::Method::GET, 3));
        assert!(!limiter.should_retry_429(&reqwest::Method::POST, 0));
        assert!(!limiter.should_retry_429(&reqwest::Method::PUT, 0));
        assert!(!limiter.should_retry_429(&reqwest::Method::DELETE, 0));
    }

    #[tokio::test]
    async fn acquire_enforces_max_concurrent_and_min_interval() {
        let limiter = Arc::new(UpstreamRateLimiter::new(UpstreamRateLimitConfig {
            enabled: true,
            max_concurrent: 2,
            min_interval: Duration::from_millis(30),
            max_retries_on_429: 0,
            base_retry_delay: Duration::ZERO,
            max_retry_wait: Duration::from_secs(1),
        }));

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let start = Instant::now();

        let mut tasks = Vec::new();
        for _ in 0..5 {
            let limiter = limiter.clone();
            let in_flight = in_flight.clone();
            let max_seen = max_seen.clone();
            tasks.push(tokio::spawn(async move {
                let _permit = limiter.acquire().await;
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(15)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        for task in tasks {
            task.await.unwrap();
        }

        assert!(
            max_seen.load(Ordering::SeqCst) <= 2,
            "concurrency exceeded 2: {}",
            max_seen.load(Ordering::SeqCst)
        );
        // 5 paced dispatches at 30ms spacing require >= 4 * 30ms = 120ms total.
        assert!(
            start.elapsed() >= Duration::from_millis(100),
            "expected paced elapsed >= 100ms, got {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn record_rate_limit_pushes_cooldown_for_subsequent_acquires() {
        let limiter = UpstreamRateLimiter::new(UpstreamRateLimitConfig {
            enabled: true,
            max_concurrent: 3,
            min_interval: Duration::from_millis(5),
            max_retries_on_429: 2,
            base_retry_delay: Duration::from_millis(80),
            max_retry_wait: Duration::from_secs(1),
        });

        let delay = limiter.record_rate_limit(None, 0).await;
        assert_eq!(delay, Duration::from_millis(80));

        let started = Instant::now();
        let _permit = limiter.acquire().await;
        assert!(
            started.elapsed() >= Duration::from_millis(65),
            "acquire should wait for shared cooldown, elapsed {:?}",
            started.elapsed()
        );
    }
}
