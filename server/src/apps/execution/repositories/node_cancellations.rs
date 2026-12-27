//! Durable Node stop orchestration. The deletion transaction snapshots identities;
//! recovery invokes the existing lifecycle owners without live Node admission.
use super::super::models::{Run as RunRecord, node_cancellation_jobs::NodeCancellationJob};
use crate::{
	Error, Result,
	database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
	federation::Federation,
};
use aidash_application::{
	ports::activation::SchedulingScope,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{RunControl, RunControlAction, TaskStatus, run_state::RawRun};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use uuid::Uuid;

pub(crate) mod home_commands;
mod snapshot;

const BATCH: usize = 32;

/// Called immediately after NodeDeletion insertion, under its policy/capacity
/// locks. The snapshot survives restore; subsequent work is never selected.
pub(in crate::apps::execution) async fn record(
	f: &Federation,
	tx: &mut dyn TransactionExecutor,
	deletion: Uuid,
	tenant: &str,
	node: &str,
) -> Result<()> {
	let address = format!("{}/{}", f.config.deployment, node);
	for (kind, table, predicate, pending) in
		snapshot::selectors(node, &address, f.config.deployment.as_str(), deletion)
	{
		let select = Query::select()
			.expr(Expr::value(format!("{}:{kind}:", deletion)).binary(
				reinhardt::query::BinOper::PgOperator(
					reinhardt::query::types::PgBinOper::Concatenate,
				),
				Expr::col("id").cast_as("text"),
			))
			.expr(Expr::value(deletion))
			.expr(Expr::value(tenant.to_owned()))
			.expr(Expr::value(node.to_owned()))
			.expr(Expr::value(kind))
			.column(Alias::new("id"))
			.expr(Expr::value(serde_json::Value::Null))
			.expr(Expr::current_timestamp())
			.from(Alias::new(table))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.and_where(predicate)
			.and_where(pending)
			.to_owned();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("node_cancellation_jobs"))
			.columns(
				[
					"id",
					"deletion_id",
					"tenant",
					"node",
					"kind",
					"work_id",
					"binding",
					"retry_at",
				]
				.map(Alias::new),
			)
			.from_subquery(select)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	// Preview Pods serve outside core operations; Node purge waits for their
	// termination proof. Restoring the Node does not restart them.
	crate::apps::execution::repositories::live_previews::mark_stopped(
		tx,
		aidash_domain::preview::live::StopReason::RunAuthorityRevoked,
		Expr::col("tenant")
			.eq(Expr::value(tenant.to_owned()))
			.and(snapshot::live_previews(node, &address)),
	)
	.await?;
	// A decided participant owns the original Run revision. Keep its recovery
	// intact; snapshot-based admission fences remain effective after restore.
	if crate::transactions::gate::try_read_in(tx).await?.is_none() {
		return Ok(());
	}

	// Remote grants and admissions rank before Runs (ADR 0256). Only their locks
	// come first: stopping them below also writes events, which rank last.
	for (kind, table, resource) in [
		(
			"grant",
			"authorization_remote_grants",
			LockResource::AuthorizationRemoteGrants,
		),
		(
			"admission",
			"authorization_remote_admissions",
			LockResource::AuthorizationRemoteAdmissions,
		),
	] {
		let ids = cancelled_work(tx, deletion, kind).await?;
		if ids.is_empty() {
			continue;
		}
		lock_order::late::query_all(
			&mut *tx,
			resource,
			ids.iter().copied().map(LockKey::Uuid).collect(),
			LockMode::Update,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(table))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
				.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)))
				.order_by(Alias::new("id"), Order::Asc)
				.to_owned(),
			None,
		)
		.await?;
	}

	// Run control is irrevocable and the old worker token cannot survive restore.
	let runs: Vec<RawRun> = lock_order::queries::query_all_record(
		&mut *tx,
		LockResource::TaskExecutions,
		vec![LockKey::All],
		LockMode::Update,
		None,
		Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column(Alias::new("work_id"))
						.from(Alias::new("node_cancellation_jobs"))
						.and_where(Expr::col("deletion_id").eq(Expr::value(deletion)))
						.and_where(Expr::col("kind").eq("run"))
						.to_owned(),
				),
			)
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
	)
	.await?;
	// Lock every end before the first control event takes the event lock. All
	// Subnodes come first and in one order, so a write in one is waited for.
	let creators: Vec<_> = runs.iter().map(|raw| raw.metadata.id).collect();
	crate::apps::execution::repositories::subnodes::lock_active(tx, &creators).await?;
	for raw in &runs {
		crate::apps::execution::repositories::subnodes::lock_for_end(tx, raw.metadata.id).await?;
	}
	for raw in runs {
		// An earlier creator's cascade may already have cancelled this Run.
		let raw: RawRun = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(raw.metadata.id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut *tx)
		.await?;
		if !raw.metadata.phase.is_terminal() && raw.metadata.control != RunControl::Cancelled {
			f.store
				.control_in_executor(tx, raw.metadata.id, RunControlAction::Cancel)
				.await?;
		}
		if let Some(token) = raw.metadata.lease_owner {
			RunRecord::worker_context(tx).await?;
			RunRecord::release_worker(tx, raw.metadata.id, token).await?;
		}
	}
	for kind in ["grant", "intent", "admission"] {
		for id in cancelled_work(tx, deletion, kind).await? {
			if kind == "grant" {
				crate::apps::identity::repositories::remote_grants::persistence::revoke_for_node_in(
					&f.store,
					tx,
					tenant,
					id,
				)
				.await?;
			} else if kind == "admission" {
				crate::apps::identity::repositories::peer_admission::cancel_in(tx, tenant, id)
					.await?;
			} else {
				crate::apps::execution::generation::repositories::foreign::home::set_cancelled_in(
					tx, id,
				)
				.await?;
			}
		}
	}
	Ok(())
}

