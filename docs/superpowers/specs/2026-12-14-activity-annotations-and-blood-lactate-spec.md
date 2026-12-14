# Recorded Activity Annotations and Blood Lactate Storage

Status: Implemented.

Decision: [ADR-0017](../../adr/0017-activity-annotations-and-blood-lactate.md).

## Problem

Athletes performing field lactate testing export capillary blood lactate readings (`mmol/L`) from handheld meters, often as multi-day CSV files with minute-level local timestamps covering mid-workout draws and post-workout clearance readings. Before this feature, every mutating intent operated on planned calendar events (`/events`), athlete profile settings, or gear. Completed recorded activities (`/activity/{id}`) had no write tool.

Intervals.icu exposes `PUT /api/v1/activity/{id}/streams` for a native `lactate` stream, but it requires an Intervals.icu Supporter subscription and cannot store readings taken before workout start or after watch stop. Writing `PUT /api/v1/activity/{id}/intervals` risks locking Intervals.icu auto-interval detection.

## Contract

Add a tenth curated intent, `annotate_activity`, dedicated to completed recorded activities while keeping `modify_training` exclusively for planned calendar events.

### Inputs and Validation

- Identify one activity with `activity_id`, or `date` (`YYYY-MM-DD`) plus optional `description_contains`. Multiple matches on a date return a disambiguation candidate list without mutating.
- Require at least one of `lactate_samples` (1–50 items), `note` (up to 2,000 characters), or `custom_fields` (flat ASCII keys with scalar JSON values only).
- Enforce physiological bounds (`0.1..=30.0 mmol/L`, rounded to `0.01 mmol/L`, preserving hundredths when non-zero), 1-based `interval_index`, bounded `clock_offset_s` (`±43,200s`), rejection of reserved block delimiters in `note`, and rejection of protected core Intervals.icu fields in `custom_fields`.
- Reject `custom_fields` and `merge_existing: true` when `target` is `comment`.
- Reject `source == "STRAVA"` activities at preflight before any write, because Intervals.icu treats Strava-sourced activities as API read-only.

### Timeline Alignment and Block Format

- Parse sample timestamps from ISO-8601/RFC3339, US meter CSV (`MM/DD/YYYY HH:MM`), European dot format (`DD.MM.YYYY HH:MM`), or clock-only `HH:MM` anchored to the activity's local date. Warn if both `elapsed_s` and `timestamp` are supplied and disagree by more than 120 seconds, or if a timestamp lies more than 1 hour outside the workout window.
- Classify samples as `PreWorkout` (`-MM:SS pre`), `InWorkout` (`+MM:SS`), `PostWorkout` (`+MM:SS post`), or `Unaligned`, sorted chronologically.
- Attribute draws taken inside a `WORK` interval (preferring `WORK` on shared boundaries) or within 90 seconds after a `WORK` interval ends back to that work rep (`+Ns post-rep`) so HR and pace/power reflect the effort that produced the lactate. Fall back to a 30-second stream lookback when no interval supplies HR or pace/power.
- Store readings in a delimited `[Blood Lactate] ... [/Blood Lactate]` block in `activity.description` (`target: "description"`, default), as an activity comment (`target: "comment"` via `POST /api/v1/activity/{id}/messages`), or both (`target: "both"`).
- Preserve all athlete prose outside complete `[Blood Lactate] ... [/Blood Lactate]` blocks, leave unclosed markers untouched, preserve existing lactate blocks during note-only updates, deduplicate notes by exact paragraph, and sanitize `[` / `]` / `|` characters in device, sample notes, and interval labels so round-trip parsing stays lossless.
- Support `merge_existing: true` on description writes to append unique sample lines while preserving the meter `device` header.

### Safety, Idempotency, and Readback

- Advertise `ToolAnnotationsSpec::destructive_open_world()`, support `dry_run: true` preview (including comment preview and alignment warnings), and require `idempotency_token` backed by the durable SQLite `OperationJournal`.
- Check cooperative cancellation before detail fetch and surface explicit reconciliation guidance if `target: "both"` updates the description but fails to post the comment.
- Surface a `Blood Lactate` table automatically in `analyze_training` across all single-workout modes (`summary`, `detailed`, `intervals`, `streams`) using fallback order: description block -> latest non-deleted comment block -> native interval lactate (`average_lactate`/`max_lactate`) -> native `lactate` stream.
- Strip complete `[Blood Lactate]` blocks from `Workout Notes` and `Workout Comments` to avoid duplication and truncation.
- Ship the eleventh embedded coaching skill, `intervals-annotate-activity` (`SKILL.md` + `references/lactate.md`), and cross-link it from related skills.

## Module Layout

- `crates/intervals_icu_client/src/http_client/activities.rs` — `fetch_send_activity_message` (`POST /api/v1/activity/{id}/messages`) and `activity_id` validation on `fetch_update_activity`.
- `crates/intervals_icu_mcp/src/domains/lactate.rs` + `domains/lactate/{align,codec,readback,tests}.rs` — pure domain invariants, alignment, block codec, and multi-source readback.
- `crates/intervals_icu_mcp/src/intents/handlers/annotate_activity.rs` + `annotate_activity/{render,tests}.rs` — intent handler, presentation seam, and unit/handler tests.
- `crates/intervals_icu_mcp/src/intents/handlers/render/{analyze_single.rs,presentation/rows.rs}` — `Blood Lactate` rendering and block stripping from notes/comments.
- `crates/intervals_icu_mcp/skills/intervals-annotate-activity/` — embedded coaching skill and lactate workflow reference.

## Verification

- Client contract and wiremock tests for `send_activity_message` (`api_surface.rs`, `http_client_contract.rs`).
- Pure domain tests for validation bounds, hundredths precision, timestamp formats, post-rep and boundary attribution, timing-conflict warnings, stream fallback, delimiter/colon round-tripping, note-only block preservation, unclosed-block safety, paragraph deduplication, merge, and multi-source readback (`domains/lactate/tests.rs`).
- Handler and router tests for validation, Strava rejection, `dry_run` previews, `merge_existing`, note-only updates, partial-write errors on `target: "both"`, date disambiguation, and SQLite journal replay (`annotate_activity/tests.rs`).
- Single-workout render tests across `summary`, `detailed`, description, and comment sources (`analyze_single.rs`).
- STDIO E2E round-trip test (`annotate_activity` -> `analyze_training`) plus `tools/list` annotations and 40 KB schema budget checks (`e2e_stdio.rs`, `skills_tests`).
