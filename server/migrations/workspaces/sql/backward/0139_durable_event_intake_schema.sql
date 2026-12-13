DROP INDEX IF EXISTS duty_triggers_topic_lookup;
DROP INDEX IF EXISTS duty_events_event_id_uniq;
DROP INDEX IF EXISTS duty_events_pending_retry;
DROP INDEX IF EXISTS duty_events_pending_duty_seq;

CREATE TABLE duty_pending_events (
    id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    duty_id uuid NOT NULL,
    trigger_id uuid,
    received_at timestamptz NOT NULL,
    payload jsonb NOT NULL,
    CONSTRAINT duty_pending_events_tenant_fkey FOREIGN KEY (tenant) REFERENCES tenants (name) ON DELETE CASCADE ON UPDATE RESTRICT,
    CONSTRAINT duty_pending_events_duty_fkey FOREIGN KEY (tenant, duty_id) REFERENCES duties (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    CONSTRAINT duty_pending_events_trigger_fkey FOREIGN KEY (tenant, trigger_id) REFERENCES duty_triggers (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT
);
CREATE INDEX duty_pending_events_by_duty ON duty_pending_events (tenant, duty_id);
CREATE INDEX duty_pending_events_by_trigger ON duty_pending_events (tenant, trigger_id) WHERE trigger_id IS NOT NULL;
ALTER TABLE public.duty_pending_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.duty_pending_events FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.duty_pending_events AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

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

ALTER TABLE duty_events DROP CONSTRAINT IF EXISTS duty_events_source_check;
ALTER TABLE duty_events DROP CONSTRAINT IF EXISTS duty_events_outcome_check;
ALTER TABLE duty_events ADD CONSTRAINT duty_events_outcome_check CHECK (
    outcome IN ('started', 'delivered', 'skipped', 'failed', 'routing', 'dropped', 'acted')
);

ALTER TABLE duty_triggers DROP CONSTRAINT IF EXISTS duty_triggers_while_busy_check;
ALTER TABLE duty_triggers DROP CONSTRAINT IF EXISTS duty_triggers_kind_check;
ALTER TABLE duty_triggers ADD CONSTRAINT duty_triggers_kind_check CHECK (
    kind IN ('webhook', 'duty_completed', 'node_event')
    AND (kind = 'duty_completed') = (source_duty_id IS NOT NULL)
    AND source_duty_id IS DISTINCT FROM duty_id
    AND (from_node IS NULL OR kind = 'node_event')
);

ALTER TABLE duty_events ALTER COLUMN seq DROP DEFAULT;
ALTER SEQUENCE duty_events_seq OWNED BY NONE;
