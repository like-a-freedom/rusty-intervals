# Blood lactate workflow

When the athlete provides a lactate meter CSV export, group rows by local workout date before calling `annotate_activity`. One CSV export often spans multiple workouts across different dates and may list rows in reverse chronological order.

For each workout date:
1. Resolve the activity by `date` (or `activity_id` from `analyze_training` period mode with `include_sessions: true`).
2. Extract `mmol_l`, local `timestamp` (preserve exact `MM/DD/YYYY HH:MM` or ISO local time), optional `note`, and `device`.
3. Preview first with `dry_run: true` and an `idempotency_token`. Inspect the aligned table: verify that work-rep samples align to the intended reps (post-rep draws within 90s of a work interval are attributed back to that work rep) and that post-workout clearance readings have reasonable `+MM:SS post` offsets. If timestamps appear shifted, pass `clock_offset_s`.
4. Apply with `dry_run: false` and a fresh `idempotency_token`.

Storage defaults to `target: "description"`, which upserts a delimited `[Blood Lactate] ... [/Blood Lactate]` block in `activity.description` while preserving athlete notes. This works without Intervals.icu Supporter, is visible in the Intervals.icu UI, and is automatically readable by `analyze_training` and any other Intervals.icu agent. Strava-sourced activities cannot be modified via the Intervals.icu API.
