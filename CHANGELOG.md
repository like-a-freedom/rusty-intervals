# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

## [5.1.2] - 2026-12-14

### Added
- Add per-athlete outbound upstream pacing, concurrency bounding, and shared `429` cooldown/retry (`UpstreamRateLimitConfig`, `UpstreamRateLimiter`, `IntervalsTransport::with_rate_limit`, ADR-0018) in `intervals_icu_client` (`2.21.0`). Defaults cap in-flight upstream requests per athlete at `3`, pace dispatches at `125 ms` (~8 req/s), honor numeric and RFC 2822 `Retry-After` headers (falling back to `400 ms` / `800 ms` / `1600 ms` backoff capped at `5 s`), release concurrency permits while waiting, and retry cloneable `GET`/`HEAD` requests up to 3 times while never auto-retrying mutating requests (`POST`/`PUT`/`PATCH`/`DELETE`).

### Fixed
- Fix inbound `/mcp` `MCP_RATE_LIMIT_PER_SECOND` semantics by converting requests per second into `tower_governor`'s nanosecond replenishment interval (`1_000_000_000 / rate`) instead of `per_second(rate)` (which meant 1 token every `rate` seconds), raise default `MCP_RATE_LIMIT_BURST` from `15` to `30`, and return `retry-after` headers on `/mcp` `429` rejections.
- Short-circuit remaining per-activity detail fetches in `fetch_period_data` when `429` still persists after client retries and append an explicit partial-coverage warning instead of failing an entire multi-week report after partial details succeed.
- Preserve upstream `429` (`FetchError::RateLimited`) and `Validation` errors in `RecoveryAssessmentEngine::build_report` instead of collapsing them into `500`, log the actual HTTP `method` (`GET`, `POST`, etc.) instead of `unknown`, and classify upstream `429` metrics/logs as `error_kind="rate_limited"` instead of `"4xx"`.

### Other
- No new dependencies, breaking MCP tool-surface changes, or wire-format changes. `rmcp` remains `3.13.0`, MSRV remains `1.99`, and `intervals_icu_client` is now `2.21.0`.

## [5.1.1] - 2026-12-14

### Fixed
- Attach an `Intervals.icu Recorded Laps (Reference)` table alongside local stream detection in single-workout `analyze_training` interval views when local detection is non-structured or the activity is a trainer/virtual workout (`trainer: true`, `VirtualRun`, `VirtualRide`, or `Treadmill`), so treadmill and device-recorded intervals remain visible.
- Normalize running and walking `average_cadence` from single-leg cycles/min (`<= 120`) to total steps per minute (`spm`) and format cycling cadence in `rpm`; render percentage `icu_intensity` values (`> 2.5`) as decimal + percentage (e.g., `0.81 (80.9%)`); hide cycling `Power-Duration Anchors` (`eFTP`/`W'`/`pMax`) on non-power running, walking, and swimming workouts.

### Changed
- Reuse the single shared `IntentRouter` across HTTP `tools/call` invocations via per-request `IntervalsClient` dispatch (`route_with_client_and_context`) instead of rebuilding all ten intent handlers on every call, and demote duplicate router start/completion logs to `DEBUG` so the structured audit line remains the single `INFO` event per tool call.
- Layer `request_id_middleware` outside `apply_public_base_path`, resolve the full public request path via `OriginalUri`, include a sanitized `user_agent` field on `4xx` (`INFO`) and `5xx` (`WARN`) HTTP access logs, and demote expected dynamic OpenAPI `multipart/form-data` operation skips from `WARN` to `DEBUG`.

### Other
- No API, tool-surface, dependency, or configuration changes. `rmcp` remains `3.13.0`, MSRV remains `1.99`, and `intervals_icu_client` remains `2.20.0`.

## [5.1.0] - 2026-12-14

