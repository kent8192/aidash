SET LOCAL aidash.scope = 'deployment';
CREATE TYPE public.aidash_execution_key AS (node text, card_id uuid);

CREATE FUNCTION public.aidash_thread_key(owner_tenant text, leaf uuid)
RETURNS public.aidash_execution_key LANGUAGE sql STABLE STRICT AS $$
    WITH RECURSIVE lineage AS (
        SELECT node, id, card_thread_id FROM public.threads
        WHERE tenant = owner_tenant AND id = leaf
        UNION
        SELECT p.node, p.id, p.card_thread_id FROM public.threads p
        JOIN lineage child ON child.card_thread_id = p.id AND child.node = p.node
        WHERE p.tenant = owner_tenant
    )
    SELECT node, id FROM lineage WHERE card_thread_id IS NULL
$$;

CREATE FUNCTION public.aidash_run_key(owner_tenant text, run uuid)
RETURNS public.aidash_execution_key LANGUAGE sql STABLE STRICT AS $$
    SELECT node, card_id FROM public.task_executions WHERE tenant = owner_tenant AND id = run
$$;

CREATE FUNCTION public.aidash_call_key(owner_tenant text, call_id uuid)
RETURNS public.aidash_execution_key LANGUAGE sql STABLE STRICT AS $$
    SELECT node, card_id FROM public.model_calls WHERE tenant = owner_tenant AND id = call_id
$$;

CREATE FUNCTION public.aidash_place_tasks() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE placement public.aidash_execution_key;
BEGIN
    placement := public.aidash_thread_key(NEW.tenant, NEW.thread_id);
    NEW.node := placement.node;
    NEW.card_id := placement.card_id;
    RETURN NEW;
END;
$$;

ALTER TABLE public.tasks
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_thread_key(tenant, thread_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_thread_key(tenant, thread_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, thread_id, card_id, node ON public.tasks
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_tasks();

CREATE FUNCTION public.aidash_place_task_executions() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE placement public.aidash_execution_key;
BEGIN
    placement := public.aidash_thread_key(NEW.tenant, CASE WHEN NEW.context #>> '{binding_snapshot,remote}' = 'true' THEN NULL ELSE NEW.thread_id END);
    NEW.card_id := placement.card_id;
    RETURN NEW;
END;
$$;

ALTER TABLE public.task_executions
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_thread_key(tenant, CASE WHEN context #>> '{binding_snapshot,remote}' = 'true' THEN NULL ELSE thread_id END))).card_id;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, thread_id, card_id, node ON public.task_executions
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_task_executions();

CREATE FUNCTION public.aidash_place_generation_requests() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE placement public.aidash_execution_key;
BEGIN
    placement := public.aidash_thread_key(NEW.tenant, NEW.local_thread_id);
    NEW.card_id := placement.card_id;
    RETURN NEW;
END;
$$;

ALTER TABLE public.generation_requests
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_thread_key(tenant, local_thread_id))).card_id;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, local_thread_id, card_id, node ON public.generation_requests
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_generation_requests();

CREATE FUNCTION public.aidash_place_events() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE placement public.aidash_execution_key;
BEGIN
    placement := public.aidash_thread_key(NEW.tenant, NEW.thread_id);
    NEW.card_id := placement.card_id;
    RETURN NEW;
END;
$$;

ALTER TABLE public.events
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_thread_key(tenant, thread_id))).card_id;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, thread_id, card_id, node ON public.events
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_events();

CREATE FUNCTION public.aidash_place_model_calls() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE placement public.aidash_execution_key;
BEGIN
    placement := public.aidash_run_key(NEW.tenant, NEW.run_id);
    NEW.card_id := placement.card_id;
    RETURN NEW;
END;
$$;

ALTER TABLE public.model_calls
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.model_calls
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_model_calls();

ALTER TABLE public.stints
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.stints
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_model_calls();

CREATE FUNCTION public.aidash_place_run_inputs() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE placement public.aidash_execution_key;
BEGIN
    placement := public.aidash_run_key(NEW.tenant, NEW.run_id);
    NEW.node := placement.node;
    NEW.card_id := placement.card_id;
    RETURN NEW;
END;
$$;

ALTER TABLE public.run_inputs
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.run_inputs
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.run_context_events
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.run_context_events
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.run_task_snapshots
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.run_task_snapshots
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.inference_progress
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.inference_progress
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.run_activations
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.run_activations
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.invocations
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.invocations
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.human_requests
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.human_requests
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.decision_evidence
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.decision_evidence
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.decision_attempts
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.decision_attempts
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_model_calls();

ALTER TABLE public.generation_usage
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.generation_usage
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.core_runs
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.core_runs
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.egress_requests
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.egress_requests
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.egress_run_revocations
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.egress_run_revocations
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.subnode_operation_receipts
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.subnode_operation_receipts
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

ALTER TABLE public.context_compaction_attempts
    ALTER COLUMN card_id TYPE uuid USING ((public.aidash_run_key(tenant, run_id))).card_id,
    ALTER COLUMN node TYPE text USING ((public.aidash_run_key(tenant, run_id))).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, card_id, node ON public.context_compaction_attempts
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_run_inputs();

CREATE FUNCTION public.aidash_place_inference_attempts() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE placement public.aidash_execution_key;
BEGIN
    placement := CASE WHEN NEW.model_call_id IS NULL THEN public.aidash_run_key(NEW.tenant, NEW.run_id) ELSE public.aidash_call_key(NEW.tenant, NEW.model_call_id) END;
    NEW.node := placement.node;
    NEW.card_id := placement.card_id;
    RETURN NEW;
END;
$$;

ALTER TABLE public.inference_attempts
    ALTER COLUMN card_id TYPE uuid USING ((CASE WHEN model_call_id IS NULL THEN public.aidash_run_key(tenant, run_id) ELSE public.aidash_call_key(tenant, model_call_id) END)).card_id,
    ALTER COLUMN node TYPE text USING ((CASE WHEN model_call_id IS NULL THEN public.aidash_run_key(tenant, run_id) ELSE public.aidash_call_key(tenant, model_call_id) END)).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, model_call_id, card_id, node ON public.inference_attempts
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_inference_attempts();

ALTER TABLE public.inference_usage
    ALTER COLUMN card_id TYPE uuid USING ((CASE WHEN model_call_id IS NULL THEN public.aidash_run_key(tenant, run_id) ELSE public.aidash_call_key(tenant, model_call_id) END)).card_id,
    ALTER COLUMN node TYPE text USING ((CASE WHEN model_call_id IS NULL THEN public.aidash_run_key(tenant, run_id) ELSE public.aidash_call_key(tenant, model_call_id) END)).node;
CREATE TRIGGER aidash_execution_placement BEFORE INSERT OR UPDATE OF tenant, run_id, model_call_id, card_id, node ON public.inference_usage
    FOR EACH ROW EXECUTE FUNCTION public.aidash_place_inference_attempts();
