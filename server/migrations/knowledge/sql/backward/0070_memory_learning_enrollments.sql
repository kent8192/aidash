DROP POLICY tenant_isolation ON public.memory_learning_enrollments;
ALTER TABLE public.memory_learning_enrollments NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_learning_enrollments DISABLE ROW LEVEL SECURITY;
