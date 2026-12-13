-- Restore pending outbox rows and remove intake-only rows across all Tenants before check reversal.
SET LOCAL aidash.scope = 'deployment';
INSERT INTO duty_pending_events (id, tenant, duty_id, trigger_id, received_at, payload)
SELECT
    e.id,
    e.tenant,
    e.duty_id,
    CASE WHEN e.source = 'watcher' THEN NULL ELSE e.trigger_id END,
    e.received_at,
    e.payload
FROM duty_events AS e
WHERE e.outcome = 'pending'
  AND e.source IN ('watcher', 'duty_completed', 'webhook', 'node_event')
  AND (
      e.source = 'watcher'
      OR EXISTS (SELECT 1 FROM duty_triggers t WHERE t.tenant = e.tenant AND t.id = e.trigger_id)
  );

DELETE FROM duty_events WHERE outcome IN ('pending', 'superseded', 'filtered') OR source IN ('topic', 'delayed');
DELETE FROM duty_triggers WHERE kind = 'topic';
