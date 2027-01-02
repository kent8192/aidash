ALTER TABLE public.tenant_dependency_policies ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_dependency_policies FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_dependency_policies AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_dependency_exceptions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_dependency_exceptions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_dependency_exceptions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_images ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_images FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_images AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.workspace_image_approvals ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_image_approvals FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.workspace_image_approvals AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.dependency_evidence ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.dependency_evidence FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.dependency_evidence AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_image_inspections ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_image_inspections FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_image_inspections AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_image_decisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_image_decisions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_image_decisions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_inspection_usage ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_inspection_usage FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_inspection_usage AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_audit_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_audit_events FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_audit_events AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
