//! Shared and isolated PostgreSQL + NATS test environments (ADR 0269).
use crate::nats::{CertifiedNats, certified_nats, shared_nats_url};
use crate::postgres::{
	CertifiedPostgres, PostgresFuture, postgres_container, shared_fast_postgres_url,
};
use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _};
use sqlx::postgres::PgPoolOptions;
use std::{fmt::Display, future::Future, sync::Arc, time::Duration};
use tokio::sync::OnceCell;

pub type EnvironmentFuture = Shared<BoxFuture<'static, Arc<TestEnvironment>>>;

/// One test step's bound.
const STEP_BOUND: Duration = Duration::from_secs(60);

/// One shared fixture stage's bound.
const SETUP_BOUND: Duration = Duration::from_secs(180);

/// The bound for starting the shared PostgreSQL and NATS containers.
const ENVIRONMENT_BOUND: Duration = Duration::from_secs(300);

/// A whole test's bound, for rstest's `#[timeout]`.
pub const TEST_BOUND: Duration = Duration::from_secs(600);

/// Disposable service endpoints arranged for integration tests.
///
/// Shared environments keep containers alive for the entire process (cleaned up
/// by an independent watcher) or reuse externally injected services from `aidash-test-env`.
/// Isolated environments own dedicated durable containers dropped with the fixture.
#[derive(Debug)]
pub struct TestEnvironment {
	isolated_postgres: Option<CertifiedPostgres>,
	_isolated_nats: Option<CertifiedNats>,
	pub database_url: String,
	pub nats_url: String,
}

impl TestEnvironment {
	/// Whether this environment owns dedicated durable containers (rather than the shared fast pool).
	pub fn is_isolated(&self) -> bool {
		self.isolated_postgres.is_some()
	}

