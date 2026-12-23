//! Explicit compliance erasure is independent of the archive deadline.
//!
//! The first commit is a permanent read fence. Whatever a crash leaves undone is
//! marked by `erasure_pending` or `purge_pending`, and journal maintenance resumes
//! it. Every step can run again.
//!
//! A Run that read the journal, or worked from it, holds a copy in its own
//! context, so its journal is erased in the same way. A Run that has not ended is
//! cancelled first, and its worker settles its Task and the work that waits for
//! it. Its evidence is redacted after that.
use super::archive::{JOURNALS, locked, update};
use crate::{
	Error, Result,
	apps::{
		execution::{
			capabilities::models::CoreOperations,
			models::subnode_journal::{JournalItem, Stream},
			repositories::external_agent_history,
		},
		knowledge::repositories::{closing_prefixes, memory_documents::phase2, purge},
	},
	authorization::execution::conductor::{settlement, work_queues},
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native::{self, Transaction},
		provider_io,
	},
	store::Store,
};
use aidash_application::{OutsideTx, tenancy::TenancyScope};
use aidash_domain::{
	ControlSource, RunControlAction, RunPhase,
	context::{Context, lifecycle::JournalState},
	run_state::RecoveryState,
	topology::{QueueItemStatus, journal::ErasedItem},
};
use chrono::{Duration, Utc};
use reinhardt::query::{
	Condition, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

/// How long the workers get to end a cancelled Run before the next look.
const SETTLING: i64 = 10;

/// How long an operation that outlasts its Run gets before the next look.
pub(super) const UNSETTLED: i64 = 300;

/// A Work Queue item that the Run worked on.
struct Item {
	stream: Stream,
	queue: String,
	item: String,
	settled: bool,
	/// What the item's own row states. Other work can quote it.
	results: Vec<String>,
	error: Option<String>,
}

impl Store {
	/// Trusted compliance entry point. The caller supplies the authorized Tenant;
	/// the Tenant-scoped lock also rejects a foreign Run before any side effect.
	///
	/// When this returns, nobody can read the journal any more. The rest may still
	/// wait for Runs to end, and then journal maintenance completes it.
	pub async fn erase_run_journal(&self, tenant: &str, run: Uuid) -> Result<()> {
		let store = self.clone();
		let tenant = tenant.to_owned();
		provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				let scope = TenancyScope::tenant(&tenant)?;
				store
					.pool
					.scoped_with(outside, &scope, async |tx| tombstone(tx, run).await)
					.await?;
				store.finish_erasure(outside, &tenant, run).await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	/// Take an erasure as far as it can go now.
	pub(super) async fn finish_erasure(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		run: Uuid,
	) -> Result<()> {
		let scope = TenancyScope::tenant(tenant)?;
		let pending = self
			.pool
			.scoped_with(outside, &scope, async |tx| {
				let row = locked(tx, run, LockMode::NoKeyUpdate).await?;
				Ok(row.try_get::<Option<bool>>("erasure_pending")? == Some(true))
			})
			.await?;
		if !pending {
			return self.prune_journal(outside, &scope, run).await;
		}
		// A reader records its read in the transaction that holds the journal
		// locked, so the readers are all known once the read fence is committed.
		let copies = self
			.pool
			.scoped_with(outside, &scope, async |tx| copies(tx, run).await)
			.await?;
		for copy in copies {
			self.pool
				.scoped_with(outside, &scope, async |tx| tombstone(tx, copy).await)
				.await?;
		}
		if !self.settle_erased(outside, &scope, run).await? {
			return self
				.pool
				.scoped_with(outside, &scope, async |tx| {
					update(tx, run, |update| {
						update.value("maintenance_at", Utc::now() + Duration::seconds(SETTLING));
					})
					.await
				})
				.await;
		}
		self.pool
			.scoped_with(outside, &scope, async |tx| redact(tx, run).await)
			.await?;
		self.pool
			.scoped_with(outside, &scope, async |tx| {
				phase2::erase_run(tx, tenant, run).await?;
				closing_prefixes::discard(&mut **tx, run).await
			})
			.await?;
		purge::erase_run(outside, self, run).await?;
		self.pool
			.scoped_with(outside, &scope, async |tx| {
				// An operation can outlast its Run while its Runner stops it. The
				// events do not wait for that, but the erasure looks again until
				// none is left.
				let complete = operations_erased(tx, run).await?;
				update(tx, run, |update| {
					update
						.value("provider_activity_summary", Option::<Value>::None)
						.value("erasure_pending", !complete)
						.value("purge_pending", true);
				})
				.await
			})
			.await?;
		self.prune_journal(outside, &scope, run).await
	}

	/// Stop what still works with the erased content. Returns whether the Run and
	/// the Work Queue items that it worked on have ended.
	async fn settle_erased(
		&self,
		outside: &mut OutsideTx,
		scope: &TenancyScope,
		run: Uuid,
	) -> Result<bool> {
		let (thread, item_task, items) = self
			.pool
			.scoped_with(outside, scope, async |tx| {
				let (task, thread, ..) = execution(tx, run).await?;
				let item = super::super::work_queue_signals::queue_item_root(tx, task).await?;
				let items = match item {
					Some(item) => self::items(tx, item).await?,
					None => vec![],
				};
				Ok((thread, item, items))
			})
			.await?;
		// An item can outlive its Runs, for example while it waits for its
		// evaluator. Its Card leaves unfinished items behind when it is deleted,
		// and nothing continues those.
		if let Some(item) = item_task
			&& items.iter().any(|item| !item.settled)
			&& self
				.pool
				.scoped_with(outside, scope, async |tx| {
					work_queues::on_task_cancelled_in_tx(self, tx, thread, item, "journal_erased")
						.await
				})
				.await?
		{
			let settled = self
				.pool
				.scoped_with(outside, scope, async |tx| {
					Ok(self::items(tx, item).await?.iter().all(|item| item.settled))
				})
				.await?;
			if !settled {
				return Ok(false);
			}
		}
		let (.., phase, control) = self
			.pool
			.scoped_with(outside, scope, async |tx| execution(tx, run).await)
			.await?;
		if phase.is_terminal() {
			return Ok(true);
		}
		if control != RunControlAction::Cancel.control().as_str() {
			let cancelled = self
				.pool
				.scoped_with(outside, scope, async |tx| {
					self.control_in_as(
						&mut **tx,
						run,
						RunControlAction::Cancel,
						ControlSource::DeploymentAdministrator,
					)
					.await
				})
				.await;
			match cancelled {
				// The Run ended, or somebody else cancelled it, since it was read.
				Err(Error::Conflict(reason)) => {
					tracing::debug!(%run, %reason, "erased Run was not cancelled here");
				}
				other => {
					other?;
				}
			}
		}
		Ok(false)
	}
}

/// Commit the read fence of one journal, once.
async fn tombstone(tx: &mut Transaction, run: Uuid) -> Result<()> {
	// A key-share proof read may coexist with normal appends. Only erasure
	// needs to exclude such readers before the revocation commits.
	let row = locked(tx, run, LockMode::Update).await?;
	if row.try_get::<JournalState>("journal_state")? == JournalState::Erased
		&& row
			.try_get::<Option<chrono::DateTime<Utc>>>("erased_at")?
			.is_some()
	{
		return Ok(());
	}
	let now = Utc::now();
	update(tx, run, |update| {
		update
			.value("journal_state", "Erased")
			.value("erased_at", now)
			.value("erasure_pending", true)
			.value("maintenance_at", now);
	})
	.await
}

/// The Runs whose context can hold a copy of this journal, and that are not
/// erased yet: Runs that read it, Runs of a team that received a range of it, and
/// the other Runs of the same Work Queue item.
async fn copies(tx: &mut Transaction, run: Uuid) -> Result<Vec<Uuid>> {
	// orm-query-exception: another statement embeds it as a subquery
	let readers = Query::select()
		.column("run_id")
		.from("authorization_run_reads")
		.and_where(Expr::col("resource_kind").eq("run"))
		.and_where(Expr::col("resource_id").eq(Expr::value(run)))
		.to_owned();
	// orm-query-exception: another statement embeds it as a subquery
	let received = Query::select()
		.column("thread_id")
		.from("tasks")
		.and_where(Expr::col("journal_range").is_not_null())
		.to_owned();
	let teams = Query::select()
		.column("thread_id")
		.from("subnodes")
		.and_where(Expr::col("creator_run_id").eq(Expr::value(run)))
		.and_where(Expr::col("thread_id").in_subquery(received))
		.to_owned();
	let mut working = Condition::any().add(Expr::col("thread_id").in_subquery(teams));
	let (task, ..) = execution(tx, run).await?;
	if let Some(item) = super::super::work_queue_signals::queue_item_root(tx, task).await? {
		working = working.add(
			Expr::col("task_id").in_subquery(
				// orm-query-exception: another statement embeds it as a subquery
				Query::select()
					.column("id")
					.from("tasks")
					.and_where(Expr::col("work_queue_item_task_id").eq(Expr::value(item)))
					.to_owned(),
			),
		);
	}
	let working = Query::select()
		.column("id")
		.from("task_executions")
		.cond_where(working)
		.to_owned();
	native::query_scalar(
		&Query::select()
			.column("run_id")
			.from(JOURNALS)
			.and_where(Expr::col("journal_state").ne("Erased"))
			.and_where(Expr::col("run_id").ne(Expr::value(run)))
			.cond_where(
				Condition::any()
					.add(Expr::col("run_id").in_subquery(readers))
					.add(Expr::col("run_id").in_subquery(working)),
			)
			.order_by("run_id", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await
}

/// The Task, Thread, phase and control of a Run.
async fn execution(tx: &mut Transaction, run: Uuid) -> Result<(Uuid, Uuid, RunPhase, String)> {
	let row = native::query(
		&Query::select()
			.columns(["task_id", "thread_id", "phase", "control"])
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **tx)
	.await?;
	Ok((
		row.try_get("task_id")?,
		row.try_get("thread_id")?,
		row.try_get("phase")?,
		row.try_get("control")?,
	))
}

async fn items(tx: &mut Transaction, task: Uuid) -> Result<Vec<Item>> {
	Ok(JournalItem::objects()
		.filter(JournalItem::field_child_task().eq(task))
		.order_by(&["subnode"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.map(|row| Item {
			// The column also has states that `QueueItemStatus` does not name.
			settled: serde_json::from_value::<QueueItemStatus>(json!(row.status))
				.is_ok_and(QueueItemStatus::is_terminal),
			error: row.record.0["error"].as_str().map(str::to_owned),
			results: ["/summary", "/pass/content"]
				.iter()
				.filter_map(|path| row.record.0.pointer(path)?.as_str())
				.map(str::to_owned)
				.collect(),
			stream: Stream {
				tenant: row.tenant,
				node: row.node,
				card: row.card,
				subnode: row.subnode,
			},
			queue: row.queue,
			item: row.item,
		})
		.collect())
}

/// Remove what the ended Run left in its Task, its Work Queue item and its own
/// records. The locks follow the order of [`LockResource`].
async fn redact(tx: &mut Transaction, run: Uuid) -> Result<()> {
	remove(tx, LockResource::ApprovalObservations, run).await?;
	crate::apps::execution::models::Run::worker_context(&mut **tx).await?;
	let (task, ..) = execution(tx, run).await?;
	let item = super::super::work_queue_signals::queue_item_root(tx, task).await?;
	let items = match item {
		Some(item) => self::items(tx, item).await?,
		None => vec![],
	};
	// The Card lock keeps a queue writer from publishing what it read before.
	for card in items
		.iter()
		.map(|item| item.stream.card)
		.collect::<BTreeSet<_>>()
	{
		settlement::lock_card_thread(&mut **tx, card).await?;
	}
	for task in item.into_iter().chain([task]).collect::<BTreeSet<_>>() {
		lock_order::execute_update_for_mode(
			&mut **tx,
			LockResource::Tasks,
			vec![LockKey::Uuid(task)],
			LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("goal_verdicts", Option::<Value>::None)
					.value("goal_history", Option::<Value>::None)
					.value("outcome_reason", Option::<String>::None)
					.and_where(Expr::col("id").eq(Expr::value(task)))
					.cond_where(
						Condition::any()
							.add(Expr::col("goal_verdicts").is_not_null())
							.add(Expr::col("goal_history").is_not_null())
							.add(Expr::col("outcome_reason").is_not_null()),
					);
			},
		)
		.await?;
	}
	let context = serde_json::to_value(Context::default())?;
	let recovery = serde_json::to_value(RecoveryState::default())?;
	lock_order::execute_update_for_mode(
		&mut **tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("context", context)
				.value("outside_versions", Option::<Value>::None)
				// The kinds stay. Only the texts beside them came from the Run.
				.value_expr(
					"causes",
					Expr::cust(
						"(causes #- '{terminal_cause,detail}') - 'current_wait' - 'unrecorded_calls'",
					),
				)
				// An ended Run never continues, and Tenant Deletion owns the rest.
				.value_expr(
					"pending",
					SimpleExpr::CustomWithExpr(
						"jsonb_set(pending, '{recovery}', ?::jsonb) - 'requires'".into(),
						vec![Expr::value(recovery).into()],
					),
				)
				.and_where(Expr::col("id").eq(Expr::value(run)));
		},
	)
	.await?;
	// The events are the replay source of the rows. What they project is
	// written again before the item's own row loses its evidence.
	for item in &items {
		redact_events(tx, item).await?;
	}
	for item in &items {
		redact_item(tx, item).await?;
	}
	lock_order::execute_update_for_mode(
		&mut **tx,
		LockResource::RunInterventions,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("detail", "[erased]")
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("detail").ne("[erased]"));
		},
	)
	.await?;
	remove(tx, LockResource::RunTaskSnapshots, run).await?;
	redact_operations(tx, run).await?;
	remove(tx, LockResource::MemoryJournalProofs, run).await?;
	remove(tx, LockResource::InferenceProgress, run).await?;
	lock_order::execute_update_for_mode(
		&mut **tx,
		LockResource::Invocations,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("input", json!({}))
				.value("result", json!({"erased": true}))
				.and_where(Expr::col("run_id").eq(Expr::value(run)));
		},
	)
	.await?;
	for resource in [
		LockResource::DecisionAttempts,
		LockResource::DecisionEvidence,
	] {
		remove(tx, resource, run).await?;
	}
	external_agent_history::erase(tx, run).await
}

/// Remove what the ended operations of the Run read and wrote.
async fn redact_operations(tx: &mut Transaction, run: Uuid) -> Result<()> {
	for operation in operations(tx, run).await? {
		let Some((input, result)) = operation.erased() else {
			continue;
		};
		if input == operation.input.0 && result == operation.result.0 {
			continue;
		}
		lock_order::execute_update_for_mode(
			&mut **tx,
			LockResource::CoreOperations,
			vec![LockKey::Uuid(operation.id)],
			LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("input", input)
					.value("result", result)
					.and_where(Expr::col("id").eq(Expr::value(operation.id)))
					// Nothing may overwrite what a Runner recorded meanwhile.
					.and_where(Expr::col("state").eq(operation.state.clone()))
					.and_where(Expr::col("result").eq(Expr::value(operation.result.0.clone())));
			},
		)
		.await?;
	}
	Ok(())
}

