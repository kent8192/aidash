-- #1847 reverse: the table goes with its constraints and policy.
SET LOCAL aidash.scope = 'deployment';

-- Keep the heartbeat stable through the reverse DDL. The migration
-- executor drops the table immediately after this RunSQL operation.
LOCK TABLE public.scratch_space_heartbeats IN ACCESS EXCLUSIVE MODE;
UPDATE public.scratch_spaces AS s
SET last_used_at = GREATEST(s.last_used_at, h.last_used_at)
FROM public.scratch_space_heartbeats AS h
WHERE s.tenant = h.tenant AND s.id = h.space_id;

DROP POLICY tenant_isolation ON public.scratch_space_heartbeats;
