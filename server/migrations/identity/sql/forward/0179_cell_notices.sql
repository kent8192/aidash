CREATE FUNCTION public.aidash_cell_notice() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    UPDATE "public"."cell_home_revisions" SET "revision" = gen_random_uuid() WHERE "tenant" = COALESCE(NEW.tenant, OLD.tenant);
    RETURN NULL;
END
$$;
CREATE TRIGGER cell_notice AFTER INSERT OR UPDATE OR DELETE ON public.authorization_bundles FOR EACH ROW EXECUTE FUNCTION public.aidash_cell_notice();
CREATE TRIGGER cell_notice AFTER INSERT OR UPDATE OR DELETE ON public.registry FOR EACH ROW EXECUTE FUNCTION public.aidash_cell_notice();
CREATE TRIGGER cell_notice AFTER INSERT OR UPDATE OR DELETE ON public.authorization_catalog FOR EACH ROW EXECUTE FUNCTION public.aidash_cell_notice();
CREATE TRIGGER cell_notice AFTER INSERT OR UPDATE OR DELETE ON public.tenant_instructions FOR EACH ROW EXECUTE FUNCTION public.aidash_cell_notice();
CREATE TRIGGER cell_notice AFTER INSERT OR UPDATE OR DELETE ON public.identity_tenant_approval_settings FOR EACH ROW EXECUTE FUNCTION public.aidash_cell_notice();
CREATE TRIGGER cell_notice AFTER INSERT OR UPDATE OR DELETE ON public.tenant_execution_settings FOR EACH ROW EXECUTE FUNCTION public.aidash_cell_notice();
