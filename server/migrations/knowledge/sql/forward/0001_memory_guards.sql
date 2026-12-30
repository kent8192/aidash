-- A late background write must not bring a deleted note back (ADR 0285).
CREATE TRIGGER memory_notes_stay_deleted BEFORE UPDATE ON public.memory_notes
    FOR EACH ROW WHEN (OLD.deleted_at IS NOT NULL AND NEW.* IS DISTINCT FROM OLD.*)
    EXECUTE FUNCTION public.aidash_refuse_change('a deleted Memory note stays deleted');
