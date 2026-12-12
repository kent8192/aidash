DROP POLICY tenant_isolation ON public.cell_home_revisions;
ALTER TABLE public.cell_home_revisions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.cell_home_revisions DISABLE ROW LEVEL SECURITY;


DROP FUNCTION public.aidash_node_writable(text,text);
DROP POLICY tenant_isolation ON public.cell_node_copies;
ALTER TABLE public.cell_node_copies NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.cell_node_copies DISABLE ROW LEVEL SECURITY;
