DROP POLICY tenant_isolation ON public.authorization_decision_counts;
ALTER TABLE public.authorization_decision_counts NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.authorization_decision_counts DISABLE ROW LEVEL SECURITY;
