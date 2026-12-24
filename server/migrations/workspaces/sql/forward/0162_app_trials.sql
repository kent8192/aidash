-- App Trials (#1658 decision 44). Raw SQL (DDL that cannot enter the model
-- state): the tenant foreign key, one trial of a version per person, and row
-- level security.
ALTER TABLE public.app_trials ADD CONSTRAINT app_trials_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
ALTER TABLE public.app_trials
    ADD CONSTRAINT app_trials_person_version_key UNIQUE (tenant, subject, app_id, version);
ALTER TABLE public.app_trials ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.app_trials FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.app_trials AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
