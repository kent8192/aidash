-- The older schema reads every row as a cap in force. A cleared cap must not
-- come back, so its row goes, as clearing it deleted the row there.
SET LOCAL aidash.scope = 'deployment';
DELETE FROM public.thread_queue_limits WHERE cleared;
