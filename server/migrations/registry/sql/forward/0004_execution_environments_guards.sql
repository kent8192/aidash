-- Append-only guards for tenant_audit_events (ADR 0295 contracts.md #2).
-- UPDATE is always refused via aidash_refuse_change.
-- Direct DELETE is refused while the parent Tenant row still exists; Tenant cascade purge succeeds.
CREATE TRIGGER tenant_audit_events_no_update BEFORE UPDATE ON public.tenant_audit_events
    FOR EACH ROW EXECUTE FUNCTION public.aidash_refuse_change('tenant_audit_events is append-only');

CREATE FUNCTION public.aidash_refuse_audit_delete() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $audit_delete$
BEGIN
    IF EXISTS (SELECT 1 FROM public.tenants WHERE id = OLD.tenant_id) THEN
        RAISE EXCEPTION USING
            ERRCODE = 'check_violation',
            MESSAGE = 'tenant_audit_events is append-only',
            SCHEMA = TG_TABLE_SCHEMA,
            TABLE = TG_TABLE_NAME,
            CONSTRAINT = TG_NAME;
    END IF;
    RETURN OLD;
END
$audit_delete$;

CREATE TRIGGER tenant_audit_events_no_delete BEFORE DELETE ON public.tenant_audit_events
    FOR EACH ROW EXECUTE FUNCTION public.aidash_refuse_audit_delete();
