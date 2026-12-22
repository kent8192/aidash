//! Purging deleted Tenants (ADR 0061). A resumable job on the hourly retention
//! loop: it purges the Tenants whose grace period has ended, and deletes the
//! audit history that outlived an earlier purge.
//!
//! A purge runs its steps in order and records the step it reached, so a
//! failed step is retried from itself at the next sweep. Every step is
//! idempotent. Provider Credentials go first, because their Key Material lives
//! outside the database where nothing but the rows names it, and capability
//! object files go before the `core_objects` rows that name them.
//!
//! # Intentional Exclusion from `LeasedSettlement` (ADR 0233 §4)
//!
//! Do NOT mechanically migrate Tenant Purge onto `database::leased_settlement`
//! or move erasure outside its database transaction. Each step intentionally
//! holds the `tenant_deletions` row lock (`tenant_purge::hold`) for the full
//! irreversible erasure transaction so a concurrent Restore cannot land
//! between the check and deletion and cause data loss. Changing this boundary
//! requires a dedicated, independently verified durable Restore-exclusion
//! protocol. Enforced statically by `scripts/static_checks.py`
//! (`purge-settlement-exclusion`).
use crate::Result;
use crate::apps::identity::models::{TenantDeletion, database_time};
use crate::apps::identity::repositories::tenant_purge;
use crate::database::{classification, native, purge};
use crate::store::Store;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::identity::tenancy::deletion::PurgeStep;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

/// The actor recorded for what a purge does.
const ACTOR: &str = "tenant-purge";
/// Capability objects erased per transaction.
const OBJECT_BATCH: u64 = 100;

fn scope() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::TenantPurge)
}

/// Purges every Tenant whose grace period has ended, then deletes the audit
/// history whose period has ended. A Tenant whose purge fails is logged and
/// left for the next sweep, so one Tenant never holds up the others.
pub async fn sweep(store: &Store, audit_retention_days: u32) -> Result<()> {
	for deletion in claim(store).await? {
		let tenant = deletion.tenant.clone();
		if let Err(error) = purge_tenant(store, deletion).await {
			tracing::warn!(%tenant, %error, "a Tenant purge failed and will resume at its failed step");
		}
	}
	erase_audit(store, audit_retention_days).await
}

/// Leases the deletions that are due to this caller. Whoever holds the lease
/// purges; the others skip the Tenant until the lease runs out.
pub async fn claim(store: &Store) -> Result<Vec<TenantDeletion>> {
	store
		.pool
		.atomic(&scope(), async |tx| tenant_purge::claim(tx).await)
		.await
}

/// Runs the remaining steps of one claimed purge. A failure is recorded on the
/// deletion, with the step, before it is returned.
pub async fn purge_tenant(store: &Store, deletion: TenantDeletion) -> Result<()> {
	let mut step = match deletion.purge_step.as_deref() {
		Some(step) => PurgeStep::parse(step)?,
		None => PurgeStep::FIRST,
	};
	loop {
		if let Err(error) = run(store, &deletion, step).await {
			let message = error.to_string();
			store
				.pool
				.atomic(&scope(), async |tx| {
					tenant_purge::fail(tx, &deletion, step, &message).await
				})
				.await?;
			return Err(error);
		}
		let Some(next) = step.next() else {
			return Ok(());
		};
		store
			.pool
			.atomic(&scope(), async |tx| {
				tenant_purge::advance(tx, &deletion, next).await
			})
			.await?;
		step = next;
	}
}

/// Runs one step. Every step works while a transaction holds the deletion row
/// (see [`tenant_purge::hold`]), so a restore can neither land between the
/// check and the step nor interleave with it, and a restored, purged or taken
/// over Tenant makes the step refuse before it deletes anything.
///
/// Intentionally excluded from `LeasedSettlement` per ADR 0233 §4: do not move
/// erasure outside the transaction holding `tenant_purge::hold` until a
/// dedicated durable Restore-exclusion protocol is designed and verified.
async fn run(store: &Store, deletion: &TenantDeletion, step: PurgeStep) -> Result<()> {
	match step {
		PurgeStep::ProviderCredentials | PurgeStep::CapabilityObjects => {
			// The deletion lease excludes restore through every external erase.
			// Use the restoration pool so retirement and object batches can
			// still borrow Control and Work while the deletion row is locked.
			let mut lease = store.restoration_pool.begin(&scope()).await?;
			tenant_purge::hold(&mut *lease, deletion).await?;
			if step == PurgeStep::ProviderCredentials {
				provider_credentials(store, &deletion.tenant).await?;
			} else {
				capability_objects(store, &deletion.tenant).await?;
			}
			lease.commit().await
		}
		PurgeStep::Rows => rows(store, deletion).await,
		PurgeStep::Finish => {
			store
				.pool
				.atomic(&scope(), async |tx| {
					tenant_purge::hold(tx, deletion).await?;
					tenant_purge::finish(tx, deletion).await
				})
				.await
		}
	}
}

