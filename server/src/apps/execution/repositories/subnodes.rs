//! Transactional Subnode lifecycle effects.
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::{
	Result as NativeResult, apps::execution::models::subnodes::SubnodeRecord, store::Store,
};
use aidash_application::{Result, ports::subnodes::EndScope};
use aidash_domain::{
	ControlSource, RunControl, RunControlAction,
	subnodes::{EndReason, SubnodeId},
};
use async_trait::async_trait;
use reinhardt::db::orm::Model as _;
use reinhardt::query::{Alias, Expr, ExprTrait, Order, Query};
use serde_json::json;
use uuid::Uuid;

/// The Subnode whose Thread is `thread`. A Subnode is created with its Thread
/// and keeps it, so this needs no lock. Every lock on the row is keyed by this
/// ID: the lock order cannot see that two keys name one row (ADR 0256).
pub(crate) async fn of_thread(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	thread: Uuid,
) -> NativeResult<Option<Uuid>> {
	let records = SubnodeRecord::objects()
		.filter(SubnodeRecord::field_thread_id().eq(thread))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(records.into_iter().next().map(|record| record.id))
}

/// Fence a Thread effect against concurrent dissolution in the same
/// transaction as the effect. Non-Subnode Threads are unaffected.
pub(crate) async fn require_writable(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	thread: Uuid,
) -> NativeResult<()> {
	require_writable_subnode(tx, thread).await.map(|_| ())
}

/// Like [`require_writable`], returning the active Subnode's ID while the
/// caller's transaction holds its `FOR SHARE` row lock.
pub(crate) async fn require_writable_subnode(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	thread: Uuid,
) -> NativeResult<Option<Uuid>> {
	let Some(subnode) = of_thread(&mut *tx, thread).await? else {
		return Ok(None);
	};
	// orm-query-exception: `lock_order` adds the row lock to this query
	let mut query = Query::select();
	query
		.column(Alias::new("state"))
		.from(Alias::new("subnodes"))
		.and_where(Expr::col("id").eq(Expr::value(subnode)));
	if let Some(row) = lock_order::query_optional(
		tx,
		LockResource::Subnodes,
		vec![LockKey::Uuid(subnode)],
		LockMode::Share,
		None,
		query,
		None,
	)
	.await?
	{
		let state: String = row
			.try_get("state")
			.map_err(|_| crate::Error::Internal("a Subnode has no state".into()))?;
		if state != "active" {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		return Ok(Some(subnode));
	}
	Ok(None)
}

/// Wait for any admitted Subnode Runner write whose database transaction was
/// released around external I/O to finish and settle before ending `subnode`
/// (ADR 0110, ADR 0234).
pub(crate) async fn wait_in_flight_writes(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	subnode: Uuid,
) -> NativeResult<()> {
	let args = vec![crate::database::authority_change::subnode_in_flight_flag(
		subnode,
	)];
	if crate::database::sweep::active() {
		if !lock_order::try_advisory_xact(
			tx,
			LockResource::AdvisorySubnodeInFlight,
			LockKey::Uuid(subnode),
			args,
		)
		.await?
		{
			use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
			return Err(crate::Error::Framework(
				DatabaseError::new(
					DatabaseErrorKind::Transaction,
					"Subnode has an in-flight Runner write",
				)
				.with_code("55P03")
				.into(),
			));
		}
		return Ok(());
	}
	lock_order::advisory_xact_late(
		tx,
		LockResource::AdvisorySubnodeInFlight,
		LockKey::Uuid(subnode),
		args,
	)
	.await
}

/// Everything an end locks before it appends its first event: the creating
/// Run's row, all descendant Subnodes and their member Runs. A caller that appends
/// an event before it reaches `control_for_creator` calls this ahead of that
/// event; one that has not may rely on `control_for_creator`.
pub(crate) async fn lock_for_end(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	creator: Uuid,
) -> NativeResult<()> {
	lock_control(tx, creator, LockMode::NoKeyUpdate).await?;
	aidash_application::subnodes::lock_end(&mut NativeCascade { tx }, creator).await?;
	Ok(())
}

/// Locks the active Subnodes that `creators` made and returns each with its
/// Thread. The caller holds the creating Runs, so no Subnode joins the set
/// meanwhile. A write in a Subnode keeps a shared lock until it commits: this
/// waits for it unless a later lock is held already (ADR 0256). A caller with
/// several creators passes them all at once, or a lower ID would come late.
pub(crate) async fn lock_active(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	creators: &[Uuid],
) -> NativeResult<Vec<(SubnodeId, Uuid)>> {
	let mut ids: Vec<Uuid> = SubnodeRecord::objects()
		.filter(SubnodeRecord::field_creator_run_id().is_in(creators.to_vec()))
		.filter(SubnodeRecord::field_state().eq("active".to_owned()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.into_iter()
		.map(|record| record.id)
		.collect();
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	ids.sort_unstable();
	// orm-query-exception: `lock_order` adds the row locks to this query
	let mut query = Query::select();
	query
		.columns(["id", "thread_id"].map(Alias::new))
		.from(Alias::new("subnodes"))
		.and_where(Expr::col("id").is_in(ids.iter().map(|id| Expr::value(*id))))
		.and_where(Expr::col("state").eq("active"))
		.order_by(Alias::new("id"), Order::Asc);
	let active: Vec<(SubnodeId, Uuid)> = lock_order::late::query_all(
		tx,
		LockResource::Subnodes,
		ids.into_iter().map(LockKey::Uuid).collect(),
		LockMode::Update,
		query,
		None,
	)
	.await?
	.into_iter()
	.map(|row| Ok((SubnodeId(row.try_get("id")?), row.try_get("thread_id")?)))
	.collect::<NativeResult<_>>()?;
	for (id, _) in &active {
		wait_in_flight_writes(tx, id.0).await?;
	}
	Ok(active)
}

async fn lock_control(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
	lock: LockMode,
) -> NativeResult<Option<(String, String)>> {
	let mut query = Query::select();
	query
		.columns(["control", "control_source"].map(Alias::new))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run)));
	let row = lock_order::query_optional(
		tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		lock,
		Some(NonBlocking::Nowait),
		query,
		None,
	)
	.await?;
	row.map(|row| Ok((row.try_get("control")?, row.try_get("control_source")?)))
		.transpose()
}

