-- #1848 reverse: the backfill's reverse restores the index on `error`.
SET LOCAL aidash.scope = 'deployment';
DROP INDEX public.dashboard_status_waiting_task_executions;
