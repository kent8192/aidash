//! The PostgreSQL logins and pools of a process.
//!
//! Migrations run as the role that owns every table. Servers and workers log in
//! as separate roles that row-level security binds (#223), so they refuse a login
//! that would bypass it. The migration Job's maintenance steps, such as
//! `memory-recovery`, run under that owner and so open [`connect_maintenance`],
//! which accepts the owner but nothing else that bypasses row-level security.
//!
//! [`open`] makes every pool. It returns none on a database of another
//! installation (ADR 0284, [`super::lineage`]) or for a login that
//! [`refuse_bypass`] refuses, and no connection it hands out has a scope of its
//! own.
mod budget;

use super::{fair_share, limits, native::Pool, workload::CheckedSessionAuth};
use crate::{Error, Result};
use reinhardt::db::backends::DatabaseConnection;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, JoinType, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr, TableRef,
};
use sqlx::{Executor as _, postgres::PgPoolOptions};
use std::time::Duration;

/// Each API or worker process constructs one set and clones the pool handles.
#[derive(Clone)]
pub(crate) struct ProcessPools {
	pub work: Pool,
	pub control: Pool,
	pub recovery: Pool,
}

impl ProcessPools {
	#[allow(clippy::disallowed_methods)] // Startup reads a PostgreSQL connection setting.
	pub(crate) async fn connect(url: &str) -> Result<Self> {
		let budget = budget::Budget::from_env()?;
		let statement_limit = limits::statement_limit()?;
		let open = async |connections, name, fair| {
			open(
				url,
				connections,
				statement_limit,
				Some(name),
				fair,
				Login::Server,
			)
			.await
		};
		let work = open(budget.work, "work", true).await?;
		let (sql, values) = Query::select()
			.expr_as(
				Expr::cust("current_setting('max_connections')::integer"),
				Alias::new("max_connections"),
			)
			.build(PostgresQueryBuilder);
		let max_connections = work
			.connection()
			.fetch_one(&sql, convert_values(values))
			.await?
			.get::<i32>("max_connections")
			.map_err(reinhardt::core::exception::Error::from)?;
		if budget.planned_connections() > max_connections as u64 {
			tracing::warn!(
				planned_connections = budget.planned_connections(),
				replicas = budget.replicas,
				max_connections,
				"Configured database pools across server and worker replicas exceed PostgreSQL max_connections"
			);
		}
		let control = open(budget.control, "control", false).await?;
		let recovery = open(budget.recovery, "recovery", false).await?;
		tracing::info!(
			control = budget.control,
			work = budget.work,
			recovery = budget.recovery,
			"Database pool sizes"
		);
		Ok(Self {
			work,
			control,
			recovery,
		})
	}
}

pub(crate) async fn connect_egress(url: &str) -> Result<Pool> {
	// The Helm connection budget reserves eight slots per Egress gateway replica.
	open(
		url,
		8,
		limits::statement_limit()?,
		Some("egress"),
		false,
		Login::Server,
	)
	.await
}

pub(crate) async fn connect_preview(url: &str) -> Result<Pool> {
	// The Helm connection budget reserves eight slots per standalone Preview replica.
	open(
		url,
		8,
		limits::statement_limit()?,
		Some("preview"),
		false,
		Login::Server,
	)
	.await
}

/// Open the server's pool, refusing a login that row-level security would not bind.
///
/// The pool settings mirror Reinhardt's PostgreSQL defaults. Every connection
/// is reset when it returns to the pool and starts its next use without a scope,
/// so a session-level setting made by mistake cannot reach the next borrower;
/// derived pools clone these options and inherit both.
#[allow(clippy::disallowed_methods)] // The caller asks for the connection itself.
pub async fn connect(url: &str, max_connections: u32) -> Result<DatabaseConnection> {
	let limit = limits::statement_limit()?;
	let pool = open(url, max_connections, limit, None, false, Login::Server).await?;
	Ok(pool.connection())
}

/// Open the pool of a host command that runs once and ends, such as
/// `issue-subject-credential` and Secret Store recovery.
///
/// The login check is the server's: a login that row-level security would not
/// bind is refused. The statement limit is not applied, because a command is not
/// a request or a worker and may legitimately run a long statement (ADR 0113).
#[allow(clippy::disallowed_methods)] // The caller asks for the connection itself.
pub async fn connect_command(url: &str, max_connections: u32) -> Result<DatabaseConnection> {
	let pool = open(url, max_connections, None, None, false, Login::Server).await?;
	Ok(pool.connection())
}

