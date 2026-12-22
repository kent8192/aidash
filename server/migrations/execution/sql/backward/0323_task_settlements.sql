DROP POLICY tenant_isolation ON public.execution_external_effect_acknowledgements;
ALTER TABLE public.execution_external_effect_acknowledgements NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_external_effect_acknowledgements DISABLE ROW LEVEL SECURITY;

DROP POLICY tenant_isolation ON public.execution_task_settlements;
ALTER TABLE public.execution_task_settlements NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_settlements DISABLE ROW LEVEL SECURITY;

DROP INDEX public.execution_task_settlements_run_idx;
DROP INDEX public.execution_task_settlements_task_idx;
DROP INDEX public.execution_task_settlements_attempt_id_uidx;
