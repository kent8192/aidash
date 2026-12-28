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
//! Tenant Purge is not on `database::leased_settlement`, and it must not be
//! moved there mechanically: a concurrent Restore must never land between the
//! check and an irreversible deletion. A step that only writes rows holds the
//! `tenant_deletions` row lock (`tenant_purge::hold`) in the transaction that
//! erases them. A step with external calls cannot hold a transaction across
//! them (ADR 0234), so it excludes Restore durably instead: `own` renews the
//! purge's lease on that row before each call, and Restore is refused while the
//! lease runs. `scripts/static_checks.py` (`purge-settlement-exclusion`) keeps
//! the settlement helpers out of this file.
use crate::Result;
use crate::apps::execution::repositories::blob_fencing::{self, deletion as fence};
use crate::apps::identity::models::{TenantDeletion, database_time};
use crate::apps::identity::repositories::tenant_purge;
use crate::database::{classification, native, purge};
use crate::store::Store;
use aidash_application::{
	OutsideTx,
	ports::blob_store::StorageGeneration,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::identity::tenancy::deletion::{Progress, PurgeStep};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::time::Duration;
use uuid::Uuid;

/// The actor recorded for what a purge does.
const ACTOR: &str = "tenant-purge";
/// Capability objects erased per transaction.
const OBJECT_BATCH: u64 = 100;
/// Blobs released per transaction. Their bytes are deleted before the next one
/// renews the lease, so with [`fence::PHASE_TWO_TIMEOUT`] a batch ends well
/// inside [`tenant_purge::LEASE`].
const BLOB_BATCH: u64 = 4;
/// The longest it may take to delete everything else the Tenant stores, also
/// inside [`tenant_purge::LEASE`]. What it deleted before then stays deleted.
const TENANT_TIMEOUT: Duration = Duration::from_secs(600);

fn scope() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::TenantPurge)
}

/// Purges every Tenant whose grace period has ended, then deletes the audit
/// history whose period has ended. A Tenant whose purge fails is logged and
/// left for the next sweep, so one Tenant never holds up the others.
pub async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	audit_retention_days: u32,
) -> Result<()> {
	for deletion in claim(outside, store).await? {
		let tenant = deletion.tenant.clone();
		if let Err(error) = purge_tenant(outside, store, deletion).await {
			tracing::warn!(%tenant, %error, "a Tenant purge failed and will resume at its failed step");
		}
	}
	erase_audit(outside, store, audit_retention_days).await
}

/// Leases the deletions that are due to this caller. Whoever holds the lease
/// purges; the others skip the Tenant until the lease runs out.
pub async fn claim(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<Vec<TenantDeletion>> {
	store
		.pool
		.atomic_with(outside, &scope(), async |tx| tenant_purge::claim(tx).await)
		.await
}

/// Runs the remaining steps of one claimed purge. A failure is recorded on the
/// deletion, with the step, before it is returned.
pub async fn purge_tenant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	deletion: TenantDeletion,
) -> Result<()> {
	let mut step = match deletion.purge_step.as_deref() {
		Some(step) => PurgeStep::parse(step)?,
		None => PurgeStep::FIRST,
	};
	loop {
		let result = run(outside, store, &deletion, step).await;
		let next = match step.after(result) {
			Progress::Retry(step, error) => {
				let message = error.to_string();
				store
					.pool
					.atomic_with(outside, &scope(), async |tx| {
						tenant_purge::fail(tx, &deletion, step, &message).await
					})
					.await?;
				return Err(error);
			}
			Progress::Advance(next) => next,
			Progress::Purged => return Ok(()),
		};
		store
			.pool
			.atomic_with(outside, &scope(), async |tx| {
				tenant_purge::advance(tx, &deletion, next).await
			})
			.await?;
		step = next;
	}
}

/// Runs one step. A step that only writes rows holds the deletion row in the
/// transaction that writes (see [`tenant_purge::hold`]). A step that also calls
/// the Secret Store, a provider or the Blob Store holds no transaction across
/// those calls: [`own`] checks and renews the purge's lease before each of them,
/// and a restore is refused while that lease runs. A restored, purged or taken
/// over Tenant therefore makes every step refuse before it deletes anything.
async fn run(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	deletion: &TenantDeletion,
	step: PurgeStep,
) -> Result<()> {
	match step {
		PurgeStep::ProviderCredentials => provider_credentials(outside, store, deletion).await,
		PurgeStep::CapabilityObjects => capability_objects(outside, store, deletion).await,
		PurgeStep::Rows => rows(outside, store, deletion).await,
		PurgeStep::Finish => {
			store
				.pool
				.atomic_with(outside, &scope(), async |tx| {
					tenant_purge::hold(tx, deletion).await?;
					tenant_purge::finish(tx, deletion).await
				})
				.await
		}
	}
}

