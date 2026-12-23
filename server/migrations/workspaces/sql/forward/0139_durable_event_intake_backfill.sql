-- Backfill new NOT NULL columns on existing triggers and events before setting NOT NULL constraints.
SET LOCAL aidash.scope = 'deployment';
UPDATE duty_triggers SET while_busy = 'skip' WHERE while_busy IS NULL;
UPDATE duty_triggers SET allow_own_events = false WHERE allow_own_events IS NULL;

UPDATE duty_events AS e
SET
    source = CASE
        WHEN e.trigger_id = e.duty_id THEN 'watcher'
        ELSE COALESCE(
            (SELECT t.kind FROM duty_triggers t WHERE t.tenant = e.tenant AND t.id = e.trigger_id),
            'webhook'
        )
    END,
    event_id = e.id,
    chain_depth = 0,
    attempts = 0,
    payload_bytes = octet_length(e.payload::text)::bigint,
    payload_visible = true
WHERE e.source IS NULL;

CREATE SEQUENCE IF NOT EXISTS duty_events_seq;

WITH ordered AS (
    SELECT id, row_number() OVER (ORDER BY received_at, id) AS n
    FROM duty_events
)
UPDATE duty_events AS e
SET seq = ordered.n
FROM ordered
WHERE e.id = ordered.id;

SELECT setval('duty_events_seq', COALESCE((SELECT MAX(seq) FROM duty_events), 0) + 1, false);
