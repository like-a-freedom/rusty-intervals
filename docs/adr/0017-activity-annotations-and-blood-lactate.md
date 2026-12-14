# ADR-0017: Recorded Activity Annotations and Blood Lactate Storage

Status: Accepted. Date: 2026-12-14.

## Context

Athletes performing field lactate testing export capillary blood lactate readings
(`mmol/L`) from external lactate meters (often as multi-day CSV exports with
minute-level local timestamps, including mid-workout post-rep draws and
post-workout clearance readings). Previously, all mutating MCP intents operated
only on planned calendar events (`/events`), athlete profile settings, or gear.
Recorded activities (`/activity/{id}`) had no write capability.

Intervals.icu exposes a native `lactate` stream upload (`PUT /api/v1/activity/{id}/streams`),
but that endpoint requires an Intervals.icu Supporter subscription and cannot store
pre- or post-workout clearance readings outside the watch recording window. Updating
interval structures (`PUT /api/v1/activity/{id}/intervals`) risks locking
Intervals.icu auto-interval detection. Conversely, `activity.description`
(`PUT /api/v1/activity/{id}`) and activity comments (`POST /api/v1/activity/{id}/messages`)
work on free accounts for all non-Strava activities (including Suunto, Garmin, Coros,
Wahoo, and uploaded FIT files), display prominently in the Intervals.icu UI, and are
universally readable by both this server and any other Intervals.icu MCP client or agent.

## Decision

- Add a tenth curated intent, `annotate_activity`, dedicated to completed recorded
  activities (leaving `modify_training` strictly for planned calendar events).
- Keep CSV parsing on the LLM side: `annotate_activity` accepts a typed
  `lactate_samples` array (`mmol_l`, `timestamp` / `elapsed_s` / `interval_index`,
  optional `note`), optional `clock_offset_s`, `device`, general `note`, and
  `custom_fields`.
- Perform deterministic validation (`0.1..=30.0 mmol/L` rounded to `0.01 mmol/L`,
  protected-field guard, delimiter-injection guard, `source == "STRAVA"` preflight
  rejection) and timeline alignment in a pure domain module (`domains/lactate.rs`
  with pathless submodules `align.rs`, `codec.rs`, and `readback.rs`). Attribute
  recovery or immediate post-workout draws taken within 90 seconds of a preceding
  `WORK` interval back to that work rep so HR and pace/power reflect the effort that
  produced the lactate, preferring `WORK` intervals on shared boundaries.
- Default `target` to `"description"`, upserting a delimited
  `[Blood Lactate] ... [/Blood Lactate]` block in `activity.description` while
  preserving all athlete prose notes outside complete blocks (and preserving existing
  lactate blocks during note-only updates). Support `"comment"` and `"both"` targets
  via `IntervalsClient::send_activity_message` (`POST /activity/{id}/messages`).
- Enforce `dry_run` preview support and `OperationJournal` idempotency protection
  (`requires_idempotency_token = true`, `ToolAnnotationsSpec::destructive_open_world()`).
- Surface blood lactate automatically in `analyze_training` across all single-workout
  modes (`summary`, `detailed`, `intervals`, `streams`) by reading `[Blood Lactate]`
  from `description` or `messages`, with automatic fallback to native Intervals.icu
  interval lactate fields (`average_lactate`/`max_lactate`) and `lactate` streams.
  Strip complete structured blocks from `Workout Notes` and `Workout Comments` to
  avoid duplication and truncation.
- Ship an embedded coaching skill (`intervals-annotate-activity`) describing the
  multi-date meter CSV workflow. See the [retrospective spec](../superpowers/specs/2026-12-14-activity-annotations-and-blood-lactate-spec.md).

## Consequences

- Athletes without Intervals.icu Supporter can record and inspect blood lactate
  readings (including pre-workout baselines and post-workout clearance samples) on
  Suunto and other direct-sync workouts with zero Intervals.icu Settings setup.
- Any third-party agent reading `GET /activity/{id}` or `GET /athlete/{id}/activities`
  immediately receives the aligned readings with HR, pace/power, and interval context.
- Strava-sourced activities remain rejected at preflight because Intervals.icu treats
  them as read-only via the API.
- Native stream upload (`PUT /api/v1/activity/{id}/streams`) can be added as an
  opt-in target in a future revision for Supporter accounts without breaking this contract.
