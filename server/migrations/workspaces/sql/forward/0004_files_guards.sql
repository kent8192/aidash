-- A Work Claim and a Memory note name an exact input version (ADR 0286).
CREATE TRIGGER workspace_files_versions_are_immutable BEFORE UPDATE ON public.workspace_files
    FOR EACH ROW WHEN ((to_jsonb(NEW) - 'deleted_at') IS DISTINCT FROM (to_jsonb(OLD) - 'deleted_at'))
    EXECUTE FUNCTION public.aidash_refuse_change(
        'a file version never changes; new content is a new version');
