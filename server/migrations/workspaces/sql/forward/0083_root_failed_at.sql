-- #1271 decision 4: the conducted Thread records when its Root Task entered
-- failed, and clears it when the Root leaves failed (a reopen). Reinhardt has
-- no migration operation for a trigger, so this is raw DDL.
CREATE FUNCTION record_root_failed_at() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status = 'FAILED' THEN
        UPDATE threads SET root_failed_at = CURRENT_TIMESTAMP
        WHERE id = NEW.thread_id AND conducted AND root_failed_at IS NULL;
    ELSE
        UPDATE threads SET root_failed_at = NULL
        WHERE id = NEW.thread_id AND conducted AND root_failed_at IS NOT NULL;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER record_root_failed_at AFTER UPDATE OF status ON tasks
FOR EACH ROW WHEN (NEW.parent_id IS NULL AND NEW.status IS DISTINCT FROM OLD.status)
EXECUTE FUNCTION record_root_failed_at();
