DROP POLICY tenant_isolation ON public.drive_index_builds;
ALTER TABLE public.drive_index_builds NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.drive_index_builds DISABLE ROW LEVEL SECURITY;
