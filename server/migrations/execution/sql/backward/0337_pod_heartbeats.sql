-- Reversing the trigger must preserve the last lease of each live incarnation.
SET LOCAL aidash.scope = 'deployment';
LOCK TABLE public.execution_task_pods, public.execution_task_layers, public.execution_pod_heartbeats IN ACCESS EXCLUSIVE MODE;
DROP TRIGGER aidash_pod_heartbeat_slot ON public.execution_task_pods;
DROP FUNCTION public.aidash_pod_heartbeat_slot();
UPDATE public.execution_task_pods p SET lease_expires_at = GREATEST(p.lease_expires_at, h.lease_expires_at),
    last_active_at = GREATEST(p.last_active_at, h.observed_at)
FROM public.execution_pod_heartbeats h
WHERE p.id = h.pod_id AND p.tenant = h.tenant AND p.generation = h.generation;
UPDATE public.execution_task_layers l SET last_active_at = GREATEST(l.last_active_at, h.observed_at)
FROM public.execution_pod_heartbeats h JOIN public.execution_task_pods p
    ON p.id = h.pod_id AND p.tenant = h.tenant AND p.generation = h.generation
WHERE p.layer_id = l.id AND p.tenant = l.tenant;
ALTER TABLE public.execution_pod_heartbeats
    DROP CONSTRAINT execution_pod_heartbeats_pod_fk;
ALTER TABLE public.execution_task_pods
    DROP CONSTRAINT execution_task_pods_heartbeat_key;
