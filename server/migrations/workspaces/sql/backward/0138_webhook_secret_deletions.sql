DROP POLICY tenant_isolation ON public.duty_webhook_secret_deletions;
ALTER TABLE public.duty_webhook_secret_deletions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.duty_webhook_secret_deletions DISABLE ROW LEVEL SECURITY;
