CREATE OR REPLACE FUNCTION public.aidash_place_events() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE placement public.aidash_execution_key;
BEGIN
    placement := public.aidash_thread_key(NEW.tenant, NEW.thread_id);
    NEW.card_id := placement.card_id;
    RETURN NEW;
END;
$$;
DROP FUNCTION public.aidash_open_event_buffer();
DROP FUNCTION public.aidash_prepare_event();
DROP FUNCTION public.aidash_lock_event_keys(text, text, uuid);
CREATE OR REPLACE TRIGGER atomic_write_guard BEFORE INSERT OR DELETE OR UPDATE OR TRUNCATE ON public.events
    FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();
DROP FUNCTION public.aidash_guard_event_batch();
