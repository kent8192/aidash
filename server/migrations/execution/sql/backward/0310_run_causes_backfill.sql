-- #1848 reverse: a Run's one `error` text takes back its wait, or its end.
-- Raw SQL: a data copy. Reinhardt's RunRust never runs (reinhardt-web #6958).
SET LOCAL aidash.scope = 'deployment';
UPDATE "task_executions" SET "error" = COALESCE(
	"causes" -> 'current_wait' ->> 'detail',
	"causes" -> 'terminal_cause' ->> 'detail')
WHERE COALESCE(
	"causes" -> 'current_wait' ->> 'detail',
	"causes" -> 'terminal_cause' ->> 'detail') IS NOT NULL;
