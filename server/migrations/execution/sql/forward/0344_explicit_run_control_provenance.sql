-- ADR 0226 §3: strip implicit state transitions from aidash_run_control_provenance().
-- Preserve monotonic control_revision and explicit control_source / control_revision
-- enforcement as a pure invariant guard.
--
-- Raw SQL (DDL the framework cannot express): PL/pgSQL trigger function body and
-- trigger column list replacement.
CREATE OR REPLACE FUNCTION public.aidash_run_control_provenance() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.control_revision < OLD.control_revision THEN
        RAISE EXCEPTION 'task_executions.control_revision must be monotonic (old %, new %)',
            OLD.control_revision, NEW.control_revision
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.control IS DISTINCT FROM OLD.control
        AND NEW.control_revision = OLD.control_revision THEN
        RAISE EXCEPTION 'updating task_executions.control from % to % requires explicit control_revision increment and control_source',
            OLD.control, NEW.control
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS aidash_run_control_provenance ON public.task_executions;
CREATE TRIGGER aidash_run_control_provenance
    BEFORE UPDATE OF control, control_revision ON public.task_executions
    FOR EACH ROW EXECUTE FUNCTION public.aidash_run_control_provenance();
