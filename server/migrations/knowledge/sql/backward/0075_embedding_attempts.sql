DROP POLICY tenant_isolation ON public.embedding_attempts;
ALTER TABLE public.embedding_attempts NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.embedding_attempts DISABLE ROW LEVEL SECURITY;
