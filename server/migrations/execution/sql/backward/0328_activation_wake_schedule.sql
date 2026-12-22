-- #2016 PR 5 reverse: remove wake_schedule indexes, triggers, and helpers,
-- and restore the previous activation trigger definitions.

DROP INDEX public.run_activations_immediate_pending_idx;
DROP INDEX public.run_activations_due_eligible_idx;
DROP INDEX public.run_inputs_run_seq_idx;
DROP INDEX public.task_executions_input_wait_idx;
DROP INDEX public.task_executions_wake_timed_idx;
DROP INDEX public.task_executions_wake_immediate_idx;

DROP TRIGGER aidash_dependency_removed_activation ON public.task_dependencies;
DROP FUNCTION public.aidash_dependency_removed_activation();

DROP TRIGGER aidash_operation_finished_activation ON public.core_operations;
CREATE OR REPLACE FUNCTION public.aidash_operation_finished_activation() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.state IN ('prepared', 'submitted', 'running', 'cancelling')
       AND NEW.state NOT IN ('prepared', 'submitted', 'running', 'cancelling') THEN
        PERFORM aidash_request_activation(NEW.run_id, 'operation_finished');
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER aidash_operation_finished_activation
    AFTER UPDATE OF state ON public.core_operations
    FOR EACH ROW EXECUTE FUNCTION public.aidash_operation_finished_activation();

DROP TRIGGER aidash_activation ON public.core_records;
CREATE TRIGGER aidash_activation
    AFTER INSERT OR UPDATE OF state, expires_at ON public.core_records
    FOR EACH ROW EXECUTE FUNCTION public.aidash_activation_trigger();

DROP TRIGGER aidash_activation ON public.human_requests;
CREATE TRIGGER aidash_activation
    AFTER UPDATE OF response ON public.human_requests
    FOR EACH ROW EXECUTE FUNCTION public.aidash_activation_trigger();

CREATE OR REPLACE FUNCTION public.aidash_activation_trigger() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_TABLE_NAME = 'task_executions' THEN
        IF TG_OP = 'UPDATE' THEN
            IF NEW.phase IS NOT DISTINCT FROM OLD.phase
               AND NEW.control IS NOT DISTINCT FROM OLD.control
               AND (CASE WHEN jsonb_typeof(NEW.pending) = 'object' THEN NEW.pending #- '{recovery,lease_recoveries}' ELSE NEW.pending END) IS NOT DISTINCT FROM (CASE WHEN jsonb_typeof(OLD.pending) = 'object' THEN OLD.pending #- '{recovery,lease_recoveries}' ELSE OLD.pending END)
               AND NEW.step IS NOT DISTINCT FROM OLD.step
               AND NOT (OLD.lease_owner IS NOT NULL AND NEW.lease_owner IS NULL) THEN
                RETURN NEW;
            END IF;
        END IF;
        PERFORM aidash_request_activation(NEW.id, 'run_transition');
    ELSIF TG_TABLE_NAME = 'tasks' THEN
        IF NEW.status IS DISTINCT FROM OLD.status THEN
            INSERT INTO run_activations (run_id, tenant, run_revision, reason)
            SELECT r.id, r.tenant, r.revision, 'dependency_release' FROM task_dependencies d
              JOIN task_executions r ON r.task_id = d.task_id
             WHERE d.dependency_id = NEW.id
               AND r.phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED');
        END IF;
    ELSIF TG_TABLE_NAME = 'run_inputs' THEN
        PERFORM aidash_request_activation(NEW.run_id, 'input');
    ELSIF TG_TABLE_NAME = 'human_requests' THEN
        IF NEW.response IS DISTINCT FROM OLD.response THEN
            PERFORM aidash_request_activation(NEW.run_id, 'human_response');
        END IF;
    ELSIF TG_TABLE_NAME = 'core_records' THEN
        IF NEW.kind IN ('outbound', 'disclosure', 'tool_call') THEN
            INSERT INTO run_activations (run_id, tenant, run_revision, reason)
            SELECT id, tenant, revision, 'approval' FROM task_executions
             WHERE id = (NEW.data ->> 'run_id')::UUID
               AND pending -> 'data' ->> 'reason' = 'approval'
               AND pending -> 'data' -> 'approval' ->> 'source' = 'capability'
               AND pending -> 'data' -> 'approval' ->> 'approval_id' = NEW.id::TEXT;
        END IF;
    ELSIF TG_TABLE_NAME = 'core_runs' THEN
        PERFORM aidash_request_activation(NEW.run_id, 'core_admission');
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE FUNCTION public.aidash_request_activation(target uuid, cause text) RETURNS void
    LANGUAGE sql
    AS $$
    INSERT INTO run_activations (run_id, tenant, run_revision, reason)
    SELECT id, tenant, revision, cause FROM task_executions WHERE id = target;
$$;

DROP TRIGGER aidash_task_execution_wake ON public.task_executions;
DROP FUNCTION public.aidash_task_execution_wake_trigger();
DROP FUNCTION public.aidash_compute_task_execution_wake(uuid, uuid, text, text, bigint, jsonb, jsonb, jsonb, timestamptz);
DROP FUNCTION public.aidash_duty_event_deliverable(text, text, uuid);
DROP FUNCTION public.aidash_waits_for_reply(jsonb);
DROP FUNCTION public.aidash_watches_tasks(jsonb);
DROP FUNCTION public.aidash_recovery_integers_decodable(jsonb);
DROP FUNCTION public.aidash_home_poll_delay(jsonb);
DROP FUNCTION public.aidash_wait_decodable(jsonb);
DROP FUNCTION public.aidash_resume_decodable(jsonb);
DROP FUNCTION public.aidash_tool_state_decodable(jsonb);
DROP FUNCTION public.aidash_thinking_state_decodable(jsonb);
DROP FUNCTION public.aidash_read_plan_decodable(jsonb);
DROP FUNCTION public.aidash_tool_call_decodable(jsonb);
DROP FUNCTION public.aidash_integers_are(jsonb, text, boolean, text[]);
DROP FUNCTION public.aidash_fields_are(jsonb, text, text[]);
DROP FUNCTION public.aidash_optional_string(jsonb);
DROP FUNCTION public.aidash_try_timestamptz(text);
DROP FUNCTION public.aidash_try_bigint(text);
DROP FUNCTION public.aidash_try_uuid(text);

ALTER TABLE public.task_executions DROP CONSTRAINT task_executions_wake_kind_check;
