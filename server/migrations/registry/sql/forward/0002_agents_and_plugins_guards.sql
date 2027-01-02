CREATE TRIGGER tenant_agents_versions_are_immutable BEFORE UPDATE ON public.tenant_agents
    FOR EACH ROW WHEN (NEW.* IS DISTINCT FROM OLD.*)
    EXECUTE FUNCTION public.aidash_refuse_change('an Agent version never changes; a change is a new version');

-- `package_blob_key` can be set once, when the package gets its own copy.
CREATE TRIGGER tenant_plugins_packages_are_immutable BEFORE UPDATE ON public.tenant_plugins
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - ARRAY['package_blob_key', 'check_report', 'enabled', 'keeps_data', 'saved_by', 'updated_at'])
        IS DISTINCT FROM
        (to_jsonb(OLD) - ARRAY['package_blob_key', 'check_report', 'enabled', 'keeps_data', 'saved_by', 'updated_at'])
        OR (OLD.package_blob_key IS NOT NULL AND NEW.package_blob_key IS DISTINCT FROM OLD.package_blob_key)
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a pinned Plugin package never changes; a change is a new package');
