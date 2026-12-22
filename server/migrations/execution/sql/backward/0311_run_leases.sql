-- #1847 reverse: the lease clock returns to the Run row with its check.
SET LOCAL aidash.scope = 'deployment';

UPDATE "public"."task_executions" SET "lease_until" = (SELECT "until" FROM "public"."run_leases" WHERE "run_leases"."run_id" = "task_executions"."id" AND "run_leases"."owner" = "task_executions"."lease_owner") WHERE "lease_owner" IS NOT NULL;
UPDATE "public"."task_executions" SET "lease_owner" = NULL WHERE "lease_owner" IS NOT NULL AND "lease_until" IS NULL;
ALTER TABLE public.task_executions ADD CONSTRAINT task_executions_lease CHECK
    (COALESCE((((lease_owner IS NULL) = (lease_until IS NULL)) AND ((lease_until IS NULL) OR isfinite(lease_until))), false));

CREATE OR REPLACE FUNCTION public.gate_legacy_run_worker() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    -- A worker that already held a lease when this migration ran must not
    -- commit an answer against inputs that were accepted beforehand.
    IF OLD.lease_owner IS NOT NULL AND NOT OLD.ledger_worker_ready
        AND EXISTS (SELECT 1 FROM run_inputs WHERE run_id = OLD.id)
        AND current_setting('aidash.input_ledger_worker', true) IS DISTINCT FROM 'true'
        AND (NEW.phase IS DISTINCT FROM OLD.phase
            OR NEW.pending IS DISTINCT FROM OLD.pending
            OR NEW.context IS DISTINCT FROM OLD.context
            OR NEW.step IS DISTINCT FROM OLD.step
            OR NEW.observed_input_seq IS DISTINCT FROM OLD.observed_input_seq
            OR NEW.revision IS DISTINCT FROM OLD.revision) THEN
        RAISE EXCEPTION 'run input ledger requires an upgraded worker';
    END IF;
    IF NEW.lease_owner IS NOT NULL
        AND (NEW.lease_owner IS DISTINCT FROM OLD.lease_owner
            OR NEW.lease_until > OLD.lease_until)
        AND (OLD.ledger_worker_ready OR EXISTS
            (SELECT 1 FROM run_inputs WHERE run_id = OLD.id))
        AND current_setting('aidash.input_ledger_worker', true) IS DISTINCT FROM 'true' THEN
        RAISE EXCEPTION 'run input ledger requires an upgraded worker';
    END IF;
    RETURN NEW;
END;
$$;

DROP POLICY tenant_isolation ON public.run_leases;
