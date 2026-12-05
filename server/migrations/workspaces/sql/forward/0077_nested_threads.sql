ALTER FUNCTION assign_thread_card() RENAME TO assign_top_level_card;
DROP TRIGGER assign_thread_card ON threads;
CREATE TRIGGER assign_thread_card BEFORE INSERT ON threads
FOR EACH ROW WHEN (NEW.card_thread_id IS NULL) EXECUTE FUNCTION assign_top_level_card();

CREATE FUNCTION inherit_card_thread() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT created_by, node_readable INTO STRICT NEW.created_by, NEW.node_readable
    FROM threads WHERE id = NEW.card_thread_id AND tenant = NEW.tenant AND node = NEW.node
        AND conducted AND card_thread_id IS NULL AND deleted_at IS NULL
        AND closed_at IS NULL AND archived_at IS NULL FOR SHARE;
    NEW.card_number := NULL;
    RETURN NEW;
END;
$$;
CREATE TRIGGER inherit_card_thread BEFORE INSERT ON threads
FOR EACH ROW WHEN (NEW.card_thread_id IS NOT NULL) EXECUTE FUNCTION inherit_card_thread();

CREATE FUNCTION propagate_card_state() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE threads SET archived_at = NEW.archived_at, deleted_at = NEW.deleted_at,
        node_readable = NEW.node_readable
    WHERE card_thread_id = NEW.id;
    RETURN NEW;
END;
$$;
CREATE TRIGGER propagate_card_state AFTER UPDATE OF archived_at, deleted_at, node_readable ON threads
FOR EACH ROW WHEN (OLD.card_thread_id IS NULL) EXECUTE FUNCTION propagate_card_state();
