//! Opening a transaction in its scope (ADR 0284).
//!
//! Right after `BEGIN`, one statement writes the scope into transaction-local
//! settings that the row-level policy functions and the activity observer
//! share:
//!
//! - `aidash.scope_mode` is `tenant`, `workspace` or `system`. A global
//!   transaction leaves it empty, which the policy functions refuse like a
//!   missing scope.
//! - `aidash.tenant_id` holds the Tenant's id in a Tenant or Workspace scope and
//!   is empty otherwise.
//! - `aidash.workspace_id` holds the Workspace's id in a Workspace scope and is
//!   empty otherwise.
//! - `application_name` names the work after the connection's own name. A scan is
//!   named `system:<label>`.
//! - A scan also sets `transaction_read_only`. Switching a transaction to
//!   read-only is allowed after its first statement, so this costs no extra
//!   round trip.
//!
//! A pooled session has no scope of its own. [`clear`] empties all three settings
//! when a connection opens and whenever it is borrowed again, and the pool resets
//! every setting when it comes back.
//!
//! Only this module writes the three settings, apart from the functions behind
//! the [lookups]; a test keeps it so. `server/migrations/README.md` documents the
//! contract.
use crate::{Error, Result};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SelectStatement,
	SimpleExpr,
};
use std::fmt;
use uuid::Uuid;

mod lookups;
pub use lookups::{
	IdentityTenant, TenantWorkspace, identity_tenants, idle_package_tenants, invitation_tenant,
	tenant_month_spend, tenant_workspaces, workspace_tenant,
};

/// The setting that names the kind of scope.
pub const MODE_SETTING: &str = "aidash.scope_mode";
/// The setting that names the Tenant of a Tenant or Workspace scope.
pub const TENANT_SETTING: &str = "aidash.tenant_id";
/// The setting that names the Workspace of a Workspace scope.
pub const WORKSPACE_SETTING: &str = "aidash.workspace_id";

/// Which rows a transaction may reach. It is fixed when the transaction opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DatabaseScope {
	/// The rows that one Tenant owns: its members, connections and Registry. A
	/// statement that reaches a Workspace-owned table is refused with
	/// [`SCOPE_MISSING`](super::policy::SCOPE_MISSING). Creating a Tenant runs in
	/// the scope of its new id.
	Tenant(Uuid),
	/// The rows of one Workspace, and those of the Tenant around it. Every request,
	/// Agent tool and Script, and all background work that writes, runs in the
	/// scope of the Workspace it is for. Creating a Workspace runs in the scope of
	/// its new id.
	Workspace { tenant_id: Uuid, workspace_id: Uuid },
	/// One declared read across every Tenant and Workspace.
	System(SystemScan),
	/// The global tables alone: identities, sign-in exchanges and the secret
	/// store's key check. A statement that reaches an owned table is refused with
	/// [`SCOPE_MISSING`](super::policy::SCOPE_MISSING).
	Global,
	/// Test fixtures, which seed and inspect the rows of every Tenant and
	/// Workspace. Only debug builds have it.
	#[cfg(debug_assertions)]
	Fixture,
}

/// The scope of test fixtures.
#[cfg(debug_assertions)]
pub const TEST_FIXTURE: DatabaseScope = DatabaseScope::Fixture;

impl DatabaseScope {
	/// The Tenant of a Tenant or Workspace scope.
	pub const fn tenant(&self) -> Option<Uuid> {
		match self {
			Self::Tenant(tenant_id) | Self::Workspace { tenant_id, .. } => Some(*tenant_id),
			_ => None,
		}
	}

	/// The Workspace of a Workspace scope.
	pub const fn workspace(&self) -> Option<Uuid> {
		match self {
			Self::Workspace { workspace_id, .. } => Some(*workspace_id),
			_ => None,
		}
	}

	/// Whether PostgreSQL refuses every write of the transaction.
	pub const fn read_only(&self) -> bool {
		matches!(self, Self::System(_))
	}

	/// The value of `aidash.scope_mode`.
	const fn mode(&self) -> &'static str {
		match self {
			Self::Tenant(_) => "tenant",
			Self::Workspace { .. } => "workspace",
			Self::System(_) => "system",
			Self::Global => "",
			#[cfg(debug_assertions)]
			Self::Fixture => "system",
		}
	}
}

