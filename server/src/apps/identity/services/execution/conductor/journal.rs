//! Map one stream to the conductor's runtime view. Physical Subnode IDs
//! identify the execution authority allocated by Management for a document.
#[path = "journal/effects.rs"]
pub(crate) mod effects;
#[path = "journal/reconcile.rs"]
pub(crate) mod reconcile;

use super::*;
use crate::apps::execution::models::subnode_journal::{Append, EffectPolicy, Stream};
use aidash_domain::topology::{
	journal::{self, Change, Command, Effect, Event},
	team::Notice,
};
use reinhardt::db::backends::TransactionExecutor;

pub(super) async fn stream(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<Stream> {
	let row = native::query(
		&Query::select()
			.columns(["tenant", "node", "card_thread_id"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	let local_card = row
		.try_get::<Option<Uuid>>("card_thread_id")?
		.unwrap_or(thread);
	let trace = nodes::arrival_in(tx, local_card)
		.await?
		.and_then(|route| route.trace_id)
		.unwrap_or(local_card);
	Ok(Stream {
		tenant: row.try_get("tenant")?,
		node: row.try_get("node")?,
		card: trace,
		subnode: thread,
	})
}

pub(crate) async fn read(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<Option<Saved>> {
	let stream = stream(tx, thread).await?;
	let rows = stream.rows(tx).await?;
	let physical = rows
		.iter()
		.rev()
		.find(|row| row.event.0["change"].get("topology_applied").is_some())
		.and_then(|row| row.management_subnode)
		.map(SubnodeId);
	let events = stream.decode(rows)?;
	let state = journal::fold(&events)
		.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why:?}")))?;
	let Some(applied) = state.topology.as_ref() else {
		return Ok(None);
	};
	let mut runtime = teams::Runtime {
		work: state.work.clone(),
		draining_members: state
			.draining
			.iter()
			.map(|(id, (m, b))| {
				(
					id.clone(),
					teams::Member {
						task: m.task,
						run: m.run,
						pending: m.pending.clone(),
						agent: b.agent.clone(),
						allowance: b.allowance.clone(),
						model: b.model.clone(),
						role_prompt: b.role_prompt.clone(),
						returned: m.returned,
						receives_node_inputs: m.receives_node_inputs,
					},
				)
			})
			.collect(),
		node_tasks: state.node_tasks.clone(),
		pending_nodes: state.pending_nodes.clone(),
		links: applied.links.clone(),
		conductor: Some(applied.conductor),
		stopped: state.stopped.clone(),
		started_at: state.started_at,
		last_change_at: state.last_change_at,
		..Default::default()
	};
	for (id, b) in &applied.bindings {
		runtime.allowances.insert(id.clone(), b.allowance.clone());
		if let Some(model) = &b.model {
			runtime.models.insert(id.clone(), model.clone());
		}
		if let Some(m) = state.members.get(id) {
			runtime.members.insert(
				id.clone(),
				teams::Member {
					task: m.task,
					run: m.run,
					pending: m.pending.clone(),
					agent: b.agent.clone(),
					allowance: b.allowance.clone(),
					model: b.model.clone(),
					role_prompt: b.role_prompt.clone(),
					returned: m.returned,
					receives_node_inputs: m.receives_node_inputs,
				},
			);
		}
	}
	let slots = topology::team::queued_slots(&applied.document);
	for (name, q) in &state.queues {
		let slot = slots
			.iter()
			.find(|s| &s.queue == name)
			.cloned()
			.unwrap_or_else(|| topology::team::QueuedSlot {
				queue: name.clone(),
				members: Default::default(),
				entries: Default::default(),
				exits: Default::default(),
				upstream: Default::default(),
			});
		runtime.queues.insert(
			name.clone(),
			work_queues::WorkQueueRuntime {
				state: q.state.clone(),
				waiter: q.waiter.clone(),
				wave_waiters: q.wave_waiters.clone(),
				executions: q.executions.clone(),
				slot,
				last_evaluated_at: q.last_evaluated_at,
				capacity_waiting: q.capacity_waiting,
				settled_trees: q.settled_trees.clone(),
			},
		);
	}
	Ok(Some(Saved {
		document: applied.document.clone(),
		revision: i64::try_from(state.revision)
			.map_err(|_| Error::Internal("Topology revision exhausted".into()))?,
		subnode: physical,
		runtime,
		stream: Some(stream),
		state,
	}))
}

fn changed<T: Serialize>(current: &T, before: &T) -> Result<bool> {
	Ok(serde_json::to_value(current)? != serde_json::to_value(before)?)
}

fn changed_rows<T: Serialize + Clone>(
	current: &BTreeMap<String, T>,
	before: &BTreeMap<String, T>,
) -> Result<BTreeMap<String, T>> {
	let mut rows = BTreeMap::new();
	for (key, value) in current {
		if let Some(old) = before.get(key)
			&& !changed(value, old)?
		{
			continue;
		}
		rows.insert(key.clone(), value.clone());
	}
	Ok(rows)
}

impl Saved {
	fn item_progress(&self) -> Result<Option<journal::ItemProgress>> {
		let mut queues = BTreeMap::new();
		for (name, q) in &self.runtime.queues {
			let old = self.state.queues.get(name).ok_or_else(|| {
				Error::Conflict("Work Queue is no longer in this Topology".into())
			})?;
			let old_progress = journal::QueueProgress {
				executions: old
					.executions
					.iter()
					.map(|(k, v)| (k.clone(), journal::ItemExecutionProgress::from_execution(v)))
					.collect(),
				wave_waiters: old.wave_waiters.clone(),
				waiter: old.waiter.clone(),
				last_evaluated_at: old.last_evaluated_at,
				settled_trees: old.settled_trees.clone(),
			};
			let executions_progress: BTreeMap<String, journal::ItemExecutionProgress> = q
				.executions
				.iter()
				.map(|(k, v)| (k.clone(), journal::ItemExecutionProgress::from_execution(v)))
				.collect();
			let unchanged_progress = journal::QueueProgress {
				executions: executions_progress.clone(),
				wave_waiters: q.wave_waiters.clone(),
				waiter: q.waiter.clone(),
				last_evaluated_at: q.last_evaluated_at,
				settled_trees: q.settled_trees.clone(),
			};
			if changed(&unchanged_progress, &old_progress)? {
				queues.insert(
					name.clone(),
					journal::QueueProgress {
						executions: changed_rows(&executions_progress, &old_progress.executions)?,
						wave_waiters: q.wave_waiters.clone(),
						waiter: q.waiter.clone(),
						last_evaluated_at: q.last_evaluated_at,
						settled_trees: q.settled_trees.clone(),
					},
				);
			}
		}
		let draining = self
			.runtime
			.draining_members
			.iter()
			.map(|(id, m)| {
				let prev = self.state.draining.get(id).map(|(member, _)| member);
				(
					id.clone(),
					(
						journal::Member {
							task: m.task,
							run: m.run,
							run_ended: prev.is_some_and(|member| member.run_ended),
							returned: m.returned,
							pending: m.pending.clone(),
							receives_node_inputs: m.receives_node_inputs,
							stopped: false,
							waiting_for_reply: prev.is_some_and(|member| member.waiting_for_reply),
						},
						journal::ParticipantBinding {
							agent: m.agent.clone(),
							allowance: m.allowance.clone(),
							model: m.model.clone(),
							role_prompt: m.role_prompt.clone(),
						},
					),
				)
			})
			.collect();
		let draining = changed(&draining, &self.state.draining)?.then_some(draining);
		let work =
			changed(&self.runtime.work, &self.state.work)?.then(|| self.runtime.work.clone());
		if queues.is_empty() && work.is_none() && draining.is_none() {
			return Ok(None);
		}
		Ok(Some(journal::ItemProgress {
			revision: self.state.revision,
			queues: journal::QueueDeltas::Progress(queues),
			draining,
			work,
		}))
	}

	pub(super) async fn append_item_progress(
		&mut self,
		tx: &mut dyn TransactionExecutor,
	) -> Result<()> {
		if let Some(progress) = self.item_progress()? {
			let key = format!("items:{}:{}", self.state.sequence, Uuid::new_v4());
			self.change(tx, Change::ItemsAdvanced(Box::new(progress)), key)
				.await?;
		}
		Ok(())
	}

	/// Commit the item transition and its access-filtered Replay projection on
	/// the same transaction and sequence as the participating Task changes.
	pub(crate) async fn persist_in(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		card: Uuid,
	) -> Result<()> {
		if self.stream.as_ref().is_none_or(|s| s.subnode != card) {
			return Err(Error::Internal(
				"Missing or mismatched Subnode stream".into(),
			));
		}
		self.append_item_progress(tx).await?;
		let summaries = self
			.runtime
			.queues
			.values()
			.map(work_queues::WorkQueueRuntime::summary)
			.collect();
		crate::apps::workspaces::repositories::topology_history::record_queues(tx, card, summaries)
			.await
	}

	pub(super) fn cause(&self) -> Option<(i64, &str, Uuid)> {
		self.cause_at(self.state.sequence)
	}

	pub(super) fn cause_at(&self, seq: u64) -> Option<(i64, &str, Uuid)> {
		let key = self
			.state
			.seen
			.iter()
			.find_map(|(k, n)| (*n == seq).then_some(k.as_str()))?;
		Some((i64::try_from(seq).ok()?, key, self.state.trace_id?))
	}

	async fn append_raw(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		sender_task: Option<Uuid>,
		at: chrono::DateTime<chrono::Utc>,
		policy: EffectPolicy,
	) -> Result<(Event, Vec<Notice>, Vec<Effect>)> {
		let stream = self
			.stream
			.as_ref()
			.ok_or_else(|| Error::Internal("Missing Subnode stream".into()))?;
		let seq = self.state.sequence;
		let command = Command {
			expected_sequence: seq,
			sender_task,
			dedup_key: key,
			cause: (seq > 0).then_some(seq),
			trace_id: stream.card,
			at,
			change,
		};
		match stream
			.append_checked(tx, command, self.subnode.map(|s| s.0), policy)
			.await?
		{
			Append::Written(event, notices, effects) => {
				let previous_work = self.state.work.clone();
				self.state
					.apply(&event)
					.map_err(|why| Error::Internal(format!("Invalid committed change: {why:?}")))?;
				// A wake, cost or Run binding can be interleaved with item routing.
				// Only transitions that actually changed shared work may refresh it.
				if changed(&self.state.work, &previous_work)? {
					self.runtime.work = self.state.work.clone();
				}
				if matches!(
					event.change,
					Change::NodeDelivery { .. }
						| Change::Routed(journal::Route::Answered {
							node_task: Some(_),
							..
						}) | Change::QueuesClosed { .. }
						| Change::Stopped { .. }
						| Change::NodeStopRequested { .. }
						| Change::NodeStopConfirmed { .. }
				) {
					self.runtime
						.pending_nodes
						.clone_from(&self.state.pending_nodes);
				}
				if matches!(event.change, Change::Stopped { .. }) {
					self.runtime.stopped.clone_from(&self.state.stopped);
				}
				if matches!(
					event.change,
					Change::Routed(
						journal::Route::NodeBound { .. }
							| journal::Route::Answered {
								node_task: Some(_),
								..
							}
					) | Change::NodeStopConfirmed { .. }
				) {
					self.runtime.node_tasks.clone_from(&self.state.node_tasks);
				}
				Ok((event, notices, effects))
			}
			Append::Replay(event) => Ok((event, vec![], vec![])),
		}
	}

	pub(crate) async fn append(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		sender_task: Option<Uuid>,
		at: chrono::DateTime<chrono::Utc>,
	) -> Result<(Event, Vec<Notice>)> {
		let (event, notices, _) = self
			.append_raw(tx, change, key, sender_task, at, EffectPolicy::RequireNone)
			.await?;
		Ok((event, notices))
	}

	pub(crate) async fn append_in(
		&mut self,
		store: &crate::store::Store,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		sender_task: Option<Uuid>,
		at: chrono::DateTime<chrono::Utc>,
	) -> Result<(Event, Vec<Notice>)> {
		let (event, notices, effects) = self
			.append_raw(tx, change, key, sender_task, at, EffectPolicy::Return)
			.await?;
		if !effects.is_empty() {
			effects::apply_effects(tx, store, &effects).await?;
		}
		Ok((event, notices))
	}

	pub(crate) async fn change(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
	) -> Result<Vec<Notice>> {
		let attempted = change_name(&change);
		let (event, notices) = self
			.append(tx, change, key, None, chrono::Utc::now())
			.await?;
		if let Change::Refused(reason) = event.change {
			tracing::warn!(change = attempted, ?reason, "Subnode transition refused");
			return Err(Error::Conflict(format!(
				"Subnode transition refused: {reason:?}"
			)));
		}
		Ok(notices)
	}

	pub(crate) async fn change_in(
		&mut self,
		store: &crate::store::Store,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
	) -> Result<Vec<Notice>> {
		let attempted = change_name(&change);
		let (event, notices) = self
			.append_in(store, tx, change, key, None, chrono::Utc::now())
			.await?;
		if let Change::Refused(reason) = event.change {
			tracing::warn!(change = attempted, ?reason, "Subnode transition refused");
			return Err(Error::Conflict(format!(
				"Subnode transition refused: {reason:?}"
			)));
		}
		Ok(notices)
	}
}

pub(crate) async fn lift_send_hold(access: &mut Access, thread: Uuid, hold: u64) -> Result<()> {
	let mut saved = saved(access, thread)
		.await?
		.ok_or_else(|| Error::NotFound("Send Hold".into()))?;
	let key = format!("send-hold-lift:{hold}");
	let by = journal::LiftBy::Person {
		subject: access.identity.subject.clone(),
	};
	if saved.state.seen.contains_key(&key) {
		return Ok(());
	}
	if !saved
		.state
		.send_holds
		.values()
		.any(|entry| entry.id == hold)
	{
		return Err(Error::NotFound("Send Hold".into()));
	}
	saved
		.change(&mut **access.tx, Change::SendHoldLifted { hold, by }, key)
		.await?;
	Ok(())
}

/// Record the reported spend and its notification in the Usage Record transaction.
pub(crate) async fn record_spend(
	store: &crate::store::Store,
	tx: &mut dyn TransactionExecutor,
	attempt: Uuid,
	attribution: &Value,
	nanocredits: i64,
) -> Result<()> {
	let Some(thread) = attribution["subnode"]
		.as_str()
		.and_then(|id| Uuid::parse_str(id).ok())
	else {
		return Ok(());
	};
	let Some(mut state) = read(tx, thread).await? else {
		return Ok(());
	};
	let participant = attribution["participant"]
		.as_str()
		.ok_or_else(|| Error::Internal("Missing Participant cost attribution".into()))?;
	if state.state.stopped.is_some()
		|| !state
			.document
			.participants
			.iter()
			.any(|member| member.id() == participant)
		|| attribution["member_task"].as_str().is_some_and(|id| {
			state
				.state
				.members
				.get(participant)
				.is_none_or(|member| Uuid::parse_str(id).ok() != Some(member.task))
		}) {
		return Ok(());
	}
	let (event, notices) = state
		.append(
			tx,
			Change::CostRecorded {
				participant: participant.into(),
				nanocredits: u64::try_from(nanocredits)
					.map_err(|_| Error::Internal("Negative Participant spend".into()))?,
			},
			format!("cost:{attempt}"),
			None,
			chrono::Utc::now(),
		)
		.await?;
	for (index, notice) in notices.into_iter().enumerate() {
		use crate::apps::execution::models::RunInput;
		let id = state.runtime.conductor.ok_or(Error::Forbidden)?;
		let conductor = RunInput::queue_receiver(tx, id).await?;
		let key = format!("team-notice:send-hold:{thread}:{}:{index}", event.sequence);
		let cause = state.cause_at(event.sequence);
		let content = notice.messages.join("\n\n");
		if crate::apps::execution::services::input_ledger::closing(&conductor) {
			// A late provider report still contributes spend. The notice remains
			// on the Thread if the original Conductor Run has already ended.
			let source =
				work_queues::notice_thread(tx, store.deployment.as_str(), &conductor).await?;
			crate::apps::workspaces::models::Message::publish_message(
				&mut *tx,
				crate::apps::workspaces::models::NewMessage {
					thread: source,
					sender: "system",
					content: &content,
					key: &key,
					run: None,
					cause,
				},
				None,
				aidash_domain::provenance::Audience::Thread(source),
				false,
			)
			.await?;
		} else {
			work_queues::deliver_notice_in(store, tx, id, &content, key, None, cause).await?;
		}
	}
	Ok(())
}

fn tracks_run(state: &journal::State, run: Uuid) -> bool {
	state.member_runs.contains_key(&run)
		|| state.members.values().any(|m| m.run == Some(run))
		|| state.draining.values().any(|(m, _)| m.run == Some(run))
		|| state.has_unconfirmed_run_end(run)
		|| state.queues.values().any(|q| {
			q.attempts
				.values()
				.flatten()
				.any(|(_, a)| a.runs.contains_key(&run))
				|| q.executions
					.values()
					.any(|e| e.participants.values().any(|p| p.run == Some(run)))
		})
}

/// Record a terminal `RunPhase` for a Subnode Run in the same transaction as
/// the `task_executions.phase` update (#1732). Uses SQL `SAVEPOINT` retries on
/// Journal sequence contention so non-`batch::retry!` callers never abort their
/// transaction on a transient conflict; any remaining gap is closed by the
/// 30-second Journal reconciler.
pub(crate) async fn record_run_ended_in(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	task: Uuid,
	phase: aidash_domain::RunPhase,
) -> Result<()> {
	if !phase.is_terminal() {
		return Ok(());
	}
	let subnode: Option<Uuid> = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::coalesce(vec![
				Expr::col(Alias::new("card_thread_id")).into(),
				Expr::col(Alias::new("id")).into(),
			]))
			.from(Alias::new("threads"))
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column(Alias::new("thread_id"))
						.from(Alias::new("tasks"))
						.and_where(Expr::col("id").eq(Expr::value(task)))
						.to_owned(),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(subnode) = subnode else {
		return Ok(());
	};
	let has_journal: Option<i32> = native::query_scalar(
		&Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("subnode_journal_events"))
			.and_where(Expr::col("subnode").eq(Expr::value(subnode)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	if has_journal.is_none() {
		return Ok(());
	}
	// The terminal phase write already holds this Run's row lock, while a stop
	// appends to the Journal before it locks the Runs it cancels (Thread
	// before Run). Waiting here on the Journal would invert that order and
	// deadlock (#1732 E2E), so wait less than PostgreSQL's deadlock check and
	// leave a busy Journal to the 30 s reconcile backfill.
	let previous =
		crate::database::authority_change::current_setting(&mut *tx, "lock_timeout").await?;
	crate::database::authority_change::set_local(
		&mut *tx,
		"lock_timeout",
		RUN_ENDED_LOCK_WAIT.into(),
	)
	.await?;
	let appended = append_run_ended(&mut *tx, subnode, run, task, phase).await;
	crate::database::authority_change::set_local(&mut *tx, "lock_timeout", previous).await?;
	match appended {
		Err(error) if error.has_database_code("55P03") => {
			tracing::debug!(%run, %task, "Subnode Journal busy; reconcile will record the Run end");
			Ok(())
		}
		other => other,
	}
}

/// Below PostgreSQL's default one-second `deadlock_timeout`.
const RUN_ENDED_LOCK_WAIT: &str = "200ms";

async fn append_run_ended(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	run: Uuid,
	task: Uuid,
	phase: aidash_domain::RunPhase,
) -> Result<()> {
	const MAX_ATTEMPTS: usize = 5;
	let key = format!("run-ended:{run}");
	for attempt in 0..MAX_ATTEMPTS {
		let sp = format!("aidash_run_ended_{attempt}");
		tx.savepoint(&sp).await?;
		let Some(mut saved) = read(&mut *tx, subnode).await? else {
			tx.release_savepoint(&sp).await?;
			return Ok(());
		};
		if saved.state.seen.contains_key(&key) || !tracks_run(&saved.state, run) {
			tx.release_savepoint(&sp).await?;
			return Ok(());
		}
		match saved
			.append(
				&mut *tx,
				Change::RunEnded { run, task, phase },
				key.clone(),
				None,
				chrono::Utc::now(),
			)
			.await
		{
			Ok((event, _)) => {
				tx.release_savepoint(&sp).await?;
				if let Change::Refused(reason) = event.change {
					tracing::warn!(%run, %task, ?reason, "RunEnded refused by Subnode Journal");
				}
				return Ok(());
			}
			Err(err)
				if crate::apps::execution::models::subnode_journal::batch::conflicted(&err)
					&& attempt + 1 < MAX_ATTEMPTS =>
			{
				tx.rollback_to_savepoint(&sp).await?;
				tx.release_savepoint(&sp).await?;
				tokio::task::yield_now().await;
			}
			Err(err)
				if crate::apps::execution::models::subnode_journal::batch::conflicted(&err) =>
			{
				tx.rollback_to_savepoint(&sp).await?;
				tx.release_savepoint(&sp).await?;
				tracing::warn!(
					%run,
					%task,
					"RunEnded conflicted after retries; 30s journal reconcile will backfill"
				);
				return Ok(());
			}
			Err(err) => {
				let _ = tx.rollback_to_savepoint(&sp).await;
				let _ = tx.release_savepoint(&sp).await;
				return Err(err);
			}
		}
	}
	Ok(())
}

/// The variant name of `change`, for logs that must say which transition the
/// Journal refused without printing its payload.
fn change_name(change: &Change) -> String {
	serde_json::to_value(change)
		.ok()
		.and_then(|value| match value {
			serde_json::Value::String(name) => Some(name),
			serde_json::Value::Object(map) => map.keys().next().cloned(),
			_ => None,
		})
		.unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use aidash_domain::{
		RunPhase,
		nodes::DeploymentId,
		registry::EntityRef,
		subnodes::Allowance,
		tenancy::TenantName,
		topology::{
			self,
			journal::{AppliedTopology, ParticipantBinding, Stop},
			work_queue::{
				QueueItemStatus, WorkQueueState,
				execution::{ItemExecution, ItemPhase},
			},
		},
	};
	use chrono::Utc;
	use serde_json::json;
	use std::collections::BTreeSet;

	fn sample_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "lead", "agent": "worker@1.0.0", "why": "Leads"},
				{"id": "worker", "agent": "worker@1.0.0", "why": "Works"}
			],
			"threads": [
				{
					"id": "main",
					"participants": ["lead", "worker"],
					"writers": ["lead", "worker"],
					"ask": [],
					"pass": [["lead", "worker"], ["worker", "lead"]],
					"back": [{"pair": ["worker", "lead"], "rounds": 1}],
					"why": "Flow"
				}
			],
			"entry_points": ["lead"],
			"exit_points": ["lead"],
			"why_entry_exit": "Lead owns",
			"load_balancing": [
				{
					"queue": "pages",
					"members": ["worker"],
					"scaling": {"mode": "dynamic"},
					"completion_criteria": "Done",
					"why": "Queue"
				}
			]
		});
		topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).unwrap()
	}

	/// Two plain members, so `worker` holds a seat that a Run can bind to.
	fn member_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "lead", "agent": "worker@1.0.0", "why": "Leads"},
				{"id": "worker", "agent": "worker@1.0.0", "why": "Works"}
			],
			"threads": [
				{
					"id": "main",
					"participants": ["lead", "worker"],
					"writers": ["lead", "worker"],
					"ask": [],
					"pass": [["lead", "worker"], ["worker", "lead"]],
					"back": [{"pair": ["worker", "lead"], "rounds": 1}],
					"why": "Flow"
				}
			],
			"entry_points": ["lead"],
			"exit_points": ["lead"],
			"why_entry_exit": "Lead owns"
		});
		topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).unwrap()
	}

	fn test_entry(kind: &str, id: &str, config: serde_json::Value) -> crate::registry::Entry {
		serde_json::from_value(json!({
			"id": id,
			"version": "1.0.0",
			"kind": kind,
			"name": {"en": id, "ja": id},
			"description": {"en": "test fixture"},
			"capabilities": ["web.search"],
			"languages": ["en"],
			"config": config
		}))
		.unwrap()
	}

	#[test]
	fn item_progress_ignores_lifecycle_only_diffs_and_emits_delivery_progress() {
		let doc = sample_doc();
		let mut saved = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			runtime: teams::Runtime::default(),
		};
		work_queues::sync_queues(&doc, &BTreeMap::new(), &mut saved.runtime).unwrap();

		let mut q_state = WorkQueueState::new("pages", Some(2));
		q_state
			.enqueue_wave(
				"worker",
				Some("w1".into()),
				vec![aidash_domain::topology::QueueItemSpec {
					item_id: "p1".into(),
					instruction: "Read p1".into(),
					inputs: vec![],
					evidence_requirements: vec![],
					completion_criteria: None,
				}],
			)
			.unwrap();
		let exec = ItemExecution::new("p1", 1, BTreeSet::from(["worker".to_owned()]));
		let q_journal = journal::Queue {
			state: q_state.clone(),
			executions: BTreeMap::from([("p1".into(), exec.clone())]),
			attempts: Default::default(),
			wave_waiters: Default::default(),
			waiter: None,
			capacity_waiting: false,
			last_evaluated_at: None,
			settled_trees: vec![],
		};
		saved.state.queues.insert("pages".into(), q_journal);
		{
			let rt = saved.runtime.queues.get_mut("pages").unwrap();
			rt.state = q_state;
			rt.executions.insert("p1".into(), exec);
		}
		assert!(saved.item_progress().unwrap().is_none());

		// Pure lifecycle mutation in runtime (status/phase) must NOT emit ItemsAdvanced.
		{
			let rt = saved.runtime.queues.get_mut("pages").unwrap();
			rt.state.items.get_mut("p1").unwrap().status = QueueItemStatus::Cancelled;
			rt.executions.get_mut("p1").unwrap().phase = ItemPhase::Cancelled;
		}
		assert!(
			saved.item_progress().unwrap().is_none(),
			"#1700: lifecycle-only changes must not be emitted via ItemsAdvanced"
		);

		// Delivery/progress change in runtime (waiter + history) MUST emit QueueProgress.
		{
			let rt = saved.runtime.queues.get_mut("pages").unwrap();
			rt.waiter = Some("feeder".into());
			rt.executions.get_mut("p1").unwrap().push_event(
				"note",
				None,
				None,
				None,
				None,
				None,
				Some("evidence".into()),
			);
		}
		let progress = saved
			.item_progress()
			.unwrap()
			.expect("progress change must emit ItemProgress");
		let journal::QueueDeltas::Progress(queues) = progress.queues else {
			panic!("Conductor produced legacy queue state");
		};
		assert_eq!(queues["pages"].waiter.as_deref(), Some("feeder"));
		assert_eq!(queues["pages"].executions["p1"].history.len(), 1);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn saved_change_errors_when_effects_require_store_and_run_ended_tracks_both_thread_shapes(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store =
			crate::store::Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
				.await
				.unwrap()
				.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let acme = TenantName::new("acme").unwrap();
		let registry =
			crate::registry::Registry::new(store.pool.clone(), &store.deployment).unwrap();
		registry
			.register(
				&acme,
				test_entry(
					"model",
					"model",
					json!({
						"provider": "openai_compatible",
						"model_id": "fixture",
						"endpoint": "http://127.0.0.1:9999/v1",
						"context_window": 128000,
						"provider_max_output_tokens": 4096,
						"modalities": ["text"],
						"cost": {}
					}),
				),
			)
			.await
			.unwrap();
		let agent = registry
			.register(
				&acme,
				test_entry(
					"agent",
					"worker",
					json!({
						"model": {"id": "model", "version": "1.0.0"},
						"instructions": "Work",
						"bindings": [],
						"remove_default": []
					}),
				),
			)
			.await
			.unwrap();

		let card = store
			.create_thread(&scope, "alice", "Journal RunEnded")
			.await
			.unwrap();
		let other_thread = store
			.create_thread(&scope, "alice", "Unrelated standalone thread")
			.await
			.unwrap();

		let new_task = |title: &str| crate::domain::NewTask {
			task_model: None,
			title: title.into(),
			description: title.into(),
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		};

		let lead_task = store
			.create_task(&scope, card.id, &new_task("lead"), "alice", None)
			.await
			.unwrap();
		let worker_task = store
			.create_task(&scope, card.id, &new_task("worker"), "alice", None)
			.await
			.unwrap();
		let unrelated_task = store
			.create_task(
				&scope,
				other_thread.id,
				&new_task("unrelated"),
				"alice",
				None,
			)
			.await
			.unwrap();

		let lead_run = crate::tenant_roots::local_run(&store, &scope, &lead_task, &agent).await;
		let worker_run = crate::tenant_roots::local_run(&store, &scope, &worker_task, &agent).await;
		let unrelated_run =
			crate::tenant_roots::local_run(&store, &scope, &unrelated_task, &agent).await;

		let doc = member_doc();
		let stream = Stream {
			tenant: "acme".into(),
			node: card.node.to_string(),
			card: card.id,
			subnode: card.id,
		};
		let mut saved = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: Some(aidash_domain::subnodes::SubnodeId(card.id)),
			stream: Some(stream.clone()),
			state: Default::default(),
			runtime: teams::Runtime::default(),
		};
		let binding = ParticipantBinding {
			agent: EntityRef {
				id: "worker".into(),
				version: "1.0.0".into(),
			},
			model: None,
			allowance: Allowance::default(),
			role_prompt: None,
		};

		let mut tx = store.pool.begin(&scope).await.unwrap();
		saved
			.append_in(
				&store,
				&mut *tx,
				Change::TopologyApplied(Box::new(AppliedTopology {
					document: doc,
					conductor: lead_run.id,
					links: BTreeMap::from([
						("lead".into(), lead_task.id),
						("worker".into(), worker_task.id),
					]),
					limits: BTreeMap::new(),
					bindings: BTreeMap::from([
						("lead".into(), binding.clone()),
						("worker".into(), binding),
					]),
				})),
				"topo-1".into(),
				None,
				Utc::now(),
			)
			.await
			.unwrap();
		for (name, task) in [("lead", lead_task.id), ("worker", worker_task.id)] {
			saved
				.append_in(
					&store,
					&mut *tx,
					Change::ParticipantJoined {
						participant: name.into(),
						task,
					},
					format!("join-{name}"),
					None,
					Utc::now(),
				)
				.await
				.unwrap();
		}
		saved
			.append_in(
				&store,
				&mut *tx,
				Change::RunBound {
					participant: "worker".into(),
					run: worker_run.id,
				},
				"bind-worker".into(),
				None,
				Utc::now(),
			)
			.await
			.unwrap();

		// Direct `record_run_ended_in` records RunEnded for a Task directly on `card.id`
		// (where `card_thread_id IS NULL`) and skips unrelated runs.
		record_run_ended_in(&mut *tx, worker_run.id, worker_task.id, RunPhase::Failed)
			.await
			.unwrap();
		record_run_ended_in(
			&mut *tx,
			unrelated_run.id,
			unrelated_task.id,
			RunPhase::Completed,
		)
		.await
		.unwrap();

		let events = stream.decode(stream.rows(&mut *tx).await.unwrap()).unwrap();
		assert!(
			events.iter().any(|ev| matches!(
				ev.change,
				Change::RunEnded {
					run,
					task,
					phase: RunPhase::Failed,
				} if run == worker_run.id && task == worker_task.id
			)),
			"{:?}",
			events.iter().map(|ev| &ev.change).collect::<Vec<_>>()
		);
		assert!(!events.iter().any(|ev| matches!(
			ev.change,
			Change::RunEnded { run, .. } if run == unrelated_run.id
		)));

		// Saved::change without a Store refuses to silently drop effects.
		// `record_run_ended_in` appended outside `saved`, so read it again.
		let mut saved = read(&mut *tx, card.id).await.unwrap().unwrap();
		let sequence = saved.state.sequence;
		let stop = Change::Stopped {
			scope: Stop::Parent,
			reason: "parent cancelled".into(),
		};
		let key = "stop-without-store";
		let err = saved
			.change(&mut *tx, stop.clone(), key.into())
			.await
			.unwrap_err();
		assert!(err.to_string().contains("Store"), "{err}");
		assert_eq!(saved.state.sequence, sequence);
		assert!(saved.runtime.stopped.is_none());
		assert_eq!(stream.rows(&mut *tx).await.unwrap().len(), events.len());
		tx.commit().await.unwrap();

		// An error handled by the caller must not consume the receipt. Retry
		// after commit with a Store, then redeliver the same command.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let mut saved = read(&mut *tx, card.id).await.unwrap().unwrap();
		saved
			.change_in(&store, &mut *tx, stop.clone(), key.into())
			.await
			.unwrap();
		let cancelled = goals::task(&mut *tx, worker_task.id, false).await.unwrap();
		assert_eq!(cancelled.status, aidash_domain::TaskStatus::Cancelled);
		assert_eq!(saved.state.sequence, sequence + 1);
		saved
			.change_in(&store, &mut *tx, stop, key.into())
			.await
			.unwrap();
		assert_eq!(stream.rows(&mut *tx).await.unwrap().len(), events.len() + 1);
		assert_eq!(
			goals::task(&mut *tx, worker_task.id, false)
				.await
				.unwrap()
				.revision,
			cancelled.revision
		);
		tx.commit().await.unwrap();
	}
}
