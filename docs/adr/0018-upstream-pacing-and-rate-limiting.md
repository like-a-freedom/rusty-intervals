# ADR-0018: Per-Athlete Upstream Pacing, 429 Cooldown/Retry, and Inbound Rate-Limit Semantics

Status: Accepted. Date: 2026-12-14.

## Context

Production telemetry on `v5.1.1` showed two compounding rate-limit failure modes when an LLM client (`zeroclaw 0.9.1`) issued a burst of concurrent coaching tool calls (`track_progress`, multiple `analyze_training` windows, `compare_periods`, `assess_recovery`, `manage_profile`):

1. **Unshaped upstream fan-out to Intervals.icu.** `IntervalsTransport` (`intervals_icu_client`) shared a `reqwest::Client` and a 5xx/network `CircuitBreaker` per `(base_url, athlete_id)`, but enforced no concurrency cap, no inter-request pacing, and no `429` backoff or retry. Parallel tool calls and `fetch_period_data` activity-detail loops fired ~18 req/s directly at Intervals.icu, triggering a cascade of 22 consecutive `HTTP 429` responses in ~1 second. In addition, `error_from_response` logged `method="unknown"`, `upstream_error_type` mapped `429` to `"4xx"` instead of `"rate_limited"`, and `RecoveryAssessmentEngine::build_report` wrapped all `FetchError` values (including `429`) in `ApiError::new(500, ...)`.
2. **Inverted inbound governor period.** `tower_governor::GovernorConfigBuilder::per_second(N)` configures a *refill interval of `N` seconds per token* (`1/N req/s`), not `N req/s`. With `MCP_RATE_LIMIT_PER_SECOND=5` and `MCP_RATE_LIMIT_BURST=15`, `/mcp` actually replenished at `0.2 req/s` (1 request every 5 seconds), causing reconnects plus normal tool bursts to exhaust the bucket and fail with `HTTP 429` even before reaching upstream.

## Decision

- **Asymmetric two-layer rate control:**
  - **Outbound (`IntervalsTransport` → Intervals.icu): queue, pace, cool down, and retry safe reads.** Add `UpstreamRateLimiter` (`crates/intervals_icu_client/src/upstream_limiter.rs`) owned by `IntervalsTransport` so all `ReqwestIntervalsClient` instances and `DynamicClientAdapter` calls for the same `(base_url, athlete_id)` share one per-athlete scheduler:
    - Bound concurrent in-flight upstream requests (`max_concurrent = 3` by default) and stagger dispatches (`min_interval = 125 ms`, ~8 req/s) so bursts queue smoothly instead of flooding Intervals.icu.
    - On `HTTP 429`, parse `Retry-After` (integer/float seconds or RFC 2822 HTTP-date) or fall back to bounded exponential backoff (`400 ms`, `800 ms`, `1600 ms`, capped at `5 s`), advance a shared per-transport `cooldown_until` deadline so concurrent queued callers also pause, release the concurrency slot during sleep, and automatically retry cloneable `GET`/`HEAD` requests up to 3 times. Non-idempotent write methods (`POST`, `PUT`, `PATCH`, `DELETE`) never auto-retry on `429`.
    - Pass the real HTTP method into `error_from_response` (removing `method=unknown`) and classify `429` as `error_type="rate_limited"` in metrics and logs.
  - **Inbound (MCP client → `/mcp`): honest req/s protection without unbounded HTTP queueing.** Replace `.per_second(config.mcp_rate_per_second)` on `/mcp` with `.per_nanosecond((1_000_000_000 / rate.max(1)).max(1))` so `MCP_RATE_LIMIT_PER_SECOND` means genuine requests per second (`5 req/s` by default), and raise the default `MCP_RATE_LIMIT_BURST` from `15` to `30`. Keeping inbound fail-fast (with `Retry-After`) protects the HTTP server from slowloris/timeout exhaustion under `REQUEST_TIMEOUT_SECONDS=30`, while outbound queuing absorbs agent tool bursts safely.
- **Short-circuit and preserve `429` in MCP engines:**
  - In `fetch_period_data_with_context`, if `get_activity_details` still returns `429` after client-side pacing/retries, break out of the remaining detail loop immediately and surface a rate-limit partial-data warning rather than issuing dozens of doomed requests.
  - Add `FetchError::RateLimited` so `RecoveryAssessmentEngine::build_report` preserves `HTTP 429` instead of re-wrapping it as `500`.

See the [specification](../superpowers/specs/2026-12-14-upstream-pacing-and-rate-limit-spec.md).

## Consequences

- Multi-tool agent bursts against one athlete queue orderly inside `IntervalsTransport` (~8 req/s, max 3 concurrent) and recover transparently from transient upstream `429` responses instead of failing mid-batch.
- `MCP_RATE_LIMIT_PER_SECOND=5` and `MCP_RATE_LIMIT_BURST=30` now match their documented `req/s` semantics and tolerate MCP reconnect + multi-tool bursts without spurious inbound `429` rejections.
- Mutating upstream writes stay strictly non-retried on `429`, preserving mutation-journal safety (ADR-0012).
- Because outbound pacing bounds single-request wait caps to `5 s`, prolonged upstream rate limiting still fails cleanly inside the `30 s` HTTP request timeout with structured `rate_limited` (`retryable: true`) output.
