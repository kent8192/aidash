DROP TRIGGER aidash_record_stint_end ON public.stints;
DROP FUNCTION public.aidash_record_stint_end();
CREATE FUNCTION public.aidash_enqueue_layer_checkpoint() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO public.execution_layer_checkpoints
        (id,tenant,scratch_space_id,layer_id,pod_id,pod_generation,task_generation,ended_at,retry_at,state)
    SELECT NEW.id,p.tenant,p.scratch_space_id,l.id,p.id,p.generation,l.task_generation,NEW.ended_at,NEW.ended_at,CASE WHEN p.state = 'lost' THEN 'lost' ELSE 'pending' END
    FROM public.task_executions r
    JOIN public.execution_task_layers l ON l.tenant = r.tenant AND l.task_id = r.task_id
    JOIN public.execution_task_pods p ON p.layer_id = l.id
    WHERE r.id = NEW.run_id AND p.state IN ('running','provisioning','stopped','lost')
    ON CONFLICT (id) DO NOTHING;
    RETURN NULL;
END;
$$;
CREATE TRIGGER aidash_enqueue_layer_checkpoint AFTER UPDATE OF ended_at ON public.stints
    FOR EACH ROW WHEN (OLD.ended_at IS NULL AND NEW.ended_at IS NOT NULL)
    EXECUTE FUNCTION public.aidash_enqueue_layer_checkpoint();
DROP POLICY tenant_isolation ON public.execution_layer_stint_ends;
ALTER TABLE public.execution_layer_stint_ends NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_layer_stint_ends DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.execution_task_layer_commands;
ALTER TABLE public.execution_task_layer_commands NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_layer_commands DISABLE ROW LEVEL SECURITY;