### Added
- Add `annotate_activity` intent (10th curated tool, ADR-0017) to attach capillary blood lactate measurements (`mmol/L`), workout notes, and scalar custom fields to completed recorded activities without requiring Intervals.icu Supporter. Supports ISO-8601, US `MM/DD/YYYY HH:MM`, European `DD.MM.YYYY HH:MM`, and clock-only `HH:MM` timestamps, deterministic alignment to `WORK` intervals (attributing draws taken within 90s after a work rep back to that rep) and 30s stream lookback, `[Blood Lactate] ... [/Blood Lactate]` upsert/merge in `activity.description` and/or activity comments, `dry_run` preview, `STRAVA` read-only preflight rejection, and SQLite `OperationJournal` idempotency protection.
- Surface a `Blood Lactate` table automatically across all single-workout `analyze_training` modes (`summary`, `detailed`, `intervals`, `streams`) by reading `[Blood Lactate]` from activity descriptions or comments, with fallback to native Intervals.icu interval lactate fields (`average_lactate`/`max_lactate`) and `lactate` streams. Strip complete structured blocks from `Workout Notes` and `Workout Comments` to avoid duplication and truncation.
- Ship the eleventh embedded coaching skill (`intervals-annotate-activity` with `references/lactate.md`) and cross-link related skills.
- Add `IntervalsClient::send_activity_message` (`POST /api/v1/activity/{id}/messages`) and `activity_id` validation on `update_activity` in `intervals_icu_client` (`2.20.0`).

### Other
- No new dependencies, configuration, or wire-format breaking changes. `rmcp` remains `3.13.0`, MSRV remains `1.99`, and `intervals_icu_client` is now `2.20.0`.

## [5.0.0] - 2026-12-12

### Breaking changes
- Discover activity stream templates through `resources/templates/list`; `resources/list` now contains only concrete profile and skill URIs. Expanded stream URIs remain readable.
- Unknown tool names and unsupported list cursors (including empty cursors) now return JSON-RPC `-32602` instead of `-32600` or a repeated catalog.

### Fixed
- Preserve quotes, backslashes, newlines and Unicode in the JSON athlete profile resource.
- Advertise `plan_training` as non-idempotent: its 24-hour replay protection does not guarantee that later identical calls have no additional effect. Calendar creation and retry protection are unchanged.

### Other
- Keep the existing bearer JWT flow and explicitly document its OAuth-only client limitation in ADR-0016. No new dependencies, configuration or credential migration.

## [4.1.0] - 2026-12-12

### Added
- Serve ten coaching skills over MCP: one for each intent and a read-only raw-data workflow. Short entrypoints link to task-specific references loaded on demand.
- Native `skills/list` and `skills/get` discovery with complete SHA-256 file manifests. Skill files use `resources/read`; entrypoints also appear in `resources/list` for clients without Skills support.

### Other
- No new dependencies or configuration. `rmcp` remains 3.13.0, MSRV remains 1.99, and `intervals_icu_client` remains 2.19.1.

## [4.0.0] - 2026-12-11

### Breaking changes
- Curated intent upstream failures now return an MCP tool result with `isError: true` and sanitized `structuredContent`; callers must inspect `isError` instead of expecting JSON-RPC `-32603`. Validation and journal safety failures retain their existing JSON-RPC error contracts.
- Browser clients sending `Origin` must configure `MCP_ALLOWED_ORIGINS`; unlisted origins are rejected with HTTP 403. Clients without `Origin` continue working.

### Added
- Four native coaching prompts and prefix completions for prompt arguments and tenant-scoped activity resource IDs.
- Cooperative cancellation of read-only work and progress notifications for long analyses and calendar batches. Dispatched journaled writes finish recording their outcome when cancelled.
- Opt-in `MCP_INCLUDE_TEXT_FALLBACK` for clients that require text alongside successful structured results.

### Fixed
- Report the application name/version, tool safety annotations and titles, resource metadata, and public discovery cache hints through native rmcp APIs.
- Preserve client identity on stateless modern requests; return protocol-appropriate missing-resource errors; synchronize HTTP body limits and cancel MCP sessions on shutdown.
- Prevent unsupported `dry_run` fields from bypassing the mutation journal, validate typed intent inputs during execution, and align coaching prompt guidance with actual tool arguments and date capabilities.
- Complete cancellation/progress wiring for comparison, recovery, race, progress tracking, raw queries, and calendar batches; clean up cancellation bridge tasks when requests are dropped.

### Other
- `rmcp` remains 3.13.0, MSRV remains 1.99, and `intervals_icu_client` remains 2.19.1. No new dependencies.

## [3.3.0] - 2026-12-11

