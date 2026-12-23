-- #1848 reverse: a Run's one `error` text takes back its wait, or its end.
-- Raw SQL: a data copy. Reinhardt's RunRust never runs (reinhardt-web #6958).
SET LOCAL aidash.scope = 'deployment';
UPDATE "task_executions" SET "error" = COALESCE(
	"causes" -> 'current_wait' ->> 'detail',
	"causes" -> 'terminal_cause' ->> 'detail')
WHERE COALESCE(
	"causes" -> 'current_wait' ->> 'detail',
	"causes" -> 'terminal_cause' ->> 'detail') IS NOT NULL;
-- Restore warnings beside any wait or terminal reason. Existing details
-- can already contain the exact note from before the upgrade.
WITH notes AS (
    SELECT r.tenant, r.id, item.position, 'Tool ' || (item.call->>'tool') ||
        ' did not record its outcome before the Run ' ||
        CASE WHEN (item.call->>'moved_on')::boolean THEN 'moved on' ELSE 'stopped' END ||
        ' and may have partly happened.' AS note
    FROM task_executions r
    CROSS JOIN LATERAL jsonb_array_elements(r.causes->'unrecorded_calls')
        WITH ORDINALITY AS item(call, position)
)
UPDATE task_executions r SET error = concat_ws(' ', nullif(r.error, ''), (
    SELECT string_agg(note, ' ' ORDER BY position) FROM notes n
    WHERE (n.tenant, n.id) = (r.tenant, r.id) AND strpos(COALESCE(r.error, ''), note) = 0
)) WHERE r.causes ? 'unrecorded_calls'
    -- Legacy resume queries compare the whole marker. The durable warning
    -- stays in invocations (UNRECORDED and not replay_safe) for these Runs.
    AND NOT (r.control = 'PAUSED' AND r.error IS NOT NULL);
-- `error` is back; so is the partial index of Runs paused for an identity
-- check (execution/0003, renamed by 0150).
CREATE INDEX dashboard_status_waiting_task_executions ON public.task_executions (id)
    WHERE control = 'PAUSED' AND error = 'identity status unavailable';

-- Older receivers compare the entire retained Activation. Its error was
-- either null or the fixed sentence, including when no Run survived purge.
-- Some partial histories have not installed identity/0064 yet.
DO $receipts$
BEGIN
    IF to_regclass('public.authorization_remote_terminal_receipts') IS NOT NULL THEN
        UPDATE public.authorization_remote_terminal_receipts AS receipt
        SET activation = (activation - 'causes') || jsonb_build_object(
            'error', CASE WHEN COALESCE(
                (SELECT run.error IS NOT NULL FROM public.task_executions AS run
                 WHERE run.id = receipt.id AND run.tenant = receipt.tenant),
                activation #>> '{causes,terminal_cause,kind}' IS NOT NULL
            ) THEN 'Remote execution requires attention.' END)
        WHERE activation ? 'causes' AND NOT (activation ? 'error');
    END IF;
END
$receipts$;
