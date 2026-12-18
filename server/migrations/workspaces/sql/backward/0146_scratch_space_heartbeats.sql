-- #1847 reverse: the table goes with its constraints and policy.
SET LOCAL aidash.scope = 'deployment';

DROP POLICY tenant_isolation ON public.scratch_space_heartbeats;
