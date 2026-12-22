ALTER TABLE public.execution_task_settlements
    ALTER COLUMN created_at SET DEFAULT CURRENT_TIMESTAMP;

CREATE UNIQUE INDEX execution_task_settlements_attempt_id_uidx
    ON public.execution_task_settlements (tenant, attempt_id)
    WHERE attempt_id IS NOT NULL;

CREATE INDEX execution_task_settlements_task_idx
    ON public.execution_task_settlements (tenant, task_id, settled_at DESC);

CREATE INDEX execution_task_settlements_run_idx
    ON public.execution_task_settlements (tenant, run_id, settled_at DESC);

ALTER TABLE public.execution_task_settlements ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_settlements FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_task_settlements AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.execution_external_effect_acknowledgements ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_external_effect_acknowledgements FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_external_effect_acknowledgements AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
