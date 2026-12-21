-- #1848 reverse.
SET LOCAL aidash.scope = 'deployment';
ALTER TABLE public.task_executions DROP CONSTRAINT task_executions_causes_object;
