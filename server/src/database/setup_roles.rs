//! Provision the PostgreSQL roles for a self-hosted Deployment.
//! Keep the role and default-privilege definitions in sync with
//! `deploy/postgres/init-roles.sh`.
use super::lineage::LineageError;
use reinhardt::commands::{CommandError, CommandResult};

pub struct Command;
#[async_trait::async_trait]
impl reinhardt::commands::CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		clap::Command::new("setup-roles")
			.about("Create the PostgreSQL roles for a self-hosted or Cloud SQL Deployment")
			.arg(
				clap::Arg::new("superuser-url")
					.long("superuser-url")
					.value_name("URL"),
			)
			.arg(
				clap::Arg::new("iam-role-map")
					.long("iam-role-map")
					.value_name("ROLE=IAM_USER")
					.action(clap::ArgAction::Append),
			)
	}
	fn requirements(
		&self,
		_: &clap::ArgMatches,
	) -> Vec<reinhardt::commands::CapabilityRequirement> {
		Vec::new()
	}
	async fn execute(
		&self,
		args: &clap::ArgMatches,
		_: &reinhardt::commands::CapabilityContext,
	) -> CommandResult<()> {
		let source = args
			.get_one::<String>("superuser-url")
			.cloned()
			.or_else(|| std::env::var("AIDASH_SUPERUSER_DATABASE_URL").ok())
			.ok_or_else(|| fail("provide --superuser-url or AIDASH_SUPERUSER_DATABASE_URL"))?;
		let mappings = args.get_many::<String>("iam-role-map").unwrap_or_default();
		provision(&source, mappings.map(String::as_str)).await
	}
}

fn fail(message: &str) -> CommandError {
	CommandError::ExecutionError(message.to_owned())
}

