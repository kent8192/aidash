-- Exception (documented): workspaces/0089_task_plan_node_stops was database_only, so MigrationState has no
-- model snapshot for Operation::DropTable to reconstruct task_plan_node_stops on rollback; recreate it here.
CREATE TABLE task_plan_node_stops (
    task_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    card_id uuid NOT NULL,
    conductor_run_id uuid NOT NULL,
    retry_at timestamptz NOT NULL,
    confirmed_at timestamptz,
    CONSTRAINT task_plan_node_stops_tenant_fkey FOREIGN KEY (tenant) REFERENCES tenants (name) ON DELETE NO ACTION ON UPDATE NO ACTION
);
CREATE INDEX task_plan_node_stops_due ON task_plan_node_stops (retry_at, task_id) WHERE confirmed_at IS NULL;
ALTER TABLE public.task_plan_node_stops ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.task_plan_node_stops FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.task_plan_node_stops AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