/// The work of one kind that a deletion's snapshot names, in ID order.
async fn cancelled_work(
	tx: &mut dyn TransactionExecutor,
	deletion: Uuid,
	kind: &str,
) -> Result<Vec<Uuid>> {
	let jobs = NodeCancellationJob::objects()
		.filter(NodeCancellationJob::field_deletion_id().eq(deletion))
		.filter(NodeCancellationJob::field_kind().eq(kind.to_owned()))
		.order_by(&["work_id"])
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(jobs.into_iter().map(|job| job.work_id).collect())
}

/// Assignment admission retains this fence even after Node restoration. Reads
/// and stop/control operations deliberately do not call this method.
pub(crate) async fn require_task_open(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<()> {
	require_work_open(tx, "task", task).await?;
	if crate::authorization::execution::conductor::journal::reconcile::node_stop_requested(tx, task)
		.await?
	{
		return Err(Error::Conflict(
			"The Task Plan has requested a stop for this Task.".into(),
		));
	}
	Ok(())
}
pub(crate) async fn require_grant_open(
	tx: &mut dyn TransactionExecutor,
	grant: Uuid,
) -> Result<()> {
	require_work_open(tx, "grant", grant).await?;
	if crate::authorization::execution::conductor::journal::reconcile::node_stop_requested_for_grant(
		tx, grant,
	)
	.await?
	{
		return Err(Error::Conflict(
			"The Task Plan has requested a stop for this Task.".into(),
		));
	}
	Ok(())
}
pub(crate) async fn require_admission_open(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
) -> Result<()> {
	require_work_open(tx, "admission", id).await
}
pub(crate) async fn require_run_open(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<()> {
	require_work_open(tx, "run", run).await
}
pub(crate) fn run_open_condition(run: SimpleExpr, tenant: SimpleExpr) -> SimpleExpr {
	Expr::exists(
		Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("node_cancellation_jobs"))
			.and_where(Expr::col("kind").eq("run"))
			.and_where(Expr::col("work_id").eq(run))
			.and_where(Expr::col("tenant").eq(tenant))
			.to_owned(),
	)
	.not()
}
/// Fresh atomic mutations use current lifecycle authority. Exact decided
/// finish/apply never calls this guard and retains its original decision proof.
pub(crate) async fn require_fresh_run(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
) -> Result<()> {
	require_run_open(tx, run).await?;
	let raw: RawRun = crate::database::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	if raw.metadata.control != RunControl::Active || raw.metadata.phase.is_terminal() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	require_admission_open(tx, run).await?;
	let cancelled: Option<bool> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("cancelled"))
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	if cancelled == Some(true) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	Ok(())
}
pub(crate) async fn require_fresh_task(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<()> {
	require_task_open(tx, task).await?;
	let task: aidash_domain::Task = crate::database::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(tx)
	.await?;
	if matches!(
		task.status,
		TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Abandoned
	) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	Ok(())
}
pub(crate) async fn require_generation_open(
	tx: &mut dyn TransactionExecutor,
	request: Uuid,
) -> Result<()> {
	require_work_open(tx, "generation", request).await
}
async fn require_work_open(tx: &mut dyn TransactionExecutor, kind: &str, id: Uuid) -> Result<()> {
	let pending: Option<String> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("node_cancellation_jobs"))
			.and_where(Expr::col("kind").eq(Expr::value(kind.to_owned())))
			.and_where(Expr::col("work_id").eq(Expr::value(id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	if pending.is_some() {
		return Err(Error::Conflict("Node cancellation is pending".into()));
	}
	Ok(())
}

/// Each tick visits at most 32 due jobs. Reserving retry_at before effects is a
/// persistent cursor: a broken first job cannot starve the next page, and restart
/// needs no in-memory progress. Owners serialize concurrent retry after expiry.
pub(crate) async fn reconcile(f: &Federation) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile);
	let jobs = f
		.store
		.pool
		.atomic(&scope, async |tx| {
			// Selection and reservation use the database clock, so host clock
			// drift cannot postpone a due stop indefinitely after restart.
			let now: chrono::DateTime<chrono::Utc> = crate::database::native::query_scalar(
				&Query::select()
					.expr(Expr::current_timestamp())
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut *tx)
			.await?;
			Ok(NodeCancellationJob::objects()
				.filter(NodeCancellationJob::field_retry_at().lte(now))
				.order_by(&["retry_at", "id"])
				.limit(BATCH)
				.all_with_executor(tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?)
		})
		.await?;
	for job in jobs {
		let scope = TenancyScope::tenant(&job.tenant)?;
		let reserved = crate::database::native::query(
			&Query::update()
				.table(Alias::new("node_cancellation_jobs"))
				.value_expr(
					Alias::new("retry_at"),
					SimpleExpr::FunctionCall(Alias::new("clock_timestamp").into_iden(), vec![])
						.add(Expr::value("30 seconds").cast_as("interval")),
				)
				.and_where(Expr::col("id").eq(Expr::value(job.id.clone())))
				.and_where(Expr::col("retry_at").lte(SimpleExpr::FunctionCall(
					Alias::new("clock_timestamp").into_iden(),
					vec![],
				)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.in_scope(&scope))
		.await?
		.rows_affected();
		if reserved == 0 {
			continue;
		}
		match process(f, &job).await {
			Ok(true) => {
				crate::database::native::query(
					&Query::delete()
						.from_table(Alias::new("node_cancellation_jobs"))
						.and_where(Expr::col("id").eq(Expr::value(job.id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(f.store.pool.in_scope(&scope))
				.await?;
			}
			Ok(false) => {}
			Err(error) => tracing::warn!(job=%job.id,%error,"Node cancellation remains queued"),
		}
	}
	f.notify.notify_waiters();
	Ok(())
}
async fn process(f: &Federation, job: &NodeCancellationJob) -> Result<bool> {
	match job.kind.as_str() {
		"admission" => {
			let scope = TenancyScope::tenant(&job.tenant)?;
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| {
					f.store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							crate::authorization::Authorization::load_with_mode(
								tx,
								&job.tenant,
								true,
							)
							.await?;
							crate::transactions::gate::read_in(tx).await?;
							crate::apps::identity::repositories::peer_admission::cancel_in(
								tx.as_mut(),
								&job.tenant,
								job.work_id,
							)
							.await?;
							Ok(true)
						})
						.await
				},
			))
			.await
		}
		"run" => stop_run(f, job).await,
		"generation" => stop_generation(f, job).await,
		"grant" => {
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| {
					crate::apps::identity::repositories::home_execution::cancel_deleted_node_grant(
						outside,
						f,
						&job.tenant,
						&job.node,
						job.work_id,
					)
					.await
				},
			))
			.await
		}
		"intent" => {
			// The existing foreign maintenance owner durably reserves retries and
			// authenticates the original exact intent before sending its cancel.
			let scope = TenancyScope::tenant(&job.tenant)?;
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| {
					f.store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							crate::authorization::Authorization::load_with_mode(
								tx,
								&job.tenant,
								true,
							)
							.await?;
							crate::transactions::gate::read_in(tx).await?;
							crate::apps::execution::generation::repositories::foreign::home::set_cancelled_in(
								tx.as_mut(),
								job.work_id,
							)
							.await
						})
						.await
				},
			))
			.await?;
			let row: Option<(bool, serde_json::Value)> = crate::database::native::query_as(
				&Query::select()
					.columns([Alias::new("cancel_delivered"), Alias::new("binding")])
					.from(Alias::new("generation_remote_intents"))
					.and_where(Expr::col("id").eq(Expr::value(job.work_id)))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["cancel_delivered", "binding"])
			.fetch_optional(f.store.pool.in_scope(&scope))
			.await?;
			let Some((delivered, binding)) = row else {
				return Err(Error::Conflict(
					"cancellation intent owner disappeared".into(),
				));
			};
			if delivered {
				return Ok(true);
			}
			let intent: aidash_domain::generation::intent::Intent =
				serde_json::from_value(binding)?;
			aidash_application::generation::foreign::maintenance::deliver_cancel(
				&crate::bootstrap::generation_foreign_maintenance(f),
				job.work_id,
				&intent.target_node,
			)
			.await?;
			let delivered: bool = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("cancel_delivered"))
					.from(Alias::new("generation_remote_intents"))
					.and_where(Expr::col("id").eq(Expr::value(job.work_id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(f.store.pool.in_scope(&scope))
			.await?;
			Ok(delivered)
		}
		"operation" => stop_operation(f, job).await,
		"task" => stop_task(f, job).await,
		_ => Err(Error::Invalid("unknown Node cancellation job".into())),
	}
}
async fn stop_generation(f: &Federation, job: &NodeCancellationJob) -> Result<bool> {
	let scope = TenancyScope::tenant(&job.tenant)?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			f.store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					crate::authorization::Authorization::load_with_mode(tx, &job.tenant, true)
						.await?;
					crate::transactions::gate::read_in(tx).await?;
					let request =
						crate::generation::lifecycle::load(tx, &job.tenant, job.work_id).await?;
					if request.node.as_str() != job.node {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::WrongScope,
						));
					}
					if !request.quota_released
						|| matches!(
							request.status.as_str(),
							"PENDING_APPROVAL" | "QUEUED" | "ACTIVE"
						) {
						let status = if matches!(
							request.status.as_str(),
							"PENDING_APPROVAL" | "QUEUED" | "ACTIVE"
						) {
							"STOPPED"
						} else {
							&request.status
						};
						crate::generation::lifecycle::transition(
							f,
							tx,
							&request,
							status,
							"node-lifecycle",
							"owning Node deleted",
						)
						.await?;
					}
					Ok(true)
				})
				.await
		},
	))
	.await
}
async fn stop_run(f: &Federation, job: &NodeCancellationJob) -> Result<bool> {
	let scope = TenancyScope::tenant(&job.tenant)?;
	let token = Uuid::new_v4();
	let prepared = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			crate::apps::execution::models::subnode_journal::batch::transaction_with!(
				outside,
				&f.store.pool,
				&scope,
				async |tx| {
					crate::transactions::gate::read_in(tx).await?;
					let raw: Option<RawRun> = lock_order::queries::query_optional_record(
						&mut **tx,
						LockResource::TaskExecutions,
						vec![LockKey::Uuid(job.work_id)],
						LockMode::Update,
						Some(NonBlocking::Nowait),
						Query::select()
							.column(reinhardt::query::ColumnRef::Asterisk)
							.from(Alias::new("task_executions"))
							.and_where(Expr::col("id").eq(Expr::value(job.work_id)))
							.and_where(Expr::col("tenant").eq(Expr::value(job.tenant.clone())))
							.to_owned(),
					)
					.await?;
					let Some(mut raw) = raw else {
						return Err(Error::Conflict("cancellation Run owner disappeared".into()));
					};
					if raw.metadata.phase.is_terminal() {
						if let Some(token) = raw.metadata.lease_owner {
							RunRecord::worker_context(tx.as_mut()).await?;
							RunRecord::release_worker(tx.as_mut(), raw.metadata.id, token).await?;
						}
						return Ok(None);
					}
					if raw.metadata.control != RunControl::Cancelled {
						f.store
							.control_in(tx, raw.metadata.id, RunControlAction::Cancel)
							.await?;
						if let Some(token) = raw.metadata.lease_owner {
							RunRecord::worker_context(tx.as_mut()).await?;
							RunRecord::release_worker(tx.as_mut(), raw.metadata.id, token).await?;
						}
						raw = crate::database::query_as(
							&Query::select()
								.column(reinhardt::query::ColumnRef::Asterisk)
								.from(Alias::new("task_executions"))
								.and_where(Expr::col("id").eq(Expr::value(job.work_id)))
								.to_string(PostgresQueryBuilder),
						)
						.fetch_one(&mut **tx)
						.await?;
					}
					// Node repair has its own lease path. Respect the same retry
					// deadline as the ordinary cancelled-delivery worker (#2268).
					if let Ok((aidash_domain::RunState::Waiting(wait), _)) =
						aidash_domain::run_state::decode(raw.metadata.phase, raw.pending.clone())
						&& let aidash_domain::WaitingState::FailureDelivery {
							wake_at,
							last_delivery_error,
							..
						} = wait.as_ref() && *wake_at > chrono::Utc::now()
						&& !aidash_domain::run_state::failure_delivery_immediate(
							raw.metadata.control,
							last_delivery_error.as_deref(),
						) {
						return Ok(Some((raw, None)));
					}
					let owned = crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false)
						.repair_lease(&raw.metadata, token, 30)
						.await?;
					Ok(Some((raw, owned)))
				},
			)
			.await
		},
	))
	.await?;
	let Some((mut raw, owned)) = prepared else {
		return Ok(true);
	};
	let Some(owned) = owned else {
		return Ok(false);
	};
	raw.metadata = owned.clone();
	if aidash_domain::federation::execution::settlement::has_saved_continuation(&raw) {
		let result =
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| settle_saved_run(outside, f, &scope, raw, token).await,
			))
			.await;
		if result.is_err() {
			f.store.release_lease(&scope, job.work_id, token).await?;
		}
		return result;
	}
	f.store
		.cancel_owned_execution(&scope, &owned, token)
		.await?;
	Ok(true)
}

