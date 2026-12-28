//! Host issuance and HTTP validation of short-lived Deployment Administrator tokens.
use super::oidc::{BrowserOrigin, deployment_administrator_grant, digest};
use crate::apps::identity::models::{
	byte_key::ByteKey, database_time, deployment_administrator_tokens::DeploymentAdministratorToken,
};
use crate::database::native::Pool;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use reinhardt::db::{backends::TransactionExecutor, orm::Model};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use serde::Serialize;
use uuid::Uuid;

const PREFIX: &str = "aidash-admin-";
const MAX_LIFETIME: i64 = 3600;

#[derive(Serialize)]
pub struct Issued {
	pub token: String,
	pub identity_id: Uuid,
	pub expires_at: DateTime<Utc>,
}

pub(crate) fn recognizes(token: &str) -> bool {
	token.starts_with(PREFIX)
}

/// Issues a Host Access credential and returns its secret once.
pub async fn issue(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	identity_id: Uuid,
	lifetime: i64,
) -> Result<Issued> {
	if !(1..=MAX_LIFETIME).contains(&lifetime) {
		return Err(Error::Invalid(
			"token lifetime must be between 1 and 3600 seconds".into(),
		));
	}
	let mut bytes = [0; 32];
	getrandom::fill(&mut bytes).map_err(|error| Error::Unavailable(error.to_string()))?;
	let token = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
	let expires_at = pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let (status, revision) = deployment_administrator_grant(tx, identity_id, true).await?;
			super::identity::validate_dashboard_status(Some(status))?;
			let expires_at = database_time(tx).await? + TimeDelta::seconds(lifetime);
			let row = DeploymentAdministratorToken::build()
				.token_hash(digest(&token).into())
				.identity_id(identity_id)
				.grant_revision(revision)
				.expires_at(expires_at)
				.finish();
			DeploymentAdministratorToken::objects()
				.create_with_conn(tx, &row)
				.await?;
			Ok(expires_at)
		})
		.await?;
	Ok(Issued {
		token,
		identity_id,
		expires_at,
	})
}

pub(crate) async fn origin(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	token: &str,
) -> Result<BrowserOrigin> {
	if !recognizes(token) || token.len() != PREFIX.len() + 43 {
		return Err(Error::Unauthorized);
	}
	let hash = digest(token);
	let policy = f.config.dashboard_policy();
	let identity_id = f
		.store
		.pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let row = DeploymentAdministratorToken::objects()
				.filter(DeploymentAdministratorToken::field_token_hash().eq(ByteKey(hash.clone())))
				.all_with_db(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let (status, revision) =
				deployment_administrator_grant(tx, row.identity_id, false).await?;
			if let Some(policy) = &policy {
				policy.require_identity(&status.0)?;
			}
			super::identity::validate_local_status(policy.as_ref(), Some(status))?;
			current(tx, &hash, row.identity_id, revision, false).await?;
			if let Some(authority) = policy.as_ref().and_then(|policy| policy.authority.as_ref()) {
				authority.validate_origin(row.identity_id).await?;
			}
			Ok(row.identity_id)
		})
		.await?;
	Ok(BrowserOrigin::host_token(identity_id, hash))
}

pub(crate) async fn current(
	tx: &mut dyn TransactionExecutor,
	hash: &[u8],
	identity_id: Uuid,
	revision: i64,
	lock: bool,
) -> Result<()> {
	use reinhardt::query::ExprTrait;
	let query = Query::select()
		.column(Alias::new("identity_id"))
		.from(Alias::new("deployment_administrator_tokens"))
		.and_where(Expr::col("token_hash").eq(Expr::value(hash.to_vec())))
		.and_where(Expr::col("identity_id").eq(Expr::value(identity_id)))
		.and_where(Expr::col("grant_revision").eq(Expr::value(revision)))
		.and_where(Expr::cust("expires_at > clock_timestamp()"))
		.to_owned();
	let person: Option<Uuid> = if lock {
		crate::database::lock_order::scalar_optional(
			tx,
			crate::database::lock_order::LockResource::DeploymentAdministratorTokens,
			vec![crate::database::lock_order::LockKey::Uuid(identity_id)],
			crate::database::lock_order::LockMode::Share,
			None,
			query,
		)
		.await?
	} else {
		crate::database::native::query_scalar(&query.to_string(PostgresQueryBuilder))
			.scalar_optional(tx)
			.await?
	};
	person.map(|_| ()).ok_or(Error::Unauthorized)
}

pub struct Command;

#[async_trait::async_trait]
impl reinhardt::commands::CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		clap::Command::new("issue-deployment-administrator-token")
			.about("Issue a Deployment Administrator token from the host and print it once as JSON")
			.arg(
				clap::Arg::new("identity")
					.long("identity")
					.required(true)
					.value_name("UUID"),
			)
			.arg(
				clap::Arg::new("lifetime")
					.long("expires-in-seconds")
					.value_name("SECONDS")
					.value_parser(clap::value_parser!(i64).range(1..=MAX_LIFETIME)),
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
				let identity = matches
					.get_one::<String>("identity")
					.and_then(|value| Uuid::parse_str(value).ok())
					.ok_or_else(|| {
						Error::Invalid("--identity requires an External Identity UUID".into())
					})?;
				let lifetime = matches
					.get_one::<i64>("lifetime")
					.copied()
					.unwrap_or(MAX_LIFETIME);
				let settings = crate::config::startup::load_settings()?;
				crate::bootstrap::require_migrated(&settings).await?;
				let config = crate::config::Config::from_settings(&settings)?;
				let database =
					crate::database::runtime::connect_command(&config.database_url, 4).await?;
				let pool = Pool::from(database.into_postgres().ok_or_else(|| {
					Error::Internal("the command's database connection is not PostgreSQL".into())
				})?);
				let issued = issue(outside, &pool, identity, lifetime).await;
				pool.close().await;
				println!("{}", serde_json::to_string(&issued?)?);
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
