-- #2016 PR 8 (ADR 0233) reverse: the table goes with its constraints, indexes and policy.
SET LOCAL aidash.scope = 'deployment';

DROP POLICY tenant_isolation ON public.card_judge_requests;
