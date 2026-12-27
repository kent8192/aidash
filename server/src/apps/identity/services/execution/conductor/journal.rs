//! Map one stream to the conductor's runtime view. Physical Subnode IDs
//! identify the execution authority allocated by Management for a document.
#[path = "journal/effects.rs"]
pub(crate) mod effects;
#[path = "journal/reconcile.rs"]
pub(crate) mod reconcile;

use super::*;
use crate::apps::execution::models::subnode_journal::{Append, EffectPolicy, JournalEvent, Stream};
use crate::apps::workspaces::models::Publisher;
use crate::cache::{
	CachedSubnodeJournal, JournalCache, JournalIdentity, SUBNODE_JOURNAL_FORMAT_VERSION,
	event_digest,
};
use aidash_domain::agent_result::render_texts;
use aidash_domain::settlement::{PilotGate, PilotGateConfig, QueueId};
use aidash_domain::topology::{
	journal::{self, Change, Command, Effect, Event, State},
	team::Notice,
	work_queue::PilotOccasion,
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
		.and_where(native::committed_row(None))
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
			Expr::cust("public.aidash_cache_placement(t.tenant, t.node)"),
			Alias::new("placement"),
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
		let placement: String = row.try_get("placement")?;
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
					placement,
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
		let Ok(next) = state.appended(event) else {
			cache.record_anomaly();
			return Ok(None);
		};
		state = next;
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
	let state = journal::fold(decoded.iter().map(|(event, _)| event))
		.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why}")))?;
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
		state = state
			.appended(&event)
			.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why}")))?;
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
	let stopped: Vec<Uuid> = result
		.iter()
		.filter_map(|(&id, team)| {
			team.as_ref()
				.is_some_and(|saved| saved.state.stopped.is_some())
				.then_some(id)
		})
		.collect();
	if !stopped.is_empty() {
		let pending = cards_with_pending_stop_effects(tx, &stopped).await?;
		for id in pending {
			if let Some(Some(saved)) = result.get_mut(&id) {
				saved.pending_stop_effects = true;
			}
		}
	}
	Ok(result)
}