/// Resume only the saved settlement, after releasing the cancellation locks.
/// Home ledgers make a lost reply retryable without repeating inference or effects.
async fn settle_saved_run(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &TenancyScope,
	raw: RawRun,
	token: Uuid,
) -> Result<bool> {
	use aidash_domain::{RunState, WaitingState, run_state::TerminalState};
	let (state, recovery) =
		aidash_domain::run_state::decode(raw.metadata.phase, raw.pending.clone())?;
	if let RunState::Waiting(wait) = &state
		&& let WaitingState::FailureDelivery { target, .. } = **wait
	{
		let delivery = super::store::run_state::FailureDelivery {
			metadata: raw.metadata,
			target,
			recovery,
		};
		if f.store
			.finish_cancelled_declaration(f, scope, &delivery, token)
			.await?
		{
			return Ok(true);
		}
		let result = async {
			f.deliver_run_message_metadata(&delivery.metadata).await?;
			f.transition_terminal_metadata(
				outside,
				&delivery.metadata,
				target.task_status(),
				None,
				target.reason(),
			)
			.await
			.map(|task| task.status)
		}
		.await;
		let settled = result.is_ok();
		f.store
			.finish_failure_delivery(scope, &delivery, token, result)
			.await?;
		return Ok(settled);
	}
	let mut run = raw.decode()?;
	let home = crate::federation::Home::new(f.clone(), run.clone());
	let saved = run.state.tool()?;
	let abandon: Vec<Uuid> = saved.abandoning.iter().map(|task| task.id).collect();
	let completion = run
		.context
		.final_completion
		.as_ref()
		.ok_or_else(|| Error::Conflict("saved Completion Message is missing".into()))?;
	let message = home
		.complete(outside, &run.completion_key(), completion, &abandon)
		.await?;
	aidash_harness::agent::restore_final_turn(&mut run)?;
	let event = if message.failed() {
		run.state = RunState::Failed(TerminalState {});
		aidash_domain::run_state::RunEventKind::Failed
	} else {
		run.state = RunState::Completed(TerminalState {});
		aidash_domain::run_state::RunEventKind::Completed
	};
	f.store.save_run(scope, &run, token, event).await?;
	Ok(true)
}
async fn stop_task(f: &Federation, job: &NodeCancellationJob) -> Result<bool> {
	let scope = TenancyScope::tenant(&job.tenant)?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			f.store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					crate::transactions::gate::read_in(tx).await?;
					// Delegated Home ledger closure belongs to the grant owner, after its stop RPC.
					let pending: Option<String> = crate::database::native::query_scalar(
						&Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("node_cancellation_jobs"))
							.and_where(Expr::col("deletion_id").eq(Expr::value(job.deletion_id)))
							.and_where(Expr::col("kind").eq(Expr::value("grant")))
							.and_where(
								Expr::col("work_id").in_subquery(
									Query::select()
										.column(Alias::new("id"))
										.from(Alias::new("authorization_remote_grants"))
										.and_where(
											Expr::col("tenant").eq(Expr::value(job.tenant.clone())),
										)
										.and_where(
											Expr::col("task_id").eq(Expr::value(job.work_id)),
										)
										.to_owned(),
								),
							)
							.limit(1)
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **tx)
					.await?;
					if pending.is_some() {
						return Ok(false);
					}
					let task = super::store::finalization::task(tx, job.work_id).await?;
					super::store::finalization::run_inboxes(tx, task.id).await?;
					// A local saved finalization/failure still owns this exact Home Task. Its
					// Run job may be retrying transport, so this tick must leave the Task intact.
					let thread: aidash_domain::Thread = crate::database::query_as(
						&Query::select()
							.column(reinhardt::query::ColumnRef::Asterisk)
							.from(Alias::new("threads"))
							.and_where(Expr::col("id").eq(Expr::value(task.thread_id)))
							.and_where(Expr::col("tenant").eq(Expr::value(job.tenant.clone())))
							.to_string(PostgresQueryBuilder),
					)
					.fetch_one(&mut **tx)
					.await?;
					let saved: Vec<RawRun> = crate::database::query_as(
						&Query::select()
							.column(reinhardt::query::ColumnRef::Asterisk)
							.from(Alias::new("task_executions"))
							.and_where(Expr::col("tenant").eq(Expr::value(job.tenant.clone())))
							.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
							.and_where(Expr::col("thread_id").eq(Expr::value(task.thread_id)))
							.and_where(Expr::col("home_node").eq(Expr::value(format!(
								"{}/{}",
								f.config.deployment, thread.node
							))))
							.and_where(Expr::col("phase").is_not_in([
								"COMPLETED",
								"FAILED",
								"CANCELLED",
							]))
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **tx)
					.await?;
					if saved.iter().any(
						aidash_domain::federation::execution::settlement::has_saved_continuation,
					) {
						return Ok(false);
					}
					if !matches!(
						task.status,
						TaskStatus::Completed
							| TaskStatus::Failed | TaskStatus::Cancelled
							| TaskStatus::Abandoned
					) {
						f.store
							.transition_in(
								tx,
								task.id,
								task.revision,
								task.owner.as_deref().unwrap_or("node-lifecycle"),
								TaskStatus::Cancelled,
								// The deleted Node takes its Tasks' authority with it.
								&super::settlement::terminal::Ending::cancelled(
									aidash_domain::settlement::CancelReason::AuthorityRevoked,
								),
							)
							.await?;
					}
					Ok(true)
				})
				.await
		},
	))
	.await
}

