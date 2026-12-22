-- #2016 PR 5 (ADR 0232): explicit wake_kind + next_wake_at on task_executions,
-- safe backfill, trigger maintenance, producer wake-eligibility fixes, and
-- index-backed partial/composite indexes for Phase 1 READ ONLY candidate scans.
--
-- Raw SQL (DDL the framework cannot express): CHECK constraint, partial and
-- expression indexes, PL/pgSQL helper/trigger functions, and backfill.
SET LOCAL aidash.scope = 'deployment';

ALTER TABLE public.task_executions
    ADD CONSTRAINT task_executions_wake_kind_check
        CHECK (wake_kind = ANY (ARRAY['immediate'::text, 'timed'::text, 'event_only'::text, 'repair'::text]));

CREATE FUNCTION public.aidash_try_uuid(value text) RETURNS uuid
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT CASE
        WHEN value IS NOT NULL
         AND value ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
            THEN value::uuid
        ELSE NULL::uuid
    END;
$$;

CREATE FUNCTION public.aidash_try_bigint(value text) RETURNS bigint
    LANGUAGE plpgsql IMMUTABLE
    AS $$
BEGIN
    IF value IS NULL OR value !~ '^-?[0-9]+$' THEN
        RETURN NULL;
    END IF;
    RETURN value::bigint;
EXCEPTION WHEN OTHERS THEN
    RETURN NULL;
END;
$$;

CREATE FUNCTION public.aidash_try_timestamptz(value text) RETURNS timestamptz
    LANGUAGE plpgsql STABLE
    AS $$
BEGIN
    -- PostgreSQL also accepts words such as 'now' and 'infinity', which the
    -- domain refuses.
    IF value IS NULL
       OR value !~* '^[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}:[0-9]{2}([.][0-9]+)?(Z|[+-][0-9]{2}:?[0-9]{2})$' THEN
        RETURN NULL;
    END IF;
    RETURN value::timestamptz;
EXCEPTION WHEN OTHERS THEN
    RETURN NULL;
END;
$$;