/// The reads that have to look across Tenants and Workspaces, because the
/// scheduler doesn't know yet which Workspace has work. Each returns ids. The work
/// itself then runs in the scope of the Workspace a row belongs to, so a scan never
/// writes.
///
/// The list is closed on purpose: no request, Agent tool or Script takes one, and
/// a new entry is a decision to read every Tenant's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SystemScan {
	/// The demand that the Worker autoscaler asks for (ADR 0287).
	WorkerDemand,
	/// Runs and help requests that wait for a Worker.
	ReadyRuns,
	/// Runs and Script calls whose Worker stopped renewing its lease.
	ExpiredLeases,
	/// Duties whose time has come, and Duty events that no Task has taken yet.
	DueDuties,
	/// Ended Tasks whose requester hasn't been told the outcome.
	UndeliveredOutcomes,
	/// Model calls that reserved money and never reported what they cost.
	UnsettledInference,
	/// Uploads that nobody finished.
	AbandonedUploads,
	/// Deleted Collections and records whose retention has passed, and the texts of steps of Tasks
	/// that ended long ago.
	DuePurges,
	/// Execution Pods due for idle/end release or eligible for early release under resource pressure.
	ExecutionPods,
	/// Dependency evidence and image inspections due for scheduled refresh or rematch.
	DueInspections,
	/// Custom images due for import, retirement grace expiry, pod stop, byte deletion, or dormancy.
	ImageUpkeep,
}

impl SystemScan {
	/// The name of the scan in `application_name`.
	pub const fn label(self) -> &'static str {
		match self {
			Self::WorkerDemand => "worker-demand",
			Self::ReadyRuns => "ready-runs",
			Self::ExpiredLeases => "expired-leases",
			Self::DueDuties => "due-duties",
			Self::UndeliveredOutcomes => "undelivered-outcomes",
			Self::UnsettledInference => "unsettled-inference",
			Self::AbandonedUploads => "abandoned-uploads",
			Self::DuePurges => "due-purges",
			Self::ExecutionPods => "execution-pods",
			Self::DueInspections => "due-inspections",
			Self::ImageUpkeep => "image-upkeep",
		}
	}
}

impl fmt::Display for SystemScan {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.label())
	}
}

fn configure(name: &str, value: String, local: bool) -> SimpleExpr {
	SimpleExpr::FunctionCall(
		"set_config".into_iden(),
		vec![
			Expr::value(name.to_owned()).into(),
			Expr::value(value).into(),
			Expr::value(local).into(),
		],
	)
}

/// Set a run-time setting for the rest of the transaction.
pub(crate) fn set_config(name: &str, value: String) -> SimpleExpr {
	configure(name, value, true)
}

/// A statement that writes all three scope settings, for the rest of the
/// transaction if `local` and of the session otherwise.
fn write(scope: &DatabaseScope, local: bool) -> SelectStatement {
	let id = |id: Option<Uuid>| id.map(|id| id.to_string()).unwrap_or_default();
	let mut select = Query::select();
	select
		.expr(configure(MODE_SETTING, scope.mode().to_owned(), local))
		.expr(configure(TENANT_SETTING, id(scope.tenant()), local))
		.expr(configure(WORKSPACE_SETTING, id(scope.workspace()), local));
	select
}

/// The Workspace of the transaction's scope, as the value of an `INSERT`'s
/// `workspace_id` column. The row-level policy refuses any other value.
pub(crate) fn workspace() -> Expr {
	Expr::cust("(SELECT public.aidash_scope_workspace())")
}

/// Leave the session without a scope, whatever its login's defaults say or its
/// last borrower did. Until a transaction [enters](enter) a scope, every
/// statement on an owned table is refused.
pub(super) async fn clear(connection: &mut sqlx::PgConnection) -> sqlx::Result<()> {
	let sql = write(&DatabaseScope::Global, false).to_string(PostgresQueryBuilder);
	sqlx::query(&sql).execute(connection).await?;
	Ok(())
}

/// A SQLx pool whose sessions hold the test fixtures' scope, for fixtures that
/// seed or inspect rows of every Tenant with plain SQL. A transaction opened
/// with a scope still writes its own transaction-local settings, which take
/// precedence until it ends, so server code on this pool behaves as on any other.
/// Only debug builds have it, and clippy keeps it out of server code.
#[cfg(debug_assertions)]
pub fn test_fixture_driver(
	options: sqlx::postgres::PgConnectOptions,
	max_connections: u32,
) -> sqlx::PgPool {
	sqlx::postgres::PgPoolOptions::new()
		.max_connections(max_connections)
		.after_connect(|connection, _| Box::pin(hold_fixture_scope(connection)))
		.after_release(|connection, _| {
			Box::pin(async move {
				use sqlx::Executor as _;
				let check_disposal = super::disposal::has_in_flight();
				let mut disposal_identity = None;
				let reusable = tokio::time::timeout(super::limits::RELEASE_LIMIT, async {
					if check_disposal {
						let mut select = Query::select();
						super::disposal::select_backend_identity(&mut select);
						let lookup = select.to_string(PostgresQueryBuilder);
						let row: super::disposal::BackendIdentityRow =
							sqlx::query_as(&lookup).fetch_one(&mut *connection).await?;
						let identity = row.into_identity();
						if super::disposal::needs_rollback(&identity) {
							connection.execute("ROLLBACK").await?;
						}
						disposal_identity = Some(identity);
					}
					connection.execute("RESET ROLE").await?;
					connection.execute("RESET ALL").await?;
					hold_fixture_scope(&mut *connection).await?;
					Ok::<_, sqlx::Error>(true)
				})
				.await
				.map_err(|_| sqlx::Error::PoolTimedOut)
				.and_then(|result| result);
				if let Some(identity) = disposal_identity {
					if matches!(reusable, Ok(true)) {
						super::disposal::confirm_identity(&identity);
					} else {
						super::disposal::await_backend_termination(&identity);
					}
				}
				Ok(matches!(reusable, Ok(true)))
			})
		})
		.connect_lazy_with(options)
}