/// Check for a Safety Stop with the Run locked until the caller's transaction ends.
pub(crate) async fn safety_paused(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
	lock: LockMode,
) -> NativeResult<bool> {
	Ok(lock_control(tx, run, lock)
		.await?
		.is_some_and(|(control, source)| {
			control == RunControl::Paused.as_str()
				&& source == ControlSource::DeploymentAdministrator.as_str()
		}))
}

/// Whether a cancellation by `source` that cascades from the parent leaves this
/// child paused for the authority that paused it (ADR 0227).
pub(super) async fn protected_child(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
	source: ControlSource,
) -> NativeResult<bool> {
	let Some((control, origin)) = lock_control(tx, run, LockMode::NoKeyUpdate).await? else {
		return Ok(false);
	};
	// No pause outranks a Safety Stop, so its cancellation ends every member
	// (ADR 0101, ADR 0110). A weaker caller leaves a stronger pause in place.
	if control != RunControl::Paused.as_str() || source == ControlSource::DeploymentAdministrator {
		return Ok(false);
	}
	let human_parent = source == ControlSource::Tenant;
	Ok(origin == ControlSource::DeploymentAdministrator.as_str()
		|| (!human_parent && origin == ControlSource::Tenant.as_str())
		|| super::interventions::summaries(tx, &[run])
			.await?
			.get(&run)
			.is_some_and(|s| s.protection.protects(human_parent)))
}

/// A Tenant resume only propagates when it releases a Safety Stop pause.
pub(crate) async fn lock_for_resume(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	creator: Uuid,
) -> NativeResult<bool> {
	let cascade = lock_control(tx, creator, LockMode::NoKeyUpdate)
		.await?
		.is_some_and(|(control, source)| {
			control == RunControl::Paused.as_str()
				&& source == ControlSource::DeploymentAdministrator.as_str()
		});
	if cascade {
		aidash_application::subnodes::lock_end(&mut NativeCascade { tx }, creator).await?;
	}
	Ok(cascade)
}

