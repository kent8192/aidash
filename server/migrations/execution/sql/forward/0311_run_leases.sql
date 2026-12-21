-- #1847: a worker's lease clock leaves the Run row, so renewing it every few
-- seconds no longer locks the row every other writer of the Run needs.
-- `lease_owner` stays on the Run row: triggers read it, and a takeover still
-- rewrites it there.
--
-- Raw SQL (DDL the framework cannot express): the primary key that is also a
-- tenant-scoped foreign key, row level security, and the legacy worker gate's
-- body. The copy keeps the leases live workers hold across the migration.
SET LOCAL aidash.scope = 'deployment';

ALTER TABLE public.run_leases
    ADD CONSTRAINT run_leases_task_executions_fkey FOREIGN KEY (tenant, run_id)
        REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT run_leases_until_finite CHECK (isfinite(until));
ALTER TABLE public.run_leases ADD CONSTRAINT run_leases_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
CREATE INDEX run_leases_until_idx ON public.run_leases (until);
ALTER TABLE public.run_leases ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_leases FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.run_leases AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

INSERT INTO "public"."run_leases" ("run_id", "tenant", "owner", "until") SELECT "id", "tenant", "lease_owner", "lease_until" FROM "public"."task_executions" WHERE "lease_owner" IS NOT NULL AND "lease_until" IS NOT NULL;

ALTER TABLE public.task_executions DROP CONSTRAINT task_executions_lease;

-- A renewal no longer writes the Run row; only taking the lease does.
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
        AND NEW.lease_owner IS DISTINCT FROM OLD.lease_owner
        AND (OLD.ledger_worker_ready OR EXISTS
            (SELECT 1 FROM run_inputs WHERE run_id = OLD.id))
        AND current_setting('aidash.input_ledger_worker', true) IS DISTINCT FROM 'true' THEN
        RAISE EXCEPTION 'run input ledger requires an upgraded worker';
    END IF;
    RETURN NEW;
END;
$$;
