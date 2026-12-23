-- Restores the trigger locks of execution 0150, workspaces 0001, 0006 and 0074.
DROP TRIGGER tasks_hierarchy_serialize_insert ON public.tasks;
DROP TRIGGER tasks_hierarchy_serialize ON public.tasks;
CREATE OR REPLACE FUNCTION public.lock_task_hierarchy_before_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(70721021, hashtext(TG_TABLE_SCHEMA));
    RETURN NULL;
END $$;
CREATE TRIGGER tasks_hierarchy_serialize BEFORE INSERT OR UPDATE OF id, parent_id, thread_id, dependencies ON public.tasks FOR EACH STATEMENT EXECUTE FUNCTION public.lock_task_hierarchy_before_change();
CREATE OR REPLACE FUNCTION public.guard_task_parent_cycle() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- The statement trigger takes the shared lock before deferred-check
    -- snapshots are established; keep this acquisition as a defensive guard.
    -- Scope serialization to this schema's task hierarchy. Isolated tenant/test
    -- schemas share a database but must not block one another's graph writes.
    PERFORM pg_advisory_xact_lock(70721021, hashtext(TG_TABLE_SCHEMA));
    IF EXISTS (
        WITH RECURSIVE walk(current_id, parent_id, path, cycle) AS (
            SELECT id, parent_id, ARRAY[id], false
            FROM tasks
            WHERE id = NEW.id
            UNION ALL
            SELECT t.id, t.parent_id, w.path || t.id, t.id = ANY(w.path)
            FROM walk w
            JOIN tasks t ON t.id = w.parent_id
            WHERE NOT w.cycle
        )
        SELECT 1 FROM walk WHERE cycle
    ) THEN
        RAISE EXCEPTION 'task parent hierarchy contains a cycle'
            USING ERRCODE = '23514', CONSTRAINT = 'tasks_parent_cycle';
    END IF;
    RETURN NEW;
END $$;
CREATE OR REPLACE FUNCTION guard_conducted_task_write() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    closed timestamptz;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF OLD.thread_id IS DISTINCT FROM NEW.thread_id AND EXISTS (
            SELECT 1 FROM threads WHERE id IN (OLD.thread_id, NEW.thread_id) AND conducted
        ) THEN
            RAISE EXCEPTION 'cannot move Tasks into or out of a conducted Thread' USING ERRCODE = '23514';
        END IF;
    END IF;
    SELECT closed_at INTO closed FROM threads
    WHERE id = NEW.thread_id AND conducted AND deleted_at IS NULL
    FOR NO KEY UPDATE;
    IF FOUND THEN
        IF closed IS NOT NULL THEN
            RAISE EXCEPTION 'conducted Thread is closed' USING ERRCODE = '23514';
        END IF;
        IF TG_OP = 'UPDATE' THEN
            IF (OLD.parent_id IS NULL) <> (NEW.parent_id IS NULL) THEN
                RAISE EXCEPTION 'cannot replace a conducted Root Task' USING ERRCODE = '23514';
            END IF;
        ELSIF NEW.parent_id IS NULL THEN
            RAISE EXCEPTION 'conducted Thread already has its Root Task' USING ERRCODE = '23514';
        END IF;
    END IF;
    RETURN NEW;
END;
$$;
CREATE OR REPLACE FUNCTION public.gate_remote_task_terminal() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'ABANDONED')
        AND NEW.status IS DISTINCT FROM OLD.status THEN
        PERFORM id FROM task_executions WHERE task_id = OLD.id FOR UPDATE;
        IF EXISTS (
                SELECT 1 FROM remote_run_message_fences
                WHERE task_id = OLD.id
                  AND NOT consumed
                  AND (expires_at IS NULL OR expires_at > CURRENT_TIMESTAMP)
            ) OR EXISTS (
                SELECT 1 FROM task_executions AS r
                WHERE r.task_id = OLD.id
                  AND r.lease_owner IS NOT NULL
                  AND NOT r.ledger_worker_ready
                  AND EXISTS (
                      SELECT 1 FROM run_inputs AS i
                      WHERE i.run_id = r.id AND i.seq > r.observed_input_seq
                  )
            ) THEN
            RAISE EXCEPTION USING ERRCODE = 'A3301',
                MESSAGE = 'run messages await inference';
        END IF;
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE FUNCTION public.gate_legacy_federated_run_message()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
DECLARE
    uuid_pattern CONSTANT text := '[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}';
