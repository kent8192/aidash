-- #1848: Runs paused for an identity check, found by their wait's kind now
-- that the `error` text (and the partial index on it) is gone.
-- Raw SQL: a partial index on a JSON expression.
SET LOCAL aidash.scope = 'deployment';
CREATE INDEX dashboard_status_waiting_task_executions ON public.task_executions (id)
    WHERE control = 'PAUSED' AND (causes -> 'current_wait' ->> 'kind') = 'identity_status';
