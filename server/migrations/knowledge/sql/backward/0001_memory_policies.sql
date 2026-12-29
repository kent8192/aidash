DROP POLICY workspace_isolation ON public.memory_notes;
ALTER TABLE public.memory_notes NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_notes DISABLE ROW LEVEL SECURITY;
