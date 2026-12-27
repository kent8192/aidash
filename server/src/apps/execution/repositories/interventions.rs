//! Run transition boundary. The caller already owns the Run row. No Card,
//! Task, recipient or inbox lock is acquired here (ADR 0227 I-1, I-2).
use crate::{
	Error, Result,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native,
	},
};
use aidash_domain::{
	Run, RunControl,
	intervention::{Intervention, Kind, Protection, Recovery, State, Summary},
	run_state::{
		HumanWaitKind, IdentityAutoRecoveryKind, PauseOwner, RunActivity, WaitKind, WaitResolver,
	},
};
use reinhardt::{
	db::backends::TransactionExecutor,
	query::{
		Alias, Expr, ExprTrait, Func, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	},
};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) async fn route(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> Result<(String, Option<Uuid>, bool)> {
	let row = native::query(
		&Query::select()
			.column(("task_executions", "tenant"))
			.expr_as(
				Func::coalesce(vec![
					Expr::col(("tasks", "node_handoff_card_id")).into(),
					Expr::col(("threads", "card_thread_id")).into(),
					Expr::col(("threads", "id")).into(),
				]),
				Alias::new("card"),
			)
			.expr_as(
				Expr::col(("tasks", "parent_id"))
					.is_not_null()
					.or(Expr::col(("threads", "card_thread_id")).is_not_null())
					.or(Expr::col(("tasks", "node_handoff_card_id")).is_not_null()),
				Alias::new("child"),
			)
			.from("task_executions")
			.left_join(
				"tasks",
				Expr::col(("tasks", "id"))
					.equals(("task_executions", "task_id"))
					.and(Expr::col(("tasks", "tenant")).equals(("task_executions", "tenant"))),
			)
			.left_join(
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	let mut card: Option<Uuid> = row.try_get("card")?;
	let child: bool = row.try_get("child")?;
	// A Task Plan member's Thread points at its Subnode, which in turn
	// points at the Root Thread. The Conductor lives on that Root.
	if let Some(id) = card.filter(|_| child) {
		let parent = native::query_scalar::<Option<Uuid>>(
			&Query::select()
				.column("card_thread_id")
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?
		.flatten();
		card = parent.or(card);
	}
	let conducted = if let Some(card) = card.filter(|_| child) {
		native::query_scalar::<bool>(
			&Query::select()
				.column("conducted")
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(card)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await?
		.unwrap_or(false)
	} else {
		false
	};
	Ok((row.try_get("tenant")?, card, conducted))
}

fn label<T: serde::Serialize>(value: T) -> Result<String> {
	serde_json::to_value(value)?
		.as_str()
		.map(str::to_owned)
		.ok_or_else(|| Error::Internal("invalid Intervention label".into()))
}

/// Post-commit Card Writer wakes accumulated inside a Run transition transaction.
///
/// Marked `#[must_use]` so callers cannot silently drop wakes after committing
/// a `card_intervention_requests` handoff (ADR 0231 §2).
#[must_use = "deliver post-commit Card Writer wakes after committing the transaction"]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PostCommitWakes(Vec<(String, Uuid)>);

impl PostCommitWakes {
	pub(crate) fn empty() -> Self {
		Self(Vec::new())
	}

	pub(crate) fn single(wake: Option<(String, Uuid)>) -> Self {
		Self(wake.into_iter().collect())
	}

	pub(crate) fn extend(&mut self, other: Self) {
		self.0.extend(other.0);
	}

	pub(crate) fn deliver(self, store: &crate::store::Store) {
		for (tenant, card) in self.0 {
			if let Ok(scope) = aidash_application::tenancy::TenancyScope::tenant(&tenant) {
				super::settle::wake_interventions(store, scope, card);
			}
		}
	}

	pub(crate) fn cards(&self) -> Vec<Uuid> {
		self.0.iter().map(|(_, card)| *card).collect()
	}

	/// Rely on the 5-second Card Writer sweep when the caller lacks a Store
	/// or its database role cannot run the Card Writer.
	pub(crate) fn defer_to_sweep(self) {}
}

pub(crate) async fn apply_effect(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	effect: &aidash_domain::run_state::InterventionEffect,
) -> Result<PostCommitWakes> {
	use aidash_domain::run_state::InterventionEffect;
	match effect {
		InterventionEffect::Keep => Ok(PostCommitWakes::empty()),
		InterventionEffect::Open { kind, detail }
		| InterventionEffect::Supersede { kind, detail } => {
			transition(tx, run, Recovery::NeedsDecision(*kind), detail).await
		}
		InterventionEffect::Resolve => transition(tx, run, Recovery::Automatic, "").await,
	}
}

pub(crate) async fn transition(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	decision: Recovery,
	detail: &str,
) -> Result<PostCommitWakes> {
	transition_with_id(tx, run, decision, detail, None)
		.await
		.map(|(_, wake)| wake)
}

pub(crate) async fn transition_with_id(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	decision: Recovery,
	detail: &str,
	preferred_id: Option<Uuid>,
) -> Result<(Option<Uuid>, PostCommitWakes)> {
	let previous = native::query(
		&Query::select()
			.columns(["intervention_id", "generation", "state", "kind"].map(Alias::new))
			.from("run_interventions")
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.order_by("generation", Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	let mut generation = 0;
	let mut open = None;
	if let Some(row) = previous {
		generation = row.try_get::<i64>("generation")?;
		if row.try_get::<String>("state")? == "open" {
			let existing_id = row.try_get::<Uuid>("intervention_id")?;
			if let Recovery::NeedsDecision(kind) = decision
				&& row.try_get::<String>("kind")? == label(kind)?
			{
				return Ok((Some(existing_id), PostCommitWakes::empty()));
			}
			open = Some(existing_id);
		}
	}
	if open.is_none() && decision == Recovery::Automatic {
		return Ok((None, PostCommitWakes::empty()));
	}
	let (tenant, card, child) = route(tx, run).await?;
	// A root or direct Run is visible through the Run projection alone.
	// Never consume a Card turn or send its own notice back to a Conductor.
	let card = card.filter(|_| child);
	if let Some(id) = open {
		let state = if decision == Recovery::Automatic {
			State::Resolved
		} else {
			State::Superseded
		};
		native::query(
			&Query::update()
				.table("run_interventions")
				.value("state", label(state)?)
				.and_where(Expr::col("intervention_id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		enqueue(tx, &tenant, card, run, id, generation, state).await?;
	}
	let mut opened_id = None;
	if let Recovery::NeedsDecision(kind) = decision {
		let id = preferred_id.unwrap_or_else(Uuid::new_v4);
		let record = Intervention {
			run_id: run,
			generation: generation
				.checked_add(1)
				.ok_or_else(|| Error::Conflict("Intervention generation exhausted".into()))?,
			state: State::Open,
			summary: kind.summary(id, child),
			detail: detail.into(),
		};
		opened_id = Some(record.summary.intervention_id);
		let s = &record.summary;
		let mut insert = Query::insert();
		insert
			.into_table("run_interventions")
			.columns(
				[
					"intervention_id",
					"tenant",
					"run_id",
					"generation",
					"state",
					"kind",
					"origin",
					"protection",
					"resolvers",
					"detail",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				Expr::value(s.intervention_id).into(),
				Expr::value(tenant.clone()).into(),
				Expr::value(run).into(),
				Expr::value(record.generation).into(),
				Expr::value(label(record.state)?).into(),
				Expr::value(label(s.kind)?).into(),
				Expr::value(s.origin.as_str()).into(),
				Expr::value(label(s.protection)?).into(),
				Expr::value(serde_json::to_value(&s.resolvers)?).into(),
				Expr::value(record.detail).into(),
			])
			.expect("one value per column");
		native::query(&insert.to_string(PostgresQueryBuilder))
			.execute(&mut *tx)
			.await?;
		enqueue(
			tx,
			&tenant,
			card,
			run,
			s.intervention_id,
			record.generation,
			record.state,
		)
		.await?;
	}
	Ok((
		opened_id,
		PostCommitWakes::single(card.map(|card| (tenant, card))),
	))
}

/// Remove the texts of an ended Run's Interventions, for its erasure. The
/// caller owns the Run row, so no transition writes one meanwhile.
pub(crate) async fn erase_details(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<()> {
	// orm-query-exception: the ORM updates by filter only on an `OrmExecutor`
	native::query(
		&Query::update()
			.table("run_interventions")
			.value("detail", "[erased]")
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// Non-locking MVCC check for an open Intervention of a specific kind (ADR 0231 §2).
pub(crate) async fn has_open_kind(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	kind: Kind,
) -> Result<bool> {
	let row = native::query_scalar::<Uuid>(
		&Query::select()
			.column("intervention_id")
			.from("run_interventions")
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("state").eq("open"))
			.and_where(Expr::col("kind").eq(label(kind)?))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(row.is_some())
}

/// Shared by fenced saves and receiver projections. A deletion owns the
/// pause even if an earlier Intervention is still open.
pub(crate) async fn pause_owner(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	wait_kind: Option<WaitKind>,
	intervention: Option<&Summary>,
	refresh_enabled: bool,
) -> Result<Option<PauseOwner>> {
	let deletion = native::query_scalar::<Uuid>(
		&Query::select()
			.expr(Expr::cust("(pending->>'tenant_deletion')::uuid"))
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::cust("pending->>'tenant_deletion' IS NOT NULL"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;

	let owner = PauseOwner::from_persisted(deletion, intervention.map(|s| s.kind));
	if owner.is_none()
		&& wait_kind == Some(WaitKind::IdentityStatus)
		&& refresh_enabled
		&& refreshable_origin(tx, id).await?
	{
		return Ok(Some(PauseOwner::IdentityAutoRecovery {
			kind: IdentityAutoRecoveryKind::IdentityRefresh,
		}));
	}
	Ok(owner)
}

/// Verify in the same transaction that a saved Run's [`WaitResolver`] is backed
/// by its required durable trigger row (ADR 0231 §2).
pub(crate) async fn verify_wait_resolver(
	tx: &mut dyn TransactionExecutor,
	run: &Run,
	deployment: &str,
	refresh_enabled: bool,
) -> Result<RunActivity> {
	if run.phase().is_terminal() {
		return Ok(RunActivity::Terminal { phase: run.phase() });
	}
	let wait_kind = run.causes.current_wait.as_ref().map(|wait| wait.kind);
	let pause_owner = if run.control == RunControl::Paused {
		let summary = summaries(tx, &[run.id]).await?.remove(&run.id);
		pause_owner(tx, run.id, wait_kind, summary.as_ref(), refresh_enabled).await?
	} else {
		None
	};
	let activity = run.activity(pause_owner)?;
	verify_wait_backing(tx, run.id, &run.state, run.is_local(deployment)).await?;
	if let RunActivity::Suspended(resolver) = &activity {
		match resolver {
			WaitResolver::Intervention { intervention } => {
				if !has_open_kind(tx, run.id, *intervention).await? {
					return Err(Error::Conflict(format!(
						"Run {} missing open {intervention:?} Intervention",
						run.id
					)));
				}
			}
			WaitResolver::CardSettle { request_id } => {
				// The Card Writer settles only the request the Run names, so
				// another generation's row is no owner of this wait.
				let exists = native::query_scalar::<Uuid>(
					&Query::select()
						.column("run_id")
						.from("settle_requests")
						.and_where(Expr::col("failed_at").is_null())
						.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
						.and_where(Expr::col("request_id").eq(Expr::value(*request_id)))
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut *tx)
				.await?
				.is_some();
				if !exists {
					return Err(Error::Conflict(format!(
						"Run {} entered CardSettle wait without settle_requests row {request_id:?}",
						run.id
					)));
				}
			}
			WaitResolver::AwaitingConductorDecision { request_id }
			| WaitResolver::PendingConductorDelivery { request_id } => {
				let pending = matches!(resolver, WaitResolver::PendingConductorDelivery { .. });
				if !crate::authorization::execution::conductor::requests::backs_participant_wait(
					&mut *tx,
					run,
					*request_id,
					pending,
				)
				.await?
				{
					return Err(Error::Conflict(format!(
						"Run {} waits on Conductor Request {request_id} that its Card's ledger does not back",
						run.id
					)));
				}
			}
			WaitResolver::TenantDeletion { deletion_id } => {
				let exists = native::query_scalar::<Uuid>(
					&Query::select()
						.column("id")
						.from("tenant_deletions")
						.and_where(Expr::col("id").eq(Expr::value(*deletion_id)))
						.and_where(Expr::col("restored_at").is_null())
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut *tx)
				.await?
				.is_some();
				if !exists {
					return Err(Error::Conflict(format!(
						"Run {} entered TenantDeletion wait without active tenant_deletions row {deletion_id}",
						run.id
					)));
				}
			}
			_ => {}
		}
	}
	Ok(activity)
}

pub(crate) async fn refreshable_origin(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> Result<bool> {
	Ok(native::query_scalar::<Uuid>(
		&Query::select()
			.column("run_id")
			.from("dashboard_execution_origins")
			.inner_join(
				"dashboard_identities",
				Expr::col("identity_id").equals(("dashboard_identities", "id")),
			)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("disabled_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?
	.is_some())
}

/// Validate the preserved continuation independently of any overlaid pause.
/// Resume transitions open an undated allowance Intervention atomically.
pub(crate) async fn verify_wait_backing(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	state: &aidash_domain::run_state::RunState,
	local: bool,
) -> Result<()> {
	let aidash_domain::run_state::RunState::Waiting(wait) = state else {
		return Ok(());
	};
	match &wait.resolver(false) {
		WaitResolver::CompletionReview { review_id } if local => {
			if super::completion_reviews::read(tx, *review_id)
				.await?
				.run_id != run
			{
				return Err(Error::Conflict(
					"Completion Review belongs to a different Run".into(),
				));
			}
		}
		WaitResolver::HumanRequest {
			request_id,
			human: HumanWaitKind::Question | HumanWaitKind::Reconciliation,
			..
		} if local => {
			let exists = native::query_scalar::<Uuid>(
				&Query::select()
					.column("id")
					.from("human_requests")
					.and_where(Expr::col("id").eq(Expr::value(*request_id)))
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
			.is_some();
			if !exists {
				return Err(Error::Conflict(format!(
					"Run {} entered HumanRequest wait without human_requests row {request_id}",
					run
				)));
			}
		}
		WaitResolver::CapabilityApproval { approval_id } => {
			let exists = native::query_scalar::<Uuid>(
				&Query::select()
					.column(("core_records", "id"))
					.from("core_records")
					.inner_join(
						"task_executions",
						Expr::col(("task_executions", "tenant")).equals(("core_records", "tenant")),
					)
					.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run)))
					.and_where(
						Expr::col(("core_records", "kind"))
							.is_in(aidash_application::capabilities::approvals::KINDS),
					)
					.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
						"(core_records.data->>'run_id' = ?)".into(),
						vec![Expr::value(run.to_string()).into()],
					))
					.and_where(Expr::col(("core_records", "id")).eq(Expr::value(*approval_id)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
			.is_some();
			if !exists {
				return Err(Error::Conflict(format!(
					"Run {} entered CapabilityApproval wait without core_records row {approval_id}",
					run
				)));
			}
		}
		WaitResolver::Operation { operation_id, .. } => {
			let exists = native::query_scalar::<Uuid>(
				&Query::select()
					.column("id")
					.from("core_operations")
					.and_where(Expr::col("id").eq(Expr::value(*operation_id)))
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
			.is_some();
			if !exists {
				return Err(Error::Conflict(format!(
					"Run {} entered Operation wait without core_operations row {operation_id}",
					run
				)));
			}
		}
		WaitResolver::ProfileHold {
			hold_id,
			hold_generation,
			..
		} => {
			let exists = native::query_scalar::<Uuid>(
				&Query::select()
					.column("id")
					.from("external_agent_profile_waits")
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.and_where(Expr::col("hold_id").eq(Expr::value(*hold_id)))
					.and_where(Expr::col("hold_generation").eq(Expr::value(
						i64::try_from(*hold_generation).unwrap_or(i64::MAX),
					)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
			.is_some();
			if !exists {
				return Err(Error::Conflict(format!(
					"Run {run} entered ProfileHold wait without external_agent_profile_waits row for {hold_id}"
				)));
			}
		}
		_ => {}
	}
	Ok(())
}

async fn enqueue(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	card: Option<Uuid>,
	run: Uuid,
	id: Uuid,
	generation: i64,
	state: State,
) -> Result<()> {
	let mut insert = Query::insert();
	insert
		.into_table("card_intervention_requests")
		.columns(
			[
				"id",
				"tenant",
				"run_id",
				"intervention_id",
				"generation",
				"change_kind",
				"card_id",
				"obsolete",
			]
			.map(Alias::new),
		)
		.values_expr(vec![
			Expr::value(Uuid::new_v4()).into(),
			Expr::value(tenant).into(),
			Expr::value(run).into(),
			Expr::value(id).into(),
			Expr::value(generation).into(),
			Expr::value(label(state)?).into(),
			Expr::value(card).into(),
			Expr::value(false).into(),
		])
		.expect("one value per column");
	native::query(&insert.to_string(PostgresQueryBuilder))
		.execute(tx)
		.await?;
	Ok(())
}

/// Non-locking projection. Never select detail into a shared response.
pub(crate) async fn summaries(
	tx: &mut dyn TransactionExecutor,
	runs: &[Uuid],
) -> Result<BTreeMap<Uuid, Summary>> {
	if runs.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows = native::query(
		&Query::select()
			.columns(
				[
					"run_id",
					"intervention_id",
					"kind",
					"origin",
					"protection",
					"resolvers",
				]
				.map(Alias::new),
			)
			.from("run_interventions")
			.and_where(Expr::col("run_id").is_in(runs.iter().copied().map(Expr::value)))
			.and_where(Expr::col("state").eq("open"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	rows.into_iter()
		.map(|row| {
			Ok((
				row.try_get("run_id")?,
				Summary {
					intervention_id: row.try_get("intervention_id")?,
					kind: serde_json::from_value(row.try_get::<String>("kind")?.into())?,
					origin: serde_json::from_value(row.try_get::<String>("origin")?.into())?,
					protection: serde_json::from_value(
						row.try_get::<String>("protection")?.into(),
					)?,
					resolvers: serde_json::from_value(row.try_get("resolvers")?)?,
				},
			))
		})
		.collect()
}

/// Apply the same safe projection to an already visibility-filtered page.
pub(crate) async fn listed(
	tx: &mut dyn TransactionExecutor,
	runs: &mut [aidash_domain::RunSummary],
) -> Result<()> {
	let ids = runs.iter().map(|r| r.id).collect::<Vec<_>>();
	let mut open = summaries(tx, &ids).await?;
	for run in runs {
		run.intervention = open.remove(&run.id);
	}
	Ok(())
}

pub(crate) async fn protected(
	tx: &mut dyn TransactionExecutor,
	run: &crate::domain::Run,
	parent: bool,
) -> Result<bool> {
	use aidash_domain::{ControlSource, RunControl};
	if run.control != RunControl::Paused {
		return Ok(false);
	}
	let policy = match run.control_source {
		ControlSource::DeploymentAdministrator => Protection::Safety,
		ControlSource::Tenant => Protection::Human,
		ControlSource::System => summaries(tx, &[run.id])
			.await?
			.get(&run.id)
			.map(|s| s.protection)
			.unwrap_or_else(|| {
				// Preserve pre-0317 typed Budget Hard Limit stops that have no
				// run_interventions row yet (ADR 0227 §4). Never inspect display
				// prose (ADR 0226).
				if run.recovery.egress_budget_paused {
					Protection::Budget
				} else {
					Protection::None
				}
			}),
	};
	Ok(policy.protects(parent))
}

/// Called before a destructive Task transition, never from a projection.
pub(crate) async fn task_protected(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	parent: bool,
) -> Result<bool> {
	let ids = lock_order::locked_ids(
		&mut *tx,
		LockResource::TaskExecutions,
		vec![LockKey::All],
		LockMode::NoKeyUpdate,
		Some(NonBlocking::Nowait),
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(Expr::col("phase").is_not_in(["FAILED", "COMPLETED", "CANCELLED"]))
			.order_by("id", Order::Asc)
			.to_owned(),
		"id",
	)
	.await?;
	for id in ids {
		let current = crate::apps::execution::models::RunInput::read_run(tx, id).await?;
		if protected(tx, &current, parent).await? {
			return Ok(true);
		}
	}
	Ok(false)
}