### Added
- Read-only dynamic query seam (`discover_raw_data` and `query_raw_data`, ADR-0013), enabled by default (`MCP_READ_ONLY_QUERY_ENABLED=true`). Searches the internal OpenAPI registry by intent, path, or tag and executes `GET`-only JSON queries with parameter validation, dot-path field projection, case-insensitive sensitive-key redaction, binary-response denial, and 48 KB payload/error caps.
- Tiered OpenAPI spec fallback (live -> cached -> optional build-time bundle via `INTERVALS_ICU_FETCH_SPEC_AT_BUILD=1` -> embedded spec) and `raw_query` metrics (`validation_error` vs `upstream_error`, `spec_source`).
- Period session table (`include_sessions`) and real two-window power-curve comparison in `analyze_training`.
- 7-day daily wellness table and extended wellness metrics in `assess_recovery`.

### Changed
- Removed the 30-day period lookback cap in `analyze_training` and expanded the `analyze_race` `last_race` search window from 60 to 365 days.
- Tightened MCP tool descriptions, schemas, and server instructions to reduce token overhead while preserving tool contracts.
- Updated workspace dependencies to latest including `rmcp` 3.13.0, `rusqlite` 0.44.0, `reqwest` 0.13.5, `tokio` 1.54.1, `axum` 0.8.9, and `metrics` 0.25.1 (protocol compatibility and MSRV 1.99 unchanged). The independently versioned client crate is now `2.19.1`.

### Fixed
- `IntervalsClient::get_activity_candidates` default fallback now derives `days_back` from the requested local date instead of hardcoding 30 days.
- `analyze_training` single-workout detail now maps terrain and extended execution fields accurately.

## [3.2.0] - 2026-12-11

### Added
- Select a single workout or stream window by activity ID. Opt in to calendar comparison for a completed workout, with an explicit event choice when a local date has several candidates.
- Read the current plan assignment and a scoped workout-folder preview through period analysis. Planning reports show the assignment separately from dated workouts.
- Show recorded strength sets and Intervals.icu submaximal-test evidence in detailed single-workout analysis when present.

### Fixed
- Read race plans from the linked historical event or the race's local day.
- Use the documented channel selector for selected activity streams.
- Journal threshold updates and check support before applying to past activities. Send positive integer BPM values and a nonblank token. Check `metadata.threshold_update.thresholds_updated` for no-op results and set `apply_to_activities: false` for a threshold-only update.
- Scope workout-library reads to the requested numeric folder, with a filtered legacy fallback.
- Recognize the upstream default activity response and wildcard JSON response metadata in the internal OpenAPI registry.

## [3.1.0] - 2026-12-10

### Added
- Single-workout `analyze_training` calls in `streams` mode can pass `stream_start_s` and `stream_end_s` together for up to 200 time-aligned observations. Omitting both bounds keeps the compact stream summary.

### Changed
- Discover activity stream URI templates through `resources/templates/list`. Legacy clients can still discover them through `resources/list` and use the same concrete URIs with `resources/read`.

### Fixed
- Isolated missing measurements no longer erase otherwise detectable workout intervals. Sparse speed can fall back to usable recorded power, and recording gaps are excluded from recovery metrics.
- The interval report identifies the source of the boundaries and the workout grade states what evidence it used.
- Activity stream resources accept both supported upstream stream formats and return the JSON payload in the resource's `text` field.

## [3.0.1] - 2026-12-05

### Added
- Single-workout analysis now warns when activity comments fail to load for reasons other than a missing comments endpoint. The warning appears in every analysis mode, while a benign 404 remains silent.

### Changed
- The HTTP client is now `2.18.1`; its public trait and request/response contracts are unchanged.
- Large server and client modules are reorganized into focused internal modules. MCP tool names, descriptions, schemas, wire formats, and required configuration are unchanged.
- CI now uses Cargo's `build.warnings` policy, and generated `lcov.info` coverage output is no longer tracked.

### Fixed
- Race-analysis responses with no matching activity retain the `# Race Analysis` heading.
- Clean source checkouts explicitly enable Chrono's Serde support instead of relying on a transitive dependency to provide it.

## [3.0.0] - 2026-11-25

### Breaking changes
- Standard HTTP and STDIO startup now require a writable local SQLite path (`MCP_STATE_DB_PATH`) and a stable 64-hex-character key (`MCP_STATE_ENCRYPTION_KEY`). Use one server process per database.
- The JSON token registry is not imported. Remove the old registry-path setting, configure SQLite, and reissue JWTs backed by the old registry. The server leaves the old file untouched.

