ALTER TABLE public.collections ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.collections FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.collections AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.collection_rules ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.collection_rules FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.collection_rules AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.collection_records ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.collection_records FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.collection_records AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.collection_record_versions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.collection_record_versions FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.collection_record_versions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.collection_unique_values ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.collection_unique_values FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.collection_unique_values AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
