ALTER TABLE public.execution_task_layer_commands ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_layer_commands FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_task_layer_commands AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.execution_layer_stint_ends ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_layer_stint_ends FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_layer_stint_ends AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
-- A Stint end is an event for the Task Layer state machine (#1731). The
-- trigger only records that the Stint ended; the server decides whether a
-- checkpoint follows.
DROP TRIGGER aidash_enqueue_layer_checkpoint ON public.stints;
DROP FUNCTION public.aidash_enqueue_layer_checkpoint();
CREATE FUNCTION public.aidash_record_stint_end() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO public.execution_layer_stint_ends (id,tenant,scratch_space_id,layer_id,ended_at)
    SELECT NEW.id,l.tenant,l.scratch_space_id,l.id,NEW.ended_at
    FROM public.task_executions r
    JOIN public.execution_task_layers l ON l.tenant = r.tenant AND l.task_id = r.task_id
    WHERE r.id = NEW.run_id
    ON CONFLICT (id) DO NOTHING;
    RETURN NULL;
END;
$$;
CREATE TRIGGER aidash_record_stint_end AFTER UPDATE OF ended_at ON public.stints
    FOR EACH ROW WHEN (OLD.ended_at IS NULL AND NEW.ended_at IS NOT NULL)
    EXECUTE FUNCTION public.aidash_record_stint_end();
