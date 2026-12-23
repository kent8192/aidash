-- Run creation and terminalization also occur outside the worker save path.
CREATE FUNCTION public.aidash_journal_phase() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        INSERT INTO public.run_context_journals (run_id, tenant, journal_state, extraction_outcome, last_seq)
        VALUES (NEW.id, NEW.tenant, 'Active', 'pending', 0);
    END IF;
    IF NEW.phase IN ('COMPLETED', 'FAILED', 'CANCELLED') THEN
        UPDATE public.run_context_journals
        SET journal_state = 'Closed', closed_at = CURRENT_TIMESTAMP,
            grace_until = CURRENT_TIMESTAMP + interval '7 days',
            extraction_outcome = CASE WHEN NEW.phase = 'CANCELLED' THEN 'not_applicable' ELSE extraction_outcome END
        WHERE run_id = NEW.id AND journal_state = 'Active';
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER journal_phase AFTER INSERT OR UPDATE OF phase ON public.task_executions
    FOR EACH ROW EXECUTE FUNCTION public.aidash_journal_phase();

-- Advance once per inserted batch, including writes by a rolling-upgrade peer.
-- A terminal save writes its last batch after updating the Run's phase.
CREATE FUNCTION public.aidash_journal_advance() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE batch record;
BEGIN
    FOR batch IN SELECT run_id, min(seq) AS first_seq, max(seq) AS last_seq FROM appended GROUP BY run_id ORDER BY run_id LOOP
        UPDATE public.run_context_journals SET last_seq = batch.last_seq
        WHERE run_id = batch.run_id AND journal_state IN ('Active', 'Closed') AND last_seq < batch.first_seq;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'Context Journal unavailable or sequence reused';
        END IF;
    END LOOP;
    RETURN NULL;
END
$$;
CREATE TRIGGER journal_advance AFTER INSERT ON public.run_context_events
    REFERENCING NEW TABLE AS appended FOR EACH STATEMENT EXECUTE FUNCTION public.aidash_journal_advance();

CREATE FUNCTION public.aidash_journal_transition() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.last_seq < OLD.last_seq OR (NEW.journal_state <> OLD.journal_state AND NOT (
        NEW.journal_state = 'Erased'
        OR (OLD.journal_state = 'Active' AND NEW.journal_state = 'Closed')
        OR (OLD.journal_state = 'Closed' AND NEW.journal_state IN ('Archived', 'Expired'))
        OR (OLD.journal_state = 'Archived' AND NEW.journal_state = 'Expired')
    )) THEN
        RAISE EXCEPTION 'Invalid Context Journal transition';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER journal_transition BEFORE UPDATE ON public.run_context_journals
    FOR EACH ROW EXECUTE FUNCTION public.aidash_journal_transition();
