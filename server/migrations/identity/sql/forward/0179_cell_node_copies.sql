ALTER TABLE public.cell_home_revisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.cell_home_revisions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.cell_home_revisions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.cell_node_copies ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.cell_node_copies FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.cell_node_copies AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

-- A gateway receives a boolean, never Directory access or a grant on receipts.
CREATE FUNCTION public.aidash_node_writable(t text, n text) RETURNS boolean
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT (t = public.aidash_scope_tenant() OR public.aidash_deployment_scope()) AND NOT EXISTS (
        SELECT 1 FROM public.cell_node_copies
        WHERE tenant = t AND node = n AND (phase <> 'active' OR home_seen_at IS NULL
            OR home_seen_at <= clock_timestamp() - interval '5 seconds')
    )
$$;
