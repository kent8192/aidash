ALTER TABLE public.run_activities DROP CONSTRAINT run_activities_activity_kind_check;
ALTER TABLE public.run_activities ADD CONSTRAINT run_activities_activity_kind_check
    CHECK (activity_kind IN ('dispatch_started', 'dispatch_finished', 'acp_turn_started', 'acp_turn_finished', 'tool_call', 'tool_update', 'plan_update', 'coordination_call', 'notice_delivered', 'source_read', 'execution_pod', 'environment'));

CREATE OR REPLACE FUNCTION public.aidash_admit_egress_grant() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $admit$
BEGIN
    PERFORM FROM public.task_runs r
    WHERE r.workspace_id = NEW.workspace_id AND r.id = NEW.run_id
      AND r.phase = 'running' AND r.paused_at IS NULL
      AND r.execution_generation = NEW.execution_generation
    FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION USING
            ERRCODE = 'check_violation',
            MESSAGE = 'Egress is granted only to the execution that holds the lease of the Run',
            SCHEMA = TG_TABLE_SCHEMA,
            TABLE = TG_TABLE_NAME,
            CONSTRAINT = TG_NAME;
    END IF;
    RETURN NEW;
END
$admit$;

CREATE OR REPLACE FUNCTION public.aidash_revoke_egress_grants() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $revoke$
BEGIN
    UPDATE public.egress_grants g SET revoked_at = clock_timestamp()
    WHERE g.workspace_id = NEW.workspace_id AND g.run_id = NEW.id AND g.revoked_at IS NULL
      AND (NEW.phase <> 'running' OR NEW.paused_at IS NOT NULL OR g.execution_generation <> NEW.execution_generation);
    RETURN NULL;
END
$revoke$;

DROP TRIGGER task_runs_revoke_egress ON public.task_runs;
CREATE TRIGGER task_runs_revoke_egress AFTER UPDATE ON public.task_runs
    FOR EACH ROW WHEN (
        OLD.phase = 'running'
        AND (NEW.phase <> 'running'
             OR NEW.execution_generation <> OLD.execution_generation
             OR (OLD.paused_at IS NULL AND NEW.paused_at IS NOT NULL))
    )
    EXECUTE FUNCTION public.aidash_revoke_egress_grants();
