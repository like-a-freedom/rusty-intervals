# HTTP Reliability

This document covers the mechanisms that keep the HTTP MCP server resilient under load, retries, and transient upstream failures.

## Rate limiting

### Per-athlete isolation

`/mcp` requests must authenticate before reaching the governor. Successful requests share a bucket with other JWTs for the same `athlete_id`; missing or rejected JWTs do not reach the bucket. `/auth` and `/ui` use separate buckets keyed by the direct TCP peer IP, so clients behind the same proxy may share those quotas.

### Configuration

| Env var | Default | Description |
|---------|---------|-------------|
| `MCP_RATE_LIMIT_PER_SECOND` | 5 | Requests per second replenished per athlete at `/mcp` |
| `MCP_RATE_LIMIT_BURST` | 30 | Burst capacity per athlete |

Invalid values (zero, negative, non-numeric) log a warning and use defaults. `/mcp` translates `MCP_RATE_LIMIT_PER_SECOND` into a nanosecond replenishment period (`1_000_000_000 / rate`) so it matches true requests per second and includes `retry-after` headers on `429` rejections. `/auth` refills one request every second (burst 3); `/ui` refills one every two seconds (burst 5).

### Outbound upstream pacing and `429` recovery

All requests sharing an `IntervalsTransport` (one transport per `(base_url, athlete_id)` pair) pass through an [`UpstreamRateLimiter`](../crates/intervals_icu_client/src/upstream_limiter.rs):
- Caps concurrent in-flight upstream requests per athlete at `3` and staggers dispatches by `125 ms` (~8 req/s) so multi-tool agent bursts and period detail loops queue orderly instead of flooding Intervals.icu.
- On `HTTP 429`, parses `Retry-After` (seconds or RFC 2822 HTTP-date) or falls back to exponential backoff (`400 ms`, `800 ms`, `1600 ms`, capped at `5 s`), advances a shared per-transport `cooldown_until` deadline so concurrent callers pause together, releases the concurrency permit while sleeping, and retries cloneable `GET`/`HEAD` requests up to 3 times. Mutating requests (`POST`/`PUT`/`PATCH`/`DELETE`) never auto-retry on `429`.
- `fetch_period_data` short-circuits remaining per-activity detail fetches if `429` still persists after client retries and appends an explicit partial-coverage warning. See [ADR-0018](adr/0018-upstream-pacing-and-rate-limiting.md).

### Metrics

The `/mcp` governor emits `intervals_icu_mcp_rate_limited_total{scope="mcp"}` for its own rejections. `/auth` and `/ui` rejections appear in the general HTTP request counter with status `429`, not in the dedicated rate-limit counter.

## TCP keepalive

Configured via `socket2::TcpKeepalive` on the listening socket:

- Time before the first probe: `IDLE_TIMEOUT_SECONDS` (default 60 s, clamped to at least 1 s)
- Interval: 10 s
- Retries: OS default

Detects dead peers before the next request arrives, preventing silent stalls.

## Request timeout

The tower-http `TimeoutLayer` returns `408 Request Timeout` if `/auth` or `/mcp` does not produce a response within `REQUEST_TIMEOUT_SECONDS` (default 30 s). It does not time out an already-started response stream. There is no separate request inactivity timeout; `IDLE_TIMEOUT_SECONDS` controls TCP keepalive, not when to close a healthy idle connection.

## Body size limiting

`MAX_HTTP_BODY_SIZE` (default 4 MiB) configures both Axum's `DefaultBodyLimit` on the `/mcp` router and rmcp's `StreamableHttpServerConfig::with_max_request_body_bytes(...)`, returning `413 Payload Too Large` when exceeded. `/auth` and UI forms use Axum's default extractor limits.

## Graceful shutdown

SIGTERM / Ctrl-C trigger `axum::serve` graceful shutdown and cancel rmcp's `StreamableHttpServerConfig` cancellation token so active SSE streams and sessions close cleanly instead of hanging until timeout: the socket stops accepting new connections, in-flight requests drain to completion, and the exit is logged with `drain_ms`. There is no readiness flip — `/health` returns plain `ok` while the process is alive.

## Request correlation

