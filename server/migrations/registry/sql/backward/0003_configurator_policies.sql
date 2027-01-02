DROP POLICY tenant_isolation ON public.configurator_models;
ALTER TABLE public.configurator_models NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.configurator_models DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.configurator_messages;
ALTER TABLE public.configurator_messages NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.configurator_messages DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.configurator_sessions;
ALTER TABLE public.configurator_sessions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.configurator_sessions DISABLE ROW LEVEL SECURITY;
