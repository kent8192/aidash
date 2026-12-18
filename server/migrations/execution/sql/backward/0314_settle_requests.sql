-- #1847 reverse: the table goes with its constraints, index and policy.
SET LOCAL aidash.scope = 'deployment';

DROP POLICY tenant_isolation ON public.settle_requests;
