DROP POLICY workspace_isolation ON public.workspace_files;
ALTER TABLE public.workspace_files NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_files DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.uploads;
ALTER TABLE public.uploads NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.uploads DISABLE ROW LEVEL SECURITY;
