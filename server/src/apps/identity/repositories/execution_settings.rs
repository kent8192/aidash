//! A Tenant's execution settings (#1009). A Tenant that never stored them uses
//! the defaults at revision 0.
use crate::{
	Error, Result,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native,
	},
};
use aidash_domain::run_state::{LEASE_RECOVERY_LIMIT, LEASE_RECOVERY_LIMITS};
use aidash_domain::scratch::execution_pod::{
	EffectivePodCapacity, PodCapacityOverride, PodCapacityPolicy,
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};

const TABLE: &str = "tenant_execution_settings";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stored {
	pub lease_recovery_limit: u32,
	pub task_pod: PodCapacityOverride,
	pub archived_thread_retention_days: u32,
	pub journal_archive: aidash_domain::context::lifecycle::ArchiveMode,
	pub journal_archive_days: u32,
	pub topology_max_rounds: u32,
	pub disabled_preinstalled_tools: Vec<String>,
	pub revision: i64,
	pub updated_at: Option<DateTime<Utc>>,
	pub updated_by: Option<String>,
}

impl Default for Stored {
	fn default() -> Self {
		Self {
			lease_recovery_limit: LEASE_RECOVERY_LIMIT,
			task_pod: PodCapacityOverride::default(),
			archived_thread_retention_days: 365,
			journal_archive: Default::default(),
			journal_archive_days: 365,
			topology_max_rounds: aidash_domain::topology::DEFAULT_MAX_ROUNDS as u32,
			disabled_preinstalled_tools: vec![],
			revision: 0,
			updated_at: None,
			updated_by: None,
		}
	}
}

async fn lock_tenant(tx: &mut dyn TransactionExecutor, tenant: &str, lock: LockMode) -> Result<()> {
	let query = Query::select()
		.column(Alias::new("name"))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant))
		.to_owned();
	let keys = vec![LockKey::Text(tenant.to_owned())];
	// A reader's key share conflicts only with a settings change, so it may
	// come late. A change takes the row before it needs anything later.
	let behavior = match lock {
		LockMode::KeyShare => lock_order::late_in(tx, LockResource::Tenants, &keys).await?,
		_ => None,
	};
	if lock_order::query_optional(
		&mut *tx,
		LockResource::Tenants,
		keys,
		lock,
		behavior,
		query,
		None,
	)
	.await?
	.is_none()
	{
		return Err(Error::NotFound("tenant not found".into()));
	}
	Ok(())
}

