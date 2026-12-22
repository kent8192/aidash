-- ADR 0240 reverse: the table goes with its constraints, index and policy.
SET LOCAL aidash.scope = 'deployment';

DROP POLICY tenant_isolation ON public.conductor_request_ledgers;
DROP INDEX public.conductor_request_ledgers_sweep;