/// Open a pool for a maintenance command that the migration Job runs under the
/// migration owner (`aidash_owner`), such as `memory-recovery`. The owner is
/// accepted because `FORCE ROW LEVEL SECURITY` binds it like any other login: a
/// statement that scans an owned table fails without a scope (`WS001`),
/// and every write through [`Pool`] opens one. The command's code issues no DDL.
/// Everything that would bypass the policy is still refused: a superuser,
/// `BYPASSRLS`, `REPLICATION`, a session that switched roles, a role that can
/// `SET ROLE` to one of those, and membership in a role that reaches the server's
/// files or programs.
#[allow(clippy::disallowed_methods)] // The caller asks for the connection itself.
pub async fn connect_maintenance(url: &str, max_connections: u32) -> Result<DatabaseConnection> {
	// A maintenance command is long by design and has no statement limit.
	let pool = open(url, max_connections, None, None, false, Login::Maintenance).await?;
	Ok(pool.connection())
}

/// The settings that every pool shares.
///
/// A connection starts without a scope, and [`run_before_acquire`] takes away the
/// one that its login's defaults would bring back each time it is borrowed. So a
/// statement outside a transaction that [entered](super::scope::enter) a scope is
/// refused, whoever used the connection before (ADR 0284).
fn pool_options(max_connections: u32, auth: CheckedSessionAuth) -> PgPoolOptions {
	PgPoolOptions::new()
		.max_connections(max_connections)
		.acquire_timeout(fair_share::ACQUIRE_TIMEOUT)
		.idle_timeout(Some(Duration::from_secs(10)))
		// `run_before_acquire` always asks the server something, which shows that
		// the connection is alive as SQLx's own ping would.
		.test_before_acquire(false)
		.after_connect(move |connection, _| {
			let auth = auth.clone();
			Box::pin(async move {
				super::workload::check_with_auth(&mut *connection, &auth).await?;
				super::scope::clear(connection).await
			})
		})
		.before_acquire(|connection, meta| Box::pin(run_before_acquire(connection, meta.age)))
}

/// Prepare a pooled connection for its next borrower. One that can't be prepared
/// is closed with `Ok(false)`, for the reason given in [`run_after_release`].
async fn run_before_acquire(
	connection: &mut sqlx::PgConnection,
	age: Duration,
) -> sqlx::Result<bool> {
	let prepared = async {
		super::scope::clear(&mut *connection).await?;
		super::workload::reusable(connection, age).await
	};
	Ok(prepared.await.unwrap_or_else(|error: sqlx::Error| {
		tracing::info!(%error, "closing a database connection that stopped answering");
		false
	}))
}