### Added
- A durable mutation journal protects `plan_training` and `modify_training` across process restarts. Matching requests can replay confirmed results for 24 hours; uncertain operations stay blocked and are not automatically cleared. Journal metrics surface failures, quota rejections, and unknown outcomes.
- Rust embedders can rotate a registry-backed JWT's upstream API key without replacing the JWT. No HTTP endpoint or UI for in-place rotation was added.

### Changed
- Intervals.icu clients can share a transport while keeping circuit-breaker state isolated by upstream and athlete. The independently versioned client crate is now `2.18.0`.
- The server bundles SQLite via `rusqlite` 0.37. MCP tool schemas, the JSON-RPC response shape, and the Rust 1.99 minimum are unchanged.

### Fixed
- Training mutations report partial or uncertain outcomes without inviting an unsafe retry. Batch event IDs are validated, and deletes validate all matches before sending the first write.
- Progress reports compare complete adjacent weeks, and recovery uses thresholds on the normalized scale.

## [2.27.0] - 2026-10-09

### Added
- Server-side token registry (ADR-0011): every issued token — via `POST /auth` and the web UI alike — is recorded by `jti`, holding its athlete, lifetime, revocation state, and the athlete's upstream credential encrypted at rest. Revocation now works for **all** tokens, and the bearer JWT no longer carries secret material (only `athlete_id` + `jti`); because the credential lives server-side, an upstream key can be rotated by updating its record without re-issuing tokens. The `/ui/tokens` list is now the registry, filterable by `?athlete=`.
- MCP sessions log their lifetime and client: `MCP session closed` records the `clientInfo` name/version captured at initialize plus `lifetime_ms`, and the sessions counter flips to `ended` on close. Reconnect storms from a single client are now observable.
- Tool-call audit events carry `client_name`/`client_version` (falling back to `unknown` until the initialize handshake completes).
- Tool-call completions record `response_bytes` and a classified `error_kind` (`validation`, `upstream`, `idempotency_conflict`, …), and a call exceeding 10s logs `tool call slow` at `warn` instead of an ordinary `info` completion.
- Upstream `intervals.icu` failures are logged with athlete, path and error class, not just counted in metrics: transport errors, circuit-open, 5xx, 429 and auth failures log at `warn`; caller-caused 4xx and decode failures are also visible.

### Changed
- `POST /auth` now issues revocable, recorded tokens (previously stateless, untracked, and permanently non-revocable).
- The UI token list no longer depends on the browser session: an expired session no longer hides the operator's tokens; the session only supplies a default athlete filter.
- `MCP_TOKEN_REGISTRY_PATH` is now load-bearing — without it the registry is in-memory and tokens issued in a previous process are rejected after a restart (the server warns at startup).
- UI error and success messages are held in the server session instead of the URL. Redirects now carry a bare path, so message text no longer lands in browser history, bookmarks, or an outbound `Referer`, and a page refresh no longer replays the previous message.
- Log level policy is now strict and documented: per-request noise (`Authenticated request`, histogram `not available`, endurance evidence) was demoted or removed so `info` carries business and audit events only.
- Dependencies bumped to latest, including majors `rmcp` 3.5.1, `jwt-simple` 0.15, `aes-gcm` 0.11, `serial_test` 4 and `maud-ui` 0.21. MSRV raised 1.88 → 1.99.

### Fixed
- The token UI reported "your session has expired" during normal use. The session cookie is re-issued with a fresh `Max-Age` on every response, so the server now slides the session lifetime to match; previously it expired on a fixed one-hour schedule while the browser still considered the session valid, and the next action failed its CSRF check.
- The token UI's empty state told users to "sign in again" when no athlete was associated with the browser session. There is no authentication flow in this UI — the session only remembers which athlete's tokens the browser created — and the message appeared even for a first-time visitor who had never had a session. It now states the actual condition and points at token creation.
- The token field on the post-creation page was flush against its card description (0px gap); it now has the same vertical rhythm as the rest of the UI.
- The UI's inline `<script>` and `<style>` were HTML-escaped, breaking the copy button and leaving a rendered `<script>`/`<style>` block in the page source.
- The flash banner survived a page refresh and the URL kept its message parameters; both are gone now that the message lives in the session.
- `docker-compose.yml` set `MCP_TOKEN_REGISTRY_PATH` to `./data/tokens.json`, which resolves under the container's runtime workdir rather than the `./data:/data` mount. The registry was therefore never persisted and tokens were lost on restart; the path now matches the mounted volume.
- A corrupt or unreadable registry file is now reported at startup instead of being silently ignored.

