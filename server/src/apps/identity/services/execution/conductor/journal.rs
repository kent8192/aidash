//! Map one stream to the conductor's runtime view. Physical Subnode IDs
//! identify the execution authority allocated by Management for a document.
use super::*;
use crate::apps::execution::models::subnode_journal::{self, Append, JournalEvent, Stream};
use crate::cache::{
	CachedSubnodeJournal, JournalCache, JournalIdentity, SUBNODE_JOURNAL_FORMAT_VERSION,
	event_digest,
};
use aidash_domain::topology::{
	journal::{self, Change, Command, Event, State},
	team::Notice,
};
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{JoinType, Order, TableRef};
use std::collections::{BTreeMap, BTreeSet};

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

pub(crate) struct SubnodeTarget {
	pub identity: JournalIdentity,
	pub committed_sequence: u64,
	pub head_dedup_key: Option<String>,
	pub has_direct_appends: bool,
}

impl SubnodeTarget {
	fn stream(&self) -> Stream {
		Stream {
			tenant: self.identity.tenant.clone(),
			node: self.identity.node.clone(),
			card: self.identity.card_trace,
			subnode: self.identity.subnode,
		}
	}
}

/// Fetch placement, Card trace, and the latest committed sequence for all
/// requested Subnodes in one batch query from PostgreSQL (ADR 0116).
pub(crate) async fn fetch_targets(
	tx: &mut dyn TransactionExecutor,
	deployment: &str,
	subnodes: &[Uuid],
) -> Result<BTreeMap<Uuid, SubnodeTarget>> {
	let unique: Vec<Uuid> = subnodes
		.iter()
		.copied()
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();
	if unique.is_empty() {
		return Ok(BTreeMap::new());
	}
	let mut head = Query::select();
	head.distinct_on([Alias::new("subnode")])
		.columns(["subnode", "sequence", "dedup_key"].map(Alias::new))
		.from(Alias::new("subnode_journal_events"))
		.and_where(Expr::col("subnode").is_in(unique.iter().copied().map(Expr::value)))
		.and_where(subnode_journal::committed_only_predicate(None))
		.order_by(Alias::new("subnode"), Order::Asc)
		.order_by(Alias::new("sequence"), Order::Desc);

	// The transaction can have an XID for unrelated work. Probe beyond each
	// committed head in this same snapshot before loading any private suffix.
	let direct = Query::select()
		.expr(Expr::value(1_i64))
		.from_as(Alias::new("subnode_journal_events"), Alias::new("pending"))
		.and_where(Expr::col(("pending", "subnode")).equals(("t", "id")))
		.and_where(Expr::col(("pending", "sequence")).gt(Expr::cust("COALESCE(head.sequence, 0)")))
		.to_owned();
	let mut query = Query::select();
	query
		.with_cte("head", head)
		.column((Alias::new("t"), Alias::new("id")))
		.column((Alias::new("t"), Alias::new("tenant")))
		.column((Alias::new("t"), Alias::new("node")))
		.expr_as(
			Expr::cust("COALESCE(t.card_thread_id, t.id)"),
			Alias::new("local_card"),
		)
		.expr_as(
			Expr::cust("(ara.description -> 'node_handoff' ->> 'trace_id')"),
			Alias::new("remote_trace_id"),
		)
		.expr_as(
			Expr::cust("COALESCE(nn.cell, 'default')"),
			Alias::new("cell"),
		)
		.expr_as(
			Expr::cust("COALESCE(nn.cell_generation, 0)"),
			Alias::new("placement_generation"),
		)
		.expr_as(
			Expr::cust("COALESCE(head.sequence, 0)"),
			Alias::new("committed_sequence"),
		)
		.column((Alias::new("head"), Alias::new("dedup_key")))
		.expr_as(Expr::exists(direct), Alias::new("has_direct_appends"))
		.from_as(Alias::new("threads"), Alias::new("t"))
		.join(
			JoinType::LeftJoin,
			TableRef::table_alias(Alias::new("threads"), Alias::new("lc")),
			Expr::cust("lc.id = COALESCE(t.card_thread_id, t.id)"),
		)
		.join(
			JoinType::LeftJoin,
			TableRef::table_alias(
				Alias::new("authorization_remote_admissions"),
				Alias::new("ara"),
			),
			Expr::col(("ara", "id")).equals(("lc", "incoming_admission")),
		)
		.join(
			JoinType::LeftJoin,
			TableRef::table_alias(Alias::new("node_names"), Alias::new("nn")),
			Expr::col(("nn", "tenant"))
				.equals(("t", "tenant"))
				.and(Expr::col(("nn", "name")).equals(("t", "node"))),
		)
		.left_join(
			Alias::new("head"),
			Expr::col(("head", "subnode")).equals(("t", "id")),
		)
		.and_where(Expr::col(("t", "id")).is_in(unique.iter().copied().map(Expr::value)));

	let (sql, values) = query.build(PostgresQueryBuilder);
	let rows =
		crate::database::native::Executor::rows(&mut *tx, &sql, convert_values(values)).await?;
	let mut targets = BTreeMap::new();
	for row in rows {
		let subnode: Uuid = row.try_get("id")?;
		let tenant: String = row.try_get("tenant")?;
		let node: String = row.try_get("node")?;
		let local_card: Uuid = row.try_get("local_card")?;
		let remote_trace_id: Option<String> = row.try_get("remote_trace_id")?;
		let card_trace = remote_trace_id
			.as_deref()
			.and_then(|value| Uuid::parse_str(value).ok())
			.unwrap_or(local_card);
		let cell: String = row.try_get("cell")?;
		let placement_generation: i64 = row.try_get("placement_generation")?;
		let committed_seq_raw: i64 = row.try_get("committed_sequence")?;
		let committed_sequence = u64::try_from(committed_seq_raw)
			.map_err(|_| Error::Internal("Negative Subnode Journal sequence".into()))?;
		let head_dedup_key: Option<String> = row.try_get("dedup_key")?;
		let has_direct_appends: bool = row.try_get("has_direct_appends")?;
		targets.insert(
			subnode,
			SubnodeTarget {
				identity: JournalIdentity {
					deployment: deployment.to_owned(),
					cell,
					placement_generation,
					tenant,
					node,
					card_trace,
					subnode,
				},
				committed_sequence,
				head_dedup_key,
				has_direct_appends,
			},
		);
	}
	Ok(targets)
}

