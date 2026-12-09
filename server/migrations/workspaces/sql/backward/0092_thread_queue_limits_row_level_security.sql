DROP POLICY tenant_isolation ON public.thread_queue_limits;
ALTER TABLE public.thread_queue_limits NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.thread_queue_limits DISABLE ROW LEVEL SECURITY;