### Breaking changes
- HTTP mode without `MCP_TOKEN_REGISTRY_PATH`: tokens issued by a previous process no longer authenticate after a restart. Set `MCP_TOKEN_REGISTRY_PATH` (e.g. `/data/tokens.json`) to persist the registry.
- Tokens issued before this release (credential embedded in the JWT, no registry record) remain valid until they expire; newly issued tokens carry no embedded credential. No change for MCP clients — the token is opaque.
- MSRV is now 1.99 (was 1.88).

## [2.26.0] - 2026-10-09

### Added
- HTTP request correlation (HTTP mode): the server adopts a well-formed inbound `X-Request-ID` (or generates one), echoes it in the response, and stamps `request_id` on auth, `/auth` and tool-call log events.
- One access-log line per HTTP request: `method`, `path`, `status`, `client_ip`, `latency_ms` (`warn` on 5xx, `info` on 4xx, `debug` otherwise); `/health` and `/metrics` stay silent.
- Tool-call completion events with `outcome`, `athlete_id`, `tool`, `latency_ms`; tokens issued via the web UI log their `jti` (traceable to revocation).
- Real client IP resolution: when the direct TCP peer is a local relay (loopback/private/link-local), `client_ip` is taken from `X-Forwarded-For` (right-most entry) or `X-Real-IP`, so logs show the true client behind nginx/Traefik/Caddy instead of the Docker bridge address.
- Graceful HTTP server shutdown on SIGTERM/Ctrl-C: in-flight requests drain, then exit is logged with `drain_ms`; thread panics are logged before the default hook runs.
- `RUST_LOG_FORMAT` (`json` = one JSON object per line) and `RUST_LOG_COLOR` (`always`/`never`) env vars.

### Changed
- Human-readable logs are single-line records with RFC 3339 UTC millisecond timestamps and structured `key=value` fields throughout.
- JWT verification rejections are attributable: `Failed JWT verification` now carries `athlete_id` and `error_kind` (`expired`/`revoked`/`invalid`).

## [2.25.0] - 2026-09-24

### Added
- `MCP_PUBLIC_BASE_PATH` runtime path prefix (HTTP mode): mounts `/mcp`, `/auth`, `/ui*`, `/health`, `/metrics` under e.g. `/intervals` for reverse-proxy **pass-through** deployments (no path rewriting). UI links, redirects, and the session cookie `Path` carry the prefix; unset/empty keeps today's root behavior. Domain root returns 404 when a prefix is set (ADR-0010).

## [2.24.0] - 2026-09-23

### Fixed
- `start_date_local` parsing routes through `parse_activity_date` (datetime-aware), so real API rows with ISO datetime dates are no longer dropped from historical averages and race analysis.
- Date-range validation (`start <= end`) now goes through the shared `validate_date_range` everywhere (`plan_training`, `compare_periods`, `analyze_training` period, `modify_training` scope), with identical error text and an optional max span.

### Changed
- Validation for `compare_periods` moves to the intent handler; the engine assumes validated input (`parse_period_range` is the single shared extractor).
- Test support is gated behind the `test-support` cargo feature (ADR-0008); CI runs `--all-features`.
- Presentation extraction: `engines/analyze_training/{single,compare,period}.rs` no longer construct `ContentBlock`s — markdown lives in `engines/analyze_training/render/`; production `n/a` literals unify on `content::date::NA`.
- `MockCoachClient` deleted; all integration tests use `test_support::MockIntervalsClient`.

### Removed
- Dead code purge (ADR-0009): `types.rs` (64/65 unused DTOs), `state.rs`, `event_id.rs`, `services.rs`, orphaned `tests.rs`, and the unwired webhook path (`webhook_*` fields/methods, e2e webhook coverage). READMEs updated to the real 9 intents.
- Test-only `parse_optional_date` (no production callers).

## [2.23.2] - 2026-09-23

### Fixed
- Rating-scale metrics (mood, stress, fatigue, API readiness, snapshot readiness) reject impossible negatives; zero is kept as a legitimate worst rating.
- CTL/ATL reject impossible negatives in fitness parsing, CTL series extraction, and the API load snapshot; the CTL point counter shares the series extractor, fixing key-list drift and integer blindness.
- Plateau detection declines non-finite CTL series as unsupported instead of misclassifying a NaN slope as Declining.

