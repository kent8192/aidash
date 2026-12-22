-- Reverse ADR 0227 §1 Settle Wait migration: unwrap WaitingState::Settle back
-- to its pre-settle phase/data with diagnostic causes.current_wait.kind='settle',
-- drop settle_requests_request_id_key, and restore 0310_run_causes_stints.sql.
SET LOCAL aidash.scope = 'deployment';
SELECT set_config('aidash.input_ledger_worker', 'true', true);

UPDATE public.task_executions
SET phase = pending->'data'->'resume'->>'phase',
    pending = (
        CASE
            WHEN jsonb_typeof(pending->'requires') = 'array' THEN
                CASE
                    WHEN (
                        SELECT COALESCE(jsonb_agg(elem), '[]'::jsonb)
                        FROM jsonb_array_elements(pending->'requires') AS elem
                        WHERE elem <> '"settle_wait"'::jsonb
                    ) = '[]'::jsonb
                    THEN pending - 'requires'
                    ELSE jsonb_set(
                        pending,
                        '{requires}',
                        (
                            SELECT jsonb_agg(elem)
                            FROM jsonb_array_elements(pending->'requires') AS elem
                            WHERE elem <> '"settle_wait"'::jsonb
                        ),
                        true
                    )
                END
            ELSE pending
        END
    ) || jsonb_build_object('data', pending->'data'->'resume'->'data'),
    causes = jsonb_set(
        causes,
        '{current_wait}',
        jsonb_build_object('kind', 'settle', 'detail', 'Waiting for its Card to settle the work it held'),
        true
    )
WHERE phase = 'WAITING'
  AND pending->'data'->>'reason' = 'settle'
  AND pending->'data'->'resume'->>'phase' IN ('READY', 'THINKING', 'TOOL_CALL');

ALTER TABLE public.settle_requests
    DROP CONSTRAINT IF EXISTS settle_requests_request_id_key,
    ALTER COLUMN request_id SET DEFAULT gen_random_uuid();

CREATE OR REPLACE FUNCTION public.aidash_stint_transition() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    taken_over boolean := false;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        taken_over := OLD.lease_owner IS NOT NULL AND NEW.lease_owner IS NOT NULL
            AND OLD.lease_owner <> NEW.lease_owner;
    END IF;
    IF NEW.control = 'PAUSED' THEN
        UPDATE public.stints
        SET ended_at = greatest(clock_timestamp(), started_at), end_reason = 'paused'
        WHERE run_id = NEW.id AND ended_at IS NULL;
        RETURN NULL;
    END IF;
    IF NEW.lease_owner IS NOT NULL THEN
        UPDATE public.stints
        SET lease_owner = NEW.lease_owner,
            lease_recoveries = lease_recoveries + CASE WHEN taken_over THEN 1 ELSE 0 END
        WHERE run_id = NEW.id AND ended_at IS NULL
            AND (taken_over OR lease_owner IS DISTINCT FROM NEW.lease_owner);
    END IF;
    IF NEW.phase IN ('COMPLETED', 'FAILED', 'CANCELLED')
        OR (NEW.phase = 'WAITING' AND COALESCE(NEW.pending #>> '{data,reason}', '') <> 'failure_delivery') THEN
        UPDATE public.stints
        SET ended_at = greatest(clock_timestamp(), started_at),
            end_reason = CASE WHEN NEW.phase = 'WAITING'
                THEN COALESCE(NEW.pending #>> '{data,reason}', 'waiting')
                ELSE lower(NEW.phase) END
        WHERE run_id = NEW.id AND ended_at IS NULL;
    END IF;
    RETURN NULL;
END;
$$;
