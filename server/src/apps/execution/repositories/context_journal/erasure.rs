//! Explicit compliance erasure is independent of the archive deadline.
//! The first commit is a permanent read fence. A crash at any subsequent
//! point leaves either erasure_pending or purge_pending for maintenance.
use super::archive::{JOURNALS, locked};
use crate::{
	Result,
	database::native::{self, Transaction},
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	context::{Context, lifecycle::JournalState},
	run_state::{self, RunState, TerminalState},
};
use chrono::Utc;
use reinhardt::query::{
	Condition, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

impl Store {
	/// Trusted compliance entry point. The caller supplies the authorized Tenant;
	/// the Tenant-scoped lock also rejects a foreign Run before any side effect.
	pub async fn erase_run_journal(&self, tenant: &str, run: Uuid) -> Result<()> {
		let scope = TenancyScope::tenant(tenant)?;
		let mut tx = self.pool.begin(&scope).await?;
		// A key-share proof read may coexist with normal appends. Only
		// erasure needs to exclude such readers before revocation commits.
		let row = native::query(
			&Query::select()
				.columns(["journal_state", "erased_at"])
				.from(JOURNALS)
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.lock(LockType::Update)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut *tx)
		.await?;
		if row.try_get::<JournalState>("journal_state")? != JournalState::Erased
			|| row
				.try_get::<Option<chrono::DateTime<Utc>>>("erased_at")?
				.is_none()
		{
			native::query(
				&Query::update()
					.table(JOURNALS)
					.value("journal_state", "Erased")
					.value("erased_at", Utc::now())
					.value("erasure_pending", true)
					.value("maintenance_at", Utc::now())
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
		}
		tx.commit().await?;

		let mut tx = self.pool.begin(&scope).await?;
		super::super::subnodes::lock_for_end(&mut *tx, run).await?;
		let row = locked(&mut tx, run).await?;
		if row.try_get::<Option<bool>>("erasure_pending")? == Some(true) {
			let (tasks, items) = invalidate_work(&mut tx, run).await?;
			redact_evidence(&mut tx, run, &tasks, &items).await?;
			crate::apps::knowledge::repositories::memory_documents::erase_journal(
				&mut tx, tenant, run,
			)
			.await?;
			crate::apps::knowledge::repositories::closing_prefixes::discard(&mut *tx, run).await?;
			native::query(
				&Query::update()
					.table("task_executions")
					.value("context", serde_json::to_value(Context::default())?)
					.value("outside_versions", Option::<Value>::None)
					.value("error", Option::<String>::None)
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			native::query(
				&Query::update()
					.table(JOURNALS)
					.value("provider_activity_summary", Option::<Value>::None)
					.value("erasure_pending", false)
					.value("purge_pending", true)
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
		}
		tx.commit().await?;
		self.prune_journal(&scope, tenant, run).await
	}
}

type Item = (Uuid, String, String);

async fn invalidate_work(tx: &mut Transaction, root: Uuid) -> Result<(BTreeSet<Uuid>, Vec<Item>)> {
	crate::apps::execution::models::Run::worker_context(&mut **tx).await?;
	let mut queue = vec![root];
	let mut seen = BTreeSet::new();
	let mut tasks = BTreeSet::new();
	let mut items = Vec::new();
	let mut roots = BTreeSet::new();
	while let Some(run) = queue.pop() {
		if !seen.insert(run) {
			continue;
		}
		let task: Uuid = native::query_scalar(
			&Query::select()
				.column("task_id")
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.lock(LockType::NoKeyUpdate)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		tasks.insert(task);
		let mut dependent = Condition::any().add(
			Expr::col("id").in_subquery(
				Query::select()
					.column("run_id")
					.from("authorization_run_reads")
					.and_where(Expr::col("resource_kind").eq("run"))
					.and_where(Expr::col("resource_id").eq(Expr::value(run)))
					.to_owned(),
			),
		);
		let threads: Vec<Uuid> = native::query_scalar(
			&Query::update()
				.table("subnodes")
				.value("state", "dissolved")
				.value("ended_at", Utc::now())
				.value("ended_reason", "dissolved")
				.and_where(Expr::col("creator_run_id").eq(Expr::value(run)))
				.and_where(Expr::col("state").eq("active"))
				.returning(["thread_id"])
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **tx)
		.await?;
		if !threads.is_empty() {
			dependent =
				dependent.add(Expr::col("thread_id").is_in(threads.into_iter().map(Expr::value)));
		}
		if let Some(item) = super::super::work_queue_signals::queue_item_root(tx, task).await?
			&& roots.insert(item)
		{
			tasks.insert(item);
			// The root can have no Run of its own. Pin the item independently of
			// which Participant first supplied evidence.
			invalidate_item(tx, item, &mut items).await?;
			dependent = dependent.add(item_runs(item));
		}
		let children: Vec<Uuid> = native::query_scalar(
			&Query::select()
				.column("id")
				.from("task_executions")
				.cond_where(dependent)
				.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **tx)
		.await?;
		queue.extend(children);
		crate::apps::execution::models::HumanRequest::close_for_run(&mut **tx, run).await?;
		crate::apps::execution::models::Invocation::close_unrecorded(&mut **tx, run, false).await?;
		let pending =
			run_state::encode(&RunState::Cancelled(TerminalState {}), &Default::default())?;
		native::query(
			&Query::update()
				.table("task_executions")
				.value("control", "CANCELLED")
				.value("control_source", "system")
				.value("phase", "CANCELLED")
				.value("pending", pending)
				.value("lease_owner", Option::<Uuid>::None)
				.value("lease_until", Option::<chrono::DateTime<Utc>>::None)
				.value_expr("revision", Expr::col("revision").add(1))
				.value_expr("control_revision", Expr::col("control_revision").add(1))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	for task in &tasks {
		native::query(
			&Query::update()
				.table("tasks")
				.value("status", "CANCELLED")
				.value("goal_verdicts", Option::<Value>::None)
				.value("goal_history", Option::<Value>::None)
				.value("outcome_reason", Option::<String>::None)
				.value_expr("revision", Expr::col("revision").add(1))
				.and_where(Expr::col("id").eq(Expr::value(*task)))
				.and_where(Expr::col("status").is_not_in([
					"COMPLETED",
					"CANCELLED",
					"FAILED",
					"ABANDONED",
				]))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	Ok((tasks, items))
}

fn item_runs(item: Uuid) -> reinhardt::query::SimpleExpr {
	Expr::col("task_id")
		.in_subquery(
			Query::select()
				.column("id")
				.from("tasks")
				.and_where(Expr::col("work_queue_item_task_id").eq(Expr::value(item)))
				.to_owned(),
		)
		.into()
}

async fn invalidate_item(tx: &mut Transaction, task: Uuid, items: &mut Vec<Item>) -> Result<()> {
	use crate::apps::execution::models::subnode_journal::{Append, Stream};
	use aidash_domain::topology::journal::{Change, Command, Stop};
	let changed = native::query(
		&Query::select()
			.columns([
				"subnode", "queue", "item", "tenant", "node", "card", "status",
			])
			.from("subnode_journal_items")
			.and_where(Expr::col("child_task").eq(Expr::value(task)))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **tx)
	.await?;
	for row in changed {
		let stream = Stream {
			tenant: row.try_get("tenant")?,
			node: row.try_get("node")?,
			subnode: row.try_get("subnode")?,
			card: row.try_get("card")?,
		};
		let queue: String = row.try_get("queue")?;
		let item: String = row.try_get("item")?;
		let status: String = row.try_get("status")?;
		if !matches!(
			status.as_str(),
			"completed" | "failed" | "cancelled" | "fold_conflict" | "delivery_check"
		) {
			// Keep historical transitions replayable. A stop at the current head
			// fences stale queue writers without changing past dispatch decisions.
			let head: Option<i64> = native::query_scalar(
				&Query::select()
					.column("sequence")
					.from("subnode_journal_events")
					.and_where(Expr::col("subnode").eq(Expr::value(stream.subnode)))
					.order_by("sequence", reinhardt::query::Order::Desc)
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?;
			if let Some(sequence) = head {
				let command = Command {
					sender_task: None,
					expected_sequence: sequence as u64,
					cause: None,
					dedup_key: format!("journal-erasure:{task}"),
					trace_id: stream.card,
					at: Utc::now(),
					change: Change::Stopped {
						scope: Stop::Item {
							queue: queue.clone(),
							item: item.clone(),
						},
						reason: "journal_erased".into(),
					},
				};
				let event = match stream.append(&mut **tx, command, None).await? {
					Append::Written(event, _) | Append::Replay(event) => event,
				};
				if !matches!(event.change, Change::Stopped { .. }) {
					return Err(crate::Error::Conflict("queue erasure stop refused".into()));
				}
			}
		}
		items.push((stream.subnode, queue, item));
	}
	native::query(
		&Query::update()
			.table("subnode_journal_items")
			.value("status", "cancelled")
			.and_where(Expr::col("child_task").eq(Expr::value(task)))
			.and_where(Expr::col("status").is_not_in(["completed", "failed", "fold_conflict"]))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;

	Ok(())
}

async fn redact_evidence(
	tx: &mut Transaction,
	run: Uuid,
	tasks: &BTreeSet<Uuid>,
	items: &[Item],
) -> Result<()> {
	for task in tasks {
		native::query(
			&Query::update()
				.table("tasks")
				.value("goal_verdicts", Option::<Value>::None)
				.value("goal_history", Option::<Value>::None)
				.value("outcome_reason", Option::<String>::None)
				.and_where(Expr::col("id").eq(Expr::value(*task)))
				.cond_where(
					Condition::any()
						.add(Expr::col("goal_verdicts").is_not_null())
						.add(Expr::col("goal_history").is_not_null())
						.add(Expr::col("outcome_reason").is_not_null()),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	for (subnode, queue, item) in items {
		let rows = native::query(
			&Query::select()
				.columns(["sequence", "event"])
				.from("subnode_journal_events")
				.and_where(Expr::col("subnode").eq(Expr::value(*subnode)))
				.lock(LockType::NoKeyUpdate)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?;
		// Remove the evidence from the replay source as well as its dispatch index.
		for row in rows {
			let mut event: aidash_domain::topology::journal::Event = row.try_get("event")?;
			if event.change.erase_item_evidence(queue, item) {
				native::query(
					&Query::update()
						.table("subnode_journal_events")
						.value("event", serde_json::to_value(event)?)
						.and_where(Expr::col("subnode").eq(Expr::value(*subnode)))
						.and_where(Expr::col("sequence").eq(row.try_get::<i64>("sequence")?))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
			}
		}
		let mut record: Value = native::query_scalar(
			&Query::select()
				.column("record")
				.from("subnode_journal_items")
				.and_where(Expr::col("subnode").eq(Expr::value(*subnode)))
				.and_where(Expr::col("queue").eq(queue.clone()))
				.and_where(Expr::col("item").eq(item.clone()))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		redact_item(&mut record);
		if !matches!(
			record["status"].as_str(),
			Some("completed" | "failed" | "fold_conflict")
		) {
			record["status"] = json!("cancelled");
		}
		native::query(
			&Query::update()
				.table("subnode_journal_items")
				.value("record", record)
				.and_where(Expr::col("subnode").eq(Expr::value(*subnode)))
				.and_where(Expr::col("queue").eq(queue.clone()))
				.and_where(Expr::col("item").eq(item.clone()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	for table in [
		"inference_progress",
		"run_task_snapshots",
		"approval_observations",
		"decision_attempts",
		"decision_evidence",
		"memory_journal_proofs",
	] {
		native::query(
			&Query::delete()
				.from_table(table)
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	native::query(
		&Query::update()
			.table("invocations")
			.value("input", json!({}))
			.value("result", json!({"erased":true}))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

fn redact_item(record: &mut Value) {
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
