//! Tenant-controlled reach of built-in cross-Run memory.
mod requester;
use crate::database::lock_order::{self, GatewayLock, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native};
use aidash_domain::memory::{Bank, SharingScope};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
pub(crate) use requester::may_read;
use uuid::Uuid;

pub(crate) async fn get(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<(SharingScope, i64)> {
	if !lock_order::gateway_found(tx, GatewayLock::Tenant(tenant.to_owned())).await? {
		return Err(Error::NotFound("tenant".into()));
	}
	let mut settings = scope_query(tenant);
	if !lock_order::gateway_found(tx, GatewayLock::Sharing(tenant.to_owned())).await? {
		settings.and_where(Expr::value(false));
	}
	scope_of(
		native::query(&settings.to_string(PostgresQueryBuilder))
			.fetch_optional(tx)
			.await?,
	)
}

pub(crate) async fn for_lease(
	lease: &mut super::access::Lease<'_>,
	tenant: &str,
) -> Result<(SharingScope, i64)> {
	lock_tenant(lease.tx(), tenant).await?;
	let direct = crate::database::gateway_locks::deployment(lease.tx());
	lock_scope(lease.tx(), tenant, direct).await
}

/// Keep the Tenant (rank 160) while its scope is read. A bank's row names it,
/// so later locks may be held already.
async fn lock_tenant(tx: &mut native::Transaction, tenant: &str) -> Result<()> {
	if !crate::database::gateway_locks::deployment(tx) {
		return if lock_order::gateway_found_late(
			tx.as_mut(),
			GatewayLock::Tenant(tenant.to_owned()),
		)
		.await?
		{
			Ok(())
		} else {
			Err(Error::NotFound("tenant".into()))
		};
	}
	let mut query = Query::select();
	query
		.column(Alias::new("name"))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant));
	let keys = vec![LockKey::Text(tenant.to_owned())];
	let behavior = lock_order::late(tx, LockResource::Tenants, &keys);
	lock_order::query_one(
		tx.as_mut(),
		LockResource::Tenants,
		keys,
		LockMode::KeyShare,
		behavior,
		query,
	)
	.await?;
	Ok(())
}

/// Lock and read `memory_tenant_scope` (rank 2640) assuming the caller has
/// already locked `tenants` (rank 160).
pub(crate) async fn lock_scope(
	tx: &mut native::Transaction,
	tenant: &str,
	direct: bool,
) -> Result<(SharingScope, i64)> {
	let mut settings = scope_query(tenant);
	let row = if direct {
		let keys = vec![LockKey::Text(tenant.to_owned())];
		let behavior = lock_order::late(tx, LockResource::MemoryTenantScope, &keys);
		lock_order::query_optional(
			tx.as_mut(),
			LockResource::MemoryTenantScope,
			keys,
			LockMode::Share,
			behavior,
			settings,
			None,
		)
		.await?
	} else {
		if !lock_order::gateway_found_late(tx.as_mut(), GatewayLock::Sharing(tenant.to_owned()))
			.await?
		{
			settings.and_where(Expr::value(false));
		}
		native::query(&settings.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **tx)
			.await?
	};
	scope_of(row)
}

fn scope_query(tenant: &str) -> reinhardt::query::SelectStatement {
	let mut settings = Query::select();
	settings
		.columns(["scope", "revision"].map(Alias::new))
		.from(Alias::new("memory_tenant_scope"))
		.and_where(Expr::col("tenant").eq(tenant));
	settings
}
fn scope_of(row: Option<native::Row>) -> Result<(SharingScope, i64)> {
	match row {
		Some(row) => Ok((
			from_stored(&row.try_get::<String>("scope")?)?,
			row.try_get("revision")?,
		)),
		None => Ok((SharingScope::default(), 0)),
	}
}

/// The stored name of a scope. `memory_scope_valid` keeps the Thread scope's
/// pre-#1008 name `workspace` (ADR 0140), so the row never changes meaning.
fn stored(scope: SharingScope) -> &'static str {
	match scope {
		SharingScope::Thread => "workspace",
		SharingScope::TenantAgent => "tenant_agent",
	}
}

fn from_stored(value: &str) -> Result<SharingScope> {
	match value {
		"workspace" => Ok(SharingScope::Thread),
		"tenant_agent" => Ok(SharingScope::TenantAgent),
		_ => Err(Error::Invalid("invalid memory scope".into())),
	}
}

pub(crate) async fn set(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	scope: SharingScope,
	expected: i64,
) -> Result<i64> {
	let mut tenant_lock = Query::select();
	tenant_lock
		.column(Alias::new("name"))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant));
	lock_order::query_one(
		tx,
		LockResource::Tenants,
		vec![LockKey::Text(tenant.to_owned())],
		LockMode::Update,
		None,
		tenant_lock,
	)
	.await?;
	let (_, current) = get(tx, tenant).await?;
	if current != expected || current < 0 || current == i64::MAX {
		return Err(Error::Conflict("memory scope revision changed".into()));
	}
	let revision = current + 1;
	let value = stored(scope);
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_tenant_scope"))
			.columns(["tenant", "scope", "revision", "updated_at"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(tenant))
					.expr(Expr::value(value))
					.expr(Expr::value(revision))
					.expr(Expr::value(chrono::Utc::now()))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("tenant"))
					.update_columns(["scope", "revision", "updated_at"].map(Alias::new))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(revision)
}

