-- #1848: a Run paused or ended before this migration keeps its reason in
-- `causes`. The markers that queries match on keep their kind and text, so a
-- Deployment that resumes still finds Runs paused by a Budget, a tenant
-- deletion or an identity check. A Run that is not paused has its wait
-- written again by its next worker, so saved failure delivery also carries its chosen end.
-- Raw SQL: a data copy. Reinhardt's RunRust never runs (reinhardt-web #6958).
SET LOCAL aidash.scope = 'deployment';
UPDATE "task_executions" SET "causes" = CASE
	WHEN "phase" = 'WAITING' AND pending #>> '{data,reason}' = 'failure_delivery' THEN
		jsonb_build_object(
			'current_wait', jsonb_build_object('kind', 'delivery', 'detail', COALESCE("error", 'Delivering failure')),
			'terminal_cause', jsonb_build_object(
				'kind', CASE pending #>> '{data,target}' WHEN 'CANCELLED' THEN 'cancelled' ELSE 'harness_failure' END,
				'detail', "error"))
	WHEN "phase" IN ('FAILED', 'CANCELLED') THEN jsonb_build_object(
		'terminal_cause', jsonb_build_object(
			'kind', CASE WHEN "phase" = 'CANCELLED' THEN 'cancelled' ELSE 'harness_failure' END,
			'detail', "error"))
	ELSE jsonb_build_object(
		'current_wait', jsonb_build_object(
			'kind', CASE "error"
				WHEN 'identity status unavailable' THEN 'identity_status'
				WHEN 'account_suspended' THEN 'account_suspended'
				WHEN 'Egress Budget Hard Limit reached; raise the limit, then resume the Run' THEN 'budget'
				ELSE 'person' END,
			'detail', "error"))
END
WHERE ("phase" = 'WAITING' AND pending #>> '{data,reason}' = 'failure_delivery')
	OR ("error" IS NOT NULL AND "error" <> 'execution.queued'
	AND ("phase" IN ('FAILED', 'CANCELLED') OR "control" = 'PAUSED'));

-- #1195: these calls were already closed. No worker will see STARTED
-- again, even for a successful Run. Preserve the old wording's distinction.
WITH warnings AS (
    SELECT i.tenant, i.run_id, jsonb_agg(jsonb_build_object(
        'tool', i.tool, 'moved_on',
        strpos(COALESCE(r.error, ''), 'Tool ' || i.tool ||
            ' did not record its outcome before the Run moved on and may have partly happened.') > 0
        OR r.phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')
    ) ORDER BY i.idempotency_key) AS calls
    FROM invocations i JOIN task_executions r ON (r.tenant, r.id) = (i.tenant, i.run_id)
    WHERE i.status = 'UNRECORDED' AND NOT i.replay_safe
    GROUP BY i.tenant, i.run_id
)
UPDATE task_executions r
SET causes = jsonb_set(r.causes, '{unrecorded_calls}', warnings.calls)
FROM warnings WHERE (r.tenant, r.id) = (warnings.tenant, warnings.run_id);
