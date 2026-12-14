# Upstream Pacing, 429 Cooldown/Retry, and Inbound Rate Limiting

Status: Implemented.

Decision: [ADR-0018](../../adr/0018-upstream-pacing-and-rate-limiting.md).

## Problem

Live production telemetry on `v5.1.1` showed two compounding rate-limit gaps when `zeroclaw 0.9.1` issued a 7-tool parallel batch:

1. `IntervalsTransport` had no outbound concurrency limit, pacing, or `429` backoff/retry, causing 22 consecutive upstream `HTTP 429` failures in ~1 second (plus `method=unknown`, `error_kind="4xx"`, and `assess_recovery` wrapping `429` as `status 500`).
2. `tower_governor::GovernorConfigBuilder::per_second(5)` replenished 1 token every 5 seconds (`0.2 req/s`) rather than 5 tokens/sec, causing normal MCP bursts (`burst=15`) to hit inbound `429` rejections.

## Contract

### 1. `intervals_icu_client`: `UpstreamRateLimiter` and Safe `429` Retry

- Add `UpstreamRateLimitConfig` and `UpstreamRateLimiter` in `crates/intervals_icu_client/src/upstream_limiter.rs`, owned by `IntervalsTransport` (so every `ReqwestIntervalsClient` and `DynamicClientAdapter` call sharing `(base_url, athlete_id)` shares one queue/pacer):
  - Default `max_concurrent = 3` (semaphore-bounded active wire requests).
  - Default `min_interval = 125 ms` (~8 req/s dispatch cadence).
  - Default `max_retries_on_429 = 3`, `base_retry_delay = 400 ms`, `max_retry_wait = 5 s`.
  - Expose `UpstreamRateLimitConfig::disabled()` and `IntervalsTransport::with_rate_limit(config)` / `ReqwestIntervalsClient::with_rate_limit(...)` for deterministic testing and embedders.
- On `HTTP 429` in `ReqwestIntervalsClient::execute_raw`:
  - Parse `Retry-After` (seconds or RFC 2822 HTTP-date), or use exponential backoff `base_retry_delay * 2^attempt`, clamped to `[10 ms, max_retry_wait]`.
  - Update the shared `cooldown_until` on the transport's `UpstreamRateLimiter` so all concurrent callers pause until the cooldown expires.
  - Release the concurrency permit before sleeping and retry only when the request is `GET` or `HEAD`, `attempt < max_retries_on_429`, and `try_clone()` succeeded prior to `.send()`. Log intermediate retried attempts at `DEBUG`.
- Propagate the actual HTTP `method` into `error_from_response` via an internal `execute_raw_with_method` helper so `method=unknown` no longer appears in upstream failure logs.
- Classify `status == 429` as `"rate_limited"` in `ReqwestIntervalsClient::upstream_error_type` (both `intervals_icu_client_upstream_errors_total{error_type="rate_limited"}` and `error_kind="rate_limited"`).

### 2. `intervals_icu_mcp`: Inbound Rate-Limit Fix, Period Fan-Out Short-Circuit, and `429` Preservation

- Fix `/mcp` governor configuration in `http_server.rs` so `MCP_RATE_LIMIT_PER_SECOND` configures true requests per second via `.per_nanosecond((1_000_000_000 / rate.max(1)).max(1))`, and update the default `MCP_RATE_LIMIT_BURST` from `15` to `30` (keeping `5` req/s default).
- In `engines/analysis_fetch/fetch.rs` (`fetch_period_data_with_context`), if `client.get_activity_details(&activity.id).await` returns `Err(e)` where `e.is_rate_limited()`, break out of the remaining loop immediately, count the skipped remaining activities in `failed_detail_count`, and include `(upstream rate limiting)` in `fetch_warnings`.
- Add `FetchError::RateLimited(String)` and `FetchError::from_intervals(context, err)` in `engines/fetch_error.rs`, use them in `fetch_recovery_data` (and `fetch_single_workout_data_with_detail` / `fetch_period_data_with_context` where relevant), and map `FetchError::RateLimited` to `IntervalsError::from_status(429, ...)` in `RecoveryAssessmentEngine::build_report` instead of `ApiError::new(500, ...)`.

## Verification

- `intervals_icu_client` tests (`upstream_limiter.rs` unit tests + `http_client.rs` / `http_client_contract.rs` wiremock tests):
  - Concurrency cap (`max_concurrent`), dispatch pacing, shared `cooldown_until`, `Retry-After` parsing (seconds + HTTP-date + cap).
  - `GET` retries on `429` and succeeds; concurrent `GET`s pause for shared `cooldown_until`; `POST` on `429` does NOT retry; exhausted `429` records `error_type="rate_limited"` and real `method`.
- `intervals_icu_mcp` tests:
  - `parse_rate_limit_values` defaults (`5`, `30`) and `replenishment_interval_ns` conversion (`5 req/s -> 200ms`).
  - HTTP integration check verifying `/mcp` allows > 15 burst requests at `5 req/s` without rejecting a normal agent batch, and emits `retry-after` when burst is exceeded.
  - `fetch_period_data` short-circuits activity-detail fetching after `429`.
  - `RecoveryAssessmentEngine::build_report` preserves `is_rate_limited()` (`status 429`) instead of `500`.
