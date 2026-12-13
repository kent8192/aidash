-- Attach monotonic sequence default after AlterColumn so AlterColumn cannot strip it.
ALTER TABLE duty_events ALTER COLUMN seq SET DEFAULT nextval('duty_events_seq');
ALTER SEQUENCE duty_events_seq OWNED BY duty_events.seq;

-- Allow topic triggers and while_busy modes while keeping latest_per_key exclusive to topic triggers.
ALTER TABLE duty_triggers DROP CONSTRAINT IF EXISTS duty_triggers_kind_check;
ALTER TABLE duty_triggers ADD CONSTRAINT duty_triggers_kind_check CHECK (
    kind IN ('webhook', 'duty_completed', 'node_event', 'topic')
    AND (kind = 'duty_completed') = (source_duty_id IS NOT NULL)
    AND source_duty_id IS DISTINCT FROM duty_id
    AND (from_node IS NULL OR kind = 'node_event')
    AND (kind = 'topic') = (node IS NOT NULL AND topic IS NOT NULL)
);
ALTER TABLE duty_triggers ADD CONSTRAINT duty_triggers_while_busy_check CHECK (
    while_busy IN ('skip', 'all', 'latest_per_key')
    AND (while_busy <> 'latest_per_key' OR kind = 'topic')
);

-- Allow durable event outcomes (pending, superseded, filtered) and event sources.
ALTER TABLE duty_events DROP CONSTRAINT IF EXISTS duty_events_outcome_check;
ALTER TABLE duty_events ADD CONSTRAINT duty_events_outcome_check CHECK (
    outcome IN ('pending', 'superseded', 'filtered', 'started', 'delivered', 'skipped', 'failed', 'routing', 'dropped', 'acted')
);
ALTER TABLE duty_events ADD CONSTRAINT duty_events_source_check CHECK (
    source IN ('webhook', 'duty_completed', 'node_event', 'watcher', 'topic', 'delayed')
);

-- Carry duty_pending_events rows into duty_events as pending in FIFO order and drop duty_pending_events.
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

DROP TABLE duty_pending_events;

-- Partial indexes for pending FIFO/retry processing, idempotent intake, and topic fanout.
CREATE INDEX duty_events_pending_duty_seq ON duty_events (tenant, duty_id, seq) WHERE outcome = 'pending';
CREATE INDEX duty_events_pending_retry ON duty_events (next_retry_at, seq) WHERE outcome = 'pending' AND next_retry_at IS NOT NULL;
CREATE UNIQUE INDEX duty_events_event_id_uniq ON duty_events (tenant, duty_id, event_id) WHERE redelivered_from IS NULL;
CREATE INDEX duty_triggers_topic_lookup ON duty_triggers (tenant, node, topic) WHERE kind = 'topic';
