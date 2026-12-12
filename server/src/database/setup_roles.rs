//! Provision the PostgreSQL roles for a self-hosted Deployment.
//! Keep the role and default-privilege definitions in sync with
//! `deploy/postgres/init-roles.sh`.
use reinhardt::db::{backends::DatabaseConnection, orm::execution::convert_values};
use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use std::time::{Duration, Instant};

pub struct Command;
#[async_trait::async_trait]
impl reinhardt::commands::CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		clap::Command::new("setup-roles")
			.about("Create the PostgreSQL roles for a self-hosted Deployment")
			.arg(
				clap::Arg::new("superuser-url")
					.long("superuser-url")
					.value_name("URL"),
			)
	}
	fn requirements(
		&self,
		_: &clap::ArgMatches,
	) -> Vec<reinhardt::commands::CapabilityRequirement> {
		Vec::new()
	}
	// A superuser creates roles and extensions before any Tenant data exists,
	// as `local-dev-db` prepares a database; no tenancy scope applies.
	#[allow(clippy::disallowed_methods)]
	async fn execute(
		&self,
		args: &clap::ArgMatches,
		_: &reinhardt::commands::CapabilityContext,
	) -> reinhardt::commands::CommandResult<()> {
		use reinhardt::commands::CommandError;
		let fail = |message: &str| CommandError::ExecutionError(message.to_owned());
		let source = args
			.get_one::<String>("superuser-url")
			.cloned()
			.or_else(|| std::env::var("AIDASH_SUPERUSER_DATABASE_URL").ok())
			.ok_or_else(|| fail("provide --superuser-url or AIDASH_SUPERUSER_DATABASE_URL"))?;
		let url =
			reqwest::Url::parse(&source).map_err(|_| fail("invalid superuser database URL"))?;
		if !matches!(url.scheme(), "postgres" | "postgresql") || url.host_str().is_none() {
			return Err(fail("invalid PostgreSQL database URL"));
		}
		let connection = DatabaseConnection::connect_postgres(&source)
			.await
			.map_err(|_| fail("could not connect using the superuser database URL"))?;
		let mut transaction = connection
			.begin()
			.await
			.map_err(|_| fail("could not begin role setup"))?;
		transaction
			.execute(
				include_str!("../../../deploy/postgres/workload-roles.sql"),
				vec![],
			)
			.await
			.map_err(|_| fail("could not provision Workload database roles"))?;

		transaction
			.commit()
			.await
			.map_err(|_| fail("could not commit role setup"))?;
		// CREATE EXTENSION is PostgreSQL DDL not expressible by Reinhardt's schema builder.
		for (name, ddl) in [
			(
				"pg_jsonschema",
				"CREATE EXTENSION IF NOT EXISTS pg_jsonschema WITH SCHEMA public",
			),
			("vector", "CREATE EXTENSION IF NOT EXISTS vector"),
		] {
			connection.execute(ddl, vec![]).await.map_err(|_| fail(&format!(
				"could not create extension {name}; the PostgreSQL image or package must provide it (see deploy/postgres). local-dev-db and migrate check pg_jsonschema 0.3.4"
			)))?;
		}
		let started = Instant::now();
		loop {
			// A failed PGroonga initialization poisons its backend. Each attempt
			// owns a new connection pool and therefore uses a fresh backend.
			let fresh = DatabaseConnection::connect_postgres(&source)
				.await
				.map_err(|_| fail("could not connect using the superuser database URL"))?;
			let result = async {
				fresh
					.execute("CREATE EXTENSION IF NOT EXISTS pgroonga", vec![])
					.await
					.map_err(|error| error.to_string())?;
				let (sql, values) = Query::select()
					.expr(Expr::cust("pgroonga_command('io_flush')"))
					.build(PostgresQueryBuilder);
				fresh
					.fetch_one(&sql, convert_values(values))
					.await
					.map_err(|error| error.to_string())?;
				Ok::<(), String>(())
			}
			.await;
			match result {
				Ok(()) => break,
				Err(error)
					if error.contains("pgroonga_crash_safer is preparing")
						&& started.elapsed() < Duration::from_secs(30) =>
				{
					drop(fresh);
					tokio::time::sleep(Duration::from_millis(100)).await;
				}
				Err(_) => {
					return Err(fail(
						"could not create or initialize extension pgroonga; the PostgreSQL image or package must provide it (see deploy/postgres). local-dev-db and migrate check pg_jsonschema 0.3.4",
					));
				}
			}
		}
		Ok(())
	}
}
