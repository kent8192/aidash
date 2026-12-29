//! `manage set-tenant-embedding --tenant <name> --embedding <id>@<version>`
//! chooses a Tenant's embedding from the host.
//!
//! The HTTP route needs a Tenant Administrator browser session, which a
//! headless setup (a node without a browser sign-in, the browser acceptance
//! suite) does not have. Host Access is trusted, so it may make the same
//! confirmed change, as `issue-subject-credential` issues a Tenant's first
//! credential. The change goes through the route's repository code and its
//! re-embedding rule: with no Thread index and no indexed Drive file the
//! choice is active at once; otherwise it stays pending until every
//! replacement index is ready.
use crate::apps::identity::repositories::embedding_settings::{
	self as repository, Settings, Update,
};
use crate::config::Config;
use crate::database::native::Pool;
use crate::{Error, Result};
use aidash_application::{embedding::EmbeddingRef, tenancy::TenancyScope};

/// Confirms `embedding` as `tenant`'s embedding at the current settings
/// revision and returns the settings after the change.
pub async fn set(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	tenant: &str,
	embedding: EmbeddingRef,
) -> Result<Settings> {
	pool.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
		let current = repository::read(tx, tenant).await?;
		repository::change(
			tx,
			tenant,
			Update {
				embedding,
				expected_revision: current.revision,
				confirm: true,
				retry: None,
			},
		)
		.await?;
		repository::read(tx, tenant).await
	})
	.await
}

/// Parses `<id>@<version>`; the version is the text after the last `@`.
fn reference(value: &str) -> Result<EmbeddingRef> {
	let (id, version) = value
		.rsplit_once('@')
		.filter(|(id, version)| !id.is_empty() && semver::Version::parse(version).is_ok())
		.ok_or_else(|| Error::Invalid("--embedding must be <id>@<semantic version>".into()))?;
	Ok(EmbeddingRef {
		id: id.into(),
		version: version.into(),
	})
}

async fn run(
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	embedding: EmbeddingRef,
) -> Result<Settings> {
	let settings = crate::config::startup::load_settings()?;
	crate::bootstrap::require_migrated(&settings).await?;
	let config = Config::from_settings(&settings)?;
	let database = crate::database::runtime::connect_command(&config.database_url, 4).await?;
	let pool = Pool::from(database.into_postgres().ok_or_else(|| {
		Error::Internal("the command's database connection is not PostgreSQL".into())
	})?);
	let changed = set(outside, &pool, tenant, embedding).await;
	pool.close().await;
	changed
}

pub struct Command;
#[async_trait::async_trait]
impl reinhardt::commands::CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		clap::Command::new("set-tenant-embedding")
			.about("Choose a Tenant's embedding from the host and print the settings as JSON")
			.arg(
				clap::Arg::new("tenant")
					.long("tenant")
					.required(true)
					.value_name("TENANT"),
			)
			.arg(
				clap::Arg::new("embedding")
					.long("embedding")
					.required(true)
					.value_name("ID@VERSION")
					.help("A registered embedding definition of the Tenant"),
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
		matches: &clap::ArgMatches,
		_: &reinhardt::commands::CapabilityContext,
	) -> reinhardt::commands::CommandResult<()> {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let result: Result<()> = async {
				let required = |name: &str| {
					matches.get_one::<String>(name).ok_or_else(|| {
						Error::Invalid(format!("set-tenant-embedding requires --{name}"))
					})
				};
				let changed = run(
					outside,
					required("tenant")?,
					reference(required("embedding")?)?,
				)
				.await?;
				println!("{}", serde_json::to_string(&changed)?);
				Ok(())
			}
			.await;
			result.map_err(|error| {
				reinhardt::commands::CommandError::ExecutionError(error.to_string())
			})
		}))
		.await
	}
}

#[cfg(test)]
mod tests;
