# Threshold updates

Read current thresholds and their source. Confirm the new AeT and LT heart rates (informed by recent lab or blood lactate step sessions read via `analyze_training`, when available) and whether historical activities should be recalculated.

`update_thresholds` requires an `idempotency_token` and does not support `dry_run`. `apply_to_activities` defaults to true: set it explicitly to the authorized scope. If historical application is unavailable, the request makes no changes; do not silently substitute a threshold-only update.

Reuse the same token and identical parameters for an ordinary retry. Reconcile uncertain outcomes before another write. Read the profile after success and report threshold persistence separately from any historical recalculation.
