-- #2268 (ADR 0227, ADR 0228, ADR 0257): align persisted wake classification for
-- cancelled FailureDelivery retries and malformed cancelled rows, then backfill
-- any existing rows whose computed wake changed.
--
-- Raw SQL (DDL the framework cannot express): replacing the PL/pgSQL helper
-- function and backfilling task_executions under Deployment Scope.
SET LOCAL aidash.scope = 'deployment';

CREATE OR REPLACE FUNCTION public.aidash_compute_task_execution_wake(
    p_id uuid,
    p_task_id uuid,
    p_phase text,
    p_control text,
    p_revision bigint,
    p_causes jsonb,
    p_pending jsonb,
    p_context jsonb,
    p_updated_at timestamptz
) RETURNS TABLE (wake_kind text, next_wake_at timestamptz)
    LANGUAGE plpgsql STABLE
    AS $$
DECLARE
    v_data jsonb;
    v_recovery jsonb;
    v_poll_delay interval;
    v_retry jsonb;
    v_retry_at timestamptz := NULL;
    v_placement jsonb;
    v_placement_retry timestamptz := NULL;
    v_placement_released timestamptz := NULL;
    v_placement_due timestamptz := NULL;
    v_floor timestamptz := NULL;
    v_is_remote boolean := false;
    v_base_time timestamptz := COALESCE(p_updated_at, CURRENT_TIMESTAMP);
    v_reason text;
    v_wake_at timestamptz := NULL;
    v_cursor bigint := NULL;
    v_team_wait boolean := false;
    v_event_at timestamptz := NULL;
    v_op_id uuid := NULL;
    v_req_id uuid := NULL;
    v_app jsonb;
    v_app_id uuid := NULL;
    v_app_state text;
    v_app_expires timestamptz;
    v_base timestamptz := NULL;
    v_immediate boolean := false;
    v_waiting boolean := NULL;
