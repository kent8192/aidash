-- #1847 (ADR 0222): a Run that held Card work does not settle it itself. It
-- leaves one Settle Request and waits (Settle Wait); the Card Writer handles
-- the Card's requests in arrival order, one per transaction. A request that
-- kept failing stays, with `failed_at`, for diagnosis.
--
-- Raw SQL (DDL the framework cannot express): tenant-scoped foreign keys and
-- row level security.
SET LOCAL aidash.scope = 'deployment';

-- An arrival time the model leaves to the database.
ALTER TABLE public.settle_requests ALTER COLUMN created_at SET DEFAULT CURRENT_TIMESTAMP;

ALTER TABLE public.settle_requests
    ADD CONSTRAINT settle_requests_task_executions_fkey FOREIGN KEY (tenant, run_id)
        REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT settle_requests_threads_fkey FOREIGN KEY (tenant, card_id)
        REFERENCES public.threads (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT settle_requests_counts CHECK (attempts >= 0 AND failures >= 0),
    ADD CONSTRAINT settle_requests_abandon_array CHECK (jsonb_typeof(abandon) = 'array');
ALTER TABLE public.settle_requests ADD CONSTRAINT settle_requests_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
CREATE INDEX settle_requests_card_order_idx ON public.settle_requests (card_id, created_at, run_id)
    WHERE failed_at IS NULL;
ALTER TABLE public.settle_requests ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.settle_requests FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.settle_requests AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
