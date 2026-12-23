-- Run workers use pending.requires. Older capability workers do not check
-- that envelope. Fence a stale submission before the Runner send boundary.
CREATE FUNCTION public.aidash_prepared_placement_fence() RETURNS trigger
    LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    -- Pod startup can outlive the contention episode. A prepared operation
    -- still needs a fresh authorization check before the first send.
    ticket text := COALESCE(OLD.result #>> '{placement_wait,ticket}', OLD.result->>'placement_recheck');
BEGIN
    IF ticket IS NULL OR NULLIF(current_setting('aidash.placement_ticket', true), '') IS DISTINCT FROM ticket THEN
        RAISE EXCEPTION 'prepared command requires its placement ticket';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER aidash_prepared_placement_fence
    BEFORE UPDATE OF state, result ON public.core_operations
    FOR EACH ROW WHEN (
        OLD.state = 'prepared'
        AND (OLD.result->'placement_wait' IS NOT NULL OR OLD.result->'placement_recheck' IS NOT NULL)
        AND (NEW.state = 'submitted' OR
             (NEW.state = 'prepared' AND NEW.result->'placement_wait' IS NULL))
    ) EXECUTE FUNCTION public.aidash_prepared_placement_fence();