/// A published bank can be discovered within the Node where its Thread lives.
pub(crate) fn node_published(bank: &Bank, home: &str, tenant: &str) -> bool {
	bank.home == home && bank.tenant == tenant && bank.participant.is_none()
}

/// Published banks from a different Node still require the Run's current
/// Tenant and NODE_USE authority. Thread and source ACLs are checked separately.
pub(crate) async fn can_read_published_node(
	lease: &mut super::access::Lease<'_>,
	bank: &Bank,
	from_home: &str,
	tenant: &str,
) -> Result<bool> {
	if bank.tenant != tenant || bank.participant.is_some() {
		return Ok(false);
	}
	if bank.home == from_home {
		return Ok(true);
	}
	let target = aidash_domain::nodes::NodeAddress::parse(&bank.home)?;
	let Some(access) = lease.access() else {
		return Ok(false);
	};
	if access.identity.tenant != tenant || target.deployment.as_str() != access.node_id {
		return Ok(false);
	}
	let resource = match access.node_resource(&target.node).await {
		Ok(resource) => resource,
		Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
			return Ok(false);
		}
		Err(error) => return Err(error),
	};
	access
		.decide(
			&resource,
			aidash_domain::identity::tenant_administration::NODE_USE,
		)
		.await
}

/// The Duty that owns the requesting Run's Task, if any. A Duty's facts cross
/// every Thread of that Duty even where the Tenant keeps memory per Thread.
pub(crate) async fn run_duty(
	lease: &mut super::access::Lease<'_>,
	run: &aidash_domain::RunMetadata,
	tenant: &str,
) -> Result<Option<Uuid>> {
	task_duty(lease, run.task_id, run.thread_id, tenant).await
}

async fn task_duty(
	lease: &mut super::access::Lease<'_>,
	task: Uuid,
	thread: Uuid,
	tenant: &str,
) -> Result<Option<Uuid>> {
	let card_duty = crate::apps::workspaces::repositories::duties::own_duty(
		Expr::col(("tasks", "thread_id")).into(),
		Expr::col(("tasks", "tenant")).into(),
	);
	Ok(native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::coalesce(vec![
				Expr::col(("tasks", "duty_id")).into(),
				card_duty,
			]))
			.from("tasks")
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
			.and_where(Expr::col(("tasks", "thread_id")).eq(Expr::value(thread)))
			.and_where(Expr::col(("tasks", "tenant")).eq(tenant))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?
	.flatten())
}

pub(crate) fn duty_threads(tenant: &str, duty: Uuid) -> reinhardt::query::SelectStatement {
	let cards = Query::select()
		.distinct()
		.column("thread_id")
		.from("tasks")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.to_owned();
	Query::select()
		.column("id")
		.from("threads")
		.and_where(Expr::col("tenant").eq(tenant))
		.cond_where(
			reinhardt::query::Condition::any()
				.add(Expr::col("id").in_subquery(cards.clone()))
				.add(Expr::col("card_thread_id").in_subquery(cards)),
		)
		.to_owned()
}

#[cfg(test)]
mod tests {
	use super::super::access::Lease;
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::apps::knowledge::repositories::fixture::{bounds, setup};
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_domain::memory::*;
	use rstest::rstest;
	use uuid::Uuid;

	#[rstest]
	#[tokio::test]
	async fn cross_node_publication_requires_current_node_use_and_never_includes_private_banks(
		#[future] database: DatabaseFixture,
		bounds: Bounds,
	) {
		use crate::apps::identity::repositories::{nodes, tenants::Creator};
		use crate::apps::knowledge::repositories::fixture::administrator;
		use crate::authorization::Authorization;

		let database = database.await;
		let (store, _, thread) = setup(&database, bounds).await;
		let actor = administrator(&store).await;
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let node = nodes::create(
			&mut *tx,
			"acme",
			"Published Memory",
			false,
			Creator::HostAccess,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let origin = store
			.deployment
			.node(aidash_domain::nodes::NodeName::derived("acme"));
		let target = store.deployment.node(node.name);
		let bank = Bank {
			home: target.to_string(),
			tenant: "acme".into(),
			thread,
			participant: None,
		};

		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |lease| {
				assert!(
					can_read_published_node(lease, &bank, &origin.to_string(), "acme")
						.await
						.unwrap()
				);
				let private = Bank {
					participant: Some(Uuid::now_v7()),
					..bank.clone()
				};
				assert!(
					!can_read_published_node(lease, &private, &origin.to_string(), "acme")
						.await
						.unwrap()
				);
				assert!(
					!can_read_published_node(lease, &bank, &origin.to_string(), "other")
						.await
						.unwrap()
				);
				Ok(())
			})
			.await
			.unwrap();
		}))
		.await;

		let policy = serde_json::json!({
			"tenant": "acme",
			"subjects": {"alice": {"kind": "user"}},
			"policies": [
				{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
				{"id":"revoke-target","effect":"deny","subjects":{"any":true},"actions":["node.use"],
				 "resources":{"kinds":["node"],"ids":[target.node]}}
			],
		});
		Authorization {
			pool: store.pool.clone(),
		}
		.replace(
			"acme",
			1,
			serde_json::from_value(policy).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |lease| {
				assert!(
					!can_read_published_node(lease, &bank, &origin.to_string(), "acme")
						.await
						.unwrap()
				);
				Ok(())
			})
			.await
			.unwrap();
		}))
		.await;
	}
}
