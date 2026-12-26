-- Raw DDL for tenant isolation and the incarnation trigger. A separate
-- heartbeat must exist before the first renewal, since an insert checking
-- the Pod foreign key would wait for a transaction holding the Pod.
ALTER TABLE public.execution_pod_heartbeats
    ADD CONSTRAINT execution_pod_heartbeats_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name),
    ADD CONSTRAINT execution_pod_heartbeats_space_fk FOREIGN KEY (tenant, scratch_space_id)
        REFERENCES public.scratch_spaces(tenant, id) ON DELETE CASCADE,
    ADD CONSTRAINT execution_pod_heartbeats_pod_fk FOREIGN KEY (tenant, scratch_space_id, pod_id)
        REFERENCES public.execution_task_pods(tenant, scratch_space_id, id) ON DELETE CASCADE;
ALTER TABLE public.execution_pod_heartbeats ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_pod_heartbeats FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_pod_heartbeats AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

CREATE FUNCTION public.aidash_pod_heartbeat_slot() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.generation <> OLD.generation THEN
        DELETE FROM public.execution_pod_heartbeats WHERE pod_id = OLD.id;
    END IF;
    IF NEW.state IN ('running', 'pooled') THEN
        INSERT INTO public.execution_pod_heartbeats (pod_id, tenant, scratch_space_id, generation)
        VALUES (NEW.id, NEW.tenant, NEW.scratch_space_id, NEW.generation)
        ON CONFLICT (pod_id) DO NOTHING;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER aidash_pod_heartbeat_slot AFTER INSERT OR UPDATE OF generation, state
    ON public.execution_task_pods FOR EACH ROW EXECUTE FUNCTION public.aidash_pod_heartbeat_slot();
