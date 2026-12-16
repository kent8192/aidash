//! Map one stream to the conductor's runtime view. Physical Subnode IDs
//! identify the execution authority allocated by Management for a document.
use super::*;
use crate::apps::execution::models::subnode_journal::{Append, Stream};
use aidash_domain::topology::{
	journal::{self, Change, Command, Event},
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
			let mut current = journal::Queue {
				state: q.state.clone(),
				waiter: q.waiter.clone(),
				capacity_waiting: q.capacity_waiting,
				last_evaluated_at: q.last_evaluated_at,
				settled_trees: q.settled_trees.clone(),
				wave_waiters: q.wave_waiters.clone(),
				executions: q.executions.clone(),
			};
			if changed(&current, old)? {
				current.state.items = changed_rows(&q.state.items, &old.state.items)?;
				current.executions = changed_rows(&q.executions, &old.executions)?;
				queues.insert(name.clone(), current);
			}
		}
		let draining = self
			.runtime
			.draining_members
			.iter()
			.map(|(id, m)| {
				(
					id.clone(),
					(
						journal::Member {
							task: m.task,
							run: m.run,
							returned: m.returned,
							pending: m.pending.clone(),
							receives_node_inputs: m.receives_node_inputs,
							stopped: false,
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
			queues,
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

	pub(crate) async fn append(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		sender_task: Option<Uuid>,
		at: chrono::DateTime<chrono::Utc>,
	) -> Result<(Event, Vec<Notice>)> {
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
			.append(tx, command, self.subnode.map(|s| s.0))
			.await?
		{
			Append::Written(event, notices) => {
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
				) {
					self.runtime
						.pending_nodes
						.clone_from(&self.state.pending_nodes);
				}
				if matches!(
					event.change,
					Change::Routed(
						journal::Route::NodeBound { .. }
							| journal::Route::Answered {
								node_task: Some(_),
								..
							}
					)
				) {
					self.runtime.node_tasks.clone_from(&self.state.node_tasks);
				}
				Ok((event, notices))
			}
			Append::Replay(event) => Ok((event, vec![])),
		}
	}

	pub(crate) async fn change(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
	) -> Result<Vec<Notice>> {
		let (event, notices) = self
			.append(tx, change, key, None, chrono::Utc::now())
			.await?;
		if let Change::Refused(reason) = event.change {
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
		let conductor = RunInput::locked_run(tx, id).await?;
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
