DROP POLICY tenant_isolation ON public.app_request_keys;
ALTER TABLE public.app_request_keys NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.app_request_keys DISABLE ROW LEVEL SECURITY;
