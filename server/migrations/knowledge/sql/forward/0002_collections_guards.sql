CREATE TRIGGER collection_record_versions_are_immutable BEFORE UPDATE ON public.collection_record_versions
    FOR EACH ROW WHEN (NEW.* IS DISTINCT FROM OLD.*)
    EXECUTE FUNCTION public.aidash_refuse_change('a Record version never changes; a change is a new version');