-- Whether `value` is null, missing or a string: an `Option<String>`.
CREATE FUNCTION public.aidash_optional_string(value jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT value IS NULL OR jsonb_typeof(value) IN ('null', 'string');
$$;

-- Whether every key in `names` holds a value of JSON type `kind` in `data`.
CREATE FUNCTION public.aidash_fields_are(data jsonb, kind text, names text[]) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT COALESCE(bool_and(jsonb_typeof(data -> name) IS NOT DISTINCT FROM kind), true)
      FROM unnest(names) AS name;
$$;

-- Whether every key in `names` holds a whole number in the range of the domain's
-- integer type `kind` (`usize` is `u64`). An `optional` one may also be null or
-- missing. A number with a fraction part, as in `1.0`, is no integer for the
-- domain.
CREATE FUNCTION public.aidash_integers_are(data jsonb, kind text, optional boolean, names text[]) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT COALESCE(bool_and(
        CASE jsonb_typeof(data -> name)
            WHEN 'number' THEN
                (data ->> name) ~ '^-?[0-9]+$'
                AND CASE kind
                    WHEN 'u8' THEN (data ->> name)::numeric BETWEEN 0 AND 255
                    WHEN 'i32' THEN (data ->> name)::numeric BETWEEN -2147483648 AND 2147483647
                    WHEN 'i64' THEN (data ->> name)::numeric BETWEEN -9223372036854775808 AND 9223372036854775807
                    WHEN 'u32' THEN (data ->> name)::numeric BETWEEN 0 AND 4294967295
                    WHEN 'u64' THEN (data ->> name)::numeric BETWEEN 0 AND 18446744073709551615
                    ELSE false
                END
            WHEN 'null' THEN optional
            ELSE optional AND data -> name IS NULL
        END), true)
      FROM unnest(names) AS name;
$$;

-- The required fields of `ToolCall` in aidash-domain.
CREATE FUNCTION public.aidash_tool_call_decodable(call jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT jsonb_typeof(call) IS NOT DISTINCT FROM 'object'
       AND public.aidash_fields_are(call, 'string', ARRAY['id', 'name'])
       AND call ? 'arguments';
$$;

-- `Option<ReadPlan>`.
CREATE FUNCTION public.aidash_read_plan_decodable(plan jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT COALESCE(plan, 'null'::jsonb) = 'null'::jsonb
        OR (jsonb_typeof(plan) = 'object'
            AND public.aidash_integers_are(plan, 'i32', false, ARRAY['step'])
            AND public.aidash_integers_are(plan, 'u64', false, ARRAY['cursor'])
            AND public.aidash_tool_call_decodable(plan->'call')
            AND plan ? 'result');
$$;

-- The required fields of `ThinkingState`. The two `workspace` names are the
-- aliases it still reads.
CREATE FUNCTION public.aidash_thinking_state_decodable(state jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT jsonb_typeof(state) IS NOT DISTINCT FROM 'object'
       AND jsonb_typeof(COALESCE(state->'force_thread_read_compaction',
                                 state->'force_workspace_read_compaction'))
           IS NOT DISTINCT FROM 'boolean'
       AND public.aidash_fields_are(state, 'array',
               ARRAY['selected_media', 'deferred_run_message_reads'])
       AND public.aidash_integers_are(state, 'i64', true, ARRAY['media_intake_through_seq']);
$$;

-- The required fields of `ToolCallState`.
CREATE FUNCTION public.aidash_tool_state_decodable(state jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT jsonb_typeof(state) IS NOT DISTINCT FROM 'object'
       AND public.aidash_fields_are(state, 'object', ARRAY['response'])
       AND public.aidash_integers_are(state->'response', 'u64', false,
               ARRAY['input_tokens', 'output_tokens'])
       AND public.aidash_integers_are(state, 'u64', false, ARRAY[
               'cursor', 'request_window', 'request_tokens', 'run_message_summary_limit'])
       AND public.aidash_integers_are(state, 'i64', false, ARRAY[
               'response_epoch', 'included_input_seq', 'media_inferred_seq_before_response',
               'observed_input_seq_before_response', 'media_intake_through_seq',
               'run_message_summary_end_seq'])
       AND public.aidash_integers_are(state, 'i64', true, ARRAY['media_inferred_through_seq'])
       AND public.aidash_integers_are(state, 'u64', true, ARRAY['batch_end'])
       AND (COALESCE(state->'connection', 'null'::jsonb) = 'null'::jsonb
            OR (public.aidash_integers_are(state->'connection', 'u32', false, ARRAY['attempt'])
                AND public.aidash_integers_are(state->'connection', 'u64', false,
                        ARRAY['waited_millis'])))
       AND public.aidash_read_plan_decodable(
               COALESCE(state->'thread_read_plan', state->'workspace_read_plan'))
       AND public.aidash_read_plan_decodable(state->'skill_read_plan')
       AND public.aidash_read_plan_decodable(state->'workspace_observation_plan')
       AND public.aidash_fields_are(state, 'boolean', ARRAY[
               'finalizing', 'deferred_human_media', 'references_read_at_inference',
               'run_message_catchup'])
       AND public.aidash_fields_are(state, 'array', ARRAY[
               'inferred_selected_media', 'deferred_selected_media', 'selected_media',
               'required_run_message_reads'])
       AND public.aidash_thinking_state_decodable(state->'deferred_reads');
$$;

-- `ResumeState`: the phase and the state it carries.
CREATE FUNCTION public.aidash_resume_decodable(resume jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT COALESCE(
        CASE resume->>'phase'
            WHEN 'READY' THEN resume->'data' = '{}'::jsonb
            WHEN 'THINKING' THEN public.aidash_thinking_state_decodable(resume->'data')
            WHEN 'TOOL_CALL' THEN public.aidash_tool_state_decodable(resume->'data')
            ELSE false
        END,
        false);
$$;

-- Whether the domain can decode this wait (`WaitingState` in aidash-domain). It
-- checks required fields and their JSON types. The waiting audit decodes every
-- wait in full and finds what a deeper field hides from this check.
CREATE FUNCTION public.aidash_wait_decodable(data jsonb) RETURNS boolean
    LANGUAGE sql STABLE
    AS $$
    SELECT COALESCE(
        CASE data->>'reason'
            WHEN 'outage' THEN
                public.aidash_fields_are(data, 'string', ARRAY['service', 'cadence'])
                AND data->>'cadence' IN ('service', 'plan_allowance', 'budget')
                AND public.aidash_try_timestamptz(data->>'started_at') IS NOT NULL
                AND public.aidash_try_timestamptz(data->>'wake_at') IS NOT NULL
                AND public.aidash_optional_string(data->'cause')
                AND public.aidash_optional_string(data->'asked')
                AND public.aidash_resume_decodable(data->'resume')
            WHEN 'task_wait' THEN
                public.aidash_try_timestamptz(data->>'wake_at') IS NOT NULL
                AND public.aidash_integers_are(data, 'i64', false, ARRAY['cursor'])
                AND public.aidash_resume_decodable(data->'resume')
            WHEN 'workspace' THEN
                public.aidash_try_timestamptz(data->>'wake_at') IS NOT NULL
                AND public.aidash_integers_are(data, 'i64', false, ARRAY['cursor'])
                AND public.aidash_resume_decodable(data->'resume')
            WHEN 'operation' THEN
                public.aidash_try_uuid(data->>'operation_id') IS NOT NULL
                AND public.aidash_try_timestamptz(data->>'wake_at') IS NOT NULL
                AND public.aidash_tool_state_decodable(data->'resume')
            WHEN 'external_agent_allowance' THEN
                (COALESCE(data->'resets_at', 'null'::jsonb) = 'null'::jsonb
                    OR public.aidash_try_timestamptz(data->>'resets_at') IS NOT NULL)
                AND public.aidash_tool_state_decodable(data->'resume')
            WHEN 'profile_hold' THEN
                public.aidash_try_uuid(data->>'hold_id') IS NOT NULL
                AND public.aidash_integers_are(data, 'u64', false, ARRAY['hold_generation'])
                AND data->>'hold' IN ('sign_in', 'api_key', 'allowance_outage')
                AND public.aidash_tool_state_decodable(data->'resume')
            WHEN 'settle' THEN
                public.aidash_try_uuid(data->>'request_id') IS NOT NULL
                AND public.aidash_resume_decodable(data->'resume')
            WHEN 'dependencies' THEN
                public.aidash_try_timestamptz(data->>'wake_at') IS NOT NULL
                AND data->'resume' = '{}'::jsonb
            WHEN 'timer' THEN
                public.aidash_try_timestamptz(data->>'wake_at') IS NOT NULL
                AND public.aidash_resume_decodable(data->'resume')
            WHEN 'human' THEN
                public.aidash_try_uuid(data->>'request_id') IS NOT NULL
                AND (COALESCE(data->'answer_by', 'null'::jsonb) = 'null'::jsonb
                    OR public.aidash_try_timestamptz(data->>'answer_by') IS NOT NULL)
                AND public.aidash_resume_decodable(data->'resume')
            WHEN 'approval' THEN
                CASE data->'approval'->>'source'
                    WHEN 'capability' THEN
                        public.aidash_try_uuid(data->'approval'->>'approval_id') IS NOT NULL
                    WHEN 'home' THEN
                        public.aidash_try_uuid(data->'approval'->>'request_id') IS NOT NULL
                        AND public.aidash_fields_are(data->'approval', 'string', ARRAY['key'])
                        AND public.aidash_try_timestamptz(data->'approval'->>'expires_at') IS NOT NULL
                        AND public.aidash_tool_call_decodable(data->'approval'->'call')
                    ELSE false
                END
                AND public.aidash_tool_state_decodable(data->'resume')
            WHEN 'reconciliation' THEN
                public.aidash_try_uuid(data->>'request_id') IS NOT NULL
                AND public.aidash_fields_are(data, 'string', ARRAY['key'])
                AND public.aidash_tool_state_decodable(data->'resume')
            WHEN 'failure_delivery' THEN
                data->>'target' IN ('FAILED', 'QUEUE_LIMIT', 'CANCELLED')
                AND public.aidash_try_timestamptz(data->>'wake_at') IS NOT NULL
                AND public.aidash_optional_string(data->'last_delivery_error')
            ELSE false
        END,
        false);
$$;

CREATE FUNCTION public.aidash_home_poll_delay(recovery jsonb) RETURNS interval
    LANGUAGE plpgsql IMMUTABLE
    AS $$
DECLARE
    step_int bigint;
    seconds bigint;
BEGIN
    IF recovery IS NULL OR jsonb_typeof(recovery) <> 'object' THEN
        RETURN NULL;
    END IF;
    IF NOT (recovery ? 'home_poll') THEN
        RETURN interval '2 seconds';
    END IF;
    IF NOT public.aidash_integers_are(recovery, 'u8', false, ARRAY['home_poll']) THEN
        RETURN NULL;
    END IF;
    step_int := (recovery->>'home_poll')::bigint;
    seconds := LEAST(30::bigint, (2::bigint << LEAST(4::bigint, step_int)::integer));
    RETURN make_interval(secs => seconds::double precision);
END;
$$;

-- The integers of `RecoveryState`, `RetryState`, `RepeatedRefusal`,
-- `ContextRetryIntervention`, `WaitContinuation` and `ConductorRefusals`, and
-- the request of a `ConductorRequestGate`. A counter that is left out is zero,
-- but it is never null.
CREATE FUNCTION public.aidash_recovery_integers_decodable(recovery jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT public.aidash_integers_are(
               '{"lease_recoveries": 0, "decision_cycle": 0, "decider_retry": 0,
                 "node_retry": 0, "held_work_notices": 0}'::jsonb || recovery,
               'u32', false,
               ARRAY['lease_recoveries', 'decision_cycle', 'decider_retry',
                     'node_retry', 'held_work_notices'])
       AND public.aidash_integers_are(recovery, 'u64', true,
               ARRAY['held_work_revision', 'summary_retry_through',
                     'account_suspension_epoch'])
       AND public.aidash_integers_are(recovery, 'i64', true,
               ARRAY['thread_event_cursor', 'workspace_event_cursor'])
       AND (COALESCE(recovery->'retry', 'null'::jsonb) = 'null'::jsonb
            OR (jsonb_typeof(recovery->'retry') = 'object'
                AND public.aidash_integers_are('{"waits": 0}'::jsonb || (recovery->'retry'),
                        'u32', false, ARRAY['count', 'waits'])))
       AND (COALESCE(recovery->'repeated_refusal', 'null'::jsonb) = 'null'::jsonb
            OR public.aidash_integers_are(recovery->'repeated_refusal',
                    'u8', false, ARRAY['count']))
       AND (COALESCE(recovery->'context_retry_intervention', 'null'::jsonb) = 'null'::jsonb
            OR (public.aidash_integers_are(recovery->'context_retry_intervention',
                    'u64', false, ARRAY['attempts_used'])
                AND public.aidash_integers_are(recovery->'context_retry_intervention',
                    'u8', false, ARRAY['retry_limit'])))
       AND (COALESCE(recovery->'wait_continuation', 'null'::jsonb) = 'null'::jsonb
            OR (recovery->'wait_continuation'->'filter' IS NOT NULL
                AND public.aidash_integers_are(recovery->'wait_continuation',
                    'i64', false, ARRAY['next_cursor', 'upper_bound_gen'])))
       AND (COALESCE(recovery->'conductor_refusals', 'null'::jsonb) = 'null'::jsonb
            OR public.aidash_integers_are(recovery->'conductor_refusals',
                    'u32', false, ARRAY['count']))
       AND (COALESCE(recovery->'conductor_request', 'null'::jsonb) = 'null'::jsonb
            OR public.aidash_try_uuid(recovery->'conductor_request'->>'request') IS NOT NULL);
$$;

-- Whether a wait watches named Tasks (`RecoveryState::watched_tasks`): its team,
-- a pending handoff, or both.
CREATE FUNCTION public.aidash_watches_tasks(recovery jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT COALESCE(recovery->'team_wait' = 'true'::jsonb, false)
        OR COALESCE(recovery->'handoff_task', 'null'::jsonb) <> 'null'::jsonb;
$$;

-- Whether a wait ends only for the reply to its Conductor Request
-- (`WaitFilter::ConductorReply`).
CREATE FUNCTION public.aidash_waits_for_reply(recovery jsonb) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    AS $$
    SELECT COALESCE(recovery->'conductor_request', 'null'::jsonb) <> 'null'::jsonb;
$$;

-- Whether the Run can still read the Duty event that `reason` names. The same
-- rule as `deliverable_duty_event_condition` in `repositories/wait_events.rs`.
CREATE FUNCTION public.aidash_duty_event_deliverable(reason text, owner text, run uuid) RETURNS boolean
    LANGUAGE sql STABLE
    AS $$
    SELECT reason LIKE 'duty_event:%' AND EXISTS (
        SELECT 1
          FROM public.duty_events e
         WHERE e.id = public.aidash_try_uuid(substr(reason, 12))
           AND e.tenant = owner
           AND (e.run_id = run OR EXISTS (
               SELECT 1
                 FROM public.duty_plan_waits w
                WHERE w.tenant = owner
                  AND w.run_id = run
                  AND w.event_id = e.id
           ))
    );
$$;

CREATE FUNCTION public.aidash_compute_task_execution_wake(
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

    IF p_control = 'CANCELLED' THEN
        RETURN QUERY SELECT 'immediate'::text, NULL::timestamptz;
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
        IF v_floor IS NULL THEN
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

-- Safe backfill of every existing row before enabling the BEFORE trigger.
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

CREATE FUNCTION public.aidash_task_execution_wake_trigger() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    w record;
BEGIN
    SELECT * INTO w
      FROM public.aidash_compute_task_execution_wake(
          NEW.id,
          NEW.task_id,
          NEW.phase,
          NEW.control,
          NEW.revision,
          NEW.causes,
          NEW.pending,
          NEW.context,
          NEW.updated_at
      );
    NEW.wake_kind := w.wake_kind;
    NEW.next_wake_at := w.next_wake_at;
    RETURN NEW;
END;
$$;

CREATE TRIGGER aidash_task_execution_wake
    BEFORE INSERT OR UPDATE OF phase, control, pending, context, updated_at, revision, causes, node, home_node, task_id
    ON public.task_executions
    FOR EACH ROW
    EXECUTE FUNCTION public.aidash_task_execution_wake_trigger();

-- Coalesce Thread and Duty events to their 2-second wake window
-- matching `next_wait_event` in domain `due()`.
CREATE OR REPLACE FUNCTION public.aidash_request_activation(target uuid, cause text) RETURNS void
    LANGUAGE sql
    AS $$
    INSERT INTO run_activations (run_id, tenant, run_revision, reason, due_at)
    SELECT
        id,
        tenant,
        revision,
        cause,
        CASE
            WHEN cause LIKE 'thread_task:%'
                 OR cause LIKE 'duty_event:%'
                 OR starts_with(cause, 'context_unreducible:')
                 OR starts_with(cause, 'context_retry_exhausted:')
                THEN CURRENT_TIMESTAMP + interval '2 seconds'
            ELSE CURRENT_TIMESTAMP
        END
    FROM task_executions
    WHERE id = target;
$$;

-- Complete producer wake-eligibility contract without taking locks on task_executions.
CREATE OR REPLACE FUNCTION public.aidash_activation_trigger() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    rec record;
    target_run uuid;
    v_state text;
    v_due timestamptz;
BEGIN
    IF TG_TABLE_NAME = 'task_executions' THEN
        IF TG_OP = 'UPDATE' THEN
            -- Heartbeats and lease acquisition are not new scheduling intent.
            IF NEW.phase IS NOT DISTINCT FROM OLD.phase
               AND NEW.control IS NOT DISTINCT FROM OLD.control
               AND (CASE WHEN jsonb_typeof(NEW.pending) = 'object' THEN NEW.pending #- '{recovery,lease_recoveries}' ELSE NEW.pending END) IS NOT DISTINCT FROM (CASE WHEN jsonb_typeof(OLD.pending) = 'object' THEN OLD.pending #- '{recovery,lease_recoveries}' ELSE OLD.pending END)
               AND NEW.step IS NOT DISTINCT FROM OLD.step
               AND NOT (OLD.lease_owner IS NOT NULL AND NEW.lease_owner IS NULL) THEN
                RETURN NEW;
            END IF;
        END IF;
        v_state := 'pending';
        v_due := CURRENT_TIMESTAMP;
        IF NEW.control = 'ACTIVE' AND NEW.phase = 'WAITING' THEN
            IF NEW.wake_kind = 'timed' AND NEW.next_wake_at IS NOT NULL THEN
                v_state := 'deferred';
                v_due := NEW.next_wake_at;
            ELSIF NEW.wake_kind = 'event_only' THEN
                v_state := 'deferred';
                v_due := NULL;
            END IF;
        ELSIF NEW.control = 'ACTIVE'
              AND NEW.wake_kind = 'timed'
              AND NEW.next_wake_at IS NOT NULL
              AND NEW.next_wake_at > CURRENT_TIMESTAMP THEN
            v_state := 'deferred';
            v_due := NEW.next_wake_at;
        END IF;
        INSERT INTO run_activations (run_id, tenant, run_revision, reason, state, due_at)
        VALUES (NEW.id, NEW.tenant, NEW.revision, 'run_transition', v_state, v_due);
    ELSIF TG_TABLE_NAME = 'tasks' THEN
        IF NEW.status IS DISTINCT FROM OLD.status THEN
            INSERT INTO run_activations (run_id, tenant, run_revision, reason)
            SELECT r.id, r.tenant, r.revision, 'dependency_release' FROM task_dependencies d
              JOIN task_executions r ON r.task_id = d.task_id
             WHERE d.dependency_id = NEW.id
               AND r.phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED');
        END IF;
    ELSIF TG_TABLE_NAME = 'run_inputs' THEN
        -- The reserved prefixes of `RunInputKind::PREFIXES`. An input that cannot
        -- end the wait requests nothing.
        IF NOT starts_with(NEW.idempotency_key, 'team-notice:conductor-reply:')
           AND EXISTS (
                SELECT 1 FROM public.task_executions r
                 WHERE r.id = NEW.run_id
                   AND r.phase = 'WAITING'
                   AND r.control = 'ACTIVE'
                   AND r.wake_kind IN ('timed', 'event_only')
                   AND (r.pending->'data'->>'reason') IN ('task_wait', 'workspace')
                   AND (public.aidash_waits_for_reply(r.pending->'recovery')
                        OR (public.aidash_watches_tasks(r.pending->'recovery')
                            AND (starts_with(NEW.idempotency_key, 'subnode-result:')
                                 OR starts_with(NEW.idempotency_key, 'team-context:')
                                 OR starts_with(NEW.idempotency_key, 'background_exit:'))))
           ) THEN
            RETURN NEW;
        END IF;
        PERFORM aidash_request_activation(NEW.run_id, 'input');
    ELSIF TG_TABLE_NAME = 'human_requests' THEN
        IF TG_OP = 'INSERT' THEN
            IF NEW.response IS NULL THEN
                RETURN NEW;
            END IF;
        ELSIF NEW.response IS NOT DISTINCT FROM OLD.response THEN
            RETURN NEW;
        END IF;
        PERFORM aidash_request_activation(NEW.run_id, 'human_response');
    ELSIF TG_TABLE_NAME = 'core_records' THEN
        IF TG_OP = 'DELETE' THEN
            rec := OLD;
        ELSE
            rec := NEW;
        END IF;
        IF rec.kind IN ('outbound', 'disclosure', 'tool_call', 'sampling') THEN
            target_run := public.aidash_try_uuid(rec.data ->> 'run_id');
            IF target_run IS NOT NULL THEN
                IF TG_OP = 'DELETE' OR rec.state NOT IN ('pending', 'awaiting_home') THEN
                    v_state := 'pending';
                    v_due := CURRENT_TIMESTAMP;
                ELSIF rec.state = 'awaiting_home' THEN
                    IF TG_OP = 'UPDATE' AND OLD.state IS NOT DISTINCT FROM NEW.state THEN
                        RETURN NEW;
                    END IF;
                    v_state := 'pending';
                    v_due := CURRENT_TIMESTAMP;
                ELSE
                    v_state := 'deferred';
                    v_due := rec.expires_at;
                END IF;
                INSERT INTO run_activations (run_id, tenant, run_revision, reason, state, due_at)
                SELECT id, tenant, revision, 'approval', v_state, v_due
                  FROM task_executions
                 WHERE id = target_run
                   AND phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')
                   -- The Run may be entering this wait in a transaction that
                   -- read the undecided record and has not committed. Its row
                   -- still shows the earlier phase here, so a decision always
                   -- records its obligation; due() ignores one that is early.
                   AND (v_state = 'pending' OR TG_OP = 'UPDATE' OR (
                       pending->'data'->>'reason' = 'approval'
                       AND pending->'data'->'approval'->>'source' = 'capability'
                       AND pending->'data'->'approval'->>'approval_id' = rec.id::text));
            END IF;
        END IF;
    ELSIF TG_TABLE_NAME = 'core_runs' THEN
        PERFORM aidash_request_activation(NEW.run_id, 'core_admission');
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$;

DROP TRIGGER aidash_activation ON public.human_requests;
CREATE TRIGGER aidash_activation
    AFTER INSERT OR UPDATE OF response ON public.human_requests
    FOR EACH ROW EXECUTE FUNCTION public.aidash_activation_trigger();

DROP TRIGGER aidash_activation ON public.core_records;
CREATE TRIGGER aidash_activation
    AFTER INSERT OR UPDATE OF state, expires_at OR DELETE ON public.core_records
    FOR EACH ROW EXECUTE FUNCTION public.aidash_activation_trigger();

CREATE OR REPLACE FUNCTION public.aidash_operation_finished_activation() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.state IN ('prepared', 'submitted', 'running', 'cancelling') THEN
            PERFORM aidash_request_activation(OLD.run_id, 'operation_finished');
        END IF;
        RETURN OLD;
    END IF;
    IF OLD.state IN ('prepared', 'submitted', 'running', 'cancelling')
       AND NEW.state NOT IN ('prepared', 'submitted', 'running', 'cancelling') THEN
        PERFORM aidash_request_activation(NEW.run_id, 'operation_finished');
    END IF;
    RETURN NEW;
END;
$$;

DROP TRIGGER aidash_operation_finished_activation ON public.core_operations;
CREATE TRIGGER aidash_operation_finished_activation
    AFTER UPDATE OF state OR DELETE ON public.core_operations
    FOR EACH ROW EXECUTE FUNCTION public.aidash_operation_finished_activation();

CREATE FUNCTION public.aidash_dependency_removed_activation() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO run_activations (run_id, tenant, run_revision, reason)
    SELECT r.id, r.tenant, r.revision, 'dependency_release'
      FROM task_executions r
     WHERE r.task_id = OLD.task_id
       AND r.phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED');
    RETURN OLD;
END;
$$;

CREATE TRIGGER aidash_dependency_removed_activation
    AFTER DELETE ON public.task_dependencies
    FOR EACH ROW EXECUTE FUNCTION public.aidash_dependency_removed_activation();

-- Index-backed candidate union branches and unread run_inputs lookup.
CREATE INDEX task_executions_wake_immediate_idx
    ON public.task_executions (updated_at, id)
    WHERE phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')
      AND control <> 'PAUSED'
      AND wake_kind IN ('immediate', 'repair');

CREATE INDEX task_executions_wake_timed_idx
    ON public.task_executions (next_wake_at, id)
    WHERE phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')
      AND control <> 'PAUSED'
      AND wake_kind = 'timed'
      AND next_wake_at IS NOT NULL;

CREATE INDEX task_executions_input_wait_idx
    ON public.task_executions (id)
    WHERE phase = 'WAITING'
      AND control <> 'PAUSED'
      AND (pending->'data'->>'reason') IN ('task_wait', 'workspace', 'operation', 'external_agent_allowance');

CREATE INDEX run_inputs_run_seq_idx
    ON public.run_inputs (run_id, seq);

CREATE INDEX run_activations_due_eligible_idx
    ON public.run_activations (due_at, run_id)
    WHERE state IN ('pending', 'deferred') AND due_at IS NOT NULL;

CREATE INDEX run_activations_immediate_pending_idx
    ON public.run_activations (run_id)
    WHERE state = 'pending' AND due_at IS NULL;