	pub async fn restart_database(&self) {
		let postgres = self
			.isolated_postgres
			.as_ref()
			.expect("restart_database requires isolated_test_environment");
		postgres.container.stop_with_timeout(Some(1)).await.unwrap();
		postgres.container.start().await.unwrap();
		let ready = tokio::time::timeout(Duration::from_secs(60), async {
			loop {
				if let Ok(pool) = sqlx::postgres::PgPoolOptions::new()
					.max_connections(1)
					.acquire_timeout(Duration::from_secs(1))
					.connect(&self.database_url)
					.await
				{
					pool.close().await;
					break;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		})
		.await;
		ready.expect("restarted PostgreSQL must accept connections");
	}

	/// Await one named test step.
	pub async fn bounded<T>(&self, stage: impl Display, step: impl Future<Output = T>) -> T {
		self.within(STEP_BOUND, stage, step).await
	}

	/// Await one named stage of a shared fixture.
	pub async fn bounded_setup<T>(&self, stage: impl Display, step: impl Future<Output = T>) -> T {
		self.within(SETUP_BOUND, stage, step).await
	}

	/// Await setup work that contains [`Self::bounded_setup`] stages of its own.
	pub async fn bounded_setup_around<T>(
		&self,
		stage: impl Display,
		step: impl Future<Output = T>,
	) -> T {
		self.within(SETUP_BOUND * 2, stage, step).await
	}

	async fn within<T>(
		&self,
		bound: Duration,
		stage: impl Display,
		step: impl Future<Output = T>,
	) -> T {
		match tokio::time::timeout(bound, step).await {
			Ok(output) => output,
			Err(_) => panic!(
				"{stage} did not finish within {bound:?}\n{}",
				self.activity().await
			),
		}
	}

	async fn activity(&self) -> String {
		let sessions = Query::select()
			.expr(Expr::cust(
				"format('pid=%s database=%s application=%s state=%s wait=%s/%s \
				 blocked_by=%s transaction_age=%s query=%s', pid, datname, \
				 application_name, state, wait_event_type, wait_event, \
				 pg_blocking_pids(pid), now() - xact_start, left(query, 300))",
			))
			.from(Alias::new("pg_stat_activity"))
			.and_where(Expr::cust(
				"pid <> pg_backend_pid() AND ((state IS DISTINCT FROM 'idle' \
				 AND wait_event_type IS DISTINCT FROM 'Activity') OR pid IN \
				 (SELECT unnest(pg_blocking_pids(pid)) FROM pg_stat_activity))",
			))
			.limit_literal(100)
			.to_string(PostgresQueryBuilder);
		let locks = Query::select()
			.expr(Expr::cust(
				"format('pid=%s %s %s granted=%s database=%s relation=%s key=%s/%s/%s', \
				 pid, locktype, mode, granted, database, relation, classid, objid, objsubid)",
			))
			.from(Alias::new("pg_locks"))
			.and_where(Expr::cust("NOT granted OR locktype = 'advisory'"))
			.limit_literal(100)
			.to_string(PostgresQueryBuilder);
		let snapshot = tokio::time::timeout(Duration::from_secs(10), async {
			let pool = PgPoolOptions::new()
				.max_connections(1)
				.connect(&self.database_url)
				.await?;
			let sessions: Vec<String> = sqlx::query_scalar(&sessions).fetch_all(&pool).await?;
			let locks: Vec<String> = sqlx::query_scalar(&locks).fetch_all(&pool).await?;
			pool.close().await;
			Ok::<_, sqlx::Error>(format!(
				"PostgreSQL sessions:\n{}\nPostgreSQL waiting and advisory locks:\n{}",
				sessions.join("\n"),
				locks.join("\n")
			))
		})
		.await;
		match snapshot {
			Ok(Ok(snapshot)) => snapshot,
			Ok(Err(error)) => format!("PostgreSQL activity is unavailable: {error}"),
			Err(_) => "PostgreSQL activity is unavailable: the snapshot timed out".into(),
		}
	}
}

/// Adapt the native Send JetStream fixture to the shared environment tuple.
pub type NatsFuture = BoxFuture<'static, (CertifiedNats, String)>;

#[rstest::fixture]
pub fn nats_container(
	#[from(certified_nats)] certified_nats: impl Future<Output = CertifiedNats> + Send + 'static,
) -> NatsFuture {
	Box::pin(async move {
		let server = certified_nats.await;
		let url = server.url("server");
		(server, url)
	})
}

/// Dedicated durable PostgreSQL + NATS containers owned by one test.
/// Used by restart, crash-recovery, and sixteen-node acceptance tests.
#[rstest::fixture]
pub fn isolated_test_environment(
	#[with(true)] postgres_container: PostgresFuture,
	nats_container: NatsFuture,
) -> EnvironmentFuture {
	async move {
		let (postgres, pool, _, database_url) = postgres_container.await;
		pool.close().await;
		let (nats, nats_url) = nats_container.await;
		Arc::new(TestEnvironment {
			isolated_postgres: Some(postgres),
			_isolated_nats: Some(nats),
			database_url,
			nats_url,
		})
	}
	.boxed()
	.shared()
}

static SHARED_ENVIRONMENT: OnceCell<Arc<TestEnvironment>> = OnceCell::const_new();

/// Shared fast PostgreSQL + NATS test environment (ADR 0269).
///
/// Reuses externally injected `AIDASH_TEST_POSTGRES_URL` / `AIDASH_TEST_NATS_URL`
/// when present; otherwise starts each service once per test process and removes
/// it on process exit via the owner watcher.
#[rstest::fixture]
pub fn test_environment() -> EnvironmentFuture {
	async move {
		tokio::time::timeout(ENVIRONMENT_BOUND, async {
			SHARED_ENVIRONMENT
				.get_or_init(|| async {
					let (database_url, nats_url) =
						tokio::join!(shared_fast_postgres_url(), shared_nats_url());
					Arc::new(TestEnvironment {
						isolated_postgres: None,
						_isolated_nats: None,
						database_url,
						nats_url,
					})
				})
				.await
				.clone()
		})
		.await
		.unwrap_or_else(|_| {
			panic!(
				"start the shared PostgreSQL and NATS containers did not finish within \
				 {ENVIRONMENT_BOUND:?}"
			)
		})
	}
	.boxed()
	.shared()
}
