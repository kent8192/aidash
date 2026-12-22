-- Row-level security and the data backfill of existing reservations have no
-- typed migration operation. Existing reservations are object or tus
-- reservations, told apart by their transfer ID.
SET LOCAL aidash.scope = 'deployment';
UPDATE public.core_blob_uploads
	SET purpose = CASE WHEN tus_id IS NULL THEN 'object' ELSE 'tus' END
	WHERE purpose IS NULL;
ALTER TABLE public.core_blob_deletions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.core_blob_deletions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.core_blob_deletions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
