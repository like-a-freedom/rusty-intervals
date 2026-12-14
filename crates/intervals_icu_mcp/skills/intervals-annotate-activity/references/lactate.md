# Blood lactate workflow

Group CSV rows by local workout date before calling `annotate_activity`. Meter exports often span multiple workouts in reverse chronological order.

For each workout:
1. Resolve the activity by `date`, or pass `activity_id` from `analyze_training` (`include_sessions: true`).
2. Pass `mmol_l`, local `timestamp` (`MM/DD/YYYY HH:MM`, ISO or `HH:MM`), `device` and any `note`.
3. Preview with `dry_run: true` and an `idempotency_token`. Check rep matching (draws within 90s after a work rep map back to that rep) and post-workout `+MM:SS post` offsets. Use `clock_offset_s` if the meter clock drifted. Preview is not a reservation.
4. Apply with `dry_run: false` and a fresh `idempotency_token`. Reuse the same token only for an identical retry; after a timeout or cancellation, read the activity before retrying.

Default `target: "description"` upserts a `[Blood Lactate]` block in `activity.description` and keeps athlete prose intact. Set `merge_existing: true` to append instead of replacing the block. This requires no Intervals.icu Supporter plan, appears on the activity card, and is read by `analyze_training` and other Intervals.icu agents. Strava activities are read-only via the API.
