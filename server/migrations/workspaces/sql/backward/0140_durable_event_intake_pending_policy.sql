-- Exception (documented): workspaces/0065_duty_pending_events was database_only, so MigrationState has no
-- model snapshot for Operation::DropTable to reconstruct duty_pending_events on rollback; recreate it here.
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
