-- Reinhardt has no typed operation to move duty_pending_events rows into duty_events and resequence.
SET LOCAL aidash.scope = 'deployment';
INSERT INTO duty_events (
    id, tenant, thread_id, duty_id, trigger_id, received_at, payload, outcome,
    source, event_id, chain_depth, attempts, payload_bytes, payload_visible
)
SELECT
    p.id,
    p.tenant,
    d.thread_id,
    p.duty_id,
    COALESCE(p.trigger_id, p.duty_id),
    p.received_at,
    p.payload,
    'pending',
    CASE
        WHEN p.trigger_id IS NULL THEN 'watcher'
        ELSE COALESCE(t.kind, 'duty_completed')
    END,
    p.id,
    0,
    0,
    octet_length(p.payload::text)::bigint,
    true
FROM duty_pending_events AS p
JOIN duties AS d ON d.tenant = p.tenant AND d.id = p.duty_id
LEFT JOIN duty_triggers AS t ON t.tenant = p.tenant AND t.id = p.trigger_id
ORDER BY p.received_at, p.id;

WITH ordered AS (
    SELECT id, row_number() OVER (ORDER BY received_at, id) AS n
    FROM duty_events
)
UPDATE duty_events AS e
SET seq = ordered.n
FROM ordered
WHERE e.id = ordered.id;

SELECT setval('duty_events_seq', COALESCE((SELECT MAX(seq) FROM duty_events), 0) + 1, false);
