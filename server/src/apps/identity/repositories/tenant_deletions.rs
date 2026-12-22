//! Recording, checking and undoing Tenant Deletions (ADR 0060). The caller
//! holds the Tenant's policy bundle exclusively, which every authenticated
//! boundary share-locks, so a deletion and a boundary never interleave.
use crate::apps::identity::models::{TenantDeletion, TenantInvitation, database_time};
use crate::{Error, Result};
use aidash_domain::identity::tenancy::deletion::{self, Actor};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, OrmExecutor};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, IntoValue, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Serialize restoration through external Plan Connection retirement without
/// holding policy or deletion row locks that retirement itself may need.
/// The caller keeps this transaction until retirement and restoration finish.
pub(crate) async fn lock_restore(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	crate::database::lock_order::advisory_xact(
		tx,
		crate::database::lock_order::LockResource::AdvisoryTenantDeletion,
		crate::database::lock_order::LockKey::Text(tenant.to_owned()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(tenant).into(), Expr::value(391_351_i64).into()],
		)],
	)
	.await
}

/// The reason a Tenant Deletion leaves on the Runs it stops. A restore turns
/// these Runs into cancelled ones; nothing resumes them.
pub(crate) const RUN_REASON: &str = "tenant deleted";

/// Who records or undoes a deletion, and through which External Identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeletionActor {
	pub kind: Actor,
	/// Historical deletions can lack a named actor.
	pub identity: Option<Uuid>,
}

impl TenantDeletion {
	pub(crate) fn deleted_by(&self) -> Result<Actor> {
		Ok(Actor::parse(&self.deleted_by_kind)?)
	}

	/// The rule's view of this row.
	pub(crate) fn rule(&self) -> Result<deletion::Deletion> {
		Ok(deletion::Deletion {
			deleted_by: self.deleted_by()?,
			purge_after: self.purge_after,
			restored: self.restored_at.is_some(),
			purged: self.purged_at.is_some(),
		})
	}
}

