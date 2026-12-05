DROP POLICY tenant_isolation ON public.external_agent_exchanges;
ALTER TABLE public.external_agent_exchanges NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_exchanges DISABLE ROW LEVEL SECURITY;