/// Create the roles and extensions on the database at `source`, whose login is a
/// superuser. `iam_role_map` holds `ROLE=IAM_USER` entries.
// This comes before any Workspace exists, as `local-dev-db` prepares a database;
// no scope applies.
#[allow(clippy::disallowed_methods)]
pub(crate) async fn provision<'a>(
	source: &str,
	iam_role_map: impl IntoIterator<Item = &'a str>,
) -> CommandResult<()> {
	let url = reqwest::Url::parse(source).map_err(|_| fail("invalid superuser database URL"))?;
	if !matches!(url.scheme(), "postgres" | "postgresql") || url.host_str().is_none() {
		return Err(fail("invalid PostgreSQL database URL"));
	}
	let options = super::workload::options_with_credentials(source)
		.await
		.map_err(|_| fail("could not resolve database credentials for role setup"))?;
	use sqlx::{Connection as _, Executor as _};
	let mut connection = sqlx::PgConnection::connect_with(&options)
		.await
		.map_err(|_| fail("could not connect using the superuser database URL"))?;
	// Before the first statement that changes a role or the database's owner.
	super::lineage::verify(&mut connection)
		.await
		.map_err(|error| match error {
			LineageError::Incompatible(refusal) => fail(&refusal.to_string()),
			LineageError::Unanswered(_) => fail("could not read the database to set up"),
		})?;
	let mut transaction = connection
		.begin()
		.await
		.map_err(|_| fail("could not begin role setup"))?;
	transaction
		.execute(include_str!("../../../deploy/postgres/workload-roles.sql"))
		.await
		.map_err(|_| fail("could not provision Workload database roles"))?;
	let mut mapped_users = std::collections::BTreeSet::new();
	for mapping in iam_role_map {
		let Some((role_key, iam_user)) = mapping.split_once('=') else {
			return Err(fail(
				"invalid --iam-role-map entry; expected <role>=<iam_user>",
			));
		};
		let target_role = match role_key {
			"owner" | "migration" => "aidash_owner",
			"server" => "aidash_server",
			"worker" => "aidash_worker",
			"egress" => "aidash_egress",
			"preview" => "aidash_preview",
			"runner" => "aidash_runner",
			"memory_recovery" | "memoryRecovery" | "memoryRecoveryPrune" => {
				"aidash_memory_recovery"
			}
			_ => return Err(fail("unknown role key in --iam-role-map")),
		};
		if iam_user.is_empty()
			|| iam_user.len() > 256
			|| iam_user
				.chars()
				.any(|c| c.is_control() || c.is_whitespace())
		{
			return Err(fail("invalid IAM database username in --iam-role-map"));
		}
		let quoted_user = format!("\"{}\"", iam_user.replace('"', "\"\""));
		let grant_sql = format!("GRANT {target_role} TO {quoted_user}");
		transaction
			.execute(grant_sql.as_str())
			.await
			.map_err(|_| fail(&format!("could not grant {target_role} to IAM principal")))?;
		// Cloud SQL IAM migrations create objects owned by the IAM
		// principal (not aidash_owner) so current_user == session_user
		// remains true for check_with_auth. Mirror aidash_owner's
		// default privileges onto that owner principal.
		if target_role == "aidash_owner" {
			for stmt in [
				format!(
					"ALTER DEFAULT PRIVILEGES FOR ROLE {quoted_user} REVOKE SELECT, INSERT, UPDATE, DELETE ON TABLES FROM aidash_dml"
				),
				format!(
					"ALTER DEFAULT PRIVILEGES FOR ROLE {quoted_user} GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO aidash_server"
				),
				format!(
					"ALTER DEFAULT PRIVILEGES FOR ROLE {quoted_user} REVOKE USAGE, SELECT ON SEQUENCES FROM aidash_server"
				),
				format!(
					"ALTER DEFAULT PRIVILEGES FOR ROLE {quoted_user} GRANT USAGE, SELECT ON SEQUENCES TO aidash_dml"
				),
			] {
				transaction.execute(stmt.as_str()).await.map_err(|_| {
					fail("could not configure default privileges for IAM migration owner")
				})?;
			}
		}
		mapped_users.insert(quoted_user);
	}
	// Isolate Environments sharing one Cloud SQL instance: revoke
	// default PUBLIC and instance-wide role CONNECT privileges on this
	// database and grant CONNECT solely to this Environment's mapped
	// IAM principals.
	if !mapped_users.is_empty() {
		let db_name: String = sqlx::query_scalar("SELECT current_database()")
			.fetch_one(&mut *transaction)
			.await
			.map_err(|_| fail("could not determine current database name"))?;
		let quoted_db = format!("\"{}\"", db_name.replace('"', "\"\""));
		let revoke_sql = format!(
			"REVOKE CONNECT ON DATABASE {quoted_db} FROM PUBLIC, aidash_owner, aidash_server, aidash_worker, aidash_egress, aidash_preview, aidash_runner, aidash_memory_recovery, aidash_dml"
		);
		transaction
			.execute(revoke_sql.as_str())
			.await
			.map_err(|_| {
				fail("could not restrict database CONNECT to Environment IAM principals")
			})?;
		for quoted_user in &mapped_users {
			let grant_connect = format!("GRANT CONNECT ON DATABASE {quoted_db} TO {quoted_user}");
			transaction
				.execute(grant_connect.as_str())
				.await
				.map_err(|_| {
					fail("could not grant database CONNECT to Environment IAM principal")
				})?;
		}
	}
	transaction
		.commit()
		.await
		.map_err(|_| fail("could not commit role setup"))?;
	// CREATE EXTENSION is PostgreSQL DDL not expressible by Reinhardt's schema builder.
	for (name, ddl) in [
		(
			"pg_trgm",
			"CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public",
		),
		("vector", "CREATE EXTENSION IF NOT EXISTS vector"),
	] {
		connection.execute(ddl).await.map_err(|_| {
			fail(&format!(
				"could not create extension {name}; PostgreSQL 17 must provide pg_trgm and vector"
			))
		})?;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