/// The deletion of `tenant` that no restore has closed, purged or not, holding
/// the row until the transaction ends, so a concurrent restore of the Tenant
/// waits for it.
pub(crate) async fn current_locked(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Option<TenantDeletion>> {
	crate::database::lock_order::queries::query_optional_model::<TenantDeletion>(
		tx,
		crate::database::lock_order::LockResource::TenantDeletions,
		vec![crate::database::lock_order::LockKey::Text(
			tenant.to_owned(),
		)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new(TenantDeletion::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.and_where(Expr::col("restored_at").is_null())
			.to_owned(),
	)
	.await
}

/// The current deletions of `tenants`, by Tenant name.
pub(crate) async fn current_of<E: OrmExecutor>(
	tx: &mut E,
	tenants: Vec<String>,
) -> Result<BTreeMap<String, TenantDeletion>> {
	if tenants.is_empty() {
		return Ok(BTreeMap::new());
	}
	Ok(TenantDeletion::objects()
		.filter(TenantDeletion::field_tenant().is_in(tenants))
		.filter(TenantDeletion::field_restored_at().is_null())
		.all_with_db(tx)
		.await?
		.into_iter()
		.map(|deletion| (deletion.tenant.clone(), deletion))
		.collect())
}

/// Whether `tenant` is deleted, for a boundary that already holds its policy.
pub(crate) async fn is_deleted(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<bool> {
	let (sql, values) = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new(TenantDeletion::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("restored_at").is_null())
		.build(PostgresQueryBuilder);
	Ok(tx
		.fetch_optional(&sql, convert_values(values))
		.await?
		.is_some())
}

/// The Tenants among `names` whose data was purged.
pub(crate) async fn purged_of<E: OrmExecutor>(
	tx: &mut E,
	names: Vec<String>,
) -> Result<std::collections::BTreeSet<String>> {
	if names.is_empty() {
		return Ok(Default::default());
	}
	Ok(TenantDeletion::objects()
		.filter(TenantDeletion::field_tenant().is_in(names))
		.filter(TenantDeletion::field_purged_at().is_not_null())
		.all_with_db(tx)
		.await?
		.into_iter()
		.map(|deletion| deletion.tenant)
		.collect())
}

/// Why `tenant` can no longer be restored or purged at once, without locking
/// anything: its data is purged (`tenant_purged`), or the grace period ended or
/// a purge owns it (`tenant_grace_period_ended`).
pub(crate) async fn ended(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Option<&'static str>> {
	let now = database_time(tx).await?;
	let (sql, values) = Query::select()
		.expr_as(Expr::col("purged_at").is_not_null(), Alias::new("purged"))
		.from(Alias::new(TenantDeletion::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("restored_at").is_null())
		.and_where(
			Expr::col("purged_at")
				.is_not_null()
				.or(Expr::col("purge_step").is_not_null())
				.or(Expr::col("purge_after").lte(Expr::value(now)))
				.or(Expr::col("purge_leased_until").gt(Expr::value(now))),
		)
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(None);
	};
	let purged: bool = row
		.get("purged")
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(Some(if purged {
		"tenant_purged"
	} else {
		"tenant_grace_period_ended"
	}))
}

/// Records the deletion of `tenant` and stops what a restore must not bring
/// back: its pending Invitations are revoked and its unfinished Runs stop.
pub(crate) async fn record(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	actor: DeletionActor,
	grace_days: u32,
) -> Result<TenantDeletion> {
	if is_deleted(tx, tenant).await? {
		return Err(Error::TenantDeleted);
	}
	let now = database_time(tx).await?;
	let row = TenantDeletion::build()
		.id(Uuid::new_v4())
		.tenant(tenant.to_owned())
		.deleted_at(now)
		.deleted_by_kind(actor.kind.as_str().to_owned())
		.deleted_by_identity_id(actor.identity)
		.purge_after(deletion::purge_after(now, grace_days))
		.restored_at(None)
		.restored_by_kind(None)
		.purged_at(None)
		.purge_step(None)
		.purge_failures(0)
		.purge_error(None)
		.purge_failed_at(None)
		.purge_lease(None)
		.purge_leased_until(None)
		.audit_erased_at(None)
		.finish();
	let (sql, values) = Query::insert()
		.into_table(Alias::new(TenantDeletion::table_name()))
		.columns(
			[
				"id",
				"tenant",
				"deleted_at",
				"deleted_by_kind",
				"deleted_by_identity",
				"purge_after",
				"purge_failures",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(row.id),
			IntoValue::into_value(row.tenant.clone()),
			IntoValue::into_value(row.deleted_at),
			IntoValue::into_value(row.deleted_by_kind.clone()),
			IntoValue::into_value(row.deleted_by_identity_id),
			IntoValue::into_value(row.purge_after),
			IntoValue::into_value(row.purge_failures),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	let (sql, values) = Query::update()
		.table(Alias::new(TenantInvitation::table_name()))
		.value_expr(Alias::new("revoked_at"), Expr::value(now))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("revoked_at").is_null())
		.and_where(Expr::col("redeemed_at").is_null())
		// An expired Invitation stays expired, also after a restore.
		.and_where(Expr::col("expires_at").gt(Expr::value(now)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	// Duties before Runs (ADR 0231). A restore leaves them stopped, as it
	// leaves stopped Runs (#557).
	crate::apps::workspaces::services::duties::stop_for_tenant(tx, tenant).await?;
	stop_runs(tx, &row).await?;
	Ok(row)
}

/// Closes `deletion` as restored. Its stopped Runs become cancelled, so the
/// workers finish them as cancelled once the Tenant's authority works again.
pub(crate) async fn restore(
	tx: &mut dyn TransactionExecutor,
	deletion: &TenantDeletion,
	actor: DeletionActor,
) -> Result<()> {
	let now = database_time(tx).await?;
	deletion::check_restore(&deletion.rule()?, actor.kind, now)?;
	let (sql, values) = Query::update()
		.table(Alias::new(TenantDeletion::table_name()))
		.value_expr(Alias::new("restored_at"), Expr::value(now))
		.value_expr(
			Alias::new("restored_by_kind"),
			Expr::value(actor.kind.as_str()),
		)
		.value_expr(
			Alias::new("restored_by_identity"),
			Expr::value(actor.identity),
		)
		.and_where(Expr::col("id").eq(Expr::value(deletion.id)))
		.and_where(Expr::col("restored_at").is_null())
		.and_where(Expr::col("purged_at").is_null())
		// A purge may already own the deletion, and the grace period may have
		// ended since the caller read it: the row lock does not stop either, so
		// the write checks both again.
		.and_where(Expr::col("purge_after").gt(Expr::value(now)))
		.and_where(Expr::col("purge_step").is_null())
		.and_where(
			Expr::col("purge_leased_until")
				.is_null()
				.or(Expr::col("purge_leased_until").lte(Expr::value(now))),
		)
		.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		!= 1
	{
		return Err(Error::Conflict("tenant_grace_period_ended".into()));
	}
	cancel_stopped_runs(tx, deletion).await
}

/// The unfinished Runs of `tenant`, local or admitted from a peer.
fn tenant_runs() -> &'static str {
	"id IN (SELECT run_id FROM authorization_execution WHERE tenant = ? \
	 UNION SELECT id FROM authorization_remote_admissions WHERE tenant = ?) \
	 AND NOT phase IN ('COMPLETED', 'FAILED', 'CANCELLED')"
}

/// Control-plane updates must stay possible while a worker lease is fenced by
/// `run_inputs`, as for a dashboard Run control.
async fn control_plane(tx: &mut dyn TransactionExecutor) -> Result<()> {
	let (sql, values) = Query::select()
		.expr(Expr::cust(
			"set_config('aidash.input_ledger_worker', 'true', true)",
		))
		.build(PostgresQueryBuilder);
	tx.fetch_one(&sql, convert_values(values)).await?;
	Ok(())
}

/// Pauses every unfinished Run of `tenant` under [`RUN_REASON`], cancelled ones
/// included. A paused Run is never claimed, so no worker keeps reclaiming a
/// Run whose authority the deletion now refuses.
async fn stop_runs(tx: &mut dyn TransactionExecutor, deletion: &TenantDeletion) -> Result<()> {
	let tenant = deletion.tenant.as_str();
	control_plane(tx).await?;
	let ids: Vec<Uuid> = crate::database::lock_order::locked_ids(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(SimpleExpr::CustomWithExpr(
				format!("({})", tenant_runs()),
				vec![Expr::value(tenant).into(), Expr::value(tenant).into()],
			))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_owned(),
		"id",
	)
	.await?;
	if !ids.is_empty() {
		let wait = serde_json::to_value(aidash_domain::run_state::CurrentWait::paused(RUN_REASON))?;
		crate::database::lock_order::execute_update_for_mode(
			tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			ids.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(Alias::new("control"), Expr::value("PAUSED"))
					.value_expr(
						Alias::new("pending"),
						SimpleExpr::CustomWithExpr(
							"jsonb_set(pending, '{tenant_deletion}', to_jsonb(?::uuid))".into(),
							vec![Expr::value(deletion.id).into()],
						),
					)
					.value_expr(
						Alias::new("causes"),
						SimpleExpr::CustomWithExpr(
							"jsonb_set(causes, '{current_wait}', ?::jsonb, true)".into(),
							vec![Expr::value(wait).into()],
						),
					)
					.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
					.value_expr(Alias::new("updated_at"), Expr::cust("CURRENT_TIMESTAMP"))
					.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)));
			},
		)
		.await?;
	}
	crate::apps::execution::repositories::live_previews::mark_stopped_for_tenant(
		tx,
		tenant,
		aidash_domain::preview::live::StopReason::TenantDeleted,
	)
	.await?;
	Ok(())
}

async fn cancel_stopped_runs(
	tx: &mut dyn TransactionExecutor,
	deletion: &TenantDeletion,
) -> Result<()> {
	let tenant = deletion.tenant.as_str();
	control_plane(tx).await?;
	let runs: Vec<Uuid> = crate::database::lock_order::locked_ids(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(SimpleExpr::CustomWithExpr(
				// Deletion stopped this entire set. A missing marker is possible
				// for deletions recorded before the typed marker existed.
				format!(
					"({}) AND control = 'PAUSED' AND (pending->'tenant_deletion' IS NULL OR pending->'tenant_deletion' = to_jsonb(?::uuid))",
					tenant_runs()
				),
				vec![
					Expr::value(tenant).into(),
					Expr::value(tenant).into(),
					Expr::value(deletion.id).into(),
				],
			))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_owned(),
		"id",
	)
	.await?;
	if !runs.is_empty() {
		crate::database::lock_order::execute_update_for_mode(
			tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			runs.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(Alias::new("control"), Expr::value("CANCELLED"))
					.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
					.value_expr(Alias::new("updated_at"), Expr::cust("CURRENT_TIMESTAMP"))
					.and_where(Expr::col("id").is_in(runs.iter().copied().map(Expr::value)));
			},
		)
		.await?;
		for run in runs {
			crate::apps::execution::repositories::interventions::transition(
				tx,
				run,
				aidash_domain::intervention::Recovery::Automatic,
				"",
			)
			.await?
			.defer_to_sweep();
			crate::apps::execution::models::HumanRequest::close_for_run(tx, run).await?;
		}
	}
	Ok(())
}