async fn try_delta_replay(
	tx: &mut dyn TransactionExecutor,
	stream: &Stream,
	target: &SubnodeTarget,
	candidate: CachedSubnodeJournal,
	cache: &JournalCache,
) -> Result<Option<(State, Option<Uuid>)>> {
	let target_seq = target.committed_sequence;
	if candidate.sequence == target_seq {
		if target.head_dedup_key.as_deref() == Some(candidate.head_dedup_key.as_str()) {
			cache.record_delta_hit();
			return Ok(Some((candidate.state, candidate.management_subnode)));
		}
		cache.record_anomaly();
		return Ok(None);
	}
	let min_seq = i64::try_from(candidate.sequence)
		.map_err(|_| Error::Internal("Journal sequence exhausted".into()))?;
	let max_seq = i64::try_from(target_seq)
		.map_err(|_| Error::Internal("Journal sequence exhausted".into()))?;
	let rows = stream.committed_range(tx, min_seq, max_seq).await?;
	let decoded = stream.decode_with_management(rows)?;
	let Some((anchor_event, _)) = decoded.first() else {
		cache.record_anomaly();
		return Ok(None);
	};
	if anchor_event.sequence != candidate.sequence
		|| anchor_event.dedup_key != candidate.head_dedup_key
		|| event_digest(anchor_event)? != candidate.head_event_digest
	{
		cache.record_anomaly();
		return Ok(None);
	}
	let delta = &decoded[1..];
	let expected_len = usize::try_from(target_seq - candidate.sequence).unwrap_or(usize::MAX);
	if delta.len() != expected_len {
		cache.record_anomaly();
		return Ok(None);
	}
	let mut state = candidate.state;
	let mut management_subnode = candidate.management_subnode;
	for (expected_seq, (event, mgmt)) in (candidate.sequence + 1..).zip(delta.iter()) {
		if event.sequence != expected_seq {
			cache.record_anomaly();
			return Ok(None);
		}
		if state.apply(event).is_err() {
			cache.record_anomaly();
			return Ok(None);
		}
		if matches!(event.change, Change::TopologyApplied(_)) {
			management_subnode = *mgmt;
		}
	}
	if state.sequence != target_seq {
		cache.record_anomaly();
		return Ok(None);
	}
	let Some((tail_event, _)) = delta.last() else {
		cache.record_anomaly();
		return Ok(None);
	};
	if target.head_dedup_key.as_deref() != Some(tail_event.dedup_key.as_str()) {
		cache.record_anomaly();
		return Ok(None);
	}
	let cached = CachedSubnodeJournal {
		identity: target.identity.clone(),
		history_generation: cache.history_generation(),
		format_version: SUBNODE_JOURNAL_FORMAT_VERSION,
		sequence: target_seq,
		head_dedup_key: tail_event.dedup_key.clone(),
		head_event_digest: event_digest(tail_event)?,
		management_subnode,
		state: state.clone(),
	};
	cache.record_delta_hit();
	cache.publish_journal_state(&cached).await;
	Ok(Some((state, management_subnode)))
}

