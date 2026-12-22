-- #1847 PR 4 (ADR 0222): triggers on the hot tables stop taking locks the
-- Card Writer and the inbox heads now own.
--
-- Raw SQL (the framework cannot express triggers or PL/pgSQL functions).
-- Moving this logic to Rust is #1850.

-- 1. The legacy message triggers served old servers during rolling upgrades.
-- Deploys now stop every process and start together, and current servers
-- bind run inputs to messages themselves (RunInput::bind_message). The
-- bridge and the output gate also locked the Run row on every message.
DROP TRIGGER gate_legacy_federated_run_message ON public.messages;
DROP TRIGGER gate_legacy_run_message ON public.messages;
DROP TRIGGER gate_legacy_run_output ON public.messages;
DROP TRIGGER legacy_run_input_bridge ON public.messages;
DROP FUNCTION public.gate_legacy_federated_run_message();
DROP FUNCTION public.gate_legacy_run_message();
DROP FUNCTION public.gate_legacy_run_output();
DROP FUNCTION public.legacy_run_input_bridge();

-- 2. Ending a Task no longer locks every Run of the Task. Every sender locks
-- the Run's inbox head before it inserts an input (0312), so locking the
-- heads is enough to keep an input from slipping past this check. Inbox
-- heads are leaf locks: nothing is taken after them.
CREATE OR REPLACE FUNCTION public.gate_remote_task_terminal() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.status IN ('COMPLETED', 'FAILED', 'CANCELLED', 'ABANDONED')
        AND NEW.status IS DISTINCT FROM OLD.status THEN
        -- Rewriting tenant with itself only takes the row lock.
        INSERT INTO run_inbox_heads (run_id, tenant)
        SELECT id, tenant FROM task_executions
        WHERE task_id = OLD.id
        ORDER BY tenant, id
        ON CONFLICT (run_id) DO UPDATE SET tenant = EXCLUDED.tenant;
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

-- 3. A Task write only needs the conducted Thread to stay open, so it shares
-- the row. Closing (close_conducted_thread) and reopening still update it.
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
    FOR SHARE;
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

-- 4. Parent and dependency edges stay inside one Thread (tasks_parent_thread,
-- tasks_dependencies_source_thread, tasks_dependencies_target_thread), so a
-- cycle can only form inside one Thread. Serialize hierarchy changes per
-- Thread, and only when an edge actually changes.
--
-- A new Task needs no key unless it has both a parent and dependencies.
-- No edge can point at a row another transaction has not committed (the
-- foreign key does not see it), so a cycle through a new row needs a path
-- into it and a path out of it. Only its parent edge leads in and only its
-- dependencies lead out: with both, a concurrent edge from a dependency
-- back to the parent closes a cycle neither deferred check can see.
DROP TRIGGER tasks_hierarchy_serialize ON public.tasks;
CREATE OR REPLACE FUNCTION public.lock_task_hierarchy_before_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- Two keys in a fixed order when a Task moves between Threads. OLD is
    -- NULL on INSERT.
    PERFORM pg_advisory_xact_lock(70721021, hashtext(TG_TABLE_SCHEMA || ':' || thread::text))
    FROM unnest(ARRAY[CASE WHEN TG_OP = 'UPDATE' THEN OLD.thread_id END, NEW.thread_id]) AS thread
    WHERE thread IS NOT NULL
    GROUP BY thread
    ORDER BY thread;
    RETURN NEW;
END $$;
CREATE TRIGGER tasks_hierarchy_serialize BEFORE UPDATE OF id, parent_id, thread_id, dependencies
    ON public.tasks FOR EACH ROW
    WHEN (OLD.id IS DISTINCT FROM NEW.id
        OR OLD.parent_id IS DISTINCT FROM NEW.parent_id
        OR OLD.thread_id IS DISTINCT FROM NEW.thread_id
        OR OLD.dependencies IS DISTINCT FROM NEW.dependencies)
    EXECUTE FUNCTION public.lock_task_hierarchy_before_change();
CREATE TRIGGER tasks_hierarchy_serialize_insert BEFORE INSERT ON public.tasks FOR EACH ROW
    WHEN (NEW.parent_id IS NOT NULL AND cardinality(NEW.dependencies) > 0)
    EXECUTE FUNCTION public.lock_task_hierarchy_before_change();
CREATE OR REPLACE FUNCTION public.guard_task_parent_cycle() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- tasks_hierarchy_serialize already took this Thread's key when an edge
    -- changed; keep the acquisition as a defensive guard.
    IF (TG_OP = 'INSERT' AND NEW.parent_id IS NOT NULL AND cardinality(NEW.dependencies) > 0)
        OR (TG_OP = 'UPDATE' AND (OLD.parent_id IS DISTINCT FROM NEW.parent_id
            OR OLD.thread_id IS DISTINCT FROM NEW.thread_id
            OR OLD.id IS DISTINCT FROM NEW.id)) THEN
        PERFORM pg_advisory_xact_lock(70721021, hashtext(TG_TABLE_SCHEMA || ':' || NEW.thread_id::text));
    END IF;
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
