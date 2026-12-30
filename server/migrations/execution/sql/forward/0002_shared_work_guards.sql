-- A renewal moves `expires_at` and nothing else. Only a new grant names another
-- holder or starts the 30 minutes again, and only after the last one ended (ADR 0286).
CREATE TRIGGER work_claims_keep_their_grant BEFORE UPDATE ON public.work_claims
    FOR EACH ROW WHEN (
        (NEW.id, NEW.workspace_id, NEW.task_id, NEW.resource_kind, NEW.resource_key, NEW.input_version)
        IS DISTINCT FROM
        (OLD.id, OLD.workspace_id, OLD.task_id, OLD.resource_kind, OLD.resource_key, OLD.input_version)
        OR CASE NEW.claim_generation - OLD.claim_generation
            WHEN 0 THEN
                (NEW.holder_run_id, NEW.initial_granted_at, NEW.hard_cap_at)
                IS DISTINCT FROM (OLD.holder_run_id, OLD.initial_granted_at, OLD.hard_cap_at)
            WHEN 1 THEN
                NEW.released_at IS NOT NULL
                OR NEW.initial_granted_at < least(OLD.released_at, OLD.expires_at)
            ELSE true
        END
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'a Work Claim changes its holder and time limit only by the next grant after it ended');

CREATE TRIGGER work_claims_never_revive BEFORE UPDATE ON public.work_claims
    FOR EACH ROW WHEN (
        NEW.claim_generation = OLD.claim_generation
        AND (
            (OLD.released_at IS NOT NULL AND NEW.released_at IS DISTINCT FROM OLD.released_at)
            OR (
                NEW.expires_at > OLD.expires_at
                AND (OLD.released_at IS NOT NULL OR OLD.expires_at <= clock_timestamp())
            )
        )
    )
    EXECUTE FUNCTION public.aidash_refuse_change('an expired or released Work Claim cannot be renewed');

CREATE TRIGGER artifacts_are_immutable BEFORE UPDATE ON public.artifacts
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - 'withdrawn_at') IS DISTINCT FROM (to_jsonb(OLD) - 'withdrawn_at')
        OR (OLD.withdrawn_at IS NOT NULL AND NEW.withdrawn_at IS DISTINCT FROM OLD.withdrawn_at)
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'a published Artifact version never changes; new content is a new version');
