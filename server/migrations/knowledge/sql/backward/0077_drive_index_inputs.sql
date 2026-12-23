DROP POLICY tenant_isolation ON public.drive_index_inputs;
ALTER TABLE public.drive_index_inputs NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.drive_index_inputs DISABLE ROW LEVEL SECURITY;
