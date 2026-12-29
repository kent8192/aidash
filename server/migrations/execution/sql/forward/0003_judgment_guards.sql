-- The judge assesses exactly what was submitted (ADR 0285).
CREATE TRIGGER completion_candidates_keep_their_submission BEFORE UPDATE ON public.completion_candidates
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - ARRAY['status', 'superseded_by_id', 'updated_at'])
        IS DISTINCT FROM (to_jsonb(OLD) - ARRAY['status', 'superseded_by_id', 'updated_at'])
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'a submitted candidate never changes; a replacement is a new candidate');

CREATE TRIGGER completion_candidates_stay_settled BEFORE UPDATE ON public.completion_candidates
    FOR EACH ROW WHEN (OLD.status IN ('accepted', 'superseded') AND NEW.status <> OLD.status)
    EXECUTE FUNCTION public.aidash_refuse_change(
        'an accepted or superseded candidate takes no other verdict');

-- Every started attempt and every call it made stays counted and paid for.
CREATE TRIGGER judgment_attempts_keep_their_verdict BEFORE UPDATE ON public.judgment_attempts
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - ARRAY['dispatches', 'verdict', 'defect_report', 'discarded', 'finished_at'])
        IS DISTINCT FROM (to_jsonb(OLD) - ARRAY['dispatches', 'verdict', 'defect_report', 'discarded', 'finished_at'])
        OR NEW.dispatches < OLD.dispatches
        OR (
            OLD.verdict IS NOT NULL
            AND (NEW.verdict, NEW.defect_report) IS DISTINCT FROM (OLD.verdict, OLD.defect_report)
        )
        OR (OLD.finished_at IS NOT NULL AND NEW.* IS DISTINCT FROM OLD.*)
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a judgment keeps its verdict and its count of calls');