pub(crate) struct Cascade<'a> {
	pub store: &'a Store,
	pub tx: &'a mut dyn reinhardt::db::backends::TransactionExecutor,
}
#[async_trait]
impl EndScope for Cascade<'_> {
	async fn active_subnodes(&mut self, creator: Uuid) -> Result<Vec<(SubnodeId, Uuid)>> {
		NativeCascade { tx: self.tx }.active_subnodes(creator).await
	}
	async fn mark_ended(&mut self, id: SubnodeId, thread: Uuid, reason: EndReason) -> Result<()> {
		let reason = serde_json::to_value(reason)?;
		let reason = reason.as_str().ok_or_else(|| {
			aidash_application::Error::Invalid("invalid Subnode end reason".into())
		})?;
		lock_order::execute_update_for_mode(
			&mut *self.tx,
			LockResource::Subnodes,
			vec![LockKey::Uuid(id.0)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value(Alias::new("state"), "dissolved")
					.value_expr(Alias::new("ended_at"), Expr::current_timestamp())
					.value(Alias::new("ended_reason"), reason)
					.and_where(Expr::col("id").eq(Expr::value(id.0)));
			},
		)
		.await?;
		self.store
			.event_in_executor(
				self.tx,
				Some(thread),
				"subnode.dissolved",
				json!({"subnode_id":id.0,"reason":reason}),
			)
			.await?;
		Ok(())
	}
	async fn member_runs(&mut self, thread: Uuid, resuming: bool) -> Result<Vec<(Uuid, bool)>> {
		NativeCascade { tx: self.tx }
			.member_runs(thread, resuming)
			.await
	}
	async fn control_run(
		&mut self,
		run: Uuid,
		action: RunControlAction,
		source: ControlSource,
	) -> Result<()> {
		// Preserve the control revision of an existing Safety Stop. A direct
		// stop's receipt identifies the paused branch during a later resume.
		let skip = match action {
			RunControlAction::Pause => safety_paused(self.tx, run, LockMode::NoKeyUpdate).await?,
			RunControlAction::Resume => !safety_paused(self.tx, run, LockMode::NoKeyUpdate).await?,
			RunControlAction::Cancel => protected_child(self.tx, run, source).await?,
		};
		if skip {
			return Ok(());
		}
		self.store
			.control_one_in_as(self.tx, run, action, source)
			.await?;
		Ok(())
	}
}

