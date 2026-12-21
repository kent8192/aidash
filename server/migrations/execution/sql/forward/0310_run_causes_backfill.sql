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
