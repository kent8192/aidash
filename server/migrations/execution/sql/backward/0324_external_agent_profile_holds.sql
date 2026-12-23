DROP POLICY tenant_isolation ON public.external_agent_aimd_signals;
ALTER TABLE public.external_agent_aimd_signals NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_aimd_signals DISABLE ROW LEVEL SECURITY;

DROP POLICY tenant_isolation ON public.external_agent_profile_waits;
ALTER TABLE public.external_agent_profile_waits NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_profile_waits DISABLE ROW LEVEL SECURITY;

DROP POLICY tenant_isolation ON public.external_agent_profiles;
ALTER TABLE public.external_agent_profiles NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_profiles DISABLE ROW LEVEL SECURITY;