BEGIN
    IF NEW.idempotency_key ~ ('^.+:' || uuid_pattern || ':human:' || uuid_pattern || ':' || uuid_pattern || '$')
        OR NEW.idempotency_key ~ ('^.+:' || uuid_pattern || ':subject-human:.+:' || uuid_pattern || ':' || uuid_pattern || '$') THEN
        IF current_setting('aidash.run_message_delivery', true) IS DISTINCT FROM 'true' THEN
            IF NOT EXISTS (SELECT 1 FROM messages AS existing
                WHERE existing.idempotency_key = NEW.idempotency_key
                    AND existing.thread_id = NEW.thread_id
                    AND existing.sender = NEW.sender
                    AND existing.content = NEW.content) THEN
                RAISE EXCEPTION 'federated run messages require upgraded ledger delivery';
            END IF;
        END IF;
    END IF;
    RETURN NEW;
END;
$function$;
CREATE OR REPLACE FUNCTION public.gate_legacy_run_message()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
DECLARE
    uuid_pattern CONSTANT text := '[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}';
    target_run uuid;
BEGIN
    IF NEW.idempotency_key IS NULL THEN
        IF EXISTS (SELECT 1 FROM task_executions WHERE thread_id = NEW.thread_id
            AND phase NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')) THEN
            RAISE EXCEPTION 'unkeyed messages require upgraded run admission while a run is active';
        END IF;
        RETURN NEW;
    END IF;

    IF NEW.idempotency_key ~ ('^human:' || uuid_pattern || ':' || uuid_pattern || '$') THEN
        target_run := split_part(NEW.idempotency_key, ':', 2)::uuid;
    ELSIF NEW.idempotency_key LIKE 'subject-human:%'
        AND right(NEW.idempotency_key, 74) ~ ('^:' || uuid_pattern || ':' || uuid_pattern || '$') THEN
        target_run := split_part(right(NEW.idempotency_key, 74), ':', 2)::uuid;
    ELSE
        RETURN NEW;
    END IF;

    IF EXISTS (SELECT 1 FROM task_executions WHERE id = target_run AND thread_id = NEW.thread_id)
        AND NOT EXISTS (SELECT 1 FROM run_inputs
            WHERE run_id = target_run AND idempotency_key = NEW.idempotency_key) THEN
        RAISE EXCEPTION 'run-directed messages require upgraded ledger admission';
    END IF;
    RETURN NEW;
END;
$function$;
CREATE OR REPLACE FUNCTION public.gate_legacy_run_output()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
DECLARE
    uuid_pattern CONSTANT text := '[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}';
    target_run uuid;
    target_task uuid;
    peer_key_parts text[];
BEGIN
    IF NEW.idempotency_key ~ ('^' || uuid_pattern || ':[0-9]+:output$') THEN
        target_run := split_part(NEW.idempotency_key, ':', 1)::uuid;
    ELSIF NEW.idempotency_key ~ ('^.*:' || uuid_pattern || ':' || uuid_pattern || ':[0-9]+:output$') THEN
        peer_key_parts := regexp_match(
            NEW.idempotency_key,
            '^.*:(' || uuid_pattern || '):(' || uuid_pattern || '):[0-9]+:output$'
        );
        target_task := peer_key_parts[1]::uuid;
        target_run := peer_key_parts[2]::uuid;
    END IF;

	IF target_task IS NOT NULL THEN
		-- Peer-prefixed output is written on the home node, where the executor's
		-- run row does not exist. Serialize against the task reservation and reject
		-- an old home API write while its remote input fence is still active.
		PERFORM id FROM tasks
		WHERE id = target_task AND thread_id = NEW.thread_id
		FOR UPDATE;
		IF FOUND
			AND current_setting('aidash.input_ledger_worker', true) IS DISTINCT FROM 'true'
			AND EXISTS (
				SELECT 1 FROM remote_run_message_fences
				WHERE task_id = target_task
				  AND run_id = target_run
				  AND NOT consumed
				  AND (expires_at IS NULL OR expires_at > CURRENT_TIMESTAMP)
			) THEN
			RAISE EXCEPTION 'run input ledger requires fenced response publication';
		END IF;
	END IF;

    IF target_run IS NOT NULL THEN
        PERFORM id FROM task_executions
        WHERE id = target_run
          AND thread_id = NEW.thread_id
          AND (target_task IS NULL OR task_id = target_task)
        FOR UPDATE;
        IF FOUND
            AND current_setting('aidash.input_ledger_worker', true) IS DISTINCT FROM 'true'
            AND EXISTS (SELECT 1 FROM run_inputs WHERE run_id = target_run) THEN
            RAISE EXCEPTION 'run input ledger requires fenced response publication';
        END IF;
    END IF;
    RETURN NEW;
END;
$function$;
CREATE OR REPLACE FUNCTION public.legacy_run_input_bridge()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
DECLARE
    uuid_pattern CONSTANT text := '[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}';
    target_run uuid;
    current_run record;
    existing_content text;
BEGIN
    IF NEW.idempotency_key ~ ('^human:' || uuid_pattern || ':' || uuid_pattern || '$') THEN
        target_run := split_part(NEW.idempotency_key, ':', 2)::uuid;
    ELSIF NEW.idempotency_key LIKE 'subject-human:%'
        AND right(NEW.idempotency_key, 74) ~ ('^:' || uuid_pattern || ':' || uuid_pattern || '$') THEN
        target_run := split_part(right(NEW.idempotency_key, 74), ':', 2)::uuid;
    ELSE
        RETURN NEW;
    END IF;

    SELECT r.phase, r.control, r.pending INTO current_run
    FROM task_executions AS r WHERE r.id = target_run AND r.thread_id = NEW.thread_id FOR UPDATE;
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;

    SELECT content INTO existing_content FROM run_inputs
    WHERE run_id = target_run AND idempotency_key = NEW.idempotency_key;
    IF FOUND THEN
        IF existing_content <> NEW.content THEN
            RAISE EXCEPTION 'run message idempotency key reused';
        END IF;
        UPDATE run_inputs SET message_id = NEW.id
        WHERE run_id = target_run AND idempotency_key = NEW.idempotency_key
            AND (message_id IS NULL OR message_id = NEW.id);
        IF NOT FOUND THEN
            RAISE EXCEPTION 'run input message binding changed';
        END IF;
        RETURN NEW;
    END IF;

    IF current_run.pending->'data'->>'finalizing' = 'true'
        OR current_run.pending->'data'->>'reason' = 'failure_delivery'
        OR current_run.control = 'CANCELLED'
        OR current_run.phase IN ('COMPLETED', 'FAILED', 'CANCELLED') THEN
        RAISE EXCEPTION 'run message arrived after finalization';
    END IF;
    INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key, message_id)
    VALUES (target_run, NEW.tenant, NEW.sender, NEW.content, NEW.idempotency_key, NEW.id);
    RETURN NEW;
END;
$function$;
CREATE TRIGGER gate_legacy_federated_run_message BEFORE INSERT ON public.messages FOR EACH ROW EXECUTE FUNCTION public.gate_legacy_federated_run_message();
CREATE TRIGGER gate_legacy_run_message BEFORE INSERT ON public.messages FOR EACH ROW EXECUTE FUNCTION public.gate_legacy_run_message();
CREATE TRIGGER gate_legacy_run_output BEFORE INSERT ON public.messages FOR EACH ROW EXECUTE FUNCTION public.gate_legacy_run_output();
CREATE TRIGGER legacy_run_input_bridge AFTER INSERT ON public.messages FOR EACH ROW EXECUTE FUNCTION public.legacy_run_input_bridge();
