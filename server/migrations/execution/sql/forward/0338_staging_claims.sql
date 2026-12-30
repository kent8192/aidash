-- Raw DDL for the composite Space reference and forced row security.
ALTER TABLE public.execution_staging_claims
    ADD CONSTRAINT execution_staging_claims_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name),
    ADD CONSTRAINT execution_staging_claims_space_fk FOREIGN KEY (tenant, scratch_space_id)
        REFERENCES public.scratch_spaces(tenant, id) ON DELETE CASCADE;
ALTER TABLE public.execution_staging_claims ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_staging_claims FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_staging_claims AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