/// Ends the Tenant's Plan Connections, if deletion could not, and revokes and
/// deletes its Provider Credentials with their stored Key Material.
async fn provider_credentials(store: &Store, tenant: &str) -> Result<()> {
	if let Some(service) = &store.oauth_connections {
		service.retire_tenant(tenant).await?;
	}
	super::oauth_clients::service(store)
		.retire_tenant(tenant)
		.await?;
	if let Some(service) = &store.plan_connections {
		service.retire_tenant(tenant, ACTOR).await?;
	}
	if let Some(service) = &store.provider_credentials {
		service.purge_tenant(tenant, ACTOR).await?;
	}
	if let Some(service) = &store.tenant_secrets {
		service.purge_tenant(tenant).await?;
	}
	if let Some(service) = &store.site_signins {
		service.delete_tenant(tenant).await?;
	}
	Ok(())
}

/// Erases the Tenant's capability object files and the `core_objects` rows
/// that name them.
async fn capability_objects(store: &Store, tenant: &str) -> Result<()> {
	// Wait for pre-deletion upload transactions before deleting their blobs.
	store
		.capabilities
		.purge_tenant_intents(&store.pool, tenant)
		.await?;
	// The Tenant is already inaccessible and its deletion row is locked. Drop
	// revision and receipt references before erasing its logical objects.
	{
		let mut tx = store.pool.begin(&scope()).await?;
		let (sql, values) = Query::delete()
			.from_table(Alias::new("core_blob_references"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.build(PostgresQueryBuilder);
		// Unbounded until #744 splits it into batches.
		crate::database::limits::execute_unlimited(&mut *tx, &sql, convert_values(values)).await?;
		tx.commit().await?;
	}
	loop {
		let mut tx = store.pool.begin(&scope()).await?;
		let ids: Vec<Uuid> = {
			let tx = &mut tx;
			native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("core_objects"))
					.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
					.limit(OBJECT_BATCH)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **tx)
			.await?
		};
		if ids.is_empty() {
			let digests: Vec<String> = native::query_scalar(
				&Query::select()
					.column(Alias::new("digest"))
					.from(Alias::new("core_blobs"))
					.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
					.limit(OBJECT_BATCH)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut *tx)
			.await?;
			if digests.is_empty() {
				tx.commit().await?;
				store
					.capabilities
					.purge_tenant_intents(&store.pool, tenant)
					.await?;
				store
					.capabilities
					.blob_store()
					.await?
					.delete_tenant(tenant)
					.await?;
				return Ok(());
			}
			let mut digests = digests;
			digests.sort();
			digests.dedup();
			for digest in digests {
				let lock = format!("core-blob:{tenant}:{digest}");
				crate::database::lock_order::advisory_xact(
					tx.as_mut(),
					crate::database::lock_order::LockResource::AdvisoryBlob,
					crate::database::lock_order::LockKey::Text(lock.clone()),
					vec![reinhardt::query::SimpleExpr::FunctionCall(
						reinhardt::query::IntoIden::into_iden("hashtextextended"),
						vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
					)],
				)
				.await?;
				let parsed = digest
					.parse()
					.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
				store
					.capabilities
					.blob_store()
					.await?
					.delete(tenant, parsed)
					.await?;
				native::query(
					&Query::delete()
						.from_table(Alias::new("core_blobs"))
						.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
						.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?;
			}
			tx.commit().await?;
			continue;
		}
		for id in ids {
			store
				.capabilities
				.erase_committed(&mut tx, tenant, id, true)
				.await?;
		}
		tx.commit().await?;
	}
}

/// Deletes the Tenant's rows of every purged table, children before parents.
async fn rows(store: &Store, deletion: &TenantDeletion) -> Result<()> {
	let tables = store
		.pool
		.atomic(&scope(), async |tx| {
			let references = purge::references(tx).await?;
			purge::deletion_order(
				classification::purged(),
				&references,
				classification::UNLINKED,
			)
		})
		.await?;
	store
		.pool
		.atomic(&scope(), async |tx| {
			tenant_purge::hold(tx, deletion).await?;
			purge::unlink(tx, classification::UNLINKED, &deletion.tenant).await
		})
		.await?;
	for table in tables {
		store
			.pool
			.atomic(&scope(), async |tx| {
				tenant_purge::hold(tx, deletion).await?;
				purge::delete_tenant_rows(tx, table, &deletion.tenant).await?;
				tenant_purge::renew(tx, deletion).await
			})
			.await?;
	}
	Ok(())
}

/// Deletes the audit history of Tenants purged more than `retention_days` ago.
pub async fn erase_audit(store: &Store, retention_days: u32) -> Result<()> {
	let due = store
		.pool
		.atomic(&scope(), async |tx| {
			let now = database_time(tx).await?;
			tenant_purge::audit_due(tx, now, retention_days).await
		})
		.await?;
	for deletion in due {
		store
			.pool
			.atomic(&scope(), async |tx| {
				let references = purge::references(tx).await?;
				for table in
					purge::deletion_order(classification::audit_history(), &references, &[])?
				{
					purge::delete_tenant_rows(tx, table, &deletion.tenant).await?;
				}
				tenant_purge::audit_erased(tx, deletion.id).await
			})
			.await?;
	}
	Ok(())
}