## [2.23.1] - 2026-09-22

### Fixed
- Fitness parsing from multi-day arrays resolves the latest day by date instead of taking the first object, so stale CTL/ATL/TSB can no longer pin when the API order puts an older day first (fully undated payloads keep the first object).
- Resting-HR and HRV sensor artifacts are now filtered like implausible sleep: dropouts (0), negatives, RHR outside 20–130 bpm, and HRV above 500 ms no longer corrupt recent averages, rolling baselines, personal-baseline observations, the lnRMSSD rollup input, or the training-plan snapshot.
- Rolling HRV/RHR baselines require at least 7 samples: shorter windows left deviation, ratio, and recovery-index denominators to single-day noise.
- Recovery Quality Index clamps the HRV ratio into the shared component band, so a glitchy-baseline day can no longer explode the score (e.g. 30x ratio displaying as "12.60").
- TSB band edge parity: exactly -10.0 renders Balanced, matching `interpret_fitness_metrics` (fatigued only strictly below -10).
- Personal-baseline duplicates resolve last-wins (later syncs correct earlier ones); the resting-HR arm drops non-positive/non-finite observations like the HRV arm.
- `wellness_days_count` counts days with data instead of raw rows, so empty entries no longer inflate it.

## [2.23.0] - 2026-09-22

### Changed
- Internal crypto helper refactor: `fill_random` now returns a fixed-size array (`fill_random::<12>()`), removing the zero-initialized AES-GCM nonce buffer from `encrypt_api_key` that CodeQL flagged as a hard-coded cryptographic value. No behavior change — the nonce is still filled by the OS CSPRNG.

## [2.22.1] - 2026-09-22

### Fixed
- Recovery table no longer fabricates readings for missing metrics (`0.0 hrs / Poor`): absent sleep, resting HR, HRV, and TSB now render as `n/a`, and zero sleep/RHR/HRV is treated as missing (0.0 remains a legitimate balanced TSB).
- Training-plan wellness snapshot resolves the latest entry by date instead of array position, so newest-first API responses no longer yield the oldest day; it shares the sleep pipeline (constants, plausibility filter, legacy `sleep` key) with the wellness parser.
- Recovery Quality Index stays `None` when sleep is entirely implausible instead of silently defaulting to neutral 7h.
- Progress-tracking baselines accept the canonical resting-HR key set (`resting_hr_bpm`, `avgSleepingHR`).
- Entry ordering is no longer defeated by a single dateless row: dated entries sort oldest-first, dateless ones sort first.

## [2.22.0] - 2026-09-22

### Fixed
- Inflated sleep metrics (e.g. "Sleep = 12.8 h/day"): wellness sleep values outside the plausible 1.0–12.0 h range are now excluded from `avg_sleep_hours`; when every sample is an artifact the field is `None` instead of a bogus average.
- Wellness date resolution: entries from the real Intervals.icu API carry the day in `id`, not `date` — `extract_wellness_observations`, `extract_ctl_series`, `extract_hrv_series`, and the `track_progress` personal-baseline extraction now fall back to `id`.
- Wellness entry order is now normalized oldest-first before splitting the recent window from the baseline, so newest-first API responses no longer skew recent averages.
- `plan_training` wellness snapshot now reads `sleepSecs`/`sleep_secs`/`sleep_hours` (converting seconds > 24 to hours) instead of only the normalized `sleep` key.

### Added
- Regression tests for implausible-sleep filtering (including the 12.0/12.1 h boundary), `id`-as-date handling in CTL/HRV series and personal baselines, entry-order normalization, `sleepSecs` snapshot parsing, and the missing-sleep recovery row rendering.

## [2.21.0] - 2026-08-02

### Changed
- Migrate `rmcp` from 2.x to 3.x (major version bump). `ServerHandler::call_tool` / `read_resource` now return `CallToolResponse` / `ReadResourceResponse` (always the `Complete` variant), and `ListToolsResult` / `ListResourcesResult` are built with `with_all_items` for the new `result_type` / `ttl_ms` / `cache_scope` fields.
- Bump MSRV to 1.88 (declared by rmcp 3.x). `rust-version = "1.88"` added to `intervals_icu_mcp/Cargo.toml`.
- Wire format unchanged for existing MCP clients: the server still negotiates `V_2025_11_25` by default, so no changes to tool/resource schemas or response shapes are required on the client side.

