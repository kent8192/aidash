-- #1848 reverse: a Run's one `error` text takes back its wait, or its end.
-- Raw SQL: a data copy. Reinhardt's RunRust never runs (reinhardt-web #6958).
SET LOCAL aidash.scope = 'deployment';
UPDATE "task_executions" SET "error" = COALESCE(
	"causes" -> 'current_wait' ->> 'detail',
	"causes" -> 'terminal_cause' ->> 'detail')
WHERE COALESCE(
	"causes" -> 'current_wait' ->> 'detail',
	"causes" -> 'terminal_cause' ->> 'detail') IS NOT NULL;
-- `error` is back; so is the partial index of Runs paused for an identity
-- check (execution/0003, renamed by 0150).
CREATE INDEX dashboard_status_waiting_task_executions ON public.task_executions (id)
    WHERE control = 'PAUSED' AND error = 'identity status unavailable';
