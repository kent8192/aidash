CREATE UNIQUE INDEX duty_seats_open_name ON public.duty_seats (tenant, thread_id, name) WHERE ended_at IS NULL AND settled_at IS NULL;
CREATE INDEX duty_seats_unsettled ON public.duty_seats (created_at) WHERE settled_at IS NULL;
CREATE INDEX duty_seats_duty ON public.duty_seats (tenant, duty_id);
ALTER TABLE public.duty_seats ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.duty_seats FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.duty_seats AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