async fn full_reconstruct_committed(
	rows: Vec<JournalEvent>,
	stream: &Stream,
	target: &SubnodeTarget,
	cache: &JournalCache,
) -> Result<(State, Option<Uuid>)> {
	cache.record_full_rebuild();
	let target_seq = target.committed_sequence;
	let decoded = stream.decode_with_management(rows)?;
	let expected_len = usize::try_from(target_seq).unwrap_or(usize::MAX);
	if decoded.len() != expected_len {
		return Err(Error::Internal(
			"Corrupt Subnode Journal: missing committed sequence".into(),
		));
	}
	for (index, (event, _)) in decoded.iter().enumerate() {
		if event.sequence != (index as u64) + 1 {
			return Err(Error::Internal(
				"Corrupt Subnode Journal: non-contiguous sequence".into(),
			));
		}
	}
	let events: Vec<&Event> = decoded.iter().map(|(event, _)| event).collect();
	let mut state = State::default();
	for event in events {
		state
			.apply(event)
			.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why:?}")))?;
	}
	if state.sequence != target_seq {
		return Err(Error::Internal(
			"Corrupt Subnode Journal: sequence mismatch".into(),
		));
	}
	let management_subnode = decoded
		.iter()
		.rev()
		.find(|(event, _)| matches!(event.change, Change::TopologyApplied(_)))
		.and_then(|(_, mgmt)| *mgmt);
	if let Some((tail_event, _)) = decoded.last() {
		let cached = CachedSubnodeJournal {
			identity: target.identity.clone(),
			history_generation: cache.history_generation(),
			format_version: SUBNODE_JOURNAL_FORMAT_VERSION,
			sequence: target_seq,
			head_dedup_key: tail_event.dedup_key.clone(),
			head_event_digest: event_digest(tail_event)?,
			management_subnode,
			state: state.clone(),
		};
		cache.publish_journal_state(&cached).await;
	}
	Ok((state, management_subnode))
}

fn apply_uncommitted_overlay(
	stream: &Stream,
	uncommitted: Vec<JournalEvent>,
	mut state: State,
	mut management_subnode: Option<Uuid>,
) -> Result<(State, Option<Uuid>)> {
	if uncommitted.is_empty() {
		return Ok((state, management_subnode));
	}
	let decoded = stream.decode_with_management(uncommitted)?;
	for (event, mgmt) in decoded {
		state
			.apply(&event)
			.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why:?}")))?;
		if matches!(event.change, Change::TopologyApplied(_)) {
			management_subnode = mgmt;
		}
	}
	Ok((state, management_subnode))
}

/// Validate all heads in one statement. Group cold misses by tenant so
/// adding participants does not add full Journal queries.
pub(super) async fn load_batch(
	tx: &mut dyn TransactionExecutor,
	subnodes: &[Uuid],
	deployment: &str,
	cache: &JournalCache,
) -> Result<BTreeMap<Uuid, Option<Saved>>> {
	let targets = fetch_targets(tx, deployment, subnodes).await?;
	if subnodes.iter().any(|id| !targets.contains_key(id)) {
		return Err(Error::NotFound("Subnode Journal".into()));
	}
	let mut result = BTreeMap::new();
	let mut misses = BTreeMap::<String, BTreeSet<Uuid>>::new();
	for (&id, target) in &targets {
		let stream = target.stream();
		let committed = if target.committed_sequence == 0 {
			Some((State::default(), None))
		} else if let Some(hit) = cache
			.get_exact_journal(
				&target.identity,
				target.committed_sequence,
				target.head_dedup_key.as_deref(),
			)
			.await
		{
			Some((hit.state, hit.management_subnode))
		} else if let Some(candidate) = cache
			.get_delta_candidate(&target.identity, target.committed_sequence)
			.await
		{
			try_delta_replay(tx, &stream, target, candidate, cache).await?
		} else {
			None
		};
		let Some((state, physical)) = committed else {
			misses.entry(stream.tenant).or_default().insert(id);
			continue;
		};
		let max = i64::try_from(target.committed_sequence)
			.map_err(|_| Error::Internal("Journal sequence exhausted".into()))?;
		let suffix = stream
			.uncommitted_rows(tx, max, target.has_direct_appends)
			.await?;
		let (state, physical) = apply_uncommitted_overlay(&stream, suffix, state, physical)?;
		result.insert(id, saved_from_state(stream, state, physical)?);
	}
	for (tenant, ids) in misses {
		let mut rows = Stream::stored_rows_for(tx, &tenant, &ids).await?;
		for id in ids {
			let target = &targets[&id];
			let stream = target.stream();
			let mut events = rows.remove(&id).unwrap_or_default();
			// Only the prefix confirmed by fetch_targets may enter a shared cache.
			let max = i64::try_from(target.committed_sequence)
				.map_err(|_| Error::Internal("Journal sequence exhausted".into()))?;
			events.truncate(events.partition_point(|row| row.sequence <= max));
			let suffix = stream
				.uncommitted_rows(tx, max, target.has_direct_appends)
				.await?;
			if events.last().map(|row| row.dedup_key.as_str()) != target.head_dedup_key.as_deref() {
				return Err(Error::Internal(
					"Subnode Journal head changed during replay".into(),
				));
			}
			let (state, physical) =
				full_reconstruct_committed(events, &stream, target, cache).await?;
			let (state, physical) = apply_uncommitted_overlay(&stream, suffix, state, physical)?;
			result.insert(id, saved_from_state(stream, state, physical)?);
		}
	}
	Ok(result)
}

