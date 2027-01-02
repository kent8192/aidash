ALTER TABLE public.inference_attempts ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.inference_attempts FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.inference_attempts AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.external_operations ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.external_operations FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.external_operations AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.tool_consents ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tool_consents FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.tool_consents AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.egress_grants ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.egress_grants FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.egress_grants AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