/// Checks in a transaction of its own that this purge still owns the Tenant,
/// and renews its lease for the external work that follows.
async fn own(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	deletion: &TenantDeletion,
) -> Result<()> {
	store
		.pool
		.atomic_with(outside, &scope(), async |tx| {
			tenant_purge::hold(tx, deletion).await?;
			tenant_purge::renew(tx, deletion).await
		})
		.await
}

/// Ends the Tenant's Plan Connections, if deletion could not, and revokes and
/// deletes its Provider Credentials with their stored Key Material.
async fn provider_credentials(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	deletion: &TenantDeletion,
) -> Result<()> {
	let tenant = deletion.tenant.as_str();
	own(outside, store, deletion).await?;
	if let Some(service) = &store.oauth_connections {
		service.retire_tenant(outside, tenant).await?;
	}
	own(outside, store, deletion).await?;
	{
		let store = store.clone();
		let tenant = tenant.to_owned();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				super::oauth_clients::service(&store)
					.retire_tenant(outside, &tenant)
					.await
					.map_err(crate::Error::from)
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value?;
	}
	own(outside, store, deletion).await?;
	if let Some(service) = &store.plan_connections {
		service.retire_tenant(outside, tenant, ACTOR).await?;
	}
	own(outside, store, deletion).await?;
	if let Some(service) = &store.provider_credentials {
		service.purge_tenant(outside, tenant, ACTOR).await?;
	}
	own(outside, store, deletion).await?;
	if let Some(service) = &store.tenant_secrets {
		service.purge_tenant(outside, tenant).await?;
	}
	own(outside, store, deletion).await?;
	if let Some(service) = &store.site_signins {
		service.delete_tenant(outside, tenant).await?;
	}
	Ok(())
}

/// What one transaction of [`capability_objects`] released.
enum Released {
	/// Neither an object nor a blob of the Tenant is recorded any more.
	Nothing,
	/// Object rows, which hold no bytes themselves.
	Objects,
	/// Blobs whose rows are gone and whose bytes are still stored, each behind
	/// its deleting marker (ADR 0255).
	Blobs(Vec<fence::Marked>),
}

/// Erases the Tenant's capability object files and the `core_objects` rows
/// that name them.
async fn capability_objects(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	deletion: &TenantDeletion,
) -> Result<()> {
	own(outside, store, deletion).await?;
	// Wait for pre-deletion upload transactions before deleting their blobs.
	store
		.capabilities
		.purge_tenant_intents(outside, &store.pool, &deletion.tenant)
		.await?;
	{
		let store = store.clone();
		let deletion = deletion.clone();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move { release_objects(&store, outside, &deletion).await })
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value?;
	}
	own(outside, store, deletion).await?;
	store
		.capabilities
		.purge_tenant_intents(outside, &store.pool, &deletion.tenant)
		.await
}

