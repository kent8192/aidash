//! Run transition boundary. The caller already owns the Run row. No Card,
//! Task, recipient or inbox lock is acquired here (ADR 0227 I-1, I-2).
use crate::{Error, Result, database::native};
use aidash_domain::intervention::{Intervention, Protection, Recovery, State, Summary};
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

pub(crate) async fn apply_effect(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	effect: &aidash_domain::run_state::InterventionEffect,
) -> Result<Option<(String, Uuid)>> {
	use aidash_domain::run_state::InterventionEffect;
	match effect {
		InterventionEffect::Keep => Ok(None),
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
) -> Result<Option<(String, Uuid)>> {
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
			if let Recovery::NeedsDecision(kind) = decision
				&& row.try_get::<String>("kind")? == label(kind)?
			{
				return Ok(None);
			}
			open = Some(row.try_get::<Uuid>("intervention_id")?);
		}
	}
	if open.is_none() && decision == Recovery::Automatic {
		return Ok(None);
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
	if let Recovery::NeedsDecision(kind) = decision {
		let record = Intervention {
			run_id: run,
			generation: generation
				.checked_add(1)
				.ok_or_else(|| Error::Conflict("Intervention generation exhausted".into()))?,
			state: State::Open,
			summary: kind.summary(Uuid::new_v4(), child),
			detail: detail.into(),
		};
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
	Ok(card.map(|card| (tenant, card)))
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
			.map_or(Protection::None, |s| s.protection),
	};
	Ok(policy.protects(parent))
}

/// Called before a destructive Task transition, never from a projection.
pub(crate) async fn task_protected(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	parent: bool,
) -> Result<bool> {
	let ids = native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(Expr::col("phase").is_not_in(["FAILED", "COMPLETED", "CANCELLED"]))
			.order_by("id", Order::Asc)
			.lock(reinhardt::query::LockType::NoKeyUpdate)
			.lock_behavior(reinhardt::query::LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	for id in ids {
		let current = crate::apps::execution::models::RunInput::read_run(tx, id).await?;
		if protected(tx, &current, parent).await? {
			return Ok(true);
		}
	}
	Ok(false)
}