## [2.20.0] - 2026-07-28

### Added
- Comprehensive unit tests for `adaptation.rs` (18.92% → 100%), `heat.rs` (52.73% → 100%), `test_support.rs` (63.28% → 98.97%), `metrics.rs` (50.32% → 84.71%)
- Unit tests for `AthleteTracker`, `init_prometheus_recorder`, and all `record_*` metrics functions
- Unit tests for `content_text` helper and all MockIntervalsClient scenario constructors
- Unit tests for `clone_intervals_error` covering all error variants (Transport, Config, Validation, Io, Cancelled, Decode)
- Unit tests for `IntervalsMcpHandler` methods: `new_multi_tenant`, `webhook_service`, `process_webhook`, `preload_dynamic_registry`
- Fix: `e2e_stdio` test now explicitly sets `MCP_TRANSPORT=stdio` to prevent inheriting host env

### Fixed
- `e2e_stdio` integration test hung when `MCP_TRANSPORT=http` was set in the host environment

### Changed
- Documentation cleanup: removed stale references to non-existent `INTENT_DRIVEN_SKILLS.md` and `docs/OBSERVABILITY_SRS.md`
- Documentation cleanup: fixed intent count from 8 to 9 in CONTRIBUTING.md
- Removed completed planning artifacts: `.scratch/`, `.superpowers/`, superseded superpowers plans
- Updated `docs/agents/issue-tracker.md` to reflect GitHub Issues (replaced `.scratch/` workflow)

## [2.19.1] - 2026-07-27

### Changed
- Migrate `rmcp` from 1.8.0 to 2.1.0 (major version bump).
- Replace `RawResource` with `Resource` (renamed in rmcp 2.0).
- Remove unused `AnnotateAble` trait import and `.no_annotation()` calls (removed in rmcp 2.0).
- Update all workspace dependencies to latest compatible versions via `cargo update`.

## [0.2.0] - 2025-12-16
- Add release checklist and container packaging docs.
- Add GitHub Actions CI: run `cargo fmt`, `cargo clippy` (fail on warnings), and `cargo test` on PRs and pushes; add release build job that produces cross-platform binaries and checksums for Linux, macOS, and Windows.
- Add multi-architecture Docker image publishing to GitHub Container Registry (GHCR) on release using Docker Buildx and BuildKit (`ghcr.io/<org-or-user>/rusty-intervals-mcp`). Docker Hub publish option removed.
- Add `CONTRIBUTING.md` and `docs/REPOSITORY_STRUCTURE.md` to document development workflow, local checks, and repo layout.
- Remove non-actionable placeholder comments, add actionable TODOs where appropriate, and fix clippy warnings & formatting issues.
- Add unit tests asserting tool registration and update documented tool count to 53 across `README.md`, `docs/SPEC.md`, and `docs/IMPLEMENTATION_PLAN.md`.
- Ensure full test suite passes locally after changes.

## [0.3.12] - 2025-12-17
- Chore: Bump crate versions to 0.3.12 and prepare release artifacts.
- Fix: Address clippy warnings and formatting; inline webhook tests and remove duplicate external test files.

## [1.0.0] - 2026-02-23
- Bump crate versions to 1.0.0 for initial stable release.

## [2.0.0] - 2026-03-07

### Changed
- Bump crate versions to 2.0.0 for both `intervals_icu_client` and `intervals_icu_mcp`.
- Major version bump reflects completed dynamic OpenAPI runtime alignment, athleteId auto-injection fix, and extensive test hardening.

## [2.1.0] - 2026-03-22

### Added
- **Prometheus metrics for MCP observability** (HTTP mode only). New `/metrics` endpoint exposes:
  - Upstream (intervals.icu) request duration, count, and error metrics
  - MCP protocol layer: tool calls, method calls, duration histograms
  - HTTP transport: request count, duration, active request gauge
  - Auth layer: token issuance, verification (valid/invalid/expired), auth failures
  - Active athletes gauge (no high-cardinality labels)