/// Releases rows in short transactions and deletes their bytes between them.
/// Removing a blob's row under its lock ends every reference to it, so nothing
/// needs the bytes once that transaction has committed. The deleting marker it
/// commits names the one generation to delete. A purge that stops before the
/// bytes are gone runs this step again and starts with the markers it left,
/// and the last call removes whatever the Tenant still stores.
async fn release_objects(
	store: &Store,
	outside: &mut OutsideTx,
	deletion: &TenantDeletion,
) -> Result<()> {
	let tenant = deletion.tenant.as_str();
	// The Tenant is already inaccessible. Drop revision and receipt references
	// before erasing its logical objects, and the Script tools' bundles, which
	// name their blobs by foreign key.
	store
		.pool
		.scoped_with(outside, &scope(), async |tx| {
			tenant_purge::hold(&mut **tx, deletion).await?;
			// Unbounded until #744 splits them into batches.
			let (sql, values) = Query::delete()
				.from_table(Alias::new("core_blob_references"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.build(PostgresQueryBuilder);
			crate::database::limits::execute_unlimited(&mut **tx, &sql, convert_values(values))
				.await?;
			// orm-query-exception: a purge runs without the statement time limit
			let (sql, values) = Query::delete()
				.from_table(Alias::new("script_tool_dependencies"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.build(PostgresQueryBuilder);
			crate::database::limits::execute_unlimited(&mut **tx, &sql, convert_values(values))
				.await?;
			Ok(())
		})
		.await?;
	let blobs = store.capabilities.blob_store().await?;
	loop {
		let released = store
			.pool
			.scoped_with(outside, &scope(), async |tx| {
				release_batch(store, tx, deletion).await
			})
			.await?;
		match released {
			Released::Objects => {}
			Released::Blobs(marked) => {
				for marked in marked {
					fence::finish(&store.pool, blobs.as_ref(), outside, &marked).await?;
				}
			}
			Released::Nothing => {
				return erase_rest(outside, blobs.delete_tenant(tenant)).await;
			}
		}
	}
}

/// Deletes whatever the Tenant still stores, with no transaction open and
/// within [`TENANT_TIMEOUT`].
async fn erase_rest(
	outside: &mut OutsideTx,
	delete: impl Future<Output = aidash_application::Result<()>>,
) -> Result<()> {
	outside
		.deadline(TENANT_TIMEOUT)
		.run(crate::database::provider_io::dispatch(
			outside,
			async move || delete.await,
		))
		.await
		.map_err(|_| crate::Error::Conflict("deleting a Tenant's stored files timed out".into()))?
		.map_err(Into::into)
}

/// Releases up to [`OBJECT_BATCH`] objects, or blobs once no object is left,
/// while this purge owns the Tenant.
async fn release_batch(
	store: &Store,
	tx: &mut native::Transaction,
	deletion: &TenantDeletion,
) -> Result<Released> {
	let tenant = deletion.tenant.as_str();
	tenant_purge::hold(&mut **tx, deletion).await?;
	tenant_purge::renew(&mut **tx, deletion).await?;
	let ids: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("core_objects"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.limit(OBJECT_BATCH)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	if !ids.is_empty() {
		for id in ids {
			store
				.capabilities
				.erase_committed(tx, tenant, id, true)
				.await?;
		}
		return Ok(Released::Objects);
	}
	// Markers of an attempt that stopped, or of another collector. Deleting the
	// same generation twice changes nothing, and only one of them clears it.
	let pending = fence::pending(tx, tenant, BLOB_BATCH).await?;
	if !pending.is_empty() {
		return Ok(Released::Blobs(pending));
	}
	let blobs: Vec<(String, i64, i64)> = native::query_as(
		&Query::select()
			.columns(["digest", "size", "storage_generation"].map(Alias::new))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.order_by(Alias::new("digest"), Order::Asc)
			.limit(BLOB_BATCH)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["digest", "size", "storage_generation"])
	.fetch_all(&mut **tx)
	.await?;
	if blobs.is_empty() {
		return Ok(Released::Nothing);
	}
	let mut released = Vec::with_capacity(blobs.len());
	for (digest, size, generation) in blobs {
		// A publication of this digest that is still running ends first.
		blob_fencing::lock_digest(tx, tenant, &digest).await?;
		if blob_fencing::deleting(tx, tenant, &digest).await? {
			// A collector marked it meanwhile. The next batch starts with that.
			continue;
		}
		let removed = native::query(
			&Query::delete()
				.from_table(Alias::new("core_blobs"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(&digest)))
				.and_where(Expr::col(Alias::new("storage_generation")).eq(Expr::value(generation)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if removed == 0 {
			// Collected and stored again since it was listed. List it again.
			continue;
		}
		let parsed = digest
			.parse()
			.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let generation = StorageGeneration::from_column(generation)?;
		released.push(fence::mark(tx, tenant, parsed, generation, size, true).await?);
	}
	Ok(Released::Blobs(released))
}

/// Deletes the Tenant's rows of every purged table, children before parents.
async fn rows(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	deletion: &TenantDeletion,
) -> Result<()> {
	let tables = store
		.pool
		.atomic_with(outside, &scope(), async |tx| {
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
		.atomic_with(outside, &scope(), async |tx| {
			tenant_purge::hold(tx, deletion).await?;
			purge::unlink(tx, classification::UNLINKED, &deletion.tenant).await
		})
		.await?;
	for table in tables {
		store
			.pool
			.atomic_with(outside, &scope(), async |tx| {
				tenant_purge::hold(tx, deletion).await?;
				purge::delete_tenant_rows(tx, table, &deletion.tenant).await?;
				tenant_purge::renew(tx, deletion).await
			})
			.await?;
	}
	Ok(())
}

/// Deletes the audit history of Tenants purged more than `retention_days` ago.
pub async fn erase_audit(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	retention_days: u32,
) -> Result<()> {
	let due = store
		.pool
		.atomic_with(outside, &scope(), async |tx| {
			let now = database_time(tx).await?;
			tenant_purge::audit_due(tx, now, retention_days).await
		})
		.await?;
	for deletion in due {
		store
			.pool
			.atomic_with(outside, &scope(), async |tx| {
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

#[cfg(test)]
mod tests;
