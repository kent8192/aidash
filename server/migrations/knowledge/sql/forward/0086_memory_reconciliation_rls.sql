ALTER TABLE public.memory_fact_supersessions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_fact_supersessions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_fact_supersessions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_fact_supersession_sources ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_fact_supersession_sources FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_fact_supersession_sources AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_fact_undo_pins ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_fact_undo_pins FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_fact_undo_pins AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_reconciliation_states ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_reconciliation_states FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_reconciliation_states AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_verified_counter_evidence ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_verified_counter_evidence FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_verified_counter_evidence AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
