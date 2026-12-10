ALTER TABLE public.subnode_journal_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.subnode_journal_events FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.subnode_journal_events AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.subnode_journal_items ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.subnode_journal_items FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.subnode_journal_items AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.subnode_journal_participants ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.subnode_journal_participants FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.subnode_journal_participants AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
