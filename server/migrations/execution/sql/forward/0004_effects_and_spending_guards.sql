-- A changed destination, target or argument needs its own consent (ADR 0289).
CREATE TRIGGER tool_consents_keep_their_call BEFORE UPDATE ON public.tool_consents
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - ARRAY['status', 'decided_by', 'decided_at', 'mcp_client_id', 'mcp_client_name', 'mcp_answer_source', 'updated_at'])
        IS DISTINCT FROM (to_jsonb(OLD) - ARRAY['status', 'decided_by', 'decided_at', 'mcp_client_id', 'mcp_client_name', 'mcp_answer_source', 'updated_at'])
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'a consent covers one exact call; a changed call needs its own');

CREATE TRIGGER tool_consents_keep_their_answer BEFORE UPDATE ON public.tool_consents
    FOR EACH ROW WHEN (
        OLD.status <> 'pending'
        AND (
            (NEW.decided_by, NEW.decided_at, NEW.mcp_client_id, NEW.mcp_client_name, NEW.mcp_answer_source)
                IS DISTINCT FROM (OLD.decided_by, OLD.decided_at, OLD.mcp_client_id, OLD.mcp_client_name, OLD.mcp_answer_source)
            OR (NEW.status <> OLD.status AND NOT (OLD.status = 'approved' AND NEW.status = 'invalidated'))
        )
    )
    EXECUTE FUNCTION public.aidash_refuse_change('an answered consent cannot be answered again');

CREATE TRIGGER external_operations_keep_their_intent BEFORE UPDATE ON public.external_operations
    FOR EACH ROW WHEN (
        (NEW.task_id, NEW.initiating_event_key, NEW.connection_id, NEW.operation_name, NEW.target_key)
        IS DISTINCT FROM
        (OLD.task_id, OLD.initiating_event_key, OLD.connection_id, OLD.operation_name, OLD.target_key)
    )
    EXECUTE FUNCTION public.aidash_refuse_change('an external operation keeps the intent it was reserved for');

-- A sent call is one call for ever. Only a receipt that it never left frees the
-- record for another send.
CREATE TRIGGER external_operations_keep_what_was_sent BEFORE UPDATE ON public.external_operations
    FOR EACH ROW WHEN (
        OLD.state IN ('dispatched_outcome_unknown', 'succeeded', 'failed_after_send')
        AND (NEW.destination, NEW.arguments_json, NEW.arguments_sha256, NEW.consent_id, NEW.advance_consent_id,
             NEW.dispatcher_run_id, NEW.dispatcher_execution_generation, NEW.dispatched_at)
            IS DISTINCT FROM
            (OLD.destination, OLD.arguments_json, OLD.arguments_sha256, OLD.consent_id, OLD.advance_consent_id,
             OLD.dispatcher_run_id, OLD.dispatcher_execution_generation, OLD.dispatched_at)
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a sent operation keeps what was sent, by whom and when');

-- A person's word that nothing arrived is not evidence, and nothing but evidence
-- may move an operation that may have left (ADR 0286).
CREATE TRIGGER external_operations_settle_on_evidence BEFORE UPDATE ON public.external_operations
    FOR EACH ROW WHEN (
        NOT (NEW.receipts_json @> OLD.receipts_json AND NEW.reports_json @> OLD.reports_json)
        OR (OLD.state IN ('succeeded', 'failed_after_send', 'stopped') AND NEW.state <> OLD.state)
        OR (
            OLD.state = 'dispatched_outcome_unknown' AND NEW.state <> OLD.state
            AND (
                NEW.state NOT IN ('succeeded', 'definitely_not_sent', 'failed_after_send')
                OR NEW.receipts_json = OLD.receipts_json
            )
        )
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'the outcome of a sent operation changes only with a new receipt, and receipts are kept');

-- `reserved` is the one state in which every check has held. A receipt that a call
-- never left does not undo a person's decision to stop what depends on it.
CREATE TRIGGER external_operations_leave_only_when_reserved BEFORE UPDATE ON public.external_operations
    FOR EACH ROW WHEN (
        (NEW.state = 'dispatched_outcome_unknown' AND OLD.state NOT IN ('reserved', 'dispatched_outcome_unknown'))
        OR (
            OLD.dependent_work_stopped_at IS NOT NULL
            AND (
                NEW.dependent_work_stopped_at IS DISTINCT FROM OLD.dependent_work_stopped_at
                OR (NEW.state = 'reserved' AND OLD.state <> 'reserved')
            )
        )
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'an operation is sent only after it was reserved, and never once a person stopped it');

-- A receipt settles the attempt it belongs to, once. It may come late, and it
-- outranks an earlier belief that nothing was sent (ADR 0285).
CREATE TRIGGER inference_attempts_settle_once BEFORE UPDATE ON public.inference_attempts
    FOR EACH ROW WHEN (
        (OLD.outcome = 'completed' AND NEW.* IS DISTINCT FROM OLD.*)
        OR (OLD.outcome = 'rejected' AND NEW.outcome NOT IN ('rejected', 'completed'))
        OR (to_jsonb(NEW) - ARRAY['settled_nanocredits', 'input_tokens', 'output_tokens', 'cache_read_tokens',
                                  'outcome', 'settled_at'])
           IS DISTINCT FROM
           (to_jsonb(OLD) - ARRAY['settled_nanocredits', 'input_tokens', 'output_tokens', 'cache_read_tokens',
                                  'outcome', 'settled_at'])
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a model call settles once, under the attempt that made it');

-- FOR SHARE makes a takeover of the Run wait for this grant, and so revoke it.
CREATE FUNCTION public.aidash_admit_egress_grant() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $admit$
BEGIN
    PERFORM FROM public.task_runs r
    WHERE r.workspace_id = NEW.workspace_id AND r.id = NEW.run_id
      AND r.phase = 'running' AND r.execution_generation = NEW.execution_generation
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

CREATE TRIGGER egress_grants_follow_the_lease BEFORE INSERT ON public.egress_grants
    FOR EACH ROW EXECUTE FUNCTION public.aidash_admit_egress_grant();

CREATE TRIGGER egress_grants_stay_revoked BEFORE UPDATE ON public.egress_grants
    FOR EACH ROW WHEN (
        (to_jsonb(NEW) - 'revoked_at') IS DISTINCT FROM (to_jsonb(OLD) - 'revoked_at')
        OR (OLD.revoked_at IS NOT NULL AND NEW.revoked_at IS DISTINCT FROM OLD.revoked_at)
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a revoked Egress grant stays revoked');

-- In the transaction that ends an execution, so no code path can forget it.
CREATE FUNCTION public.aidash_revoke_egress_grants() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $revoke$
BEGIN
    UPDATE public.egress_grants g SET revoked_at = clock_timestamp()
    WHERE g.workspace_id = NEW.workspace_id AND g.run_id = NEW.id AND g.revoked_at IS NULL
      AND (NEW.phase <> 'running' OR g.execution_generation <> NEW.execution_generation);
    RETURN NULL;
END
$revoke$;

CREATE TRIGGER task_runs_revoke_egress AFTER UPDATE ON public.task_runs
    FOR EACH ROW WHEN (
        OLD.phase = 'running'
        AND (NEW.phase <> 'running' OR NEW.execution_generation <> OLD.execution_generation)
    )
    EXECUTE FUNCTION public.aidash_revoke_egress_grants();
