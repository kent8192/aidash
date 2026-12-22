-- ADR 0227 §1: promote Settle Wait to WaitingState::Settle { request_id, resume },
-- migrate in-flight settle_requests rows, and align aidash_stint_transition()
-- with WaitingState::ends_stint() so entering Settle Wait emits no spurious
-- Stint end or execution_layer_stint_ends row (0301_stint_end_trigger.sql).
--
-- Raw SQL (DDL the framework cannot express): unique constraint, JSONB state
-- migration, and PL/pgSQL trigger function body.
SET LOCAL aidash.scope = 'deployment';
SELECT set_config('aidash.input_ledger_worker', 'true', true);

UPDATE public.settle_requests
SET request_id = run_id
WHERE request_id IS DISTINCT FROM run_id;

ALTER TABLE public.settle_requests
    ALTER COLUMN request_id DROP DEFAULT,
    ADD CONSTRAINT settle_requests_request_id_key UNIQUE (request_id);

-- The trigger function comes first: the update below moves Runs to WAITING, and
-- the old function would end their open Stints and close their Task Layers.
CREATE OR REPLACE FUNCTION public.aidash_stint_transition() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    taken_over boolean := false;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        -- Every claim takes a new token and a holder releases by clearing it,
        -- so a token replacing another is a takeover: a Lease Recovery.
        taken_over := OLD.lease_owner IS NOT NULL AND NEW.lease_owner IS NOT NULL
            AND OLD.lease_owner <> NEW.lease_owner;
    END IF;
    IF NEW.control = 'PAUSED' THEN
        -- A person, a Budget set to stop or a Safety Stop paused it: the Agent
        -- cannot move it forward itself.
        UPDATE public.stints
        SET ended_at = greatest(clock_timestamp(), started_at), end_reason = 'paused'
        WHERE run_id = NEW.id AND ended_at IS NULL;
        RETURN NULL;
    END IF;
    -- The last holder stays recorded after it releases the lease.
    IF NEW.lease_owner IS NOT NULL THEN
        UPDATE public.stints
        SET lease_owner = NEW.lease_owner,
            lease_recoveries = lease_recoveries + CASE WHEN taken_over THEN 1 ELSE 0 END
        WHERE run_id = NEW.id AND ended_at IS NULL
            AND (taken_over OR lease_owner IS DISTINCT FROM NEW.lease_owner);
    END IF;
    IF NEW.phase IN ('COMPLETED', 'FAILED', 'CANCELLED')
        OR (NEW.phase = 'WAITING' AND COALESCE(NEW.pending #>> '{data,reason}', '') NOT IN ('failure_delivery', 'settle')) THEN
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

UPDATE public.task_executions AS te
SET phase = 'WAITING',
    pending = jsonb_set(
        jsonb_set(
            te.pending,
            '{data}',
            jsonb_build_object(
                'reason', 'settle',
                'request_id', sr.request_id,
                'resume', jsonb_build_object(
                    'phase', te.phase,
                    'data', te.pending->'data'
                )
            ),
            true
        ),
        '{requires}',
        CASE
            WHEN te.pending ? 'requires'
                AND jsonb_typeof(te.pending->'requires') = 'array'
                AND NOT (te.pending->'requires' ? 'settle_wait')
                THEN (te.pending->'requires') || '["settle_wait"]'::jsonb
            WHEN te.pending ? 'requires'
                AND jsonb_typeof(te.pending->'requires') = 'array'
                THEN te.pending->'requires'
            ELSE '["settle_wait"]'::jsonb
        END,
        true
    )
FROM public.settle_requests AS sr
WHERE sr.tenant = te.tenant
  AND sr.run_id = te.id
  AND sr.failed_at IS NULL
  AND te.causes->'current_wait'->>'kind' = 'settle'
  AND te.phase IN ('READY', 'THINKING', 'TOOL_CALL');
