CREATE FUNCTION assign_thread_card() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE nodes SET last_card_number = last_card_number + 1
    WHERE tenant = NEW.tenant AND name = NEW.node
    RETURNING last_card_number INTO STRICT NEW.card_number;
    RETURN NEW;
END;
$$;
CREATE TRIGGER assign_thread_card BEFORE INSERT ON threads
FOR EACH ROW EXECUTE FUNCTION assign_thread_card();

CREATE FUNCTION close_conducted_thread() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE threads SET closed_at = CURRENT_TIMESTAMP, revision = revision + 1
    WHERE id = NEW.thread_id AND conducted AND closed_at IS NULL AND deleted_at IS NULL;
    RETURN NEW;
END;
$$;
CREATE TRIGGER close_conducted_thread AFTER UPDATE OF status ON tasks
FOR EACH ROW WHEN (NEW.parent_id IS NULL AND NEW.status IN ('COMPLETED', 'CANCELLED', 'ABANDONED')
    AND NEW.status IS DISTINCT FROM OLD.status) EXECUTE FUNCTION close_conducted_thread();

-- Worker and remote callbacks also write Tasks. Lock the same conducted
-- Thread as the reopen decision before accepting an insert or update.
CREATE FUNCTION guard_conducted_task_write() RETURNS trigger LANGUAGE plpgsql AS $$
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
CREATE TRIGGER guard_conducted_task_write BEFORE INSERT OR UPDATE ON tasks
FOR EACH ROW EXECUTE FUNCTION guard_conducted_task_write();
