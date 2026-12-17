-- Run workers use pending.requires. Older capability workers do not check
-- that envelope. Fence a stale submission before the Runner send boundary.
CREATE FUNCTION public.aidash_prepared_placement_fence() RETURNS trigger
    LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF NULLIF(current_setting('aidash.placement_ticket', true), '') IS DISTINCT FROM
       (OLD.result #>> '{placement_wait,ticket}') THEN
        RAISE EXCEPTION 'prepared command requires its placement ticket';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER aidash_prepared_placement_fence
    BEFORE UPDATE OF state, result ON public.core_operations
    FOR EACH ROW WHEN (
        OLD.state = 'prepared' AND OLD.result->'placement_wait' IS NOT NULL
        AND (NEW.state = 'submitted' OR
             (NEW.state = 'prepared' AND NEW.result->'placement_wait' IS NULL))
    ) EXECUTE FUNCTION public.aidash_prepared_placement_fence();