async fn cards_with_pending_stop_effects(
	tx: &mut dyn TransactionExecutor,
	cards: &[Uuid],
) -> Result<BTreeSet<Uuid>> {
	if cards.is_empty() {
		return Ok(BTreeSet::new());
	}
	let rows: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.distinct()
			.column(Alias::new("card_id"))
			.from(Alias::new("card_effects"))
			.and_where(Expr::col("card_id").is_in(cards.iter().copied().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	Ok(rows.into_iter().collect())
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
	let mut saved = reconstruct(stream, rows)?;
	if let Some(team) = saved.as_mut()
		&& team.state.stopped.is_some()
	{
		team.pending_stop_effects = !cards_with_pending_stop_effects(tx, &[thread])
			.await?
			.is_empty();
	}
	Ok(saved)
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
	let stopped: Vec<Uuid> = teams
		.iter()
		.filter_map(|(&id, team)| team.state.stopped.is_some().then_some(id))
		.collect();
	if !stopped.is_empty() {
		let pending = cards_with_pending_stop_effects(tx, &stopped).await?;
		for id in pending {
			if let Some(team) = teams.get_mut(&id) {
				team.pending_stop_effects = true;
			}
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
		.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why}")))?;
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
						external_agent: b.external_agent.clone(),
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
					external_agent: b.external_agent.clone(),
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
		pending_stop_effects: false,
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
							external_agent: m.external_agent.clone(),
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
		self.append_item_progress_with_policy(tx, journal::AdmissionPolicy::default())
			.await
	}

	pub(super) async fn append_item_progress_with_policy(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		policy: journal::AdmissionPolicy,
	) -> Result<()> {
		if let Some(progress) = self.item_progress()? {
			let key = format!("items:{}:{}", self.state.sequence, Uuid::new_v4());
			self.change_with_policy(tx, Change::ItemsAdvanced(Box::new(progress)), key, policy)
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
			.map(|queue| {
				let mut summary = queue.summary();
				summary.evidence_gates_retired = self.state.evidence_cutover.is_some();
				for entry in &mut summary.items {
					entry.follow_ups = self
						.state
						.follow_ups
						.item_summaries(&summary.queue, &entry.item_id);
				}
				summary
			})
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

	/// Append one change and journal what it means to the Pilot Gate of each
	/// Work Queue (ADR 0253 Section 4). Every change of a team passes here, so
	/// a queue cannot move without its gate.
	// The arguments are one Journal append record plus its two policies.
	#[allow(clippy::too_many_arguments)]
	async fn append_raw(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		sender_task: Option<Uuid>,
		at: chrono::DateTime<chrono::Utc>,
		policy: EffectPolicy,
		admission: journal::AdmissionPolicy,
	) -> Result<(Event, Vec<Notice>, Vec<Effect>)> {
		let held = self.held_queues();
		let before = self.state.sequence;
		let appended = self
			.append_once(&mut *tx, change, key, sender_task, at, policy, admission)
			.await?;
		// A replayed command was observed when it was written.
		if self.state.sequence > before {
			self.observe_gates(tx, &appended.0.change, &held, at)
				.await?;
		}
		Ok(appended)
	}

	fn held_queues(&self) -> BTreeSet<String> {
		self.state
			.queues
			.iter()
			.filter(|(_, queue)| queue.state.circuit_breaker.hold.is_some())
			.map(|(name, _)| name.clone())
			.collect()
	}

	async fn observe_gates(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: &Change,
		held: &BTreeSet<String>,
		at: chrono::DateTime<chrono::Utc>,
	) -> Result<()> {
		if matches!(
			change,
			Change::Refused(_) | Change::PilotGateRecorded { .. } | Change::Evaluated { .. }
		) {
			return Ok(());
		}
		let enqueued = match change {
			Change::Enqueued { queue, .. }
			| Change::QueuePassEnqueued { queue, .. }
			| Change::QueuePassAdmitted { queue, .. } => Some(queue.as_str()),
			_ => None,
		};
		let names: Vec<String> = self
			.state
			.queues
			.iter()
			.filter(|(name, queue)| {
				queue.state.pilot_gate.is_some() || enqueued == Some(name.as_str())
			})
			.map(|(name, _)| name.clone())
			.collect();
		for name in names {
			let occasion = PilotOccasion {
				enqueued: enqueued == Some(name.as_str()),
				reopened: held.contains(&name)
					&& self.state.queues[&name]
						.state
						.circuit_breaker
						.hold
						.is_none(),
			};
			self.observe_gate(&mut *tx, &name, occasion, at).await?;
		}
		Ok(())
	}

	/// Bring the Pilot Gate of one queue in line with its rows and the time.
	pub(super) async fn observe_gate(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		name: &str,
		occasion: PilotOccasion,
		at: chrono::DateTime<chrono::Utc>,
	) -> Result<()> {
		// An ended team records no more changes and starts nothing either.
		if self.state.stopped.is_some() || self.state.orphaned_by.is_some() {
			return Ok(());
		}
		let (Some(stream), Some(queue)) = (&self.stream, self.state.queues.get(name)) else {
			return Ok(());
		};
		let gate = QueueId::new(stream.tenant.clone(), stream.subnode, name)?;
		let known = queue
			.state
			.pilot_gate
			.as_ref()
			.and_then(PilotGate::endpoints);
		// A queue that left the document drains with the endpoints it had.
		let Some(endpoints) =
			work_queues::pilot::endpoints(&self.state, name)?.or_else(|| known.cloned())
		else {
			return Ok(());
		};
		let events = queue
			.observe_pilot(&gate, PilotGateConfig::default(), &endpoints, occasion, at)
			.map_err(|refusal| {
				Error::Internal(format!("Pilot Gate of Work Queue {name:?}: {refusal}"))
			})?;
		if events.is_empty() {
			return Ok(());
		}
		let key = format!("pilot-gate:{name}:{}", self.state.sequence);
		let recorded = Change::PilotGateRecorded {
			queue: name.to_owned(),
			gate,
			events,
		};
		let (event, ..) = self
			.append_once(
				tx,
				recorded,
				key,
				None,
				at,
				EffectPolicy::RequireNone,
				Default::default(),
			)
			.await?;
		if let Change::Refused(reason) = event.change {
			return Err(Error::Conflict(format!(
				"Pilot Gate transition refused: {reason}"
			)));
		}
		// The dispatcher reads the runtime copy.
		if let Some(runtime) = self.runtime.queues.get_mut(name) {
			let gate = &self.state.queues[name].state.pilot_gate;
			runtime.state.pilot_gate.clone_from(gate);
		}
		Ok(())
	}

	#[allow(clippy::too_many_arguments)]
	async fn append_once(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		sender_task: Option<Uuid>,
		at: chrono::DateTime<chrono::Utc>,
		policy: EffectPolicy,
		admission: journal::AdmissionPolicy,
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
			.append_checked_with_policy(tx, command, self.subnode.map(|s| s.0), policy, admission)
			.await?
		{
			Append::Written(event, notices, effects) => {
				let previous_work = self.state.work.clone();
				let next =
					self.state.clone().appended(&event).map_err(|why| {
						Error::Internal(format!("Invalid committed change: {why}"))
					})?;
				// An item with a Task is settled where that Task ends.
				let ended = self.state.ended_unstarted(&next);
				if !ended.is_empty() {
					let parent = matches!(
						&event.change,
						Change::Stopped {
							scope: journal::Stop::Parent,
							..
						} | Change::GuardedStop {
							scope: journal::Stop::Parent,
							..
						}
					);
					crate::apps::execution::repositories::settlement::terminal::end_unstarted_items_in(
						&mut *tx,
						&stream.tenant,
						stream.subnode,
						&ended,
						parent,
						event.at,
					)
					.await?;
				}
				self.state = next;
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
						| Change::GuardedStop { .. }
						| Change::NodeStopRequested { .. }
						| Change::NodeStopConfirmed { .. }
				) {
					self.runtime
						.pending_nodes
						.clone_from(&self.state.pending_nodes);
				}
				if matches!(
					event.change,
					Change::Stopped { .. } | Change::GuardedStop { .. }
				) {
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
		self.append_with_policy(
			tx,
			change,
			key,
			sender_task,
			at,
			journal::AdmissionPolicy::default(),
		)
		.await
	}

	/// [`Self::append`] under an explicit admission policy (ADR 0240 §8).
	pub(crate) async fn append_with_policy(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		sender_task: Option<Uuid>,
		at: chrono::DateTime<chrono::Utc>,
		admission: journal::AdmissionPolicy,
	) -> Result<(Event, Vec<Notice>)> {
		let (event, notices, _) = self
			.append_raw(
				tx,
				change,
				key,
				sender_task,
				at,
				EffectPolicy::RequireNone,
				admission,
			)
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
		self.append_in_with_policy(
			store,
			tx,
			change,
			key,
			sender_task,
			at,
			journal::AdmissionPolicy::default(),
		)
		.await
	}

	/// [`Self::append_in`] under an explicit admission policy, for the changes
	/// only the Conductor Request contract admits (ADR 0240 §8).
	// The arguments are one Journal append record plus its admission policy;
	// a wrapper struct would only rename them at each call site.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn append_in_with_policy(
		&mut self,
		store: &crate::store::Store,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		sender_task: Option<Uuid>,
		at: chrono::DateTime<chrono::Utc>,
		admission: journal::AdmissionPolicy,
	) -> Result<(Event, Vec<Notice>)> {
		let change = match change {
			Change::Stopped {
				scope:
					scope
					@ (journal::Stop::Subnode | journal::Stop::Parent | journal::Stop::Orphaned(_)),
				reason,
			} => {
				let deferred = effects::deferred(tx, &self.state, &scope).await?;
				if deferred.is_empty() && !matches!(scope, journal::Stop::Parent) {
					Change::Stopped { scope, reason }
				} else {
					Change::GuardedStop {
						scope,
						reason,
						deferred,
					}
				}
			}
			other => other,
		};
		let (event, notices, effects) = self
			.append_raw(
				tx,
				change,
				key,
				sender_task,
				at,
				EffectPolicy::Return,
				admission,
			)
			.await?;
		if effects.is_empty() {
			return Ok((event, notices));
		}
		// A stop of the whole team reaches every member; a busy one leaves
		// its effect to the Card Writer instead of failing the stop (#1847).
		let team_stop = matches!(
			event.change,
			Change::GuardedStop { .. }
				| Change::Stopped {
					scope: journal::Stop::Subnode
						| journal::Stop::Parent
						| journal::Stop::Orphaned(_),
					..
				}
		);
		match self.stream.as_ref().filter(|_| team_stop) {
			Some(stream) => {
				if effects::queue_stop(
					tx,
					store,
					stream.subnode,
					&effects,
					self.state.parent_cancelled,
				)
				.await?
				{
					self.pending_stop_effects = true;
				}
			}
			None => effects::apply_effects(tx, store, &effects).await?,
		}
		Ok((event, notices))
	}

	pub(crate) async fn change(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
	) -> Result<Vec<Notice>> {
		self.change_with_policy(tx, change, key, journal::AdmissionPolicy::default())
			.await
	}

	pub(crate) async fn change_with_policy(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		policy: journal::AdmissionPolicy,
	) -> Result<Vec<Notice>> {
		let attempted = change_name(&change);
		let (event, notices) = self
			.append_with_policy(tx, change, key, None, chrono::Utc::now(), policy)
			.await?;
		if let Change::Refused(reason) = event.change {
			tracing::warn!(change = attempted, ?reason, "Subnode transition refused");
			return Err(Error::Conflict(format!(
				"Subnode transition refused: {reason}"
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
		self.change_in_with_policy(store, tx, change, key, journal::AdmissionPolicy::default())
			.await
	}

	pub(crate) async fn change_in_with_policy(
		&mut self,
		store: &crate::store::Store,
		tx: &mut dyn TransactionExecutor,
		change: Change,
		key: String,
		policy: journal::AdmissionPolicy,
	) -> Result<Vec<Notice>> {
		let attempted = change_name(&change);
		let (event, notices) = self
			.append_in_with_policy(store, tx, change, key, None, chrono::Utc::now(), policy)
			.await?;
		if let Change::Refused(reason) = event.change {
			tracing::warn!(change = attempted, ?reason, "Subnode transition refused");
			return Err(Error::Conflict(format!(
				"Subnode transition refused: {reason}"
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
		let id = state.runtime.conductor.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let conductor = RunInput::read_run(tx, id).await?;
		let key = format!("team-notice:send-hold:{thread}:{}:{index}", event.sequence);
		let cause = state.cause_at(event.sequence);
		let content = render_texts(&notice.messages);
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
					key: Some(&key),
					publisher: Publisher::System,
					cause,
				},
				aidash_domain::provenance::Audience::Thread(source),
			)
			.await?;
		} else {
			work_queues::deliver_notice_in(store, tx, id, &notice.messages, key, None, cause)
				.await?;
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
	use crate::database::fixture::PoolFixture as _;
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

	use crate::apps::identity::services::execution::conductor::registry_fixtures::test_entry;

	#[test]
	fn item_progress_ignores_lifecycle_only_diffs_and_emits_delivery_progress() {
		let doc = sample_doc();
		let mut saved = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			pending_stop_effects: false,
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
		let exec = ItemExecution::new("p1", BTreeSet::from(["worker".to_owned()]));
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
		let pages = &progress.queues["pages"];
		assert_eq!(pages.waiter.as_deref(), Some("feeder"));
		assert_eq!(pages.executions["p1"].history.len(), 1);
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
		crate::database::test_root(async |outside| {
			registry
				.register(
					outside,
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
		})
		.await
		.unwrap();
		let agent = crate::database::test_root(async |outside| {
			registry
				.register(
					outside,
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
		})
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
			pending_stop_effects: false,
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
			external_agent: None,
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
					confirmed_inputs: Default::default(),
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
