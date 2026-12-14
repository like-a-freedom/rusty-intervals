# Single-Workout Reporting Clarity, Router Reuse, and HTTP Access Diagnostics

Status: Implemented.

## Problem

Live production telemetry and coaching transcripts on `v5.1.0` revealed four concrete usability and operational gaps:

1. **Treadmill and non-structured interval reporting**: On `VirtualRun` / `trainer: true` workouts (such as treadmill intervals with smooth or slightly noisy speed streams), local stream detection can classify a session as `NonStructured` or `Fartlek`, omitting the device/Intervals.icu recorded work and recovery laps that the athlete expects to inspect.
2. **Running metric formatting and cross-sport leakage**: Intervals.icu stores running `average_cadence` as single-leg cycles/min (e.g., `72` rather than `144 spm`) and returns `icu_intensity` as a percentage (e.g., `80.86` rather than `0.81`). Single-workout reports also rendered cycling `Power-Duration Anchors` (`eFTP` / `W'` / `pMax`) on non-power running, walking, and swimming workouts.
3. **Per-request `IntentRouter` reconstruction and duplicate `INFO` logs**: In HTTP mode, every `tools/call` rebuilt all ten intent handlers and a fresh `IntentRouter`, generating noisy `INFO` log chatter (`IntentRouter initialized`, `Tool call started`, `Tool call completed`) alongside the structured audit log in `lib.rs`.
4. **Access-log blind spots and startup noise**: OpenAPI schema loading emitted a `WARN` for every expected `multipart/form-data` operation skipped by the dynamic dispatcher. Under `MCP_PUBLIC_BASE_PATH`, `request_id_middleware` ran inside the nested router, so unmatched paths outside the prefix bypassed correlation/access logging, inner paths dropped the prefix unless resolved via `OriginalUri`, and `4xx`/`5xx` access logs lacked `user_agent`.

## Contract

### 1. Recorded Laps Reference in Single-Workout Interval Analysis

- In `analyze_training` single-workout interval rendering, when local stream detection classifies a session as anything other than `StructuredIntervals`, or when the activity has `trainer == true` or `type` in `VirtualRun | VirtualRide | Treadmill`, attach an `Intervals.icu Recorded Laps (Reference)` table whenever upstream intervals exist.
- Reuse `domains::lactate::extract_raw_interval_slice` to support both raw array and `{ "icu_intervals": [...] }` payload shapes.
- Cap the reference table at 25 rows with an explicit truncation note (`showing first N of M`), displaying `#`, `Type` (with optional `label`), `Start`, `Duration`, `Avg HR`, and `Avg Power` or `Avg Pace`.

### 2. Running Metrics Normalization and Power Anchor Gating

- In detailed workout metrics:
  - For running/walking activity types (`Run`, `TrailRun`, `VirtualRun`, `TrackRun`, `Walk`, `Hike`), double `average_cadence` when `<= 120.0` to report total steps per minute (`spm`).
  - For cycling activity types (`Ride`, `VirtualRide`, `MountainBikeRide`, `GravelRide`, `EBikeRide`, `EMountainBikeRide`, `Handcycle`, `Velomobile`), render cadence in `rpm` without doubling.
  - Format `icu_intensity` values `> 2.5` as `{decimal:.2} ({pct:.1}%)` (e.g., `80.86` -> `0.81 (80.9%)`), while keeping already-decimal values (`<= 2.5`) formatted as `{intensity:.2}`.
- Suppress `Power-Duration Anchors` (`eFTP` / `W'` / `pMax`) on non-power sports (`Run`, `TrailRun`, `VirtualRun`, `TrackRun`, `Walk`, `Hike`, `Swim`, `OpenWaterSwim`) unless power is present in `workout_detail` (`average_watts`, `icu_weighted_avg_watts`, `weighted_average_watts` > 0) or in the `watts` stream.

### 3. Shared `IntentRouter` Dispatch and Single-Line Tool Audit Logging

- Extend `IntentRouter` with `route_with_client_and_context(client, name, input, RouteScope, ctx)` so HTTP `tools/call` reuses the single server-level `self.intent_router` with the per-request authenticated `IntervalsClient` instead of reconstructing all handlers per request.
- Remove the now-redundant `idempotency` field from `IntervalsMcpHandler` (owned once inside `IntentRouter`).
- Demote `IntentRouter` initialization and per-call start/completion messages (`Tool call started`, `Tool call completed`) from `INFO` to `DEBUG`, leaving the structured audit event in `lib.rs` as the single `INFO` line per tool invocation.

### 4. OpenAPI Parser Log Hygiene and Outer HTTP Access Diagnostics

- Demote expected `multipart/form-data` skips in `dynamic/parser.rs` from `WARN` to `DEBUG`.
- Layer `request_id_middleware` outside `apply_public_base_path` in `http_server.rs` so requests both inside and outside `MCP_PUBLIC_BASE_PATH` receive `X-Request-ID`, client IP resolution, and structured access logs.
- Resolve the logged `path` via Axum's `OriginalUri` when present (preserving the public prefix) and include a sanitized, printable-ASCII, whitespace-collapsed `user_agent` field (max 160 chars, `"none"` if absent) on `4xx` (`INFO`) and `5xx` (`WARN`) access logs.

## Module Layout

- `crates/intervals_icu_mcp/src/intents/handlers/render/analyze_single/interval.rs` — attaches `Intervals.icu Recorded Laps (Reference)` on non-structured or trainer/virtual activities via `domains::lactate::extract_raw_interval_slice`.
- `crates/intervals_icu_mcp/src/intents/handlers/render/presentation/{rows.rs,single.rs}` — lap reference rows/section, running/cycling cadence normalization, and `icu_intensity` percentage/decimal formatting.
- `crates/intervals_icu_mcp/src/intents/handlers/render/analyze_single/{sections.rs}` & `analyze_single.rs` — power-anchor sport/data gating and unit tests.
- `crates/intervals_icu_mcp/src/intents/router.rs` & `src/lib.rs` — `RouteScope`, `route_with_client_and_context`, router reuse, and `DEBUG` log demotion.
- `crates/intervals_icu_mcp/src/dynamic/parser.rs`, `src/http_middleware.rs`, & `src/http_server.rs` — multipart `DEBUG` logging, outer `request_id_middleware` placement, `OriginalUri` path resolution, and sanitized `user_agent` logging on `4xx`/`5xx`.

## Verification

- Render unit tests verifying recorded laps reference rendering on trainer/virtual runs, cadence normalization (`spm` vs `rpm`), `icu_intensity` percentage formatting, and cycling power-anchor gating (`intents::handlers::render::analyze_single::tests`).
- Router unit test verifying per-request `IntervalsClient` dispatch without rebuilding `IntentRouter` (`intents::router::tests::route_with_client_and_context_uses_per_request_client_without_rebuilding_router`).
- Middleware unit tests verifying `sanitize_user_agent` (missing, whitespace/control chars, 160-char cap) and `resolved_request_path` (`OriginalUri` precedence) (`http_middleware::tests`).
- Full quality gates: `cargo fmt --all -- --check`, `cargo modernize --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all --all-features --no-fail-fast`, and `cargo build -p intervals_icu_mcp --release`.
