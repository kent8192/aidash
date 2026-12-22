//! Purging deleted Tenants (ADR 0061). A resumable job on the hourly retention
//! loop: it purges the Tenants whose grace period has ended, and deletes the
//! audit history that outlived an earlier purge.
//!
//! A purge runs its steps in order and records the step it reached, so a
//! failed step is retried from itself at the next sweep. Every step is
//! idempotent. Provider Credentials go first, because their Key Material lives
//! outside the database where nothing but the rows names it, and capability
//! object files go before the `core_objects` rows that name them.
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
	// Each Work-pool batch runs on an isolated root so it never shares the
	// caller task holding the restoration_pool deletion lease (ADR 0234).
	{
		let store = store.clone();
		let tenant = tenant.to_owned();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope(), async |tx| {
						let (sql, values) = Query::delete()
							.from_table(Alias::new("core_blob_references"))
							.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(&tenant)))
							.build(PostgresQueryBuilder);
						// Unbounded until #744 splits it into batches.
						crate::database::limits::execute_unlimited(
							&mut **tx,
							&sql,
							convert_values(values),
						)
						.await
					})
					.await
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value?;
	}
	loop {
		let batch_store = store.clone();
		let batch_tenant = tenant.to_owned();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				enum Batch {
					Done,
					DeletedObjects,
					ClaimedBlobs(Vec<(String, Uuid)>),
				}
				let step = batch_store
					.pool
					.scoped_with(outside, &scope(), async |tx| {
						let ids: Vec<Uuid> = native::query_scalar(
							&Query::select()
								.column(Alias::new("id"))
								.from(Alias::new("core_objects"))
								.and_where(
									Expr::col(Alias::new("tenant")).eq(Expr::value(&batch_tenant)),
								)
								.limit(OBJECT_BATCH)
								.to_string(PostgresQueryBuilder),
						)
						.scalar_all(&mut **tx)
						.await?;
						if ids.is_empty() {
							let mut digests: Vec<String> = native::query_scalar(
								&Query::select()
									.column(Alias::new("digest"))
									.from(Alias::new("core_blobs"))
									.and_where(
										Expr::col(Alias::new("tenant"))
											.eq(Expr::value(&batch_tenant)),
									)
									.order_by(Alias::new("digest"), reinhardt::query::Order::Asc)
									.limit(OBJECT_BATCH)
									.to_string(PostgresQueryBuilder),
							)
							.scalar_all(&mut **tx)
							.await?;
							if digests.is_empty() {
								return Ok(Batch::Done);
							}
							digests.sort();
							let mut claimed = Vec::with_capacity(digests.len());
							for digest in digests {
								let lock = format!("core-blob:{batch_tenant}:{digest}");
								native::query(
									&Query::select()
										.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
											"(pg_advisory_xact_lock(hashtextextended(?, 0)))"
												.into(),
											vec![Expr::value(lock).into()],
										))
										.to_string(PostgresQueryBuilder),
								)
								.execute(&mut **tx)
								.await?;
								let candidate = Uuid::now_v7();
								let token: Option<Uuid> = native::query_scalar(
									&Query::update()
										.table(Alias::new("core_blobs"))
										.value_expr(
											Alias::new("reclaiming_token"),
											reinhardt::query::SimpleExpr::CustomWithExpr(
												"COALESCE(reclaiming_token, ?)".into(),
												vec![Expr::value(candidate).into()],
											),
										)
										.and_where(
											Expr::col(Alias::new("tenant"))
												.eq(Expr::value(&batch_tenant)),
										)
										.and_where(
											Expr::col(Alias::new("digest"))
												.eq(Expr::value(&digest)),
										)
										.returning_col(Alias::new("reclaiming_token"))
										.to_string(PostgresQueryBuilder),
								)
								.scalar_optional(&mut **tx)
								.await?;
								if let Some(token) = token {
									claimed.push((digest, token));
								}
							}
							return Ok(Batch::ClaimedBlobs(claimed));
						}
						for id in ids {
							batch_store
								.capabilities
								.erase_committed(tx, &batch_tenant, id, true)
								.await?;
						}
						Ok(Batch::DeletedObjects)
					})
					.await?;
				match step {
					Batch::Done => Ok(true),
					Batch::DeletedObjects => Ok(false),
					Batch::ClaimedBlobs(claimed) => {
						let blobs = batch_store.capabilities.blob_store().await?;
						for (digest, _) in &claimed {
							let parsed = digest
								.parse()
								.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
							blobs.delete(&batch_tenant, parsed).await?;
						}
						batch_store
							.pool
							.scoped_with(outside, &scope(), async |tx| {
								for (digest, token) in claimed {
									native::query(
										&Query::delete()
											.from_table(Alias::new("core_blobs"))
											.and_where(
												Expr::col(Alias::new("tenant"))
													.eq(Expr::value(&batch_tenant)),
											)
											.and_where(
												Expr::col(Alias::new("digest"))
													.eq(Expr::value(digest)),
											)
											.and_where(
												Expr::col(Alias::new("reclaiming_token"))
													.eq(Expr::value(token)),
											)
											.to_string(PostgresQueryBuilder),
									)
									.execute(&mut **tx)
									.await?;
								}
								Ok(false)
							})
							.await
					}
				}
			})
		})
		.await
		.map_err(|error| crate::Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		if output.value? {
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