The outermost HTTP middleware (`request_id_middleware`, layered outside `apply_public_base_path`) adopts a trimmed inbound `X-Request-ID` of up to 128 ASCII letters, digits, dashes, underscores, or dots. Otherwise it generates a random 32-character hex ID. It echoes the ID in the response and passes it to handlers for correlation in access, auth, and tool logs, including out-of-prefix 404s and trailing-slash prefix redirects under `MCP_PUBLIC_BASE_PATH`.

Access logs resolve the full public `path` (preserving any `MCP_PUBLIC_BASE_PATH` prefix via Axum's `OriginalUri`) and include `method`, `path`, `status`, `client_ip`, and `latency_ms`, plus a sanitized `user_agent` (printable ASCII, whitespace-collapsed, capped at 160 chars, `"none"` when absent) on `4xx` and `5xx` responses: `warn` for 5xx, `info` for 4xx, `debug` otherwise. Paths ending in `/health` or `/metrics` skip the access log but are still measured when they reach the metrics middleware.

## Log-level policy

`warn` means an operator (or athlete) should look; `info` marks business events worth keeping forever; anything routine or per-request is `debug`/`trace`. In practice:
- `info`: auth issuance and 4xx access logs (with `user_agent`), single tool-call audit line per invocation (`outcome`, `response_bytes`), session open/close with `client_name`, startup/shutdown, config summary, cache refreshes that succeed.
- `warn`: 5xx responses (with `user_agent`), JWT refusals, upstream intervals.icu failures (`transport`, `5xx`, `429`, `auth`, `circuit_open`), tool errors and slow calls (`> 10 s`), response serialization failures, rate-limit rejections, invalid config values falling back to defaults, mutex poisoning, panics.
- `debug`: routine per-request lines (access log on success, authenticated request, router start/completion, intermediate retried upstream `429` backoffs), expected dynamic OpenAPI `multipart/form-data` operation skips, upstream 4xx/not-found, optional-data gaps (missing histograms), internal fallbacks and retries, engine fetch detail.

## Real client IP behind proxies

For logging, the server trusts forwarding headers only from a loopback, private/unique-local, or link-local TCP peer. It uses the rightmost parseable `X-Forwarded-For` address, then `X-Real-IP`, then the socket peer. There is no configurable trusted-proxy allowlist and no traversal of a proxy chain. If the nearest proxy sees another proxy, its address may be what gets logged. These headers do not affect the rate-limit keys.

Restrict direct access to the backend from networks treated as trusted. At the last trusted proxy, set `X-Forwarded-For` from a verified client address (for a single nginx edge proxy, `proxy_set_header X-Forwarded-For $remote_addr;`) rather than passing client-supplied headers unchanged. Depending on the platform and network mode, Docker port publishing may show a bridge or relay address instead of the original client.

`MCP_ALLOWED_HOSTS` configures rmcp's `Host` check at `/mcp`, not trusted peers or access to `/ui`. Set it to the comma-separated hostnames the proxy sends to rmcp; the default allows loopback hosts. `MCP_ALLOWED_ORIGINS` configures rmcp's `Origin` allowlist for browser-based MCP clients; when unset, rmcp enforces DNS-rebinding origin validation (rejecting cross-origin browser requests with `403 Forbidden` while permitting non-browser clients without an `Origin` header). With `MCP_PUBLIC_BASE_PATH`, pass the full request path through and use the prefix for health and metrics checks too.

## 429 recovery strategy for clients

When a client (e.g., Hermes) receives a 429:

1. **Back off** — do not retry immediately; respect `Retry-After` if present.
2. **Reconnect with jitter** — randomize reconnection delay to avoid thundering-herd.
3. **Use per-athlete limits** — each athlete has its own bucket; a single slow client cannot block others.

## Observability checklist

| Metric | What to watch |
|--------|---------------|
| `intervals_icu_mcp_rate_limited_total{scope="mcp"}` | `/mcp` governor rejections |
| `intervals_icu_mcp_http_requests_total{status="429"}` | HTTP 429s by route and method, including `/auth` and `/ui` |
| `intervals_icu_mcp_active_requests` | Requests still waiting for a response, not open SSE streams |
| `intervals_icu_mcp_token_verifications_total{status=~"invalid\|expired\|revoked\|registry_error"}` | Separate rejected credentials from token registry errors |
| `intervals_icu_mcp_operation_journal_unknown_operations`, `intervals_icu_mcp_operation_journal_oldest_unknown_age_seconds` | Unresolved writes that need upstream investigation, not automatic retries |