async fn run_after_release(
	connection: &mut sqlx::PgConnection,
	age: Duration,
	#[cfg(test)] hook: Option<&TestReleaseHook>,
) -> std::result::Result<bool, sqlx::Error> {
	#[cfg(test)]
	if let Some(hook) = hook {
		hook.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		if let Some(fault) = &hook.before_identity {
			fault.key_ready.notify_one();
			fault.proceed.notified().await;
			hook.finished.notify_one();
			return Ok(false);
		}
	}
	let check_disposal = super::disposal::has_in_flight();
	let mut disposal_identity = None;
	// RESET ALL, unlike DISCARD ALL, keeps SQLx's cached prepared
	// statements valid. It skips the active role, so a borrower's
	// SET ROLE is reset explicitly. A failed reset closes the connection.
	// RESET ALL keeps what the connection set at login. A connection
	// whose server stopped answering would otherwise keep its pool slot.
	let reusable = tokio::time::timeout(limits::RELEASE_LIMIT, async {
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
		#[cfg(test)]
		if let Some(hook) = hook
			&& let Some(fault) = &hook.after_identity
		{
			fault.key_ready.notify_one();
			fault.proceed.notified().await;
			return Err(sqlx::Error::Protocol(
				"injected after_release failure after identity lookup".into(),
			));
		}
		connection.execute("RESET ROLE").await?;
		connection.execute("RESET ALL").await?;
		// The age check may ask the server too, so it shares the limit.
		super::workload::reusable(&mut *connection, age).await
	})
	.await
	.map_err(|_| {
		sqlx::Error::Io(std::io::Error::new(
			std::io::ErrorKind::TimedOut,
			"database connection reset timed out in after_release",
		))
	})
	.and_then(|result| result);
	if let Some(identity) = disposal_identity {
		if matches!(reusable, Ok(true)) {
			super::disposal::confirm_identity(&identity);
		} else {
			super::disposal::await_backend_termination(&identity);
		}
	}
	#[cfg(test)]
	if let Some(hook) = hook {
		hook.finished.notify_one();
	}
	// In sqlx-core 0.8.6, returning `Err` calls `close_hard()`, which runs
	// `BufferedSocket::shutdown() -> poll_flush() -> RustlsSocket::poll_complete_io()`.
	// On an idle `VerifyFull` TLS connection (`wants_write == false`, `wants_read == true`),
	// `complete_io()` waits forever for PostgreSQL to speak first and never sends
	// `close_notify` or TCP FIN. Returning `Ok(false)` calls `close()`, which writes
	// `Terminate` first so PostgreSQL closes the backend and releases its locks promptly.
	match reusable {
		Ok(flag) => Ok(flag),
		Err(error) => {
			tracing::warn!(%error, "closing database connection after failed after_release");
			Ok(false)
		}
	}
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct ReleaseFault {
	pub(super) key_ready: std::sync::Arc<tokio::sync::Notify>,
	pub(super) proceed: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct TestReleaseHook {
	pub(super) calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
	pub(super) before_identity: Option<ReleaseFault>,
	pub(super) after_identity: Option<ReleaseFault>,
	pub(super) finished: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(test)]
pub(super) async fn open_for_test(
	url: &str,
	max_connections: u32,
	max_lifetime: Duration,
	hook: TestReleaseHook,
) -> Result<Pool> {
	let base_options = limits::with_server_keepalive(super::workload::options(url)?);
	let options =
		limits::with_server_keepalive(super::workload::options_with_credentials(url).await?);
	let session_auth = super::workload::current_session_auth(&options)?;
	let session_auth_mode = session_auth.mode;
	let pool = pool_options(max_connections, session_auth)
		.min_connections(0)
		.max_lifetime(Some(max_lifetime))
		.after_release(move |connection, meta| {
			let hook = hook.clone();
			Box::pin(async move { run_after_release(connection, meta.age, Some(&hook)).await })
		})
		.connect_with(options)
		.await?;
	super::workload::spawn_cloud_sql_token_refresher(pool.clone(), base_options, session_auth_mode);
	Ok(Pool::new(pool, None, false))
}

#[allow(clippy::disallowed_methods)] // The login check reads only PostgreSQL catalogs.
async fn open(
	url: &str,
	max_connections: u32,
	statement_limit: Option<Duration>,
	name: Option<&'static str>,
	fair: bool,
	login: Login,
) -> Result<Pool> {
	let base_options = limits::with_statement_limit(
		limits::with_server_keepalive(super::workload::options(url)?),
		statement_limit,
	);
	let base_options = match base_options.get_application_name() {
		Some(_) => base_options,
		None => base_options.application_name(super::labels::process()),
	};
	let options = limits::with_statement_limit(
		limits::with_server_keepalive(super::workload::options_with_credentials(url).await?),
		statement_limit,
	);
	// A URL that names its connections keeps that name; tests name theirs
	// after their schema.
	let options = match options.get_application_name() {
		Some(_) => options,
		None => options.application_name(super::labels::process()),
	};
	let session_auth = super::workload::current_session_auth(&options)?;
	let session_auth_mode = session_auth.mode;
	let driver = match pool_options(max_connections, session_auth)
		.min_connections(1)
		.max_lifetime(Some(Duration::from_secs(55 * 60)))
		.after_release(|connection, meta| {
			Box::pin(async move {
				run_after_release(
					connection,
					meta.age,
					#[cfg(test)]
					None,
				)
				.await
			})
		})
		.connect_with(options.clone())
		.await
	{
		Ok(driver) => driver,
		Err(error) => return Err(limits::startup_error(&options, error).await),
	};
	{
		let mut connection = match driver.acquire().await {
			Ok(connection) => connection,
			Err(error) => return Err(limits::startup_error(&options, error).await),
		};
		super::lineage::verify(&mut connection).await?;
	}
	let pool = Pool::new(driver.clone(), name, fair);
	refuse_bypass(&pool.connection(), login).await?;
	super::workload::spawn_cloud_sql_token_refresher(driver, base_options, session_auth_mode);
	Ok(pool)
}

/// Which logins a check accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Login {
	/// The server and its workers: no privilege beyond row-level DML.
	Server,
	/// A maintenance command under the migration owner, which owns objects but
	/// stays bound by `FORCE ROW LEVEL SECURITY`.
	Maintenance,
}

/// Whether the session's role is, or is a member of, the role in `owner`.
/// `MEMBER` covers both inherited privileges and `SET ROLE`, so ownership
/// held through an owning role counts like direct ownership. Reinhardt Query
/// has no builder for this function call.
fn member_of(owner: &str) -> SimpleExpr {
	SimpleExpr::from(Expr::cust(format!("pg_has_role(r.oid, {owner}, 'MEMBER')")))
}

/// Refuse a superuser, a role with `BYPASSRLS` or `REPLICATION`, the owner of
/// the current database, or the owner of any schema or relation outside
/// PostgreSQL's own schemas, directly or through membership in the owning role.
/// The database owner implicitly owns `public` through `pg_database_owner`, and
/// a schema owner can create and drop its objects. Role attributes are never
/// inherited through membership, so the session's own role decides those.
/// Functions count as owned objects. Privileges such as `CREATE`, `TRUNCATE`
/// and `TRIGGER` are checked for every role the login is a member of, because
/// `SET ROLE` reaches a role whose privileges are not inherited.
/// [`Login::Maintenance`] may own objects, but nothing else on this list.
async fn refuse_bypass(connection: &DatabaseConnection, login: Login) -> Result<()> {
	let role = Alias::new("r");
	let class = Alias::new("c");
	let namespace = Alias::new("n");
	let owned = Query::select()
		.expr(Expr::val(1))
		.from_as(Alias::new("pg_class"), class.clone())
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("pg_namespace"), namespace.clone()),
			SimpleExpr::from(Expr::col((namespace.clone(), Alias::new("oid"))))
				.eq(Expr::col((class.clone(), Alias::new("relnamespace")))),
		)
		.and_where(member_of("c.relowner"))
		// Names starting with `pg_` are reserved for PostgreSQL, including the
		// TOAST and per-session temporary schemas.
		.and_where(
			SimpleExpr::from(Expr::col((namespace.clone(), Alias::new("nspname"))))
				.not_like("pg\\_%"),
		)
		.and_where(
			SimpleExpr::from(Expr::col((namespace, Alias::new("nspname"))))
				.ne("information_schema"),
		)
		.to_owned();
	let function = Alias::new("f");
	let function_namespace = Alias::new("fns");
	// A function owner can replace its definition, such as a trigger guard's.
	let owned_function = Query::select()
		.expr(Expr::val(1))
		.from_as(Alias::new("pg_proc"), function.clone())
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("pg_namespace"), function_namespace.clone()),
			SimpleExpr::from(Expr::col((function_namespace.clone(), Alias::new("oid"))))
				.eq(Expr::col((function, Alias::new("pronamespace")))),
		)
		.and_where(member_of("f.proowner"))
		.and_where(
			SimpleExpr::from(Expr::col((
				function_namespace.clone(),
				Alias::new("nspname"),
			)))
			.not_like("pg\\_%"),
		)
		.and_where(
			SimpleExpr::from(Expr::col((function_namespace, Alias::new("nspname"))))
				.ne("information_schema"),
		)
		.to_owned();
	let schema = Alias::new("s");
	let owned_schema = Query::select()
		.expr(Expr::val(1))
		.from_as(Alias::new("pg_namespace"), schema.clone())
		.and_where(member_of("s.nspowner"))
		.and_where(
			SimpleExpr::from(Expr::col((schema.clone(), Alias::new("nspname")))).not_like("pg\\_%"),
		)
		.and_where(
			SimpleExpr::from(Expr::col((schema, Alias::new("nspname")))).ne("information_schema"),
		)
		.to_owned();
	let database = Alias::new("d");
	let owned_database = Query::select()
		.expr(Expr::val(1))
		.from_as(Alias::new("pg_database"), database.clone())
		.and_where(member_of("d.datdba"))
		.and_where(
			SimpleExpr::from(Expr::col((database, Alias::new("datname"))))
				.eq(Expr::cust("current_database()")),
		)
		.to_owned();
	let (sql, values) = Query::select()
		.expr_as(
			Expr::col((role.clone(), Alias::new("rolsuper"))),
			Alias::new("superuser"),
		)
		.expr_as(
			Expr::col((role.clone(), Alias::new("rolbypassrls"))),
			Alias::new("bypass"),
		)
		.expr_as(
			Expr::col((role.clone(), Alias::new("rolreplication"))),
			Alias::new("replication"),
		)
		.expr_as(Expr::exists(owned), Alias::new("owner"))
		.expr_as(Expr::exists(owned_function), Alias::new("function_owner"))
		.expr_as(Expr::exists(owned_schema), Alias::new("schema_owner"))
		.expr_as(Expr::exists(owned_database), Alias::new("database_owner"))
		// A startup `role` setting can make `current_user` look safe while the
		// authenticated login keeps its own privileges: check that login, and
		// refuse a session that already switched roles.
		.expr_as(Expr::cust("session_user <> current_user"), Alias::new("switched"))
		// Membership usable through SET ROLE carries a superuser's, a
		// BYPASSRLS role's or a REPLICATION role's attributes, which
		// inheritance never does.
		.expr_as(
			Expr::cust(
				"EXISTS (SELECT 1 FROM pg_roles b WHERE b.oid <> r.oid \
				 AND (b.rolsuper OR b.rolbypassrls OR b.rolreplication) \
				 AND pg_has_role(r.oid, b.oid, 'SET'))",
			),
			Alias::new("privileged_member"),
		)
		// These predefined roles read and write the server's files or run
		// programs as its operating-system user, which bypasses every
		// database permission. Their privileges are inherited, so any
		// membership counts.
		.expr_as(
			Expr::cust(
				"EXISTS (SELECT 1 FROM pg_roles b WHERE b.rolname IN \
				 ('pg_execute_server_program', 'pg_read_server_files', 'pg_write_server_files') \
				 AND pg_has_role(r.oid, b.oid, 'MEMBER'))",
			),
			Alias::new("server_access"),
		)
		// CREATE on the database or an application schema lets the login
		// change the schema without owning anything yet. `MEMBER` covers the
		// login itself and every role it inherits from or can SET ROLE to.
		.expr_as(
			Expr::cust(
				"EXISTS (SELECT 1 FROM pg_roles m WHERE pg_has_role(r.oid, m.oid, 'MEMBER') \
				 AND (has_database_privilege(m.oid, current_database(), 'CREATE') \
				 OR EXISTS (SELECT 1 FROM pg_namespace p WHERE p.nspname NOT LIKE 'pg\\_%' \
				 AND p.nspname <> 'information_schema' \
				 AND has_schema_privilege(m.oid, p.oid, 'CREATE'))))",
			),
			Alias::new("creator"),
		)
		// TRUNCATE skips row-level security, so it empties every Workspace's rows.
		// TRIGGER lets the login replace a table's triggers, including the
		// guards migrations install, with any function it may execute.
		.expr_as(
			Expr::cust(
				"EXISTS (SELECT 1 FROM pg_roles m \
				 JOIN pg_class t ON pg_has_role(r.oid, m.oid, 'MEMBER') \
				 JOIN pg_namespace q ON q.oid = t.relnamespace \
				 WHERE t.relkind IN ('r', 'p', 'f') AND q.nspname NOT LIKE 'pg\\_%' \
				 AND q.nspname <> 'information_schema' \
				 AND has_table_privilege(m.oid, t.oid, 'TRUNCATE, TRIGGER'))",
			),
			Alias::new("table_privileged"),
		)
		.from_as(Alias::new("pg_roles"), role.clone())
		.and_where(
			SimpleExpr::from(Expr::col((role, Alias::new("rolname"))))
				.eq(Expr::cust("session_user")),
		)
		.build(PostgresQueryBuilder);
	let row = connection.fetch_one(&sql, convert_values(values)).await?;
	let flag = |name: &str| {
		row.get::<bool>(name)
			.map_err(|error| Error::Unavailable(format!("database login check: {error}")))
	};
	let reason = if flag("switched")? {
		"starts as another role"
	} else if flag("superuser")? {
		"is a superuser"
	} else if flag("bypass")? {
		"has BYPASSRLS"
	} else if flag("replication")? {
		"has REPLICATION"
	} else if flag("privileged_member")? {
		"can SET ROLE to a superuser, BYPASSRLS or REPLICATION role"
	} else if flag("server_access")? {
		"is a member of a role that reaches the server's files or programs"
	} else if login == Login::Maintenance {
		return Ok(());
	} else if flag("database_owner")? {
		"owns the database"
	} else if flag("schema_owner")? {
		"owns a schema"
	} else if flag("owner")? {
		"owns database objects"
	} else if flag("function_owner")? {
		"owns database functions"
	} else if flag("creator")? {
		"can create schemas or objects"
	} else if flag("table_privileged")? {
		"can truncate tables or create triggers on them"
	} else {
		return Ok(());
	};
	Err(Error::Invalid(format!(
		"the {} database login {reason}, so row-level security would not apply to it; \
		 connect as the server role (aidash_server) and run migrations as the owner role \
		 (aidash_owner); run `aidash setup-roles --superuser-url <url>` once to create them",
		match login {
			Login::Server => "server's",
			Login::Maintenance => "maintenance",
		}
	)))
}

#[cfg(test)]
mod tests;
