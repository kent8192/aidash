CREATE FUNCTION public.require_human_request_run_thread()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1
    FROM public.task_executions AS run
    -- A remote Run can name a Thread that exists only at its home Node.
    LEFT JOIN public.threads AS source ON source.tenant = run.tenant AND source.id = run.thread_id
    WHERE run.tenant = NEW.tenant
      AND run.id = NEW.run_id
      AND (
          run.thread_id = NEW.thread_id
          OR (
              NEW.participant_recipient IS NOT NULL
              AND source.card_thread_id = NEW.thread_id
              AND EXISTS (
                  SELECT 1
                  FROM public.threads AS card
                  WHERE card.tenant = NEW.tenant AND card.id = NEW.thread_id AND card.conducted
              )
          )
      );

    IF NOT FOUND THEN
        RAISE foreign_key_violation
            USING MESSAGE = 'Human request must belong to its Run Thread or addressed Card',
                  CONSTRAINT = 'human_requests_run_thread',
                  TABLE = 'human_requests',
                  SCHEMA = 'public';
    END IF;
    RETURN NEW;
END;
$$;

CREATE CONSTRAINT TRIGGER human_requests_run_thread
AFTER INSERT OR UPDATE OF tenant, run_id, thread_id, participant_recipient
ON public.human_requests
FOR EACH ROW EXECUTE FUNCTION public.require_human_request_run_thread();