async fn read(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<Stored> {
	// orm-query-exception: `Stored` decodes the columns, defaults included, itself
	let query = Query::select()
		.columns(
			[
				"lease_recovery_limit",
				"archived_thread_retention_days",
				"journal_archive",
				"journal_archive_days",
				"topology_max_rounds",
				"task_pod",
				"disabled_preinstalled_tools",
				"revision",
				"updated_at",
				"updated_by",
			]
			.map(Alias::new),
		)
		.from(Alias::new(TABLE))
		.and_where(Expr::col("tenant").eq(tenant))
		.to_string(PostgresQueryBuilder);
	Ok(match native::query(&query).fetch_optional(tx).await? {
		Some(row) => Stored {
			journal_archive: row
				.try_get::<Option<aidash_domain::context::lifecycle::ArchiveMode>>(
					"journal_archive",
				)?
				.unwrap_or_default(),
			journal_archive_days: row
				.try_get::<Option<i32>>("journal_archive_days")?
				.unwrap_or(365)
				.clamp(1, 365) as u32,
			task_pod: decode_task_pod(row.try_get("task_pod")?)?,
			archived_thread_retention_days: row.try_get::<i32>("archived_thread_retention_days")?
				as u32,
			topology_max_rounds: u32::try_from(row.try_get::<i32>("topology_max_rounds")?)
				.unwrap_or(aidash_domain::topology::DEFAULT_MAX_ROUNDS as u32),
			disabled_preinstalled_tools: row
				.try_get::<Option<serde_json::Value>>("disabled_preinstalled_tools")?
				.map(serde_json::from_value)
				.transpose()?
				.unwrap_or_default(),
			lease_recovery_limit: u32::try_from(row.try_get::<i32>("lease_recovery_limit")?)
				.unwrap_or(LEASE_RECOVERY_LIMIT),
			revision: row.try_get("revision")?,
			updated_at: Some(row.try_get("updated_at")?),
			updated_by: Some(row.try_get("updated_by")?),
		},
		None => Stored::default(),
	})
}

pub(crate) async fn get(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<Stored> {
	lock_tenant(tx, tenant, LockMode::KeyShare).await?;
	read(tx, tenant).await
}

/// Read current switches in the caller's Tenant and transaction, including
/// for historical Built-in declarations that share a Memory switch.
pub(crate) async fn tool_disabled(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	entry: &aidash_domain::registry::Entry,
) -> Result<bool> {
	if !aidash_application::registry::system::switchable(entry) {
		return Ok(false);
	}
	let disabled = disabled_preinstalled_tools(tx, tenant).await?;
	Ok(aidash_domain::tool::preinstalled::disabled(
		&entry.id, &disabled,
	))
}

/// The Tenant rounds ceiling for bounded and unbounded Back Passes.
/// A Tenant that never stored settings reads the default.
pub(crate) async fn topology_max_rounds(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<u32> {
	Ok(read(tx, tenant).await?.topology_max_rounds)
}

/// Disabled preinstalled tool IDs read from the transaction snapshot without
/// locking `Tenants` (160), so catalog reads after `AuthorizationCredentials`
/// (520), `AuthorizationCatalog` (920), or `Registry` (1300) stay ordered.
pub(crate) async fn disabled_preinstalled_tools(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Vec<String>> {
	Ok(read(tx, tenant).await?.disabled_preinstalled_tools)
}

fn decode_task_pod(value: Option<serde_json::Value>) -> Result<PodCapacityOverride> {
	Ok(value
		.map(serde_json::from_value)
		.transpose()?
		.unwrap_or_default())
}

/// Called in the placement transaction so new reservations see committed settings.
pub(crate) async fn task_pod_capacity(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	policy: &PodCapacityPolicy,
) -> Result<EffectivePodCapacity> {
	let query = Query::select()
		.column(Alias::new("task_pod"))
		.from(Alias::new(TABLE))
		.and_where(Expr::col("tenant").eq(tenant))
		.to_string(PostgresQueryBuilder);
	let value: Option<Option<serde_json::Value>> =
		native::query_scalar(&query).scalar_optional(tx).await?;
	let input = decode_task_pod(value.flatten())?;
	policy.check_override(tenant, &input)?;
	Ok(policy.describe(&input))
}

pub(crate) async fn validate_task_pods(
	tx: &mut dyn TransactionExecutor,
	policy: &PodCapacityPolicy,
) -> Result<()> {
	let query = Query::select()
		.columns(["tenant", "task_pod"].map(Alias::new))
		.from(Alias::new(TABLE))
		.and_where(Expr::col("task_pod").is_not_null())
		.to_string(PostgresQueryBuilder);
	let mut invalid = Vec::new();
	for row in native::query(&query).fetch_all(tx).await? {
		let tenant: String = row.try_get("tenant")?;
		let settings = decode_task_pod(row.try_get("task_pod")?)?;
		if let Err(error) = policy.check_override(&tenant, &settings) {
			invalid.push(error.to_string());
		}
	}
	if !invalid.is_empty() {
		return Err(Error::Invalid(invalid.join("\n")));
	}
	Ok(())
}

/// Replaces the settings when `expected` is still the current revision.
pub(crate) async fn set(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	update: crate::apps::identity::serializers::execution_settings::TenantExecutionSettingsUpdate,
	policy: &PodCapacityPolicy,
	by: &str,
) -> Result<i64> {
	let lease_recovery_limit = update.lease_recovery_limit;
	if !LEASE_RECOVERY_LIMITS.contains(&lease_recovery_limit) {
		return Err(Error::Invalid(format!(
			"lease_recovery_limit must be from {} to {}",
			LEASE_RECOVERY_LIMITS.start(),
			LEASE_RECOVERY_LIMITS.end()
		)));
	}
	lock_tenant(tx, tenant, LockMode::Update).await?;
	let stored = read(tx, tenant).await?;
	let current = stored.revision;
	let archive = update.journal_archive.unwrap_or(stored.journal_archive);
	let days = update
		.journal_archive_days
		.unwrap_or(stored.journal_archive_days);
	if !(1..=365).contains(&days) {
		return Err(Error::Invalid(
			"journal_archive_days must be from 1 to 365".into(),
		));
	}
	let retention_days = update
		.archived_thread_retention_days
		.unwrap_or(stored.archived_thread_retention_days);
	let task_pod = match update.task_pod {
		Some(update) => update.apply(stored.task_pod),
		None => stored.task_pod,
	};
	policy.check_override(tenant, &task_pod)?;
	if !(1..=365).contains(&retention_days) {
		return Err(Error::Invalid(
			"archived_thread_retention_days must be from 1 to 365".into(),
		));
	}
	let max_rounds = update
		.topology_max_rounds
		.unwrap_or(stored.topology_max_rounds);
	if !(1..=aidash_domain::topology::MAX_ROUNDS_LIMIT as u32).contains(&max_rounds) {
		return Err(Error::Invalid(format!(
			"topology_max_rounds must be from 1 to {}",
			aidash_domain::topology::MAX_ROUNDS_LIMIT
		)));
	}
	if current != update.expected_revision || current == i64::MAX {
		return Err(Error::Conflict(
			"execution settings revision changed".into(),
		));
	}
	let revision = current + 1;
	let disabled = update
		.disabled_preinstalled_tools
		.unwrap_or(stored.disabled_preinstalled_tools);
	native::query(
		&Query::insert()
			.into_table(Alias::new(TABLE))
			.columns(
				[
					"tenant",
					"lease_recovery_limit",
					"archived_thread_retention_days",
					"journal_archive",
					"journal_archive_days",
					"topology_max_rounds",
					"task_pod",
					"disabled_preinstalled_tools",
					"revision",
					"updated_at",
					"updated_by",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(tenant),
				Expr::value(lease_recovery_limit as i32),
				Expr::value(retention_days as i32),
				Expr::value(
					serde_json::to_value(archive)?
						.as_str()
						.expect("unit variant"),
				),
				Expr::value(days as i32),
				Expr::value(max_rounds as i32),
				Expr::value(serde_json::to_value(task_pod)?),
				Expr::value(serde_json::to_value(disabled)?),
				Expr::value(revision),
				Expr::value(Utc::now()),
				Expr::value(by),
			])
			.on_conflict(
				OnConflict::column(Alias::new("tenant"))
					.update_columns(
						[
							"lease_recovery_limit",
							"archived_thread_retention_days",
							"journal_archive",
							"journal_archive_days",
							"topology_max_rounds",
							"task_pod",
							"disabled_preinstalled_tools",
							"revision",
							"updated_at",
							"updated_by",
						]
						.map(Alias::new),
					)
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(revision)
}
