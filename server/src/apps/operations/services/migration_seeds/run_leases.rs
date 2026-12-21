//! Static execution/0311 assets. Only the legacy trigger, constraints and
//! RLS need handwritten DDL. The lease copy uses Reinhardt Query in both directions.
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};

pub(super) fn forward() -> String {
	let source = Query::select()
		.columns(["id", "tenant", "lease_owner", "lease_until"].map(Alias::new))
		.from((Alias::new("public"), Alias::new("task_executions")))
		.and_where(Expr::col("lease_owner").is_not_null())
		.and_where(Expr::col("lease_until").is_not_null())
		.to_owned();
	let copy = Query::insert()
		.into_table((Alias::new("public"), Alias::new("run_leases")))
		.columns(["run_id", "tenant", "owner", "until"].map(Alias::new))
		.from_subquery(source)
		.to_string(PostgresQueryBuilder);
	format!(
		r#"-- #1847: a worker's lease clock leaves the Run row, so renewing it every few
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

{copy};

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
"#
	)
}

pub(super) fn backward() -> String {
	let deadline = Query::select()
		.column(Alias::new("until"))
		.from((Alias::new("public"), Alias::new("run_leases")))
		.and_where(Expr::col(("run_leases", "run_id")).equals(("task_executions", "id")))
		.and_where(Expr::col(("run_leases", "owner")).equals(("task_executions", "lease_owner")))
		.to_owned();
	let restore = Query::update()
		.table((Alias::new("public"), Alias::new("task_executions")))
		.value_expr(Alias::new("lease_until"), Expr::subquery(deadline))
		.and_where(Expr::col("lease_owner").is_not_null())
		.to_string(PostgresQueryBuilder);
	let clear = Query::update()
		.table((Alias::new("public"), Alias::new("task_executions")))
		.value_expr(Alias::new("lease_owner"), Expr::value(None::<uuid::Uuid>))
		.and_where(Expr::col("lease_owner").is_not_null())
		.and_where(Expr::col("lease_until").is_null())
		.to_string(PostgresQueryBuilder);
	format!(
		r#"-- #1847 reverse: the lease clock returns to the Run row with its check.
SET LOCAL aidash.scope = 'deployment';

{restore};
{clear};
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
"#
	)
}
