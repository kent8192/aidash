-- A data backfill has no typed migration operation. Existing checkpoint
-- waits become the checkpoint category; they pin no checkpoint, so they keep
-- the capacity deadline until a placement attempt pins one.
SET LOCAL aidash.scope = 'deployment';
UPDATE public.execution_task_capacity_waits
	SET category = 'checkpoint'
	WHERE kind = 'checkpoint';