- Optional `PROMETHEUS_METRICS_TOKEN` for `/metrics` endpoint authentication
- `docs/METRICS.md`: full metrics SRS document with all metric definitions, alert examples, and design decisions
- `intervals_icu_client`: add `metrics` crate dependency and instrument upstream HTTP calls (`execute_json`, `execute_text`, `execute_empty`) with duration histograms and error counters
- `intervals_icu_mcp`: add `record_auth_failure`, `record_mcp_session`, `record_mcp_method_call` metric functions
- `intervals_icu_mcp`: add `endpoint` label to `rate_limited_total` metric
- `intervals_icu_mcp`: expand `token_verifications_total` labels to include `expired` status
- `intervals_icu_mcp`: add metrics integration tests (`tests/metrics_tests.rs`)
- `intervals_icu_client`: add spec-aligned weather config and athlete route client methods, plus `update_wellness_bulk` for the current wellness bulk endpoint.
- `intervals_icu_client`: add an ignored live OpenAPI smoke test in `src/http_client.rs` that validates critical client contracts against `https://intervals.icu/api/v1/docs`.
- `intervals_icu_mcp`: add dynamic registry regression coverage for current-spec athlete path placeholders, including `/api/v1/athlete/{athleteId}/sport-settings/{id}/apply`.
- `intervals_icu_mcp`: add deterministic runtime coverage for explicit OpenAPI source failures and successful loading/building from the checked-in fallback spec.

### Changed
- Move new unit-level contract regression coverage inline into `crates/intervals_icu_client/src/http_client.rs` and remove standalone test files for those checks.
- Document the strict workspace validation gate as `cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`, and `cargo test --all-targets --all-features`.
- `intervals_icu_mcp`: treat `athleteId` as an auto-injected athlete path parameter in the dynamic OpenAPI runtime, but stop auto-injecting nested resource ids such as `/sport-settings/{id}`.
- `intervals_icu_mcp`: replace several production-adjacent test mocks that previously panicked via `unimplemented!()` with deterministic event stubs so MCP/client alignment regressions fail informatively.
- `intervals_icu_mcp`: intent tools now return schema-only MCP results (`structuredContent` + empty `content`) instead of duplicating the same payload as markdown text, improving token efficiency and matching the declared output contract.

### Added
- Token-efficiency features: `get_activity_streams` now supports `max_points` (downsample arrays), `summary` (return statistics instead of arrays), and `streams` filtering to reduce tokens when returning long time-series.
- `get_activity_details` gained `expand` (boolean) and `fields` (array) parameters. By default the MCP now returns a compact activity summary; set `expand=true` to fetch full payload when needed.
- Shortened tool descriptions and prompt templates to reduce token overhead in tool metadata and prompt injection.

### Fixed / Notes
- Tests added for sampling, summary stats, and compact activity extraction. All tests updated to reflect new API shapes and behavior.

### Breaking changes
- `get_activity_details` defaults to a compact summary (previously returned the full details by default). If your integrations rely on the full payload, update calls to `get_activity_details` to pass `{"expand": true}`.

## [2.13.0] - 2026-07-04

### Fixed
- Corrected historical activity fetch bounds: `fetch_period_data` now anchors lookback to today (not window width), removes the internal 200-activity cap, and filters summaries to the requested date window before fetching details.
- Detail requests are now scoped to the required current/previous windows; partial failures produce explicit `fetch_warnings` with exact failed/succeeded counts.
- `analyze_training` period calls with `target_type="period"` now reject mistaken `start_date`/`end_date` usage with actionable guidance naming `period_start`/`period_end`.
- `compare_periods` validates both date ranges before network I/O and fetches independent periods concurrently via `tokio::try_join!`.
- Empty-period guidance in `analyze_training` now states the uncapped query succeeded and recommends checking the range or using `compare_periods`, instead of speculative device-sync advice.

### Added
- Integration regressions for historical YoY comparison (Q2 2025 vs Q2 2026), high-volume period (250 activities), and partial-detail failure scenarios.
- Intent-routing documentation: `track_progress` limited to trailing 4–24 weeks; `compare_periods` handles YoY and quarter-over-quarter; `analyze_training` reserves `period_start`/`period_end` for `target_type="period"`.

## [0.1.0] - 2025-12-15
- Initial MCP-compatible Intervals.icu client in Rust.
- Auth via API key and athlete id, configurable base URL.
- Activity listing, streams, intervals, best-efforts, GAP histogram.
- Event CRUD with `start_date_local` and expanded categories.
- Gear, sport settings, power curves support.
- File download helper with streaming to disk.
- Integration tests using wiremock and runnable examples.
- Criterion benchmark for streaming download path.
