use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
#[path = "access.rs"]
pub mod access;
#[path = "catalog.rs"]
pub mod catalog;
#[path = "execution.rs"]
pub mod execution;
#[path = "identity.rs"]
pub mod identity;
#[path = "interaction.rs"]
pub mod interaction;
#[path = "peer.rs"]
pub mod peer;
pub use super::policy;
#[path = "remote.rs"]
pub mod remote;
#[path = "resources.rs"]
pub mod resources;
#[path = "thread.rs"]
pub mod thread;

use crate::apps::identity::models::{
	AuthorizationBundle, AuthorizationDecision, AuthorizationRevision,
};
use crate::database::native::Pool;
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use policy::{Decision, Evaluation, PolicyBundle, identifier};
use reinhardt::db::backends::TransactionExecutor;
use serde_json::Value;

#[derive(Clone)]
pub struct Authorization {
	pub pool: Pool,
}

impl Authorization {
	pub(crate) async fn evaluate_native(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		input: &Evaluation,
	) -> Result<Decision> {
		let mut scope = crate::apps::identity::repositories::NativePolicyScope(tx);
		Ok(
			aidash_application::authorization::Authorization::evaluate_in(
				&mut scope, tenant, input,
			)
			.await?,
		)
	}

	pub async fn replace(
		&self,
		tenant: &str,
		expected_revision: i64,
		bundle: PolicyBundle,
		actor: &str,
	) -> Result<Snapshot> {
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let actor = actor.to_owned();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				crate::bootstrap::authorization(pool)
					.replace(outside, &tenant, expected_revision, bundle, &actor)
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?;
		output.apply_refusal_note();
		Ok(output.value?)
	}

	pub(crate) async fn load(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
	) -> Result<Snapshot> {
		Self::load_with_mode(tx, tenant, false).await
	}

	/// Holds the policy of `tenant` for a transaction that may check a
	/// recipient's authority after it wrote a Card. The policy ranks before the
	/// Card (ADR 0256), so the check itself would come too late to wait for it.
	pub(crate) async fn hold(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
	) -> Result<()> {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		if lock_order::is_held(
			tx,
			LockResource::AuthorizationBundles,
			&LockKey::Text(tenant.to_owned()),
			LockMode::Share,
		) {
			return Ok(());
		}
		// orm-query-exception: `lock_order` adds the row lock to this query
		crate::database::lock_order::queries::gateway_select_optional(
			tx,
			Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("authorization_bundles"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.to_owned(),
			crate::database::lock_order::GatewayLock::Policy(tenant.to_owned()).late(),
		)
		.await?;
		Ok(())
	}

	pub(crate) async fn load_with_mode(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		exclusive: bool,
	) -> Result<Snapshot> {
		identifier(tenant)?;
		let select = Query::select()
			.columns(["revision", "document"].map(Alias::new))
			.from(Alias::new("authorization_bundles"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.to_owned();
		let waiting = if exclusive {
			Some(crate::database::authority_change::raise(&mut **tx, tenant).await?)
		} else {
			None
		};
		let row = if exclusive {
			crate::database::lock_order::query_optional(
				&mut **tx,
				crate::database::lock_order::LockResource::AuthorizationBundles,
				vec![crate::database::lock_order::LockKey::Text(
					tenant.to_owned(),
				)],
				crate::database::lock_order::LockMode::Update,
				None,
				select,
				None,
			)
			.await
		} else {
			crate::database::lock_order::queries::gateway_select_optional(
				tx,
				select,
				crate::database::lock_order::GatewayLock::Policy(tenant.to_owned()),
			)
			.await
		};
		let row = match waiting {
			Some(waiting) => waiting.settle(&mut **tx, row).await?,
			None => row?,
		};
		let row = row.ok_or_else(|| Error::NotFound("authorization policy".into()))?;
		let (revision, document): (i64, Value) =
			(row.try_get("revision")?, row.try_get("document")?);
		// Checked once the policy is held, as `AuthorizationBundle::lock_snapshot` does.
		let deleted: Option<i32> = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new("tenant_deletions"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant")))
						.eq(Expr::cust("$1")),
				)
				.and_where(Expr::col(Alias::new("restored_at")).is_null())
				.to_string(PostgresQueryBuilder),
		)
		.bind(tenant)
		.scalar_optional(&mut **tx)
		.await?;
		if deleted.is_some() {
			return Err(Error::TenantDeleted);
		}
		let mut bundle = serde_json::from_value(document)?;
		crate::apps::identity::services::configurator::constrain(&mut bundle)?;
		Ok(Snapshot { revision, bundle })
	}

	pub async fn snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
	) -> Result<Snapshot> {
		self.pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				AuthorizationBundle::lock_snapshot(tx, tenant, false).await
			})
			.await
	}

	pub async fn evaluate_in_transaction(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		input: &Evaluation,
	) -> Result<Decision> {
		let mut scope = crate::apps::identity::repositories::SqlPolicyScope(tx);
		Ok(
			aidash_application::authorization::Authorization::evaluate_in(
				&mut scope, tenant, input,
			)
			.await?,
		)
	}

	pub(crate) async fn record(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		input: &Evaluation,
		decision: &Decision,
	) -> Result<()> {
		Self::record_many(tx, tenant, &[(input.clone(), decision.clone())]).await
	}

	/// Retain every decision and its allocation/commit order, while acquiring
	/// the transaction-wide audit controls only once for a compound check.
	pub(super) async fn record_many(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		records: &[(Evaluation, Decision)],
	) -> Result<()> {
		AuthorizationDecision::append_many(&mut **tx, tenant, records).await
	}

	/// Write the new rows of one Access's audit in its own transaction.
	pub(super) async fn record_rows(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		rows: Vec<crate::apps::identity::models::DecisionRow>,
	) -> Result<()> {
		AuthorizationDecision::append_unrecorded(&mut **tx, tenant, rows).await
	}

	pub async fn evaluate(&self, tenant: &str, input: &Evaluation) -> Result<Decision> {
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let input = input.clone();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				crate::bootstrap::authorization(pool)
					.evaluate(outside, &tenant, &input)
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?;
		output.apply_refusal_note();
		Ok(output.value?)
	}

	pub async fn simulate(&self, tenant: &str, input: &Evaluation) -> Result<Decision> {
		let pool = self.pool.clone();
		let tenant = tenant.to_owned();
		let input = input.clone();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				crate::bootstrap::authorization(pool)
					.simulate(outside, &tenant, &input)
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?;
		output.apply_refusal_note();
		Ok(output.value?)
	}

	pub async fn revisions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		after: i64,
		limit: i64,
	) -> Result<Vec<Value>> {
		self.pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				crate::authorization::remote::deployment_administrator::tenant(tx, tenant).await?;
				AuthorizationRevision::page(tx, tenant, after, limit).await
			})
			.await
	}

	pub async fn decisions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		after: i64,
		limit: i64,
	) -> Result<Vec<Value>> {
		self.pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				crate::authorization::remote::deployment_administrator::tenant(tx, tenant).await?;
				AuthorizationDecision::page(tx, tenant, after, limit).await
			})
			.await
	}
}

#[path = "oidc.rs"]
pub mod oidc;

pub use crate::apps::identity::serializers::contracts::Snapshot;