use aidash_application::federation::inbound::RequestDigest;
use aidash_domain::{federation::route::Sender, nodes::NodeAddress};

/// Only the exact two stop operations can use retained Node routing. Parsing
/// their real strict request types also rejects extra effect-bearing fields.
enum Stop {
	Generation(Uuid),
	Execution { admission: Uuid, grant: Uuid },
}
fn stop(request: &RequestDigest<'_>) -> Option<Stop> {
	if request.method != "POST" || request.path.contains('?') {
		return None;
	}
	if request.path == "/scoped/generation/cancel" {
		let input: aidash_domain::generation::intent::Reference =
			serde_json::from_slice(request.body).ok()?;
		return Some(Stop::Generation(input.intent_id));
	}
	let (admission, grant) =
		crate::apps::identity::serializers::peer_admission::cancel_request(request)?;
	Some(Stop::Execution { admission, grant })
}

/// Proof for the sending side: durable cancellation, exact original Home Node,
/// target, intent/grant/admission and Tenant. A caller cannot supply an exemption.
pub(crate) async fn allows_closed_node_delivery_in(
	tx: &mut dyn TransactionExecutor,
	own: &aidash_domain::nodes::DeploymentId,
	sender: &Sender,
	receiver: &NodeAddress,
	request: &RequestDigest<'_>,
) -> Result<bool> {
	if sender.subject.is_some() {
		return Ok(false);
	}
	let Some(node) = &sender.node else {
		return Ok(false);
	};
	let allowed = match stop(request) {
		Some(Stop::Generation(id)) => {
			let binding: Option<serde_json::Value> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("binding"))
					.from(Alias::new("generation_remote_intents"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(
						Expr::col("tenant").eq(Expr::value(sender.tenant.as_str().to_owned())),
					)
					.and_where(Expr::col("cancelled"))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			binding
				.map(|value| {
					serde_json::from_value::<aidash_domain::generation::intent::Intent>(value)
				})
				.transpose()?
				.is_some_and(|intent| {
					intent.id == id
						&& intent.source_tenant == sender.tenant.as_str()
						&& intent.home_node == own.node(node.clone()).to_string()
						&& intent.target_node == receiver.to_string()
				})
		}
		Some(Stop::Execution { admission, grant }) => {
			use snapshot::column as col;
			let id: Option<Uuid> = crate::database::native::query_scalar(
				&Query::select()
					.column((Alias::new("g"), Alias::new("id")))
					.from_as(Alias::new("authorization_remote_grants"), Alias::new("g"))
					.and_where(col("g", "id").eq(Expr::value(grant)))
					.and_where(col("g", "tenant").eq(Expr::value(sender.tenant.as_str())))
					.and_where(col("g", "node").eq(Expr::value(node.as_str())))
					.and_where(col("g", "node_id").eq(Expr::value(receiver.to_string())))
					.and_where(col("g", "revoked").eq(true))
					.and_where(Expr::exists(
						Query::select()
							.expr(Expr::value(1_i32))
							.from_as(
								Alias::new("authorization_remote_execution"),
								Alias::new("e"),
							)
							.and_where(col("e", "grant_id").eq(col("g", "id")))
							.and_where(col("e", "tenant").eq(col("g", "tenant")))
							.and_where(col("e", "task_id").eq(col("g", "task_id")))
							.and_where(col("e", "admission_id").eq(Expr::value(admission)))
							.to_owned(),
					))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			id.is_some()
		}
		None => false,
	};
	Ok(allowed)
}

/// Inbound proof may be revalidated inside a key-continuity CAS transaction.
/// Signature/trust validation remains with the common inbound boundary. Only
/// Node-acting requests naming this receiver's immutable old obligation pass.
pub(crate) async fn allows_closed_node_request_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver: &NodeAddress,
	sender: &NodeAddress,
	subject: &str,
	request: &RequestDigest<'_>,
) -> Result<bool> {
	if !subject.is_empty() {
		return Ok(false);
	}
	if crate::apps::identity::repositories::peer_admission::terminal::replay_in(
		tx, tenant, receiver, sender, subject, request,
	)
	.await?
	.is_some()
	{
		return Ok(true);
	}
	let id: Option<Uuid> = match stop(request) {
		Some(Stop::Generation(id)) => {
			crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("generation_requests"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
					.and_where(Expr::col("node").eq(Expr::value(receiver.node.as_str().to_owned())))
					.and_where(Expr::col("home_node").eq(Expr::value(sender.to_string())))
					.and_where(
						snapshot::json_text(Expr::col("foreign_intent").into(), "id")
							.eq(Expr::value(id.to_string())),
					)
					.and_where(
						snapshot::json_text(Expr::col("foreign_intent").into(), "home_node")
							.eq(Expr::value(sender.to_string())),
					)
					.and_where(
						snapshot::json_text(Expr::col("foreign_intent").into(), "target_node")
							.eq(Expr::value(receiver.to_string())),
					)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(tx)
			.await?
		}
		Some(Stop::Execution { admission, grant }) => {
			crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("authorization_remote_admissions"))
					.and_where(Expr::col("id").eq(Expr::value(admission)))
					.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
					.and_where(Expr::col("node").eq(Expr::value(receiver.node.as_str().to_owned())))
					.and_where(Expr::col("source_node").eq(Expr::value(sender.to_string())))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(tx)
			.await?
		}
		None => None,
	};
	Ok(id.is_some())
}

/// Fence reuse of a mutable Area/session until its captured writer has stopped.
pub(crate) async fn require_area_open(tx: &mut dyn TransactionExecutor, area: Uuid) -> Result<()> {
	let work = |kind: &str, table: &str| {
		Expr::col("kind").eq(Expr::value(kind)).and(
			Expr::col("work_id").in_subquery(
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new(table))
					.and_where(Expr::col("area_id").eq(Expr::value(area)))
					.to_owned(),
			),
		)
	};
	let pending: Option<String> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("node_cancellation_jobs"))
			.and_where(work("operation", "core_operations"))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	if pending.is_some() {
		return Err(Error::Conflict("Area cancellation is pending".into()));
	}
	Ok(())
}
async fn stop_operation(f: &Federation, job: &NodeCancellationJob) -> Result<bool> {
	use crate::apps::execution::repositories::operations::Operation;
	let scope = TenancyScope::tenant(&job.tenant)?;
	let operation: Operation = crate::database::native::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("id").eq(Expr::value(job.work_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.in_scope(&scope))
	.await?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			aidash_application::capabilities::withdrawal::stop_captured_writer(
				outside,
				&crate::bootstrap::operation_withdrawal_repository(&f.store, scope.clone()),
				operation.area_id,
				operation.id,
			)
			.await
		},
	))
	.await?;
	// The existing runtime housekeeping owns command ACK and its independent
	// allocation usage journal; a deletion job only observes their durable result.
	let state: (String, serde_json::Value, Option<String>) = crate::database::native::query_as(
		&Query::select()
			.columns([
				Alias::new("state"),
				Alias::new("result"),
				Alias::new("runner_instance"),
			])
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("id").eq(Expr::value(job.work_id)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["state", "result", "runner_instance"])
	.fetch_one(f.store.pool.in_scope(&scope))
	.await?;
	Ok(
		aidash_domain::capabilities::operations::withdrawal::safe_to_erase(
			&state.0,
			&state.1,
			state.2.as_deref(),
		),
	)
}
