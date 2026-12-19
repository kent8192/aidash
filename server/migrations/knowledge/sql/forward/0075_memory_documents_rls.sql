ALTER TABLE public.memory_documents ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_documents FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_documents AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_document_versions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_document_versions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_document_versions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_amendments ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_amendments FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_amendments AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_sources ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_sources FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_sources AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_sharing_grants ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_sharing_grants FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_sharing_grants AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_document_sources ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_document_sources FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_document_sources AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_revocation_fences ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_revocation_fences FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_revocation_fences AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
