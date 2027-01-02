CREATE TRIGGER task_goal_revisions_are_immutable BEFORE UPDATE ON public.task_goal_revisions
    FOR EACH ROW WHEN (NEW.* IS DISTINCT FROM OLD.*)
    EXECUTE FUNCTION public.aidash_refuse_change(
        'an approved Goal never changes; another Goal is another revision');

-- The counters bound paid work for the life of the Task (ADR 0283, ADR 0288).
CREATE TRIGGER tasks_counters_only_rise BEFORE UPDATE ON public.tasks
    FOR EACH ROW WHEN (
        NEW.current_goal_revision < OLD.current_goal_revision
        OR NEW.started_judgment_attempts < OLD.started_judgment_attempts
        OR NEW.all_retired_review_rounds < OLD.all_retired_review_rounds
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'a Task keeps its Goal revision, judgment attempts and review rounds');

CREATE TRIGGER tasks_stay_ended BEFORE UPDATE ON public.tasks
    FOR EACH ROW WHEN (
        OLD.ended_at IS NOT NULL
        AND (NEW.status, NEW.ended_at, NEW.deliverable_candidate_id)
            IS DISTINCT FROM (OLD.status, OLD.ended_at, OLD.deliverable_candidate_id)
    )
    EXECUTE FUNCTION public.aidash_refuse_change('an ended Task keeps its outcome');

CREATE TRIGGER task_runs_stay_ended BEFORE UPDATE ON public.task_runs
    FOR EACH ROW WHEN (
        OLD.phase IN ('retired', 'completed', 'stopped', 'failed') AND NEW.phase <> OLD.phase
    )
    EXECUTE FUNCTION public.aidash_refuse_change('an ended Run cannot continue');

CREATE TRIGGER task_runs_keep_their_agent BEFORE UPDATE ON public.task_runs
    FOR EACH ROW WHEN (
        (NEW.task_id, NEW.role_kind, NEW.agent_id, NEW.agent_version)
        IS DISTINCT FROM (OLD.task_id, OLD.role_kind, OLD.agent_id, OLD.agent_version)
    )
    EXECUTE FUNCTION public.aidash_refuse_change('replacing an Agent starts a new Run');

CREATE TRIGGER task_specialists_versions_are_immutable BEFORE UPDATE ON public.task_specialists
    FOR EACH ROW WHEN (NEW.* IS DISTINCT FROM OLD.*)
    EXECUTE FUNCTION public.aidash_refuse_change('an Agent version never changes; a change is a new version');

-- Every write and Egress grant is checked against the generation, so a new holder
-- without a new generation would leave the previous one able to act (ADR 0287).
CREATE TRIGGER task_runs_leases_advance_the_generation BEFORE UPDATE ON public.task_runs
    FOR EACH ROW WHEN (
        NEW.execution_generation < OLD.execution_generation
        OR (
            NEW.phase = 'running'
            AND NEW.execution_generation = OLD.execution_generation
            AND (OLD.phase <> 'running' OR NEW.lease_holder_worker_id <> OLD.lease_holder_worker_id)
        )
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'taking the execution lease of a Run advances its generation');