/// The same cascade when a native compound transaction owns an erased
/// executor rather than Store's concrete transaction wrapper.
pub(crate) struct NativeCascade<'a> {
	pub tx: &'a mut dyn reinhardt::db::backends::TransactionExecutor,
}
#[async_trait]
impl EndScope for NativeCascade<'_> {
	async fn active_subnodes(&mut self, creator: Uuid) -> Result<Vec<(SubnodeId, Uuid)>> {
		Ok(lock_active(self.tx, &[creator]).await?)
	}
	async fn mark_ended(&mut self, id: SubnodeId, thread: Uuid, reason: EndReason) -> Result<()> {
		let value = serde_json::to_value(reason)?;
		let reason = value.as_str().ok_or_else(|| {
			aidash_application::Error::Invalid("invalid Subnode end reason".into())
		})?;
		lock_order::execute_update_for_mode(
			self.tx,
			LockResource::Subnodes,
			vec![LockKey::Uuid(id.0)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value(Alias::new("state"), "dissolved")
					.value_expr(Alias::new("ended_at"), Expr::current_timestamp())
					.value(Alias::new("ended_reason"), reason)
					.and_where(Expr::col("id").eq(Expr::value(id.0)));
			},
		)
		.await?;
		crate::apps::execution::models::event_records::append(
			self.tx,
			Some(thread),
			"subnode.dissolved",
			json!({"subnode_id":id.0,"reason":reason}),
		)
		.await?;
		Ok(())
	}
	async fn member_runs(&mut self, thread: Uuid, resuming: bool) -> Result<Vec<(Uuid, bool)>> {
		let run = Alias::new("r");
		let controllable = Expr::col("phase")
			.is_not_in(["COMPLETED", "FAILED", "CANCELLED"])
			.and(Expr::col("control").ne("CANCELLED"));
		// Subnodes outlive a completed creator, so keep walking through ended
		// members when they still have active descendants of their own.
		let creates_subnodes = Expr::exists(
			Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("creator_run_id").equals((run.clone(), Alias::new("id"))))
				.and_where(Expr::col("state").eq("active"))
				.to_owned(),
		);
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.expr_as(controllable.clone(), Alias::new("controllable"))
			.from_as(Alias::new("task_executions"), run.clone())
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(controllable.clone().or(creates_subnodes))
			.order_by(Alias::new("id"), Order::Asc);
		if resuming {
			// The receipt holds the revision immediately before the stop.
			let direct_pause = Expr::exists(
				Query::select()
					.expr(Expr::value(1_i32))
					.from(Alias::new("run_safety_stops"))
					.and_where(Expr::col("run_id").equals((run.clone(), Alias::new("id"))))
					.and_where(Expr::col("tenant").equals((run.clone(), Alias::new("tenant"))))
					.and_where(Expr::col("action").eq("pause"))
					.and_where(Expr::col("outcome").eq("accepted"))
					.and_where(
						Expr::col("expected_control_revision").eq(Expr::col((
							run,
							Alias::new("control_revision"),
						))
						.sub(1_i64)),
					)
					.to_owned(),
			);
			query.and_where(controllable.and(direct_pause).not());
		}
		let rows = lock_order::query_all(
			self.tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(thread)],
			LockMode::NoKeyUpdate,
			Some(NonBlocking::Nowait),
			query,
			None,
			Some("id"),
		)
		.await?;
		rows.into_iter()
			.map(|row| Ok((row.try_get("id")?, row.try_get("controllable")?)))
			.collect()
	}
	async fn control_run(
		&mut self,
		run: Uuid,
		action: RunControlAction,
		source: ControlSource,
	) -> Result<()> {
		// This is the cancellation-only branch of Store's control path. It is
		// needed for native multi-party transaction executors, and preserves
		// the same control revision, Safety Stop provenance, preview shutdown,
		// input-ledger fence and execution.control event.
		if action != RunControlAction::Cancel {
			return Err(aidash_application::Error::Invalid(
				"native terminal cascade only cancels".into(),
			));
		}
		if protected_child(self.tx, run, source).await? {
			return Ok(());
		}
		crate::apps::execution::models::Run::worker_context(self.tx).await?;
		let row = lock_order::execute_update_returning_optional(
			self.tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(run)],
			LockMode::NoKeyUpdate,
			|update| {
				update
					.value(Alias::new("control"), "CANCELLED")
					.value(Alias::new("control_source"), source.as_str())
					.value_expr(
						Alias::new("control_revision"),
						Expr::col("control_revision").add(Expr::value(1_i64)),
					)
					.value_expr(
						Alias::new("revision"),
						Expr::col("revision").add(Expr::value(1_i64)),
					)
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
					.and_where(Expr::col("control").ne("CANCELLED"))
					.returning([Alias::new("thread_id")]);
			},
		)
		.await?
		.ok_or_else(|| {
			aidash_application::Error::Conflict("member Run is already terminal".into())
		})?;
		let thread: Uuid = row
			.try_get("thread_id")
			.map_err(|_| crate::Error::Internal("a Subnode member row has no Thread".into()))?;
		crate::apps::execution::repositories::interventions::transition(
			self.tx,
			run,
			aidash_domain::intervention::Recovery::Automatic,
			"",
		)
		.await?
		.defer_to_sweep();
		crate::apps::execution::models::HumanRequest::close_for_run(self.tx, run).await?;
		crate::apps::execution::repositories::live_previews::mark_stopped_for_run(
			self.tx,
			run,
			aidash_domain::preview::live::StopReason::RunCancelled,
		)
		.await?;
		crate::apps::execution::models::event_records::append_run(
			self.tx,
			run,
			Some(thread),
			"execution.control",
			json!({"run_id":run,"action":action,"source":source}),
		)
		.await?;
		Ok(())
	}
}
