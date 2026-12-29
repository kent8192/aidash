-- A Personal Workspace can never be opened to someone else (ADR 0282).
CREATE TRIGGER workspaces_stay_what_they_are BEFORE UPDATE ON public.workspaces
    FOR EACH ROW WHEN (
        NEW.kind <> OLD.kind
        OR (OLD.kind = 'personal' AND NEW.owner_identity_id <> OLD.owner_identity_id)
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'a Workspace keeps its kind, and a Personal Workspace its person');
