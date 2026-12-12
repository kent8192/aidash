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

impl Saved {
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
				self.state
					.apply(&event)
					.map_err(|why| Error::Internal(format!("Invalid committed change: {why:?}")))?;
				self.runtime.work = self.state.work.clone();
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
		let source = if conductor.is_local(store.deployment.as_str()) {
			conductor.thread_id
		} else {
			native::query_scalar(
				&Query::select()
					.column("id")
					.from("threads")
					.and_where(Expr::col("incoming_admission").eq(Expr::value(id)))
					.and_where(Expr::col("deleted_at").is_null())
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut *tx)
			.await?
		};
		let key = format!("team-notice:send-hold:{thread}:{}:{index}", event.sequence);
		let cause = state.cause_at(event.sequence);
		let content = notice.messages.join("\n\n");
		if crate::apps::execution::services::input_ledger::closing(&conductor) {
			// A late provider report still contributes spend. The notice remains
			// on the Thread if the original Conductor Run has already ended.
			crate::apps::workspaces::models::Message::append_caused(
				&mut *tx, source, "system", &content, &key, None, cause,
			)
			.await?;
		} else {
			work_queues::deliver_notice_in(store, tx, source, id, &content, key, cause).await?;
		}
	}
	Ok(())
}
