-- Reinhardt cannot express composite tenant references, partial indexes,
-- cross-column checks or PostgreSQL FORCE RLS policies (ADR 0227).
SET LOCAL aidash.scope = 'deployment';

ALTER TABLE public.run_interventions
 ADD CONSTRAINT run_interventions_run_fkey FOREIGN KEY (tenant, run_id)
 REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
 ADD CHECK (generation > 0);
ALTER TABLE public.run_interventions ADD CONSTRAINT run_interventions_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
ALTER TABLE public.run_interventions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_interventions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.run_interventions AS PERMISSIVE FOR ALL TO PUBLIC
 USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
 WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.card_intervention_requests
 ADD CONSTRAINT card_intervention_requests_run_fkey FOREIGN KEY (tenant, run_id)
 REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
 ADD CHECK (generation > 0);
ALTER TABLE public.card_intervention_requests ADD CONSTRAINT card_intervention_requests_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
ALTER TABLE public.card_intervention_requests ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.card_intervention_requests FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.card_intervention_requests AS PERMISSIVE FOR ALL TO PUBLIC
 USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
 WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.run_interventions
 ADD CHECK (state IN ('open','resolved','superseded')),
 ADD UNIQUE (tenant, run_id, generation);
CREATE UNIQUE INDEX run_interventions_open_idx ON public.run_interventions (tenant, run_id) WHERE state = 'open';
CREATE INDEX run_interventions_lookup_idx ON public.run_interventions (run_id, generation DESC);
CREATE INDEX run_interventions_active_idx ON public.run_interventions (run_id) WHERE state = 'open';
ALTER TABLE public.card_intervention_requests
 ADD CHECK (change_kind IN ('open','resolved','superseded')),
 ADD UNIQUE (tenant, intervention_id, generation, change_kind);
CREATE INDEX card_intervention_requests_run_idx ON public.card_intervention_requests (tenant, run_id);
CREATE INDEX card_intervention_requests_pending_idx ON public.card_intervention_requests (card_id, run_id, generation DESC) WHERE NOT obsolete;
