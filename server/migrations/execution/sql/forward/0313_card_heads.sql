-- #1847 (ADR 0222): a Card's team state has one writer at a time. The writer
-- holds the Card's head row; every other writer waits for it there instead
-- of refusing on the Card's Thread row without waiting. The Thread answers
-- only whether the Card exists and is closed. The head holds no state.
--
-- Raw SQL (DDL the framework cannot express): the primary key that is also a
-- tenant-scoped foreign key, and row level security.
SET LOCAL aidash.scope = 'deployment';

ALTER TABLE public.card_heads
    ADD CONSTRAINT card_heads_threads_fkey FOREIGN KEY (tenant, card_id)
        REFERENCES public.threads (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT;
ALTER TABLE public.card_heads ADD CONSTRAINT card_heads_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
ALTER TABLE public.card_heads ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.card_heads FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.card_heads AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
