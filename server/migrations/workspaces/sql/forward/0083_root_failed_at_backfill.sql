-- Existing failed conducted Threads keep the failure time their recorded
-- transition history holds. The trigger could not have run before this
-- migration, and a deployment that already has such Threads must not start
-- every 30-day clock now. A Root with no recorded failure has no older time to
-- keep, so its 30 days start now.
SET LOCAL aidash.scope = 'deployment';
UPDATE threads t
SET root_failed_at = COALESCE(
    (SELECT max(e.created_at)
     FROM events e
     WHERE e.thread_id = t.id
       AND e.kind IN ('task.updated', 'task.failed')
       AND COALESCE(e.data->'task'->>'id', e.data->>'id') = k.id::text
       AND COALESCE(e.data->'task'->>'status', e.data->>'status') = 'FAILED'),
    now())
FROM tasks k
WHERE k.thread_id = t.id
  AND k.parent_id IS NULL
  AND k.status = 'FAILED'
  AND t.conducted
  AND t.root_failed_at IS NULL;
