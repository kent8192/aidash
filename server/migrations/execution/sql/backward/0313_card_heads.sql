-- #1847 reverse: the table goes with its constraint and policy.
SET LOCAL aidash.scope = 'deployment';

DROP POLICY tenant_isolation ON public.card_heads;