/// Read one Subnode Journal using the cross-request cache.
pub(crate) async fn read_cached(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	deployment: &str,
	cache: &JournalCache,
) -> Result<Option<Saved>> {
	load_batch(tx, &[thread], deployment, cache)
		.await?
		.remove(&thread)
		.ok_or_else(|| Error::NotFound("Subnode Journal".into()))
}

pub(crate) async fn read(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<Option<Saved>> {
	let stream = stream(tx, thread).await?;
	let rows = stream.rows(tx).await?;
	reconstruct(stream, rows)
}

/// Resolve the Card trace once for sibling Subnodes. Restore each distinct
/// Journal once, including transaction-local appends, before projecting it.
pub(super) async fn read_many(
	tx: &mut dyn TransactionExecutor,
	threads: BTreeSet<Uuid>,
) -> Result<BTreeMap<Uuid, Saved>> {
	if threads.is_empty() {
		return Ok(BTreeMap::new());
	}
	let records = native::query(
		&Query::select()
			.columns(["id", "tenant", "node", "card_thread_id"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").is_in(threads.iter().copied().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	let mut traces = BTreeMap::new();
	let mut streams = BTreeMap::new();
	let mut tenants = BTreeMap::<String, BTreeSet<Uuid>>::new();
	for row in records {
		let subnode: Uuid = row.try_get("id")?;
		let tenant: String = row.try_get("tenant")?;
		let local = row
			.try_get::<Option<Uuid>>("card_thread_id")?
			.unwrap_or(subnode);
		let card = match traces.entry(local) {
			std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
			std::collections::btree_map::Entry::Vacant(entry) => *entry.insert(
				nodes::arrival_in(tx, local)
					.await?
					.and_then(|route| route.trace_id)
					.unwrap_or(local),
			),
		};
		tenants.entry(tenant.clone()).or_default().insert(subnode);
		streams.insert(
			subnode,
			Stream {
				tenant,
				node: row.try_get("node")?,
				card,
				subnode,
			},
		);
	}
	if streams.len() != threads.len() {
		return Err(Error::NotFound("Subnode Thread".into()));
	}
	let mut teams = BTreeMap::new();
	for (tenant, ids) in tenants {
		let mut rows = Stream::rows_for(tx, &tenant, &ids).await?;
		for id in ids {
			let stream = streams.remove(&id).expect("grouped stream");
			let team = reconstruct(stream, rows.remove(&id).unwrap_or_default())?
				.ok_or_else(|| Error::NotFound("Subnode Journal".into()))?;
			teams.insert(id, team);
		}
	}
	Ok(teams)
}

fn reconstruct(stream: Stream, rows: Vec<JournalEvent>) -> Result<Option<Saved>> {
	let physical = rows
		.iter()
		.rev()
		.find(|row| row.event.0["change"].get("topology_applied").is_some())
		.and_then(|row| row.management_subnode);
	let events = stream.decode(rows)?;
	let state = journal::fold(&events)
		.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why:?}")))?;
	saved_from_state(stream, state, physical)
}

fn saved_from_state(
	stream: Stream,
	state: State,
	management_subnode: Option<Uuid>,
) -> Result<Option<Saved>> {
	let physical = management_subnode.map(SubnodeId);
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
	let mut slots: BTreeMap<_, _> = topology::team::queued_slots(&applied.document)
		.into_iter()
		.map(|slot| (slot.queue.clone(), slot))
		.collect();
	for (name, q) in &state.queues {
		let slot = slots
			.remove(name)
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
			crate::apps::workspaces::models::Message::append_caused(
				&mut *tx, source, "system", &content, &key, None, cause,
			)
			.await?;
		} else {
			work_queues::deliver_notice_in(store, tx, id, &content, key, cause).await?;
		}
	}
	Ok(())
}
