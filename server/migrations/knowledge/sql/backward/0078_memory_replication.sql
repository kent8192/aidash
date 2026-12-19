DROP POLICY tenant_isolation ON public.memory_replica_states;
ALTER TABLE public.memory_replica_states NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_replica_states DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.memory_cell_watermarks;
ALTER TABLE public.memory_cell_watermarks NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_cell_watermarks DISABLE ROW LEVEL SECURITY;
