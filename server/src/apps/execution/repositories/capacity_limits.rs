//! Deployment Administrators' capacity limits (ADR 0146 amendment, #1168):
//! the Deployment's row and each Tenant's override, read in the transaction
//! that charges or checks capacity.
use crate::apps::execution::capabilities::models::capacity_limits::DEPLOYMENT_ROW;
use crate::{Error, Result};
use aidash_domain::capacity::{CapacityLimits, DeploymentCapacity};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};

fn bytes(value: Option<i64>) -> Option<u64> {
	value.and_then(|bytes| u64::try_from(bytes).ok())
}

/// `(tenant, retained_bytes, scratch_capacity_bytes, completion_attachment_files,
/// completion_attachment_bytes)` as stored.
type StoredRow = (String, Option<i64>, Option<i64>, Option<i64>, Option<i64>);

/// The Deployment's row and the Tenant's override, as stored.
pub(crate) async fn stored(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<(CapacityLimits, CapacityLimits)> {
	let rows: Vec<StoredRow> = crate::database::native::query_as(
		&Query::select()
			.columns(
				[
					"tenant",
					"retained_bytes",
					"scratch_capacity_bytes",
					"completion_attachment_files",
					"completion_attachment_bytes",
				]
				.map(Alias::new),
			)
			.from(Alias::new("core_capacity_limits"))
			.and_where(
				Expr::col(Alias::new("tenant")).is_in([DEPLOYMENT_ROW, tenant].map(Expr::value)),
			)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&[
		"tenant",
		"retained_bytes",
		"scratch_capacity_bytes",
		"completion_attachment_files",
		"completion_attachment_bytes",
	])
	.fetch_all(tx)
	.await?;
	let mut deployment = CapacityLimits::default();
	let mut own = CapacityLimits::default();
	for (row, retained, scratch, attachments, attachment_bytes) in rows {
		let limits = CapacityLimits {
			retained_bytes: bytes(retained),
			scratch_capacity_bytes: bytes(scratch),
			completion_attachment_files: bytes(attachments),
			completion_attachment_bytes: bytes(attachment_bytes),
		};
		if row == DEPLOYMENT_ROW {
			deployment = limits;
		} else {
			own = limits;
		}
	}
	Ok((own, deployment))
}

/// What applies to `tenant`: its override, then the Deployment's row, then
/// the `[deployment]` file. Unset means no limit.
pub(crate) async fn effective(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	file: &DeploymentCapacity,
) -> Result<CapacityLimits> {
	if tenant == DEPLOYMENT_ROW {
		return Err(Error::Invalid("capacity limits need a Tenant".into()));
	}
	let (own, deployment) = stored(tx, tenant).await?;
	Ok(CapacityLimits::effective(&own, &deployment, file))
}

use crate::apps::execution::capabilities::{
	models::CoreCapacityLimits,
	serializers::capacity::{CapacityLimitsInput, CapacityLimitsList, CapacityLimitsRow},
};
use crate::apps::execution::repositories::store::Store;
use crate::authorization::identity::Actor;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::db::orm::Model as _;

fn row(model: &CoreCapacityLimits) -> CapacityLimitsRow {
	CapacityLimitsRow {
		tenant: (model.tenant != DEPLOYMENT_ROW).then(|| model.tenant.clone()),
		retained_bytes: bytes(model.retained_bytes),
		scratch_capacity_bytes: bytes(model.scratch_capacity_bytes),
		completion_attachment_files: bytes(model.completion_attachment_files),
		completion_attachment_bytes: bytes(model.completion_attachment_bytes),
		revision: model.revision,
	}
}

/// Only Deployment Administrators read or set capacity limits (decision 1).
fn require_administrator(actor: &Actor) -> Result<()> {
	match actor {
		Actor::DeploymentAdministrator => Ok(()),
		Actor::Subject(_) => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		)),
	}
}

