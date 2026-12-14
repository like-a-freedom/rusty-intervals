# Safe block creation

Review the requested period with `analyze_training`; include assigned-plan context when relevant. Check existing sessions, any recorded blood lactate readings from recent threshold or step sessions, and the athlete's constraints. Use current `assess_recovery` only if today's state matters.

Present the intended block when calendar creation is not yet authorized. `plan_training` does not support `dry_run: true`; do not call it to obtain a proposal.

For an authorized write, supply an `idempotency_token` for that logical operation. Retry identical parameters with the same token; use a new token for a genuinely different operation. If the result is partial or unknown, reconcile the calendar before attempting more writes. Cancellation after dispatch does not imply rollback.

Verify the affected dates using period analysis with sessions included. Report confirmed creation and unresolved items separately.