async fn operations(tx: &mut Transaction, run: Uuid) -> Result<Vec<CoreOperations>> {
	CoreOperations::objects()
		.filter(CoreOperations::field_run_id().eq(run))
		.order_by(&["id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(|error| FrameworkError::from(error).into())
}

impl CoreOperations {
	fn erased(&self) -> Option<(Value, Value)> {
		aidash_domain::capabilities::operations::erasure::erased(
			&self.state,
			&self.input.0,
			&self.result.0,
		)
	}
}

/// Whether every operation of the Run has ended and lost its texts.
async fn operations_erased(tx: &mut Transaction, run: Uuid) -> Result<bool> {
	Ok(operations(tx, run).await?.iter().all(|operation| {
		operation.erased().is_some_and(|(input, result)| {
			input == operation.input.0 && result == operation.result.0
		})
	}))
}

/// Delete the rows that a table keeps for the Run.
async fn remove(tx: &mut Transaction, resource: LockResource, run: Uuid) -> Result<()> {
	lock_order::execute_delete_for(
		&mut **tx,
		resource,
		vec![LockKey::Uuid(run)],
		true,
		|delete| {
			delete.and_where(Expr::col("run_id").eq(Expr::value(run)));
		},
	)
	.await?;
	Ok(())
}

async fn redact_item(tx: &mut Transaction, item: &Item) -> Result<()> {
	let named = |column: &'static str, value: &str| Expr::col(column).eq(value.to_owned());
	let mut record: Value = lock_order::late::scalar_one(
		&mut **tx,
		LockResource::SubnodeJournalItems,
		vec![LockKey::Uuid(item.stream.subnode)],
		LockMode::NoKeyUpdate,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.column("record")
			.from("subnode_journal_items")
			.and_where(Expr::col("subnode").eq(Expr::value(item.stream.subnode)))
			.and_where(named("queue", &item.queue))
			.and_where(named("item", &item.item))
			.to_owned(),
	)
	.await?;
	redact_record(&mut record);
	lock_order::execute_update_for_mode(
		&mut **tx,
		LockResource::SubnodeJournalItems,
		vec![LockKey::Uuid(item.stream.subnode)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("record", record)
				.and_where(Expr::col("subnode").eq(Expr::value(item.stream.subnode)))
				.and_where(named("queue", &item.queue))
				.and_where(named("item", &item.item));
		},
	)
	.await?;
	Ok(())
}

async fn redact_events(tx: &mut Transaction, item: &Item) -> Result<()> {
	let mut erased = ErasedItem::new(
		item.queue.clone(),
		item.item.clone(),
		item.results.iter().cloned(),
		item.error.clone(),
	);
	item.stream
		.rewrite(&mut **tx, |events| {
			for event in events.iter() {
				erased.learn(&event.change);
			}
			for event in events {
				event.change.erase(&erased);
			}
		})
		.await
}

fn redact_record(record: &mut Value) {
	if let Some(map) = record.as_object_mut() {
		if let Some(pass) = map.get_mut("pass").and_then(Value::as_object_mut) {
			pass.insert("content".into(), json!("[erased]"));
		}
		for field in [
			"summary",
			"error",
			"acp",
			"evidence",
			"evidence_history",
			"readings",
		] {
			map.remove(field);
		}
	}
}
