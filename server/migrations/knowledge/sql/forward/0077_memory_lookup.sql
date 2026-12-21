-- Reinhardt cannot express forced RLS or Tenant policies.
ALTER TABLE public.memory_document_reads ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_document_reads FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_document_reads AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_remote_document_reads ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_remote_document_reads FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_remote_document_reads AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_synonyms ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_synonyms FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_synonyms AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
