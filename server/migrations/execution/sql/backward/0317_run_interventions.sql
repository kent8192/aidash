SET LOCAL aidash.scope = 'deployment';
DROP POLICY tenant_isolation ON public.run_interventions;
DROP POLICY tenant_isolation ON public.card_intervention_requests;
