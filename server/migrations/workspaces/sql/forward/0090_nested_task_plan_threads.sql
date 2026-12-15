CREATE OR REPLACE FUNCTION inherit_card_thread() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT created_by, node_readable INTO STRICT NEW.created_by, NEW.node_readable
    FROM threads WHERE id = NEW.card_thread_id AND tenant = NEW.tenant AND node = NEW.node
        AND conducted AND deleted_at IS NULL AND closed_at IS NULL AND archived_at IS NULL FOR SHARE;
    NEW.card_number := NULL;
    RETURN NEW;
END;
$$;

DROP TRIGGER propagate_card_state ON threads;
CREATE TRIGGER propagate_card_state AFTER UPDATE OF archived_at, deleted_at, node_readable ON threads
FOR EACH ROW WHEN (OLD.archived_at IS DISTINCT FROM NEW.archived_at
    OR OLD.deleted_at IS DISTINCT FROM NEW.deleted_at
    OR OLD.node_readable IS DISTINCT FROM NEW.node_readable) EXECUTE FUNCTION propagate_card_state();
