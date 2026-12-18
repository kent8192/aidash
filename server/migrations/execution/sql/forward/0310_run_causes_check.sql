-- #1848: a Run's causes must decode as an object (`null` is valid JSON).
-- Raw SQL: a check constraint the model cannot declare.
SET LOCAL aidash.scope = 'deployment';
ALTER TABLE public.task_executions
    ADD CONSTRAINT task_executions_causes_object CHECK (jsonb_typeof(causes) = 'object');