BEGIN
    IF p_phase IN ('COMPLETED', 'FAILED', 'CANCELLED')
       OR p_control = 'PAUSED'
       OR p_revision >= 9223372036854775805
       -- The Card Writer owns a Run in Settle Wait, even a cancelled one.
       OR (p_phase = 'WAITING' AND COALESCE(p_pending->'data'->>'reason', '') = 'settle') THEN
        RETURN QUERY SELECT 'event_only'::text, NULL::timestamptz;
        RETURN;
    END IF;

    IF p_pending IS NULL OR jsonb_typeof(p_pending) <> 'object'
       OR p_context IS NULL OR jsonb_typeof(p_context) <> 'object' THEN
        RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
        RETURN;
    END IF;

    IF jsonb_typeof(p_pending->'state_version') <> 'number'
       OR (p_pending->>'state_version') <> '1' THEN
        RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
        RETURN;
    END IF;

    v_data := p_pending->'data';
    v_recovery := p_pending->'recovery';
    IF v_data IS NULL OR jsonb_typeof(v_data) <> 'object'
       OR v_recovery IS NULL OR jsonb_typeof(v_recovery) <> 'object' THEN
        RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
        RETURN;
    END IF;

    v_poll_delay := public.aidash_home_poll_delay(v_recovery);
    IF v_poll_delay IS NULL OR NOT public.aidash_recovery_integers_decodable(v_recovery) THEN
        RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
        RETURN;
    END IF;

    IF v_recovery ? 'retry' AND v_recovery->'retry' <> 'null'::jsonb THEN
        v_retry := v_recovery->'retry';
        IF jsonb_typeof(v_retry) <> 'object' THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        v_retry_at := public.aidash_try_timestamptz(v_retry->>'at');
        IF v_retry_at IS NULL THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
    END IF;

    IF v_recovery ? 'placement' AND v_recovery->'placement' <> 'null'::jsonb THEN
        v_placement := v_recovery->'placement';
        IF jsonb_typeof(v_placement) <> 'object' THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        v_placement_retry := public.aidash_try_timestamptz(v_placement->>'retry_at');
        IF v_placement_retry IS NULL THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        IF v_placement ? 'released_at' AND v_placement->'released_at' <> 'null'::jsonb THEN
            v_placement_released := public.aidash_try_timestamptz(v_placement->>'released_at');
            IF v_placement_released IS NULL THEN
                RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
                RETURN;
            END IF;
            v_placement_due := LEAST(v_placement_retry, v_placement_released);
        ELSE
            v_placement_due := v_placement_retry;
        END IF;
    END IF;

    v_floor := CASE
        WHEN v_retry_at IS NULL THEN v_placement_due
        WHEN v_placement_due IS NULL THEN v_retry_at
        ELSE GREATEST(v_retry_at, v_placement_due)
    END;

    v_is_remote := (p_context->'binding_snapshot'->'remote' = 'true'::jsonb);

    IF p_phase IN ('READY', 'THINKING', 'TOOL_CALL') THEN
        IF p_control = 'CANCELLED' OR v_floor IS NULL THEN
            RETURN QUERY SELECT 'immediate'::text, NULL::timestamptz;
        ELSE
            RETURN QUERY SELECT 'timed'::text, v_floor;
        END IF;
        RETURN;
    END IF;

    IF p_phase <> 'WAITING' THEN
        RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
        RETURN;
    END IF;

    v_reason := v_data->>'reason';
    -- A payload the domain cannot decode is due at once, so its repair must not
    -- wait for a timer or an event.
    IF NOT public.aidash_wait_decodable(v_data) THEN
        RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
        RETURN;
    END IF;

    -- Stopping a Run expedites ordinary waits and the initial failure delivery
    -- attempt (`last_delivery_error` absent/null); subsequent retries obey
    -- `wake_at` backoff (#2268, ADR 0227, ADR 0228).
    IF p_control = 'CANCELLED'
       AND (v_reason IS DISTINCT FROM 'failure_delivery'
            OR COALESCE(v_data->'last_delivery_error', 'null'::jsonb) = 'null'::jsonb) THEN
        RETURN QUERY SELECT 'immediate'::text, NULL::timestamptz;
        RETURN;
    END IF;

    IF v_reason IN ('outage', 'timer', 'failure_delivery') THEN
        v_wake_at := public.aidash_try_timestamptz(v_data->>'wake_at');
        IF v_wake_at IS NULL THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        v_base := v_wake_at;
    ELSIF v_reason IN ('task_wait', 'workspace') THEN
        v_wake_at := public.aidash_try_timestamptz(v_data->>'wake_at');
        v_cursor := public.aidash_try_bigint(v_data->>'cursor');
        IF v_wake_at IS NULL OR v_cursor IS NULL THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        v_base := v_wake_at;
        IF COALESCE(v_recovery->'wait_continuation', 'null'::jsonb) <> 'null'::jsonb THEN
            -- A page of wait events is still unread, so the Run continues at once.
            v_immediate := true;
        ELSIF v_is_remote THEN
            v_base := LEAST(v_base, v_base_time + v_poll_delay);
        ELSIF p_id IS NOT NULL THEN
            v_team_wait := COALESCE(v_recovery->'team_wait' = 'true'::jsonb, false);
            SELECT MIN(ra.created_at) + interval '2 seconds'
              INTO v_event_at
              FROM public.run_activations ra
             WHERE ra.run_id = p_id
               AND ra.generation > v_cursor
               AND (
                   public.aidash_duty_event_deliverable(ra.reason, ra.tenant, ra.run_id)
                   OR starts_with(ra.reason, 'context_unreducible:')
                   OR starts_with(ra.reason, 'context_retry_exhausted:')
                   OR (
                       starts_with(ra.reason, 'thread_task:')
                       AND NOT public.aidash_waits_for_reply(v_recovery)
                       AND (
                           NOT public.aidash_watches_tasks(v_recovery)
                           OR (
                               ((v_team_wait
                                 AND COALESCE(v_recovery->'team_tasks', '[]'::jsonb)
                                     ? split_part(ra.reason, ':', 2))
                                OR v_recovery->>'handoff_task' = split_part(ra.reason, ':', 2))
                               AND split_part(ra.reason, ':', 3) IN
                                   ('COMPLETED', 'FAILED', 'CANCELLED', 'ABANDONED', 'BLOCKED')
                           )
                       )
                   )
               );
            IF v_event_at IS NOT NULL THEN
                v_base := LEAST(v_base, v_event_at);
            END IF;
        END IF;
    ELSIF v_reason = 'operation' THEN
        v_wake_at := public.aidash_try_timestamptz(v_data->>'wake_at');
        v_op_id := public.aidash_try_uuid(v_data->>'operation_id');
        IF v_wake_at IS NULL OR v_op_id IS NULL THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        IF NOT EXISTS (
            SELECT 1
              FROM public.core_operations o
             WHERE o.id = v_op_id
               AND o.run_id = p_id
               AND o.state IN ('prepared', 'submitted', 'running', 'cancelling')
        ) THEN
            v_immediate := true;
        ELSE
            v_base := v_wake_at;
        END IF;
    ELSIF v_reason = 'external_agent_allowance' THEN
        IF v_data ? 'resets_at' AND v_data->'resets_at' <> 'null'::jsonb THEN
            v_wake_at := public.aidash_try_timestamptz(v_data->>'resets_at');
            IF v_wake_at IS NULL THEN
                RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
                RETURN;
            END IF;
            v_base := v_wake_at;
        ELSE
            v_base := NULL;
        END IF;
        -- The shared outage the Run joined decides instead of its own reset time
        -- (`SchedulingScope::external_agent_allowance_released`).
        SELECT bool_or(pw.status = 'waiting')
          INTO v_waiting
          FROM public.external_agent_profile_waits pw
         WHERE pw.run_id = p_id
           AND pw.operation_id = public.aidash_try_uuid(
                   v_data->'resume'->'wait_result'->>'operation_id')
           AND pw.hold_kind = 'allowance_outage'
           AND pw.status IN ('waiting', 'ready');
        IF v_waiting THEN
            v_base := NULL;
        ELSIF NOT v_waiting THEN
            v_immediate := true;
        END IF;
    ELSIF v_reason = 'profile_hold' THEN
        -- The Run's own subscription to this hold generation decides. One that is
        -- gone counts as resolved.
        IF EXISTS (
            SELECT 1
              FROM public.external_agent_profile_waits pw
             WHERE pw.run_id = p_id
               AND pw.hold_id = public.aidash_try_uuid(v_data->>'hold_id')
               AND pw.hold_generation = LEAST(
                       (v_data->>'hold_generation')::numeric, 9223372036854775807)::bigint
               AND pw.status = 'waiting'
        ) THEN
            v_base := NULL;
        ELSE
            v_immediate := true;
        END IF;
    ELSIF v_reason = 'dependencies' THEN
        v_wake_at := public.aidash_try_timestamptz(v_data->>'wake_at');
        IF v_wake_at IS NULL THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        IF NOT EXISTS (
            SELECT 1
              FROM public.task_dependencies d
              JOIN public.tasks t ON t.id = d.dependency_id
             WHERE d.task_id = p_task_id
               AND t.status <> 'COMPLETED'
        ) OR EXISTS (
            SELECT 1
              FROM public.task_dependencies d
              JOIN public.tasks t ON t.id = d.dependency_id
             WHERE d.task_id = p_task_id
               AND t.status IN ('FAILED', 'CANCELLED', 'ABANDONED')
        ) THEN
            v_immediate := true;
        ELSE
            v_base := v_wake_at;
        END IF;
    ELSIF v_reason = 'human' THEN
        v_req_id := public.aidash_try_uuid(v_data->>'request_id');
        IF v_req_id IS NULL THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        IF v_is_remote THEN
            v_base := v_base_time + v_poll_delay;
        ELSIF EXISTS (
            SELECT 1
              FROM public.human_requests h
             WHERE h.id = v_req_id
               AND h.response IS NOT NULL
        ) THEN
            v_immediate := true;
        ELSIF v_data ? 'answer_by' AND v_data->'answer_by' <> 'null'::jsonb THEN
            v_wake_at := public.aidash_try_timestamptz(v_data->>'answer_by');
            IF v_wake_at IS NULL THEN
                RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
                RETURN;
            END IF;
            v_base := v_wake_at;
        ELSE
            v_base := NULL;
        END IF;
    ELSIF v_reason = 'reconciliation' THEN
        v_req_id := public.aidash_try_uuid(v_data->>'request_id');
        IF v_req_id IS NULL THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        IF v_is_remote THEN
            v_base := v_base_time + v_poll_delay;
        ELSIF EXISTS (
            SELECT 1
              FROM public.human_requests h
             WHERE h.id = v_req_id
               AND h.response IS NOT NULL
        ) THEN
            v_immediate := true;
        ELSE
            v_base := NULL;
        END IF;
    ELSIF v_reason = 'approval' THEN
        v_app := v_data->'approval';
        IF v_app IS NULL OR jsonb_typeof(v_app) <> 'object' THEN
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
        IF v_app->>'source' = 'home' THEN
            v_req_id := public.aidash_try_uuid(v_app->>'request_id');
            v_wake_at := public.aidash_try_timestamptz(v_app->>'expires_at');
            IF v_req_id IS NULL OR v_wake_at IS NULL
               OR jsonb_typeof(v_app->'key') IS DISTINCT FROM 'string'
               OR jsonb_typeof(v_app->'call') IS DISTINCT FROM 'object' THEN
                RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
                RETURN;
            END IF;
            IF v_is_remote THEN
                v_base := v_base_time + v_poll_delay;
            ELSIF EXISTS (
                SELECT 1
                  FROM public.human_requests h
                 WHERE h.id = v_req_id
                   AND h.response IS NOT NULL
            ) THEN
                v_immediate := true;
            ELSE
                v_base := v_wake_at;
            END IF;
        ELSIF v_app->>'source' = 'capability' THEN
            v_app_id := public.aidash_try_uuid(v_app->>'approval_id');
            IF v_app_id IS NULL THEN
                RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
                RETURN;
            END IF;
            SELECT c.state, c.expires_at
              INTO v_app_state, v_app_expires
              FROM public.core_records c
             WHERE c.id = v_app_id;
            IF NOT FOUND OR v_app_state NOT IN ('pending', 'awaiting_home') THEN
                v_immediate := true;
            ELSIF v_app_state = 'awaiting_home' THEN
                v_base := v_base_time + v_poll_delay;
            ELSE
                v_base := v_app_expires;
            END IF;
        ELSE
            RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
            RETURN;
        END IF;
    ELSE
        RETURN QUERY SELECT 'repair'::text, NULL::timestamptz;
        RETURN;
    END IF;

    -- Trigger also folds in any existing `thread_task:`/`duty_event:` row on INSERT/UPDATE.
    IF v_immediate THEN
        IF v_floor IS NULL THEN
            RETURN QUERY SELECT 'immediate'::text, NULL::timestamptz;
        ELSE
            RETURN QUERY SELECT 'timed'::text, v_floor;
        END IF;
    ELSIF v_base IS NULL THEN
        RETURN QUERY SELECT 'event_only'::text, NULL::timestamptz;
    ELSE
        RETURN QUERY SELECT 'timed'::text,
            CASE WHEN v_floor IS NULL THEN v_base ELSE GREATEST(v_base, v_floor) END;
    END IF;
END;
$$;

-- Recompute rows whose wake classification changed.
UPDATE public.task_executions te
   SET wake_kind = w.wake_kind,
       next_wake_at = w.next_wake_at
  FROM (
      -- UPDATE cannot pass its target's columns to a LATERAL function.
      SELECT source.id, computed.wake_kind, computed.next_wake_at
        FROM public.task_executions source
       CROSS JOIN LATERAL public.aidash_compute_task_execution_wake(
           source.id,
           source.task_id,
           source.phase,
           source.control,
           source.revision,
           source.causes,
           source.pending,
           source.context,
           source.updated_at
       ) AS computed
  ) AS w
 WHERE te.id = w.id
   AND (te.wake_kind IS DISTINCT FROM w.wake_kind
        OR te.next_wake_at IS DISTINCT FROM w.next_wake_at);

