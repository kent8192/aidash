DROP POLICY tenant_isolation ON public.drive_index_parts;
ALTER TABLE public.drive_index_parts NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.drive_index_parts DISABLE ROW LEVEL SECURITY;