#[cfg(debug_assertions)]
async fn hold_fixture_scope(connection: &mut sqlx::PgConnection) -> sqlx::Result<()> {
	let sql = write(&TEST_FIXTURE, false)
		.expr(configure(
			"application_name",
			"system:test-fixture".to_owned(),
			false,
		))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&sql).execute(connection).await?;
	Ok(())
}

/// Starts a SQLx transaction that holds the test fixtures' scope, for fixtures
/// that write owned rows through a pool with no scope of its own. Only debug
/// builds have it, and clippy keeps it out of server code.
#[cfg(debug_assertions)]
pub async fn begin_fixture(
	pool: &sqlx::PgPool,
) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
	let mut transaction = pool.begin().await?;
	let sql = write(&TEST_FIXTURE, true).to_string(PostgresQueryBuilder);
	sqlx::query(&sql).execute(&mut *transaction).await?;
	Ok(transaction)
}

/// The lock wait of an ordinary transaction: none for a sweep, which leaves a busy
/// item for its next pass, and the session's unlimited wait otherwise.
pub(super) fn lock_timeout() -> String {
	// 1 ms is the shortest positive PostgreSQL lock timeout. Zero disables it.
	let limit = if super::sweep::active() { "1ms" } else { "0" };
	limit.to_owned()
}

/// Write `scope` into the transaction's settings. Call it once, before any
/// other statement of the transaction.
///
/// The row policies take both ids of a Workspace scope on trust, one for each
/// tier. So a Workspace of another Tenant is refused here, before any work could
/// use one Tenant's credentials on the other's rows. An id that names no
/// Workspace passes, because that is how one is created.
///
/// `application_name` labels the transaction in `pg_stat_activity`, after the
/// connection's own name and a `|`. A scan is labelled with its own name.
pub(crate) async fn enter(
	tx: &mut dyn TransactionExecutor,
	scope: &DatabaseScope,
	application_name: Option<&str>,
) -> Result<()> {
	const WORKSPACE_TENANT: &str = "workspace_tenant";
	let mut select = write(scope, true);
	if let Some(workspace) = scope.workspace() {
		select.expr_as(
			Expr::cust_with_values(
				"public.aidash_workspace_tenant(?)",
				[Expr::value(workspace)],
			),
			Alias::new(WORKSPACE_TENANT),
		);
	}
	let name = match scope {
		DatabaseScope::System(scan) => Some(format!("system:{scan}")),
		_ => application_name.map(str::to_owned),
	};
	if let Some(name) = name {
		// The connection's own name (a worker's `worker`, a test's schema)
		// stays in front, so whatever tells backends apart by it still can.
		select.expr(SimpleExpr::FunctionCall(
			"set_config".into_iden(),
			vec![
				Expr::value("application_name".to_owned()).into(),
				Expr::cust_with_values(
					"left(concat_ws('|', nullif(split_part(current_setting('application_name'), '|', 1), ''), ?), 63)",
					[name],
				)
				.into(),
				Expr::value(true).into(),
			],
		));
	} else if let Some(name) = super::labels::transaction_name() {
		select.expr(name);
	}
	if super::sweep::active() {
		select.expr(set_config("lock_timeout", lock_timeout()));
	} else if let Some(deadline) = super::leased_settlement::active() {
		// A lock wait must end inside the settlement's budget, on the server too:
		// a client that gives up does not stop a backend that waits for a lock.
		let limit = deadline
			.remaining_lock_timeout()
			.unwrap_or(std::time::Duration::from_millis(1));
		select.expr(set_config(
			"lock_timeout",
			format!("{}ms", limit.as_millis()),
		));
	}
	if scope.read_only() {
		select.expr(set_config("transaction_read_only", "on".into()));
	}
	let (sql, values) = select.build(PostgresQueryBuilder);
	let entered = tx.fetch_one(&sql, convert_values(values)).await?;
	if scope.workspace().is_some() {
		let tenant: Option<Uuid> =
			super::native::Row::from_backend(entered).try_get(WORKSPACE_TENANT)?;
		if tenant.is_some() && tenant != scope.tenant() {
			return Err(Error::NotFound("Workspace".into()));
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