async fn set_in(
	mut checked: crate::apps::identity::oidc::CheckedDeploymentAdministrator<
		'_,
		crate::database::native::Transaction,
	>,
	key: &str,
	limits: &CapacityLimits,
	expected_revision: i64,
) -> Result<CoreCapacityLimits> {
	let tx = checked.executor();
	let mut query = reinhardt::query::Query::select();
	query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(reinhardt::query::Alias::new(
			CoreCapacityLimits::table_name(),
		))
		.and_where(reinhardt::query::Expr::col("tenant").eq(reinhardt::query::Expr::value(key)));
	let stored = crate::database::lock_order::query_optional(
		tx.as_mut(),
		crate::database::lock_order::LockResource::CoreCapacityLimits,
		vec![crate::database::lock_order::LockKey::Text(key.to_owned())],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
		None,
	)
	.await?
	.map(|row| {
		serde_json::from_value::<CoreCapacityLimits>(
			reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
		)
		.map_err(Error::from)
	})
	.transpose()?;
	if stored.as_ref().map_or(0, |row| row.revision) != expected_revision {
		return Err(Error::Conflict("CAPACITY_LIMITS_REVISION_CHANGED".into()));
	}
	let model = CoreCapacityLimits::build()
		.tenant(key.to_owned())
		.retained_bytes(limits.retained_bytes.map(|bytes| bytes as i64))
		.scratch_capacity_bytes(limits.scratch_capacity_bytes.map(|bytes| bytes as i64))
		.completion_attachment_files(limits.completion_attachment_files.map(|value| value as i64))
		.completion_attachment_bytes(limits.completion_attachment_bytes.map(|value| value as i64))
		.revision(expected_revision + 1)
		.updated_at(chrono::Utc::now())
		.finish();
	if stored.is_some() {
		CoreCapacityLimits::objects()
			.save_with_executor(&mut **tx, &model)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
	} else {
		CoreCapacityLimits::objects()
			.insert_with_executor(&mut **tx, &model)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
	}
	Ok(model)
}

async fn remove_in(
	mut checked: crate::apps::identity::oidc::CheckedDeploymentAdministrator<
		'_,
		crate::database::native::Transaction,
	>,
	tenant: &str,
) -> Result<()> {
	let tx = checked.executor();
	crate::database::native::query(
		&Query::delete()
			.from_table(Alias::new("core_capacity_limits"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

/// The Deployment's row and every Tenant override.
pub(crate) async fn list(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
) -> Result<CapacityLimitsList> {
	require_administrator(actor)?;
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DeploymentAdministratorList);
	let rows = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			CoreCapacityLimits::objects()
				.all()
				.order_by(&["tenant"])
				.all_with_executor(&mut **tx)
				.await
				.map_err(|error| Error::from(reinhardt::core::exception::Error::from(error)))
		})
		.await?;
	let mut deployment = CapacityLimitsRow {
		tenant: None,
		retained_bytes: None,
		scratch_capacity_bytes: None,
		completion_attachment_files: None,
		completion_attachment_bytes: None,
		revision: 0,
	};
	let mut tenants = Vec::new();
	for model in &rows {
		if model.tenant == DEPLOYMENT_ROW {
			deployment = row(model);
		} else {
			tenants.push(row(model));
		}
	}
	Ok(CapacityLimitsList {
		deployment,
		tenants,
		file_scratch_capacity_bytes: store.capacity.scratch_capacity_bytes,
		file_completion_attachment_files: store.capacity.completion_attachment_files,
		file_completion_attachment_bytes: store.capacity.completion_attachment_bytes,
	})
}

/// Set the Deployment's row (`tenant` = `None`) or one Tenant's override.
pub(crate) async fn set(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	origin: Option<&crate::dashboard_auth::BrowserOrigin>,
	tenant: Option<&str>,
	input: CapacityLimitsInput,
) -> Result<CapacityLimitsRow> {
	require_administrator(actor)?;
	let origin = crate::dashboard_auth::required_origin(origin)?;
	let limits = CapacityLimits {
		retained_bytes: input.retained_bytes,
		scratch_capacity_bytes: input.scratch_capacity_bytes,
		completion_attachment_files: input.completion_attachment_files,
		completion_attachment_bytes: input.completion_attachment_bytes,
	};
	limits.validate()?;
	let key = match tenant {
		Some(tenant) => {
			aidash_domain::tenancy::TenantName::new(tenant)
				.map_err(|_| Error::Invalid("invalid tenant".into()))?;
			tenant
		}
		None => DEPLOYMENT_ROW,
	};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DeploymentAdministration)?;
	let model = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let checked = origin.prove_deployment_administrator(tx, true).await?;
			set_in(checked, key, &limits, input.expected_revision).await
		})
		.await?;
	tracing::info!(
		tenant = tenant.unwrap_or("(deployment)"),
		retained_bytes = ?limits.retained_bytes,
		scratch_capacity_bytes = ?limits.scratch_capacity_bytes,
		"capacity limits changed"
	);
	Ok(row(&model))
}

/// Remove one Tenant's override, so the Deployment's limits apply to it.
pub(crate) async fn remove(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	origin: Option<&crate::dashboard_auth::BrowserOrigin>,
	tenant: &str,
) -> Result<()> {
	require_administrator(actor)?;
	let origin = crate::dashboard_auth::required_origin(origin)?;
	if tenant == DEPLOYMENT_ROW {
		return Err(Error::Invalid("invalid tenant".into()));
	}
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DeploymentAdministration);
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let checked = origin.prove_deployment_administrator(tx, true).await?;
			remove_in(checked, tenant).await
		})
		.await
}
