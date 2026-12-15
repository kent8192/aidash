DO $$ BEGIN
    IF EXISTS (SELECT 1 FROM threads WHERE card_thread_id IS NOT NULL) THEN
        RAISE EXCEPTION 'nested Threads require the Card hierarchy' USING ERRCODE = '55000';
    END IF;
END $$;
DROP TRIGGER propagate_card_state ON threads;
DROP FUNCTION propagate_card_state();
DROP TRIGGER inherit_card_thread ON threads;
DROP FUNCTION inherit_card_thread();
DROP TRIGGER assign_thread_card ON threads;
ALTER FUNCTION assign_top_level_card() RENAME TO assign_thread_card;
CREATE TRIGGER assign_thread_card BEFORE INSERT ON threads
FOR EACH ROW EXECUTE FUNCTION assign_thread_card();
