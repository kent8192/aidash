//! Server Work Queue & Conductor Runtime execution layer (ADR 0193).
use super::{Access, Error, Federation, Result, Saved, nodes, plan, teams};
use crate::{
	apps::{
		execution::{
			models::{RunInput, task_pods::SpaceBaseVersion},
			repositories::work_queue_signals,
		},
		identity::repositories::{budgets, subnodes::Management},
		workspaces::models::Message,
	},
	database::native,
	store::Store,
};
use aidash_application::ports::subnodes::ManageScope;
use aidash_domain::{
	Run, Task, TaskModel,
	budgets::Gate,
	deliverable::Completion,
	goal::{TaskOutcome, Verdict},
	nodes::NodeAddress,
	subnodes::{Allowance, SubnodeId},
	topology::{
		Participant, QueueItemInput, QueueItemSpec, QueueSource, Topology,
		team::{Notice, QueuedSlot, can_enqueue, queued_slots},
		work_queue::{
			AcpItemMetadata, AcpProfileKey, AcpProfileMode, AggregatedManifest, Congestion,
			CongestionKind, DispatchAdmission, QueueItemStatus, ScalingChange, ScalingSignals,
			WorkQueueState, WorkQueueSummary, normalize_item,
		},
	},
};
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

const MAX_MANIFEST_BYTES: u64 = 1 << 20;
/// Dispatches of one item after which an infrastructure failure counts as a
/// logical one, so an item that keeps failing for the same reason ends (#1403).
const MAX_ITEM_ATTEMPTS: u32 = 3;
/// How long a settled item's Task tree stays in the response count, so the
/// responses it gave just before settling still reach the next pass.
const SETTLED_TREE_KEEP: chrono::Duration = chrono::Duration::seconds(30);

mod slot_serde {
	use super::QueuedSlot;
	use serde::{Deserialize, Deserializer, Serialize, Serializer};
	use std::collections::BTreeSet;

	#[derive(Serialize, Deserialize)]
	struct WireSlot {
		queue: String,
		members: BTreeSet<String>,
		entries: BTreeSet<String>,
		exits: BTreeSet<String>,
		upstream: BTreeSet<String>,
	}

	pub(super) fn serialize<S: Serializer>(
		slot: &QueuedSlot,
		serializer: S,
	) -> Result<S::Ok, S::Error> {
		WireSlot {
			queue: slot.queue.clone(),
			members: slot.members.clone(),
			entries: slot.entries.clone(),
			exits: slot.exits.clone(),
			upstream: slot.upstream.clone(),
		}
		.serialize(serializer)
	}

	pub(super) fn deserialize<'de, D: Deserializer<'de>>(
		deserializer: D,
	) -> Result<QueuedSlot, D::Error> {
		let wire = WireSlot::deserialize(deserializer)?;
		Ok(QueuedSlot {
			queue: wire.queue,
			members: wire.members,
			entries: wire.entries,
			exits: wire.exits,
			upstream: wire.upstream,
		})
	}
}

/// Durable runtime state for one Work Queue inside a Conducted Thread.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WorkQueueRuntime {
	pub state: WorkQueueState,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub waiter: Option<String>,
	#[serde(with = "slot_serde")]
	pub slot: QueuedSlot,
	/// When the evaluation loop last read this queue's signals; the next pass
	/// reads from here (#1403).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_evaluated_at: Option<DateTime<Utc>>,
	/// An item Task waited for Pod capacity at the latest evaluation; nothing
	/// new starts meanwhile (decision 12).
	#[serde(default)]
	pub capacity_waiting: bool,
	/// Item Task trees that settled recently, with when: their last responses
	/// still count in the next evaluation.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub settled_trees: Vec<(Uuid, DateTime<Utc>)>,
}

/// Settlement outcome for a single Work Queue child Task.
#[derive(Clone, Debug)]
pub(crate) enum ItemOutcome {
	Completed {
		summary: Option<String>,
		fold_conflict: Option<String>,
		acp: Option<AcpItemMetadata>,
	},
	TransientFailure {
		error: String,
	},
	LogicalFailure {
		error: String,
	},
	AcpSignInRequired {
		profile: AcpProfileKey,
		request_id: String,
	},
	AcpAllowanceExhausted {
		profile: AcpProfileKey,
		reset_at: Option<String>,
		reason: String,
	},
	AcpUnknownDisconnect {
		detail: String,
	},
}

/// Result of settling one Work Queue item.
#[derive(Clone, Debug)]
pub(crate) struct SettleDecision {
	pub wave_completed: Option<AggregatedManifest>,
	pub cancelled_items: Vec<String>,
	pub emit_sign_in_prompt: bool,
	pub circuit_broken: bool,
	pub should_dispatch_more: bool,
}

/// Select the `/profile` concurrency mode for an ACP External Agent Pod (#1321's ACP delegation ADR + ADR 0193).
#[allow(dead_code)]
pub(crate) fn acp_profile_mode(for_sign_in_or_refresh: bool) -> AcpProfileMode {
	if for_sign_in_or_refresh {
		AcpProfileMode::MasterSerialized
	} else {
		AcpProfileMode::EphemeralSnapshot
	}
}

impl WorkQueueRuntime {
	pub(crate) fn new(queue: impl Into<String>, limit: Option<u32>, slot: QueuedSlot) -> Self {
		Self {
			state: WorkQueueState::new(queue, limit),
			waiter: None,
			slot,
			last_evaluated_at: None,
			capacity_waiting: false,
			settled_trees: Vec::new(),
		}
	}

	#[allow(dead_code)]
	pub(crate) fn summary(&self) -> WorkQueueSummary {
		self.state.summary()
	}

	/// Apply item settlement to the Work Queue state machine and emit Prometheus metrics.
	pub(crate) fn on_item_settled(
		&mut self,
		item_id: &str,
		outcome: ItemOutcome,
		now: DateTime<Utc>,
	) -> SettleDecision {
		let queue = self.state.queue.clone();
		let (child_task, attempts) = self
			.state
			.items
			.get(item_id)
			.map_or((None, 0), |item| (item.child_task_id, item.attempts));
		// An item that keeps failing for infrastructure reasons ends instead of
		// looping (#1403 decision 15).
		let outcome = match outcome {
			ItemOutcome::TransientFailure { error } if attempts >= MAX_ITEM_ATTEMPTS => {
				ItemOutcome::LogicalFailure {
					error: format!("Failed {attempts} times for infrastructure reasons: {error}"),
				}
			}
			other => other,
		};
		let wave = self
			.state
			.items
			.get(item_id)
			.map(|item| item.wave.clone())
			.or_else(|| self.state.current_wave.clone())
			.unwrap_or_default();
		let mut emit_sign_in_prompt = false;
		let mut circuit_broken = false;
		let mut cancelled_items = Vec::new();

		match outcome {
			ItemOutcome::Completed {
				summary: _,
				fold_conflict: Some(conflict),
				..
			} => {
				self.state.record_fold_conflict(item_id, conflict);
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "fold_conflict"
				)
				.increment(1);
			}
			ItemOutcome::Completed {
				summary,
				fold_conflict: None,
				acp,
			} => {
				self.state.record_success(item_id, summary, acp);
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "completed"
				)
				.increment(1);
			}
			ItemOutcome::TransientFailure { error } => {
				self.state.record_transient_failure(item_id, error);
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "retried"
				)
				.increment(1);
			}
			ItemOutcome::LogicalFailure { error } => {
				cancelled_items = self.state.record_logical_failure(item_id, error);
				circuit_broken = self.state.circuit_breaker.tripped;
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "failed"
				)
				.increment(1);
			}
			ItemOutcome::AcpSignInRequired {
				profile,
				request_id,
			} => {
				emit_sign_in_prompt = self
					.state
					.record_acp_sign_in_required(item_id, profile, request_id);
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "waiting_sign_in"
				)
				.increment(1);
			}
			ItemOutcome::AcpAllowanceExhausted {
				profile,
				reset_at,
				reason,
			} => {
				self.state
					.record_acp_allowance_exhausted(item_id, &profile, reset_at, reason);
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "waiting_outage"
				)
				.increment(1);
			}
			ItemOutcome::AcpUnknownDisconnect { detail } => {
				self.state.record_acp_unknown_disconnect(item_id, detail);
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "needs_reconciliation"
				)
				.increment(1);
			}
		}

		if let Some(task) = child_task {
			self.settled_trees.push((task, now));
		}
		emit_queue_gauges(&self.state);
		let wave_completed = (!wave.is_empty() && self.state.wave_complete(&wave))
			.then(|| self.state.manifest(&wave));
		let should_dispatch_more = self.state.runnable_count() > 0;
		SettleDecision {
			wave_completed,
			cancelled_items,
			emit_sign_in_prompt,
			circuit_broken,
			should_dispatch_more,
		}
	}
}

pub(crate) fn emit_queue_gauges(state: &WorkQueueState) {
	metrics::gauge!(
		"aidash_work_queue_runnable_items",
		"queue" => state.queue.clone()
	)
	.set(state.runnable_count() as f64);
	metrics::gauge!(
		"aidash_work_queue_active_concurrency",
		"queue" => state.queue.clone()
	)
	.set(state.running_count() as f64);
}

/// Synchronize `runtime.queues` with the declared queues and their derived interfaces.
/// `limits` is the person-owned ceiling per queue (ADR 0193): the Conductor's
/// document never carries it. A changed limit applies from the next dispatch
/// slot without cancelling running items.
pub(crate) fn sync_queues(
	doc: &Topology,
	limits: &BTreeMap<String, u32>,
	runtime: &mut teams::Runtime,
) -> Result<()> {
	let slots = queued_slots(doc);
	let declared: BTreeSet<&str> = doc
		.load_balancing
		.iter()
		.map(|lb| lb.queue.as_str())
		.collect();

	for (name, existing) in &runtime.queues {
		if !declared.contains(name.as_str())
			&& existing
				.state
				.items
				.values()
				.any(|item| !item.status.is_terminal())
		{
			return Err(Error::Conflict(format!(
				"Work Queue {name:?} has unfinished items and cannot be removed."
			)));
		}
	}
	runtime
		.queues
		.retain(|name, _| declared.contains(name.as_str()));

	for slot in slots {
		let queue = slot.queue.clone();
		let new_max = limits.get(&queue).copied();
		if let Some(existing) = runtime.queues.get_mut(&queue) {
			if existing
				.state
				.items
				.values()
				.any(|item| !item.status.is_terminal() && !slot.members.contains(&item.entry))
			{
				return Err(Error::Conflict(format!(
					"Work Queue {queue:?} cannot lose a Participant with unfinished items."
				)));
			}
			let prev_limit = existing.state.scaler.current_limit;
			existing.slot = slot;
			existing.state.scaler.set_max_concurrency(new_max);
			if existing.state.scaler.current_limit != prev_limit {
				metrics::counter!(
					"aidash_work_queue_scale_adjustments_total",
					"queue" => queue.clone(),
					"reason" => "person_limit"
				)
				.increment(1);
			}
			emit_queue_gauges(&existing.state);
		} else {
			let created = WorkQueueRuntime::new(&queue, new_max, slot);
			emit_queue_gauges(&created.state);
			runtime.queues.insert(queue.clone(), created);
		}
	}
	Ok(())
}

/// Apply a person's queue limit to the live runtime, from the next dispatch
/// slot. `None` clears the ceiling and returns the queue to unbounded-but-
/// scaled slow-start/AIMD. Reports whether a live queue took the edit.
pub(crate) fn apply_person_limit(
	runtime: &mut teams::Runtime,
	queue: &str,
	limit: Option<u32>,
) -> bool {
	let Some(existing) = runtime.queues.get_mut(queue) else {
		return false;
	};
	let prev_limit = existing.state.scaler.current_limit;
	existing.state.scaler.set_max_concurrency(limit);
	if existing.state.scaler.current_limit != prev_limit {
		metrics::counter!(
			"aidash_work_queue_scale_adjustments_total",
			"queue" => queue.to_owned(),
			"reason" => "person_limit"
		)
		.increment(1);
	}
	emit_queue_gauges(&existing.state);
	true
}

/// Whether every Work Queue in the team has settled: each declared queue has
/// received its items and none is still pending, running or waiting out an
/// outage. A queue that declares a source but holds no items has not started.
pub(crate) fn settled(document: &Topology, runtime: &teams::Runtime) -> bool {
	let started = document.load_balancing.iter().all(|lb| {
		lb.source.is_none()
			|| runtime
				.queues
				.get(&lb.queue)
				.is_some_and(|queue| !queue.state.items.is_empty())
	});
	started
		&& runtime.queues.values().all(|queue| {
			queue
				.state
				.items
				.values()
				.all(|item| item.status.is_terminal())
		})
}

/// Set of Participant IDs owned by any declared Work Queue body.
pub(crate) fn queued_member_ids(runtime: &teams::Runtime) -> BTreeSet<String> {
	runtime
		.queues
		.values()
		.flat_map(|q| q.slot.members.iter().cloned())
		.collect()
}

/// Find the Participant ID owning a running Work Queue child Task, if any.
pub(crate) fn participant_for_task(runtime: &teams::Runtime, task_id: Uuid) -> Option<String> {
	runtime.queues.values().find_map(|q| {
		q.state
			.items
			.values()
			.find(|item| item.child_task_id == Some(task_id))
			.map(|item| item.entry.clone())
	})
}

/// A pass owns a separate wave. Explicit queue_enqueue waves keep their caller
/// as the recipient, even if an unrelated pass settles between them.
pub(super) fn enqueue_pass(
	state: &mut Saved,
	notice: &Notice,
	source: Uuid,
) -> Result<Option<String>> {
	let Some(holder) = notice.recipient.as_deref() else {
		return Ok(None);
	};
	let Some(queue) = state
		.runtime
		.queues
		.values_mut()
		.find(|q| q.slot.members.contains(holder))
	else {
		return Ok(None);
	};
	let item_id = format!("pass-{}", Uuid::new_v4());
	state
		.runtime
		.work
		.bind_queue(holder, &item_id)
		.map_err(|e| Error::Refused(e.into()))?;
	let spec = QueueItemSpec {
		item_id: item_id.clone(),
		instruction: notice.messages.join("\n\n"),
		inputs: vec![],
		completion_criteria: None,
	};
	let (_, added) = queue
		.state
		.enqueue_wave(holder, Some(item_id), vec![spec])
		.map_err(Error::Invalid)?;
	queue.state.set_source_task(&added, source);
	emit_queue_gauges(&queue.state);
	Ok(Some(queue.slot.queue.clone()))
}

/// Enqueue a wave into `queue` from an authorized upstream Participant (`queue_enqueue` tool).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn enqueue(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	card_thread_id: Uuid,
	caller: &str,
	input: &Value,
	key: &str,
) -> Result<Value> {
	let queue_name = input["queue"]
		.as_str()
		.filter(|s| !s.trim().is_empty())
		.ok_or_else(|| Error::Invalid("A Work Queue name is required.".into()))?;
	if !can_enqueue(&state.document, caller, queue_name) {
		return Err(Error::Forbidden);
	}
	let wave = input.get("wave").and_then(Value::as_str).map(str::to_owned);
	let specs = parse_enqueue_specs(access, f, card_thread_id, input).await?;

	let (wave_id, added) = {
		let queue_rt = state
			.runtime
			.queues
			.get_mut(queue_name)
			.ok_or_else(|| Error::Invalid(format!("Unknown Work Queue {queue_name:?}.")))?;
		let entry_id = state
			.document
			.threads
			.iter()
			.flat_map(|thread| &thread.pass)
			.find(|[from, to]| from == caller && queue_rt.slot.entries.contains(to))
			.map(|[_, to]| to)
			.ok_or(Error::Forbidden)?;
		queue_rt.waiter = Some(caller.to_owned());
		let (wave_id, added) = queue_rt
			.state
			.enqueue_wave(entry_id, wave, specs)
			.map_err(Error::Invalid)?;
		// Items start from the enqueuing Participant's Task Layer (#1386).
		queue_rt.state.set_source_task(&added, run.task_id);
		metrics::counter!(
			"aidash_work_queue_items_total",
			"queue" => queue_name.to_owned(),
			"status" => "enqueued"
		)
		.increment(added.len() as u64);
		emit_queue_gauges(&queue_rt.state);
		(wave_id, added)
	};
	let dispatched = dispatch_queue_batch(access, f, state, run, queue_name, key).await?;

	f.store
		.event(
			&mut access.tx,
			Some(card_thread_id),
			"work_queue.enqueued",
			json!({
				"queue": queue_name,
				"wave": wave_id,
				"caller": caller,
				"items": added.len(),
				"dispatched": dispatched.len(),
			}),
		)
		.await?;

	Ok(json!({
		"queue": queue_name,
		"wave": wave_id,
		"enqueued": added.len(),
		"dispatched": dispatched.len(),
		"child_tasks": dispatched,
		"team_wait": true,
		"wait_seconds": 3600,
	}))
}

/// Dispatch declarative `load_balancing.source` items on `work_handoff` for any
/// entry-point Work Queue.
pub(crate) async fn handoff_sources(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	task: &Task,
	handoff_instruction: &str,
	key: &str,
) -> Result<Vec<Uuid>> {
	let entry_set: BTreeSet<&str> = state
		.document
		.entry_points
		.iter()
		.map(String::as_str)
		.collect();
	let mut dispatched_tasks = Vec::new();
	let targets: Vec<(String, QueueSource, String)> = state
		.document
		.load_balancing
		.iter()
		.filter_map(|lb| {
			let source = lb.source.clone()?;
			let queue_rt = state.runtime.queues.get(&lb.queue)?;
			let entry_id = queue_rt
				.slot
				.entries
				.iter()
				.find(|e| entry_set.contains(e.as_str()))?
				.clone();
			Some((lb.queue.clone(), source, entry_id))
		})
		.collect();

	for (queue_name, source, entry_id) in targets {
		let mut specs = resolve_source(access, f, task.thread_id, &source).await?;
		for spec in &mut specs {
			spec.instruction = format!("{}\n\nContext: {}", spec.instruction, handoff_instruction);
		}
		let (wave_id, added) = {
			let queue_rt = state
				.runtime
				.queues
				.get_mut(&queue_name)
				.ok_or(Error::Forbidden)?;
			queue_rt.waiter = None;
			let (wave_id, added) = queue_rt
				.state
				.enqueue_wave(&entry_id, None, specs)
				.map_err(Error::Invalid)?;
			metrics::counter!(
				"aidash_work_queue_items_total",
				"queue" => queue_name.clone(),
				"status" => "enqueued"
			)
			.increment(added.len() as u64);
			emit_queue_gauges(&queue_rt.state);
			(wave_id, added)
		};
		let batch = dispatch_queue_batch(access, f, state, run, &queue_name, key).await?;
		f.store
			.event(
				&mut access.tx,
				Some(task.thread_id),
				"work_queue.enqueued",
				json!({
					"queue": queue_name,
					"wave": wave_id,
					"caller": "conductor",
					"items": added.len(),
					"dispatched": batch.len(),
				}),
			)
			.await?;
		dispatched_tasks.extend(batch);
	}
	Ok(dispatched_tasks)
}

pub(super) async fn dispatch_queue_batch(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	creator_run: &Run,
	queue_name: &str,
	key: &str,
) -> Result<Vec<Uuid>> {
	let subnode_id = state.subnode.ok_or(Error::Forbidden)?;
	let now = Utc::now();
	// Ask the Budgets only when an item could start: the gate reads every
	// covering Budget.
	let wants_items = state
		.runtime
		.queues
		.get(queue_name)
		.is_some_and(|q| q.state.runnable_count() > 0 && !q.state.window_full());
	if !wants_items {
		return Ok(Vec::new());
	}
	// The same gate the item Runs pass: they draw on their creator's person,
	// Node and Duty Budgets (ADR 0143). A Soft Limit never closes it.
	let budget_refused = !matches!(
		budgets::gate(&mut **access.tx, creator_run.id, now)
			.await?
			.0,
		Gate::Open
	);
	let mut management = Management {
		access,
		federation: f,
		creator_authority: Allowance::default(),
		candidate_authority: Some(Allowance::default()),
		message_limit: 0,
	};
	let subnode = management.lock(subnode_id).await?.ok_or(Error::Forbidden)?;
	let balancing = state
		.document
		.load_balancing
		.iter()
		.find(|lb| lb.queue == queue_name)
		.ok_or(Error::Forbidden)?;
	let items_to_spawn: Vec<SpawnItem> = {
		let queue_rt = state
			.runtime
			.queues
			.get_mut(queue_name)
			.ok_or(Error::Forbidden)?;
		let ids = queue_rt.state.next_dispatch_batch(DispatchAdmission {
			budget_refused,
			capacity_waiting: queue_rt.capacity_waiting,
			now,
		});
		// The first pass reads from the first dispatch, not from a fixed 5 s
		// back, so the responses given before it still count.
		if !ids.is_empty() {
			queue_rt.last_evaluated_at.get_or_insert(now);
		}
		ids.into_iter()
			.filter_map(|id| {
				queue_rt.state.items.get(&id).map(|rec| SpawnItem {
					entry: rec.entry.clone(),
					criteria: balancing.effective_criteria(&rec.spec).to_owned(),
					id,
					spec: rec.spec.clone(),
					output_dir: rec.output_dir.clone(),
					attempts: rec.attempts,
					capacity_returns: rec.capacity_returns,
					source_task: rec.source_task_id,
				})
			})
			.collect()
	};
	if items_to_spawn.is_empty() {
		return Ok(Vec::new());
	}

	let doc_json = serde_json::to_string(&state.document)?;
	let mut spawned = Vec::with_capacity(items_to_spawn.len());
	for SpawnItem {
		entry,
		id: item_id,
		spec,
		output_dir,
		attempts,
		capacity_returns,
		source_task,
		criteria,
	} in items_to_spawn
	{
		let entry_id = entry.as_str();
		let entry_team = resolve_participant_ref(&state.document, entry_id)?;
		let mut instruction = item_task_instruction(
			queue_name,
			entry_id,
			&item_id,
			&output_dir,
			&spec,
			&criteria,
			&doc_json,
		);
		if let Some(written) = state.runtime.playbook_instructions.get(entry_id) {
			use std::fmt::Write as _;
			let _ = write!(
				instruction,
				"\n\nPlaybook instruction for seat {entry_id}\n\n{written}"
			);
		}
		if state.runtime.work.holds_item(entry_id, &item_id)
			&& state
				.document
				.threads
				.iter()
				.flat_map(|thread| &thread.back)
				.any(|back| {
					back.pair[0] == entry_id
						&& back.control() == aidash_domain::topology::LoopControl::BreakContinue
				}) {
			instruction.push_str("\n\nBefore finishing, call pass with loop set to continue or break. The host applies your choice when the item settles.");
		}
		// A capacity return leaves `attempts` where it was, so the key also
		// carries the return count to ask for a fresh Task (#1503 D11).
		let mut item_key = format!("{key}:wq:{queue_name}:{item_id}:a{attempts}");
		if capacity_returns > 0 {
			use std::fmt::Write as _;
			write!(item_key, ":c{capacity_returns}").expect("writing to a String");
		}
		let title = format!("{queue_name}/{item_id}");
		let (child_task_id, _) = management
			.task_for(
				&subnode,
				&entry_team,
				&creator_run.metadata(),
				&item_key,
				&title,
				&instruction,
				None,
				state.runtime.models.get(entry_id).cloned(),
				// The criteria are the item's Goal: the Goal judge decides success
				// (#1403 decision 13).
				Some(criteria),
			)
			.await?;
		let tenant = management.access.identity.tenant.clone();
		work_queue_signals::mark_work_queue_item(
			management.access.tx.native_mut(),
			&tenant,
			child_task_id,
		)
		.await?;
		if let Some(source) = source_task {
			crate::apps::execution::repositories::task_pods::record_layer_source(
				management.access.tx.native_mut(),
				&tenant,
				child_task_id,
				source,
			)
			.await?;
		}
		if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
			queue_rt.state.bind_child_task(&item_id, child_task_id);
			emit_queue_gauges(&queue_rt.state);
		}
		spawned.push(child_task_id);
	}
	Ok(spawned)
}

/// One item picked for dispatch, with the criteria that become its Goal.
struct SpawnItem {
	entry: String,
	id: String,
	spec: QueueItemSpec,
	output_dir: String,
	attempts: u32,
	capacity_returns: u32,
	source_task: Option<Uuid>,
	criteria: String,
}

fn resolve_participant_ref(
	doc: &Topology,
	participant_id: &str,
) -> Result<aidash_domain::registry::EntityRef> {
	let participant = doc
		.participants
		.iter()
		.find(|p| p.id() == participant_id)
		.ok_or(Error::Forbidden)?;
	let raw = match participant {
		Participant::Agent { agent, .. } => agent.as_str(),
		Participant::ExternalAgent { external_agent, .. } => external_agent.as_str(),
		_ => return Err(Error::Forbidden),
	};
	super::reference(raw).ok_or(Error::Forbidden)
}

fn item_task_instruction(
	queue_name: &str,
	participant_id: &str,
	item_id: &str,
	output_dir: &str,
	spec: &QueueItemSpec,
	criteria: &str,
	topology_json: &str,
) -> String {
	let mut text = format!(
		"Work Queue: {queue_name}\nItem ID: {item_id}\nParticipant ID: {participant_id}\n\
		 Write all item outputs under your host-assigned directory prefix: {output_dir}\n\n\
		 Task Instruction:\n{}",
		spec.instruction
	);
	if !spec.inputs.is_empty() {
		text.push_str("\n\nInputs:\n");
		for input in &spec.inputs {
			text.push_str("- ");
			text.push_str(input);
			text.push('\n');
		}
	}
	text.push_str("\nCompletion Criteria (your Goal):\n");
	text.push_str(criteria);
	text.push_str("\n\nTeam Topology: ");
	text.push_str(topology_json);
	text
}

async fn parse_enqueue_specs(
	access: &mut Access,
	f: &Federation,
	thread_id: Uuid,
	input: &Value,
) -> Result<Vec<QueueItemSpec>> {
	if let Some(items_val) = input.get("items").filter(|v| !v.is_null()) {
		let items: Vec<QueueItemInput> = serde_json::from_value(items_val.clone())?;
		if items.is_empty() {
			return Err(Error::Invalid(
				"Provide at least one item to enqueue.".into(),
			));
		}
		return Ok(items
			.iter()
			.enumerate()
			.map(|(i, item)| normalize_item(item, i))
			.collect());
	}
	if let Some(source_val) = input.get("source").filter(|v| !v.is_null()) {
		let source: QueueSource = serde_json::from_value(source_val.clone())?;
		return resolve_source(access, f, thread_id, &source).await;
	}
	Err(Error::Invalid(
		"Provide either items or source when calling queue_enqueue.".into(),
	))
}

async fn resolve_source(
	access: &mut Access,
	f: &Federation,
	thread_id: Uuid,
	source: &QueueSource,
) -> Result<Vec<QueueItemSpec>> {
	match source {
		QueueSource::Items { items } => {
			if items.is_empty() {
				return Err(Error::Invalid(
					"Provide at least one item in source.items.".into(),
				));
			}
			Ok(items
				.iter()
				.enumerate()
				.map(|(i, item)| normalize_item(item, i))
				.collect())
		}
		QueueSource::Glob { glob } => resolve_glob(access, f, thread_id, glob).await,
		QueueSource::ManifestPath { manifest_path } => {
			resolve_manifest_path(access, f, thread_id, manifest_path).await
		}
	}
}

async fn load_space_manifest(
	access: &mut Access,
	f: &Federation,
	thread_id: Uuid,
) -> Result<aidash_domain::scratch::space_base::SpaceBaseManifest> {
	let tenant = access.identity.tenant.clone();
	let space = crate::apps::workspaces::repositories::scratch::thread_space_id(
		&mut **access.tx,
		&tenant,
		thread_id,
	)
	.await?;
	let version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(space))
		.filter(SpaceBaseVersion::field_is_current().eq(true))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or_else(|| {
			Error::Invalid("No Scratch Space files exist for this Work Queue source.".into())
		})?;
	let digest = version
		.digest
		.parse()
		.map_err(|_| Error::Invalid("Invalid Space Base digest.".into()))?;
	let blobs = f.store.capabilities.blob_store().await?;
	Ok(aidash_application::scratch::space_base::read_manifest(
		blobs.as_ref(),
		&tenant,
		digest,
		version.manifest_bytes as u64,
	)
	.await?)
}

fn compile_glob(pattern: &str) -> Result<regex::Regex> {
	let trimmed = pattern.trim().trim_start_matches('/');
	let normalized = trimmed.strip_prefix("work/").unwrap_or(trimmed);
	if normalized.is_empty() || normalized.len() > 1024 {
		return Err(Error::Invalid("Invalid Work Queue glob pattern.".into()));
	}
	let mut regex = String::from("^");
	let mut chars = normalized.chars().peekable();
	while let Some(ch) = chars.next() {
		match ch {
			'*' if chars.next_if_eq(&'*').is_some() => {
				if chars.peek() == Some(&'/') {
					chars.next();
					regex.push_str("(?:.*/)?");
				} else {
					regex.push_str(".*");
				}
			}
			'*' => regex.push_str("[^/]*"),
			'?' => regex.push_str("[^/]"),
			ch => regex.push_str(&regex::escape(&ch.to_string())),
		}
	}
	regex.push('$');
	regex::Regex::new(&regex).map_err(|e| Error::Invalid(e.to_string()))
}

/// The most Space Base paths a "not found" source error suggests.
const CANDIDATE_LIMIT: usize = 5;

/// Space Base paths whose file name `wanted` accepts, sorted, as stored but
/// without the `work/` prefix (#1448). Source paths stay full paths from
/// `/work`; this only helps the Conductor find where a member wrote the file.
fn candidate_paths<'a>(
	paths: impl Iterator<Item = &'a str>,
	wanted: impl Fn(&str) -> bool,
) -> Vec<String> {
	let mut found: Vec<String> = paths
		.map(|path| path.strip_prefix("work/").unwrap_or(path))
		.filter(|path| wanted(path.rsplit('/').next().unwrap_or(path)))
		.map(str::to_owned)
		.collect();
	found.sort();
	found.dedup();
	found.truncate(CANDIDATE_LIMIT);
	found
}

fn did_you_mean<'a>(paths: impl Iterator<Item = &'a str>, wanted: impl Fn(&str) -> bool) -> String {
	let found = candidate_paths(paths, wanted);
	if found.is_empty() {
		return String::new();
	}
	let quoted: Vec<_> = found.iter().map(|path| format!("{path:?}")).collect();
	format!(" Did you mean {}?", quoted.join(", "))
}

async fn resolve_glob(
	access: &mut Access,
	f: &Federation,
	thread_id: Uuid,
	pattern: &str,
) -> Result<Vec<QueueItemSpec>> {
	let regex = compile_glob(pattern)?;
	let manifest = load_space_manifest(access, f, thread_id).await?;
	let mut matches: Vec<String> = manifest
		.files()
		.filter_map(|(path, _)| {
			let rel = path.strip_prefix("work/").unwrap_or(path);
			(regex.is_match(rel) || regex.is_match(path)).then(|| rel.to_owned())
		})
		.collect();
	matches.sort();
	matches.dedup();
	if matches.is_empty() {
		let last = pattern.rsplit('/').next().unwrap_or(pattern);
		let hint = match compile_glob(last) {
			Ok(name) => did_you_mean(manifest.files().map(|(path, _)| path), |n| name.is_match(n)),
			Err(_) => String::new(),
		};
		return Err(Error::Invalid(format!(
			"No Scratch Space files matched Work Queue glob {pattern:?}.{hint}"
		)));
	}
	Ok(matches
		.into_iter()
		.enumerate()
		.map(|(i, path)| normalize_item(&QueueItemInput::Shorthand(path), i))
		.collect())
}

async fn resolve_manifest_path(
	access: &mut Access,
	f: &Federation,
	thread_id: Uuid,
	manifest_path: &str,
) -> Result<Vec<QueueItemSpec>> {
	let trimmed = manifest_path.trim().trim_start_matches('/');
	let work_prefixed = format!("work/{}", trimmed.strip_prefix("work/").unwrap_or(trimmed));
	let manifest = load_space_manifest(access, f, thread_id).await?;
	let digest = manifest
		.files()
		.find(|(path, _)| *path == trimmed || *path == work_prefixed)
		.map(|(_, d)| d)
		.ok_or_else(|| {
			let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
			let hint = did_you_mean(manifest.files().map(|(path, _)| path), |n| n == name);
			Error::Invalid(format!(
				"Work Queue manifest {manifest_path:?} was not found in the Scratch Space.{hint}"
			))
		})?;
	let blobs = f.store.capabilities.blob_store().await?;
	let tenant = access.identity.tenant.clone();
	let reader = blobs
		.get(&tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound("Work Queue manifest blob".into()))?;
	let mut bytes = Vec::new();
	reader
		.take(MAX_MANIFEST_BYTES + 1)
		.read_to_end(&mut bytes)
		.await?;
	if bytes.len() as u64 > MAX_MANIFEST_BYTES {
		return Err(Error::Invalid(
			"Work Queue manifest exceeds 1 MiB limit.".into(),
		));
	}
	let raw: Value = serde_json::from_slice(&bytes)?;
	let inputs: Vec<QueueItemInput> = if raw.is_array() {
		serde_json::from_value(raw)?
	} else if let Some(items) = raw.get("items") {
		serde_json::from_value(items.clone())?
	} else {
		return Err(Error::Invalid(
			"Work Queue manifest must be a JSON array or {\"items\": [...]}.".into(),
		));
	};
	if inputs.is_empty() {
		return Err(Error::Invalid(
			"Work Queue manifest contains no items.".into(),
		));
	}
	Ok(inputs
		.iter()
		.enumerate()
		.map(|(i, item)| normalize_item(item, i))
		.collect())
}

/// Machine tokens an External Agent Pod puts in its failure text. Free prose
/// never classifies an item: only these exact tokens do (#1403 decision 15).
const SIGN_IN_TOKEN: &str = "EXTERNAL_AGENT_SIGN_IN";
const ALLOWANCE_TOKEN: &str = "EXTERNAL_AGENT_ALLOWANCE_EXHAUSTED";
const DISCONNECT_TOKEN: &str = "EXTERNAL_AGENT_UNKNOWN_DISCONNECT";

/// How a child Task ended, from what the completion recorded: the Goal judge's
/// verdict, the Agent's declared outcome and the Harness failure, never the
/// completion's prose.
///
/// - A completion that did not fail carries a terminal Goal verdict `met` (the
///   completion path refuses it otherwise): confirmed success.
/// - A Goal verdict `impossible` or an Agent `could_not` is a logical failure.
/// - A Task Aidash itself ended as failed (`harness_failure`) is an
///   infrastructure failure: the item is retried, up to
///   `MAX_ITEM_ATTEMPTS`.
fn classify_outcome(completion: &Completion) -> ItemOutcome {
	let text = completion.text.as_str();
	if !completion.failed() {
		let fold_conflict = text
			.lines()
			.filter(|line| line.starts_with("Fold conflict:"))
			.collect::<Vec<_>>();
		return ItemOutcome::Completed {
			summary: (!text.trim().is_empty()).then(|| text.to_owned()),
			fold_conflict: (!fold_conflict.is_empty()).then(|| fold_conflict.join("; ")),
			acp: None,
		};
	}
	let failure = completion
		.harness_failure
		.as_deref()
		.filter(|reason| !reason.trim().is_empty())
		.unwrap_or(text);
	let carries = |token: &str| text.contains(token) || failure.contains(token);
	let profile = || AcpProfileKey {
		requester: "requester".into(),
		harness: "external_agent".into(),
	};
	if carries(SIGN_IN_TOKEN) {
		return ItemOutcome::AcpSignInRequired {
			profile: profile(),
			request_id: failure.to_owned(),
		};
	}
	if carries(ALLOWANCE_TOKEN) {
		return ItemOutcome::AcpAllowanceExhausted {
			profile: profile(),
			reset_at: None,
			reason: failure.to_owned(),
		};
	}
	if carries(DISCONNECT_TOKEN) {
		return ItemOutcome::AcpUnknownDisconnect {
			detail: failure.to_owned(),
		};
	}
	if let Some(judgment) = completion
		.verdict
		.as_ref()
		.filter(|judgment| judgment.verdict == Verdict::Impossible)
	{
		return ItemOutcome::LogicalFailure {
			error: format!("The Goal is impossible: {}", judgment.reason),
		};
	}
	if completion.outcome == Some(TaskOutcome::CouldNot) {
		return ItemOutcome::LogicalFailure {
			error: completion
				.outcome_reason
				.clone()
				.unwrap_or_else(|| "The Agent could not do the item.".into()),
		};
	}
	ItemOutcome::TransientFailure {
		error: failure.to_owned(),
	}
}

/// Before the worker fences its final answer, return an omitted loop decision
/// as a new input. Settlement rechecks the choice under the Card lock.
pub(crate) async fn request_missing_pass(
	store: &Store,
	tx: &mut native::Transaction,
	run: &Run,
) -> Result<bool> {
	if work_queue_signals::queue_item_root(tx, run.task_id).await? != Some(run.task_id) {
		return Ok(false);
	}
	// The caller already holds the Run. Read the Card without taking its
	// lock here: Participant operations lock the Card before the Run.
	let Some(card) = native::query(
		&Query::select()
			.columns(["topology", "tenant"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column(Alias::new("card_thread_id"))
						.from(Alias::new("threads"))
						.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
						.to_owned(),
				),
			)
			.and_where(Expr::col("topology").is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?
	else {
		return Ok(false);
	};
	let state: Saved = serde_json::from_value(card.try_get("topology")?)?;
	let Some(item) = state
		.runtime
		.queues
		.values()
		.flat_map(|q| q.state.items.values())
		.find(|item| {
			item.child_task_id == Some(run.task_id)
				&& item.status == QueueItemStatus::Running
				&& item.pass.is_none()
		})
	else {
		return Ok(false);
	};
	if !state.runtime.work.holds_item(&item.entry, &item.item_id) {
		return Ok(false);
	}
	let tenant: String = card.try_get("tenant")?;
	let max_rounds = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		&mut **tx, &tenant,
	)
	.await?;
	let Err(reason) = state.runtime.work.check_queue_pass(
		&state.document,
		&item.entry,
		&item.item_id,
		None,
		u64::from(max_rounds),
	) else {
		return Ok(false);
	};
	deliver_notice_in(
		store,
		tx,
		run.thread_id,
		run.id,
		&format!("Before completing this queue item, choose a route. {reason}"),
		format!(
			"{}queue-choice:{}:{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			run.id,
			run.observed_input_seq
		),
	)
	.await?;
	Ok(true)
}

/// Settle a completed or failed child Task into its owning Work Queue inside
/// the Task completion transaction.
pub(crate) async fn settle_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	task: &Task,
	completion: Option<&Completion>,
) -> Result<()> {
	use crate::apps::execution::repositories::task_pods::waits;
	if completion.is_none() && waits::returned_reason(tx, task.id).await?.is_none() {
		return Ok(());
	}
	let card_thread: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("card_thread_id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(task.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.flatten();
	let Some(root_thread_id) = card_thread else {
		waits::clear(tx, task.id).await?;
		return Ok(());
	};
	// Lock the Card row in the same order as Conductor operations.
	let Some(card) = native::query(
		&Query::select()
			.columns(["topology", "tenant"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
			.and_where(Expr::col("deleted_at").is_null())
			.lock(reinhardt::query::LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?
	else {
		waits::clear(tx, task.id).await?;
		return Ok(());
	};
	let Some(topology_val) = card.try_get::<Option<Value>>("topology")? else {
		waits::clear(tx, task.id).await?;
		return Ok(());
	};
	let mut state: Saved = serde_json::from_value(topology_val)?;
	let target = state.runtime.queues.iter().find_map(|(q_name, q)| {
		q.state
			.items
			.iter()
			// A closed queue already reads the item cancelled; a Run that
			// finishes after the stop does not reopen it (#1408).
			.find(|(_, rec)| rec.child_task_id == Some(task.id) && !rec.status.is_terminal())
			.map(|(item_id, _)| (q_name.clone(), item_id.clone()))
	});
	let Some((queue_name, item_id)) = target else {
		waits::clear(tx, task.id).await?;
		return Ok(());
	};

	// The Task waited out the Pod capacity deadline: its item goes back to the
	// queue as "capacity" without counting an attempt or tripping the circuit
	// breaker, and its next dispatch works on a fresh Task (#1503 decision 11).
	if waits::take_returned(tx, task.id).await? {
		if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
			queue_rt.state.record_capacity_return(&item_id);
			emit_queue_gauges(&queue_rt.state);
		}
		state.runtime.last_change_at = Some(chrono::Utc::now());
		store
			.event(
				tx,
				Some(root_thread_id),
				"work_queue.item_capacity_returned",
				json!({
					"queue": queue_name,
					"item_id": item_id,
					"task_id": task.id,
				}),
			)
			.await?;
		native::query(
			&Query::update()
				.table(Alias::new("threads"))
				.value(Alias::new("topology"), serde_json::to_value(&state)?)
				.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		return Ok(());
	}

	let Some(completion) = completion else {
		return Ok(());
	};
	let outcome = classify_outcome(completion);
	state.runtime.last_change_at = Some(chrono::Utc::now());
	let (decision, waiter) = {
		let queue_rt = state
			.runtime
			.queues
			.get_mut(&queue_name)
			.ok_or(Error::Forbidden)?;
		let decision = queue_rt.on_item_settled(&item_id, outcome, Utc::now());
		(decision, queue_rt.waiter.clone())
	};

	store
		.event(
			tx,
			Some(root_thread_id),
			"work_queue.item_settled",
			json!({
				"queue": queue_name,
				"item_id": item_id,
				"task_id": task.id,
				"circuit_broken": decision.circuit_broken,
				"emit_sign_in_prompt": decision.emit_sign_in_prompt,
				"should_dispatch_more": decision.should_dispatch_more,
			}),
		)
		.await?;

	let mut waves = Vec::new();
	if let Some(manifest) = decision.wave_completed {
		waves.push((item_id, manifest));
	}
	// Each pass owns a separate wave. A cancelled pass has no child Task
	// to release its work, so settle it before checking the team below.
	let queue = &state.runtime.queues[&queue_name].state;
	for id in decision.cancelled_items {
		let item = &queue.items[&id];
		if state.runtime.work.holds_item(&item.entry, &id) {
			waves.push((id, queue.manifest(&item.wave)));
		}
	}
	for (item_id, manifest) in &waves {
		let item = &state.runtime.queues[&queue_name].state.items[item_id];
		if state.runtime.work.holds_item(&item.entry, item_id) {
			let tenant: String = card.try_get("tenant")?;
			let max_rounds =
				crate::apps::identity::repositories::execution_settings::topology_max_rounds(
					&mut **tx, &tenant,
				)
				.await?;
			let mut content = manifest_content(manifest)?;
			if item.status == QueueItemStatus::Completed
				&& let Some(pass) = &item.pass
			{
				content.push_str("\n\n");
				content.push_str(&pass.content);
			}
			let pass = state
				.runtime
				.work
				.settle_queue(&state.document, item, &content, u64::from(max_rounds))
				.map_err(|e| Error::Refused(e.into()))?;
			for link in pass.destinations.keys() {
				let thread = *state.runtime.links.get(link).ok_or(Error::Forbidden)?;
				Message::append_keyed(
					&mut **tx,
					thread,
					"system",
					&content,
					&format!("queue-pass:{item_id}:{thread}"),
					None,
				)
				.await?;
			}
			for (i, stop) in pass.ceilings_reached.into_iter().enumerate() {
				let thread = *state
					.runtime
					.links
					.get(&stop.thread)
					.ok_or(Error::Forbidden)?;
				let notice = stop.message();
				let key = format!("queue-ceiling:{item_id}:{i}");
				Message::append_keyed(&mut **tx, thread, "system", &notice, &key, None).await?;
				deliver_notice_in(
					store,
					tx,
					root_thread_id,
					state.runtime.conductor.ok_or(Error::Forbidden)?,
					&notice,
					format!("{}{key}", aidash_domain::run_input::TEAM_NOTICE_PREFIX),
				)
				.await?;
			}
			for (index, notice) in pass.notices.into_iter().enumerate() {
				if enqueue_pass(&mut state, &notice, task.id)?.is_none() {
					teams::deliver_queue_notice(
						store,
						tx,
						&mut state,
						root_thread_id,
						notice,
						format!(
							"{}queue:{item_id}:{index}",
							aidash_domain::run_input::TEAM_NOTICE_PREFIX
						),
					)
					.await?;
				}
			}
		} else {
			deliver_manifest_in(
				store,
				tx,
				&state,
				root_thread_id,
				waiter.as_deref(),
				manifest,
			)
			.await?;
		}
		store
			.event(
				tx,
				Some(root_thread_id),
				"work_queue.wave_completed",
				json!(manifest),
			)
			.await?;
	}

	// The last item may end the planned Task. Members that returned their work
	// end with it; a pure Work Queue has no member Task to wake the Conductor,
	// so it gets one notice. Item results alone never notify (#1418).
	if state.runtime.stopped.is_none()
		&& teams::is_settled(&state)
		&& let Some(conductor) = state.runtime.conductor
		&& let Some(name) = plan::card_name(&mut **tx, conductor, root_thread_id).await?
	{
		teams::complete_returned_members(store, tx, &mut state, None).await?;
		if state.runtime.members.is_empty() {
			deliver_notice_in(
				store,
				tx,
				root_thread_id,
				conductor,
				&format!("Task {name} finished."),
				format!(
					"{}plan-task:{name}:finished",
					aidash_domain::run_input::TEAM_NOTICE_PREFIX
				),
			)
			.await?;
		}
	}

	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("topology"), serde_json::to_value(&state)?)
			.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	// The Task ended, so any capacity wait left for it is stale.
	waits::clear(tx, task.id).await?;
	Ok(())
}

fn manifest_content(manifest: &AggregatedManifest) -> Result<String> {
	Ok(format!(
		"Work Queue {:?} wave {:?} settled:\n{}",
		manifest.queue,
		manifest.wave,
		serde_json::to_string_pretty(manifest)?
	))
}

async fn deliver_manifest_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	root_thread_id: Uuid,
	waiter: Option<&str>,
	manifest: &AggregatedManifest,
) -> Result<()> {
	let target_run = match waiter {
		Some(id) => state.runtime.members.get(id).and_then(|m| m.run),
		None => state.runtime.conductor,
	};
	let Some(run_id) = target_run else {
		return Ok(());
	};
	let content = manifest_content(manifest)?;
	let key = format!(
		"{}{}:wq:{}:{}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
		run_id,
		manifest.queue,
		manifest.wave
	);
	deliver_notice_in(store, tx, root_thread_id, run_id, &content, key).await
}

/// Put a system notice into `root_thread_id` and admit it to the input ledger
/// of `run_id`, which a team wait treats as a reason to wake.
pub(super) async fn deliver_notice_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	root_thread_id: Uuid,
	run_id: Uuid,
	content: &str,
	key: String,
) -> Result<()> {
	let _receiver = RunInput::locked_run(&mut **tx, run_id).await?;
	let limit = 1_048_576_usize.max(content.len().saturating_add(4096));
	let (message, _) =
		Message::append_keyed(&mut **tx, root_thread_id, "system", content, &key, None).await?;
	RunInput::team_message(
		&mut **tx,
		store.deployment.as_str(),
		run_id,
		&message,
		&key,
		limit,
	)
	.await?;
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut **tx,
		run_id,
		message.thread_id,
		&[("message".into(), message.id)],
	)
	.await?;
	Ok(())
}

/// Save the source Task before contacting the peer. Retries reuse its grant.
#[derive(Serialize, Deserialize)]
pub(super) enum PendingNode {
	Notice {
		seat: String,
		target: NodeAddress,
		content: String,
	},
	Dispatch {
		task: Uuid,
		target: NodeAddress,
		model: TaskModel,
	},
}

async fn prepare_node_deliveries(
	access: &mut Access,
	f: &Federation,
	creator: &Run,
	card: Uuid,
	state: &mut Saved,
) -> Result<Vec<(String, Uuid, NodeAddress, TaskModel)>> {
	let mut dispatches = Vec::new();
	if state.runtime.pending_nodes.is_empty() || state.runtime.stopped.is_some() {
		return Ok(dispatches);
	}
	let root = crate::apps::workspaces::repositories::conducted::latest_root(access, card)
		.await?
		.ok_or(Error::Forbidden)?;
	for (key, delivery) in std::mem::take(&mut state.runtime.pending_nodes) {
		let (task, target, model) = match delivery {
			PendingNode::Notice {
				seat,
				target,
				content,
			} => {
				let (task, model) = nodes::handoff(
					access,
					f,
					creator,
					&root,
					&target,
					&key,
					&content,
					&seat,
					state.revision,
					&[],
				)
				.await?;
				state.runtime.bind_node(&seat, task.id, Some(&key))?;
				(task.id, target, model)
			}
			PendingNode::Dispatch {
				task,
				target,
				model,
			} => (task, target, model),
		};
		state.runtime.pending_nodes.insert(
			key.clone(),
			PendingNode::Dispatch {
				task,
				target: target.clone(),
				model: model.clone(),
			},
		);
		dispatches.push((key, task, target, model));
	}
	Ok(dispatches)
}

async fn dispatch_node(
	f: &Federation,
	creator: &Run,
	card: Uuid,
	key: &str,
	task: Uuid,
	target: &NodeAddress,
	model: &TaskModel,
) -> Result<()> {
	let guard = super::super::DeliveryGuard::begin(f, &creator.metadata()).await?;
	let result = async {
		let authority = guard.local_authority().ok_or(Error::Forbidden)?;
		authority
			.delegate_selected(
				f,
				creator,
				task,
				&target.to_string(),
				&nodes::executor(),
				Some(model),
			)
			.await?;
		// The peer call released the lease. Acknowledge against a fresh Card
		// so a concurrent settlement or Node return cannot be overwritten.
		let mut access = authority.access.write().await;
		if teams::lock_open_root(&mut access, card).await?
			&& let Some(mut state) = super::saved(&mut access, card).await?
			&& state.runtime.pending_nodes.remove(key).is_some()
		{
			teams::persist(&mut access, card, &state).await?;
		}
		Ok(())
	}
	.await;
	guard.finish(result).await
}

/// Dispatch any remaining `Pending` items after a child Task settles and frees
/// concurrency slots.
pub(crate) async fn dispatch_pending_for_thread(
	f: &Federation,
	scope: &aidash_application::tenancy::TenancyScope,
	thread_id: Uuid,
) -> Result<()> {
	let (card_thread, subnode_creator): (Option<Uuid>, Option<Uuid>) = {
		let mut tx = f.store.pool.begin(scope).await?;
		let card: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("card_thread_id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?
		.flatten();
		let creator = if card.is_some() {
			native::query_scalar(
				&Query::select()
					.column(Alias::new("creator_run_id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("thread_id").eq(Expr::value(thread_id)))
					.and_where(Expr::col("state").eq("active"))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
		} else {
			None
		};
		tx.commit().await?;
		(card, creator)
	};
	let (Some(root_thread_id), Some(creator_run_id)) = (card_thread, subnode_creator) else {
		return Ok(());
	};
	card_pass(f, scope, root_thread_id, creator_run_id, false).await
}

/// One pass over a Card's Work Queues under the Card lock: with `evaluate`,
/// first read each queue's signals and scale it (#1403), then start the items
/// the queue now admits.
async fn card_pass(
	f: &Federation,
	scope: &aidash_application::tenancy::TenancyScope,
	root_thread_id: Uuid,
	creator_run_id: Uuid,
	evaluate: bool,
) -> Result<()> {
	let creator_run = match f.store.run(scope, creator_run_id).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => return Ok(()),
		Err(e) => return Err(e),
	};
	let Some(mut access) =
		super::super::access_for_run(&f.store, &creator_run.metadata(), true).await?
	else {
		return Ok(());
	};
	// Scaling changes are counted only once the pass commits (#1455).
	let mut dispatches = Vec::new();
	let mut changes: Vec<(String, ScalingChange)> = Vec::new();
	let result: Result<()> = async {
		if evaluate {
			// The evaluation pass never waits on a lock: a busy Card is
			// skipped until the next tick instead of holding up every other
			// Card behind the statement timeout (#1455).
			native::query(&format!(
				"SET LOCAL lock_timeout = '{}ms'",
				EVALUATION_LOCK_TIMEOUT.as_millis()
			))
			.execute(&mut **access.tx)
			.await?;
			// Another replica or a settlement holds the Card: leave it to them.
			if !try_lock_open_root(&mut access, root_thread_id).await? {
				return Ok(());
			}
		} else {
			teams::lock_root(&mut access, root_thread_id).await?;
		}
		let Some(mut state) = super::saved(&mut access, root_thread_id).await? else {
			return Ok(());
		};
		if evaluate {
			let tenant = access.identity.tenant.clone();
			let now = Utc::now();
			for queue_rt in state.runtime.queues.values_mut() {
				let change = evaluate_queue(access.tx.native_mut(), &tenant, queue_rt, now).await?;
				changes.push((queue_rt.state.queue.clone(), change));
			}
		}
		let pending_queues: Vec<_> = state
			.runtime
			.queues
			.iter()
			.filter(|(_, q)| q.state.runnable_count() > 0)
			.map(|(name, _)| name.clone())
			.collect();
		if pending_queues.is_empty() && state.runtime.pending_nodes.is_empty() && !evaluate {
			return Ok(());
		}
		for queue_name in pending_queues {
			let key = format!("wq-next:{}:{queue_name}", creator_run.id);
			dispatch_queue_batch(&mut access, f, &mut state, &creator_run, &queue_name, &key)
				.await?;
		}
		dispatches =
			prepare_node_deliveries(&mut access, f, &creator_run, root_thread_id, &mut state)
				.await?;
		teams::persist(&mut access, root_thread_id, &state).await
	}
	.await;
	access.finish(result).await?;
	for (queue, change) in changes {
		emit_scale_change(&queue, change);
	}
	for (key, task, target, model) in dispatches {
		dispatch_node(f, &creator_run, root_thread_id, &key, task, &target, &model).await?;
	}
	Ok(())
}

/// Lock an open Card for update, or report that another transaction holds it.
async fn try_lock_open_root(access: &mut Access, root: Uuid) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root)))
			.and_where(Expr::col("deleted_at").is_null())
			.and_where(Expr::col("closed_at").is_null())
			.and_where(Expr::col("archived_at").is_null())
			.lock(reinhardt::query::LockType::NoKeyUpdate)
			.lock_behavior(reinhardt::query::LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.is_some())
}

/// How often the server evaluates the Work Queues that have items to scale or
/// start (#1403 decision 18).
pub(crate) const EVALUATION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// How long an evaluation pass may wait for one lock before it skips the Card.
const EVALUATION_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// The longest a pass reads back, however long a queue went unevaluated.
const MAX_EVALUATION_LOOKBACK: chrono::Duration = chrono::Duration::seconds(60);

/// Read what a queue's item Task trees did since the previous pass and move its
/// concurrency window (#1403 decisions 1-9). Never cancels a running item.
async fn evaluate_queue(
	tx: &mut native::Transaction,
	tenant: &str,
	queue_rt: &mut WorkQueueRuntime,
	now: DateTime<Utc>,
) -> Result<ScalingChange> {
	let active = queue_rt.state.items.values().any(|item| {
		matches!(
			item.status,
			QueueItemStatus::Pending | QueueItemStatus::Running
		)
	});
	if queue_rt.state.stopped || !active {
		return Ok(ScalingChange::Unchanged);
	}
	let since = queue_rt.last_evaluated_at.map_or(
		now - chrono::Duration::from_std(EVALUATION_INTERVAL).unwrap_or_default(),
		|at| at.max(now - MAX_EVALUATION_LOOKBACK),
	);
	let mut trees: BTreeSet<Uuid> = queue_rt
		.state
		.items
		.values()
		.filter(|item| !item.status.is_terminal())
		.filter_map(|item| item.child_task_id)
		.collect();
	trees.extend(queue_rt.settled_trees.iter().map(|(task, _)| *task));
	let trees: Vec<Uuid> = trees.into_iter().collect();
	let read = work_queue_signals::queue_signals(tx, tenant, &trees, since, now).await?;
	// A Throttle outranks a capacity wait, which outranks a scheduling delay.
	let congestion = if let Some(throttle) = &read.throttle {
		Some(Congestion {
			kind: CongestionKind::Throttle,
			retry_after_until: throttle.retry_after_until,
		})
	} else if read.capacity_waiting {
		Some(Congestion {
			kind: CongestionKind::CapacityWait,
			retry_after_until: None,
		})
	} else if read.scheduling_delayed {
		Some(Congestion {
			kind: CongestionKind::SchedulingDelay,
			retry_after_until: None,
		})
	} else {
		None
	};
	// Missed passes (rolled back) leave the round stale; do not count the gap
	// as a quiet round (#1457).
	queue_rt.state.scaler.restart_round_after_gap(
		queue_rt.last_evaluated_at,
		chrono::Duration::from_std(EVALUATION_INTERVAL * 3).unwrap_or_default(),
		now,
	);
	let change = queue_rt.state.evaluate(
		ScalingSignals {
			responses: read.responses,
			congestion,
			window_full: queue_rt.state.window_full(),
		},
		now,
	);
	queue_rt.capacity_waiting = read.capacity_waiting;
	queue_rt.last_evaluated_at = Some(now);
	// A tree that settled before `since` has given all its responses.
	queue_rt
		.settled_trees
		.retain(|(_, at)| now - *at < SETTLED_TREE_KEEP);
	emit_queue_gauges(&queue_rt.state);
	Ok(change)
}

fn emit_scale_change(queue: &str, change: ScalingChange) {
	let reason = match change {
		ScalingChange::Unchanged => return,
		ScalingChange::Increased {
			slow_start: true, ..
		} => "slow_start",
		ScalingChange::Increased { .. } => "aimd_increase",
		ScalingChange::Decreased { kind, .. } => match kind {
			CongestionKind::Throttle => "throttle",
			CongestionKind::CapacityWait => "capacity_wait",
			CongestionKind::SchedulingDelay => "scheduling_delay",
		},
	};
	metrics::counter!(
		"aidash_work_queue_scale_adjustments_total",
		"queue" => queue.to_owned(),
		"reason" => reason
	)
	.increment(1);
}

/// The server loop of #1403 decision 18: evaluate every open Card whose Work
/// Queues have pending or running items.
///
/// Discovery is a JSONB predicate over `threads.topology` limited to open
/// Cards that have a saved Topology; no marker column exists for it. Every
/// replica runs it; the SKIP LOCKED Card lock keeps one Card to one evaluator.
pub(crate) async fn evaluation_pass(f: &Federation) -> Result<()> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	const PAGE: u64 = 64;
	let scope = TenancyScope::Deployment(DeploymentScopeReason::WorkQueueEvaluation);
	let mut after: Option<Uuid> = None;
	loop {
		let mut query = Query::select();
		query
			.columns(["id", "tenant"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("deleted_at").is_null())
			.and_where(Expr::col("closed_at").is_null())
			.and_where(Expr::col("archived_at").is_null())
			.and_where(Expr::col("topology").is_not_null())
			.and_where(Expr::cust(
				r#"topology @@ '($.runtime.queues.*.state.items.*.status == "pending") || ($.runtime.queues.*.state.items.*.status == "running") || exists($.runtime.pending_nodes.*)'::jsonpath"#,
			))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.limit(PAGE);
		if let Some(after) = after {
			query.and_where(Expr::col("id").gt(Expr::value(after)));
		}
		let rows = native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_all(f.store.pool.in_scope(&scope))
			.await?;
		let more = rows.len() as u64 == PAGE;
		for row in rows {
			let id: Uuid = row.try_get("id")?;
			let tenant: String = row.try_get("tenant")?;
			after = Some(id);
			match evaluate_card(f, &tenant, id).await {
				Ok(()) => {}
				// A lock timeout or another transient failure: the next tick
				// evaluates this Card again (#1455).
				Err(error) if error.is_transient_database() => {
					tracing::debug!(card = %id, %error, "Work Queue evaluation skipped this tick");
				}
				Err(error) => {
					tracing::warn!(card = %id, %error, "Work Queue evaluation failed");
				}
			}
		}
		if !more {
			return Ok(());
		}
	}
}

/// Evaluate one Card's queues in the Card's Tenant scope.
async fn evaluate_card(f: &Federation, tenant: &str, root_thread_id: Uuid) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let creator: Option<Uuid> = {
		let mut tx = f.store.pool.begin(&scope).await?;
		// Only the Subnode is needed here, so only it is read: evaluation must
		// not depend on the rest of the document's shape.
		let subnode: Option<Value> = native::query_scalar(
			&Query::select()
				.expr(Expr::cust("topology -> 'subnode'"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?
		.flatten();
		let subnode = subnode
			.map(serde_json::from_value::<Option<SubnodeId>>)
			.transpose()?
			.flatten();
		let creator = match subnode {
			Some(subnode) => {
				native::query_scalar(
					&Query::select()
						.column(Alias::new("creator_run_id"))
						.from(Alias::new("subnodes"))
						.and_where(Expr::col("id").eq(Expr::value(subnode.0)))
						.and_where(Expr::col("state").eq("active"))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut *tx)
				.await?
			}
			None => None,
		};
		tx.commit().await?;
		creator
	};
	let Some(creator_run_id) = creator else {
		return Ok(());
	};
	card_pass(f, &scope, root_thread_id, creator_run_id, true).await
}

/// Close every Work Queue of the team on `root_thread_id` and return the child
/// Task IDs of the items that were under way, whose Runs the caller cancels.
/// `Stop this flow`, a Card stop and a cancelled Conductor Run all use it
/// (#1408, #1396).
pub(crate) async fn close_queues(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	root_thread_id: Uuid,
	reason: &str,
) -> Result<Vec<Uuid>> {
	let topology_val: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("topology"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
			.lock(reinhardt::query::LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	.flatten();
	let Some(topology_val) = topology_val else {
		return Ok(Vec::new());
	};
	let mut state: Saved = serde_json::from_value(topology_val)?;
	if state.runtime.queues.is_empty() {
		return Ok(Vec::new());
	}
	state.runtime.pending_nodes.clear();
	let mut running_tasks = Vec::new();
	for queue_rt in state.runtime.queues.values_mut() {
		running_tasks.extend(queue_rt.state.close(reason));
		emit_queue_gauges(&queue_rt.state);
	}
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("topology"), serde_json::to_value(&state)?)
			.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(running_tasks)
}

/// The Runs of `tasks` that are neither ended nor already cancelled.
pub(crate) async fn live_runs(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tasks: &[Uuid],
) -> Result<Vec<Uuid>> {
	if tasks.is_empty() {
		return Ok(Vec::new());
	}
	let runs: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").is_in(tasks.iter().copied().map(Expr::value)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne("CANCELLED"))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await?;
	Ok(runs)
}

#[cfg(test)]
mod tests {
	use super::*;

	use aidash_domain::{
		deliverable::Completion,
		goal::Judgment,
		topology::{self, work_queue::QueueItemStatus},
	};
	use metrics_exporter_prometheus::PrometheusBuilder;

	#[test]
	fn candidates_share_the_file_name_and_drop_the_work_prefix() {
		let paths = [
			"work/threads/b/ocr_manifest.json",
			"threads/a/ocr_manifest.json",
			"work/threads/a/other.json",
			"work/threads/b/ocr_manifest.json",
		];
		assert_eq!(
			did_you_mean(paths.into_iter(), |n| n == "ocr_manifest.json"),
			" Did you mean \"threads/a/ocr_manifest.json\", \"threads/b/ocr_manifest.json\"?"
		);
		assert_eq!(did_you_mean(paths.into_iter(), |n| n == "none"), "");
		let name = compile_glob("**/*.json").unwrap();
		assert_eq!(
			candidate_paths(paths.into_iter(), |n| name.is_match(n)).len(),
			3
		);
		let many: Vec<String> = (0..9).map(|i| format!("work/t{i}/m.json")).collect();
		let found = candidate_paths(many.iter().map(String::as_str), |n| n == "m.json");
		assert_eq!(found.len(), CANDIDATE_LIMIT);
		assert_eq!(found[0], "t0/m.json");
	}

	fn queued_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "lead", "agent": "lead@1.0.0", "why": "Coordinates waves"},
				{"id": "worker", "external_agent": "claude-code@1.0.0", "why": "Processes each item"}
			],
			"threads": [
				{
					"id": "dispatch",
					"participants": ["lead", "worker"],
					"writers": ["lead", "worker"],
					"ask": [],
					"pass": [["lead", "worker"], ["worker", "lead"]],
					"back": [{"pair":["worker","lead"],"rounds":1}],
					"why": "Lead feeds work to worker"
				}
			],
			"entry_points": ["lead"],
			"exit_points": ["lead"],
			"why_entry_exit": "Lead owns the engagement",
			"load_balancing": [
				{
					"queue": "sections",
					"members": ["worker"],
					"scaling": {"mode": "dynamic"},
					"completion_criteria": "Verified markdown deliverable",
					"why": "Dynamic scaling across sections"
				}
			]
		});
		topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS)
			.expect("valid queued topology")
	}

	/// The person-owned ceiling for `sections`, when a test sets one.
	fn limits(max_concurrency: Option<u32>) -> BTreeMap<String, u32> {
		max_concurrency
			.map(|cap| BTreeMap::from([("sections".to_string(), cap)]))
			.unwrap_or_default()
	}

	fn t0() -> DateTime<Utc> {
		DateTime::from_timestamp(1_800_000_000, 0).unwrap()
	}

	fn admit() -> DispatchAdmission {
		DispatchAdmission {
			budget_refused: false,
			capacity_waiting: false,
			now: t0(),
		}
	}

	fn completion(text: &str) -> Completion {
		Completion::new(Uuid::new_v4(), "attempt", text.into(), None)
	}

	fn judgment(verdict: Verdict, reason: &str) -> Judgment {
		Judgment {
			verdict,
			reason: reason.into(),
		}
	}

	fn spec(id: &str) -> QueueItemSpec {
		QueueItemSpec {
			item_id: id.into(),
			instruction: format!("Author section {id}"),
			inputs: vec![format!("inputs/{id}.md")],
			completion_criteria: Some("Verified markdown deliverable".into()),
		}
	}

	#[test]
	fn queued_child_uses_its_selected_entry_across_batches_and_retries() {
		let mut runtime = teams::Runtime::default();
		let mut slot = queued_slots(&queued_doc()).remove(0);
		slot.members.insert("another".into());
		slot.entries.insert("another".into());
		for name in ["another", "worker"] {
			runtime.allowances.insert(
				name.into(),
				Allowance {
					tools: [format!("{name}_tool")].into(),
					..Default::default()
				},
			);
		}
		let mut queue = WorkQueueRuntime::new("sections", Some(1), slot);
		queue
			.state
			.enqueue_wave("worker", None, vec![spec("first"), spec("second")])
			.unwrap();
		runtime.queues.insert("sections".into(), queue);
		for (index, expected) in ["first", "first", "second"].into_iter().enumerate() {
			let queue = runtime.queues.get_mut("sections").unwrap();
			assert_eq!(queue.state.next_dispatch_batch(admit()), [expected]);
			let task = Uuid::new_v4();
			queue.state.bind_child_task(expected, task);
			runtime = serde_json::from_value(serde_json::to_value(runtime).unwrap()).unwrap();
			let id = participant_for_task(&runtime, task).unwrap();
			assert_eq!(
				runtime.allowances[&id].tools,
				["worker_tool".to_owned()].into()
			);
			let outcome = if index == 0 {
				ItemOutcome::TransientFailure {
					error: "retry".into(),
				}
			} else {
				ItemOutcome::Completed {
					summary: None,
					fold_conflict: None,
					acp: None,
				}
			};
			runtime
				.queues
				.get_mut("sections")
				.unwrap()
				.on_item_settled(expected, outcome, t0());
		}
	}

	#[test]
	fn multi_wave_enqueue_and_manifest_generation() {
		let doc = queued_doc();
		let caps = limits(Some(4));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.waiter = Some("lead".into());

		let (wave1, added1) = q
			.state
			.enqueue_wave(
				"worker",
				Some("discover".into()),
				vec![spec("s1"), spec("s2")],
			)
			.unwrap();
		assert_eq!(wave1, "discover");
		assert_eq!(added1, vec!["s1", "s2"]);

		let batch = q.state.next_dispatch_batch(admit());
		assert_eq!(batch, vec!["s1", "s2"]);

		let d1 = q.on_item_settled(
			"s1",
			ItemOutcome::Completed {
				summary: Some("Done s1".into()),
				fold_conflict: None,
				acp: Some(AcpItemMetadata {
					exchange_id: "ex-1".into(),
					harness: "claude_code".into(),
					saved_files: vec![],
					findings_ref: Some("findings/s1.md".into()),
				}),
			},
			t0(),
		);
		assert!(d1.wave_completed.is_none());

		let d2 = q.on_item_settled(
			"s2",
			ItemOutcome::Completed {
				summary: Some("Done s2".into()),
				fold_conflict: Some("Fold conflict: /work/shared.txt (both_modified)".into()),
				acp: None,
			},
			t0(),
		);
		let manifest = d2.wave_completed.expect("wave-1 manifest ready");
		assert_eq!(manifest.wave, "discover");
		assert_eq!(manifest.completed, 1);
		assert_eq!(manifest.fold_conflicts, 1);
		assert!(!manifest.circuit_broken);

		// Wave 2 enqueues into the same Work Queue cleanly.
		let (wave2, _) = q
			.state
			.enqueue_wave("worker", Some("synthesize".into()), vec![spec("s3")])
			.unwrap();
		assert_eq!(wave2, "synthesize");
		assert_eq!(q.state.next_dispatch_batch(admit()), vec!["s3"]);
	}

	#[test]
	fn child_self_enqueue_refused_while_upstream_allowed() {
		let doc = queued_doc();
		assert!(can_enqueue(&doc, "lead", "sections"));
		assert!(!can_enqueue(&doc, "worker", "sections"));
		assert!(!can_enqueue(&doc, "unknown", "sections"));
	}

	#[test]
	fn person_limit_is_the_ceiling_and_a_lower_edit_applies_from_the_next_slot() {
		let doc = queued_doc();
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &limits(Some(4)), &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state.scaler.current_limit = 4;
		let specs: Vec<_> = ["a", "b", "c", "d", "e"]
			.iter()
			.map(|id| spec(id))
			.collect();
		q.state.enqueue_wave("worker", None, specs).unwrap();
		let running = q.state.next_dispatch_batch(admit());
		assert_eq!(running.len(), 4);

		// A person lowers the limit: running items keep going and the next
		// dispatch slot honours the new ceiling.
		assert!(apply_person_limit(&mut runtime, "sections", Some(2)));
		let q = runtime.queues.get_mut("sections").unwrap();
		assert_eq!(q.state.running_count(), 4);
		assert_eq!(q.state.scaler.max_concurrency, Some(2));
		assert_eq!(q.state.scaler.current_limit, 2);
		assert_eq!(q.state.scaler.effective_limit(), 2);
		assert!(q.state.next_dispatch_batch(admit()).is_empty());

		// Clearing the person's limit returns to unbounded-but-scaled scaling.
		assert!(apply_person_limit(&mut runtime, "sections", None));
		let q = runtime.queues.get("sections").unwrap();
		assert_eq!(q.state.scaler.max_concurrency, None);
		assert_eq!(q.state.scaler.effective_limit(), 2);
	}

	#[test]
	fn a_topology_replacement_keeps_the_person_limit() {
		let doc = queued_doc();
		let caps = limits(Some(3));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state.scaler.set_max_concurrency(Some(3));
		q.state.scaler.current_limit = 3;
		q.state
			.enqueue_wave("worker", None, vec![spec("a"), spec("b"), spec("c")])
			.unwrap();
		let running = q.state.next_dispatch_batch(admit());
		assert_eq!(running.len(), 3);

		// Re-applying the document (a Replace) must not resurrect a document
		// ceiling: the person's stored limit wins.
		sync_queues(&queued_doc(), &caps, &mut runtime).unwrap();
		let q = runtime.queues.get("sections").unwrap();
		assert_eq!(q.state.running_count(), 3);
		assert_eq!(q.state.scaler.max_concurrency, Some(3));
		assert_eq!(q.state.scaler.current_limit, 3);
	}

	#[test]
	fn initial_consecutive_failure_circuit_breaker_and_close() {
		let doc = queued_doc();
		let caps = limits(Some(2));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		let specs: Vec<_> = (1..=7).map(|i| spec(&format!("item-{i}"))).collect();
		q.state.enqueue_wave("worker", None, specs).unwrap();

		for i in 1..=5 {
			let batch = q.state.next_dispatch_batch(admit());
			assert!(!batch.is_empty());
			for id in batch {
				let decision = q.on_item_settled(
					&id,
					ItemOutcome::LogicalFailure {
						error: format!("corrupt item {i}"),
					},
					t0(),
				);
				if q.state.circuit_breaker.tripped {
					assert!(decision.circuit_broken);
					break;
				}
			}
			if q.state.circuit_breaker.tripped {
				break;
			}
		}
		assert!(q.state.circuit_breaker.tripped);
		assert_eq!(q.state.runnable_count(), 0);
		assert!(q.state.next_dispatch_batch(admit()).is_empty());

		// Also verify close cancels pending & returns running task IDs.
		let mut runtime2 = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime2).unwrap();
		let q2 = runtime2.queues.get_mut("sections").unwrap();
		q2.state
			.enqueue_wave("worker", None, vec![spec("x1"), spec("x2"), spec("x3")])
			.unwrap();
		let batch = q2.state.next_dispatch_batch(admit());
		let t1 = Uuid::new_v4();
		let t2 = Uuid::new_v4();
		q2.state.bind_child_task(&batch[0], t1);
		q2.state.bind_child_task(&batch[1], t2);
		let to_cancel = q2.state.close("User clicked Stop this flow");
		assert_eq!(to_cancel, vec![t1, t2]);
		assert_eq!(q2.state.items["x3"].status, QueueItemStatus::Cancelled);
	}

	#[test]
	fn acp_profile_snapshot_signin_coalescing_and_shared_outage() {
		assert_eq!(acp_profile_mode(false), AcpProfileMode::EphemeralSnapshot);
		assert_eq!(acp_profile_mode(true), AcpProfileMode::MasterSerialized);

		let doc = queued_doc();
		let caps = limits(Some(4));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state
			.enqueue_wave("worker", None, vec![spec("c1"), spec("c2"), spec("c3")])
			.unwrap();
		let _ = q.state.next_dispatch_batch(admit());

		let profile = AcpProfileKey {
			requester: "alice".into(),
			harness: "claude_code".into(),
		};
		let first = q.on_item_settled(
			"c1",
			ItemOutcome::AcpSignInRequired {
				profile: profile.clone(),
				request_id: "req-1".into(),
			},
			t0(),
		);
		assert!(first.emit_sign_in_prompt);
		let second = q.on_item_settled(
			"c2",
			ItemOutcome::AcpSignInRequired {
				profile: profile.clone(),
				request_id: "req-2".into(),
			},
			t0(),
		);
		assert!(!second.emit_sign_in_prompt);
		assert_eq!(q.state.runnable_count(), 0);

		q.state.resume_after_sign_in();
		// c3 started with c1 and c2 (the window starts at 4) and is still running.
		assert_eq!(q.state.runnable_count(), 2);
		let _ = q.state.next_dispatch_batch(admit());

		let outage = q.on_item_settled(
			"c1",
			ItemOutcome::AcpAllowanceExhausted {
				profile,
				reset_at: Some("2026-12-06T18:00:00Z".into()),
				reason: "Claude Code subscription allowance exhausted".into(),
			},
			t0(),
		);
		assert!(!outage.circuit_broken);
		assert!(!q.state.circuit_breaker.tripped);
		let hold = q.state.outage_hold.as_ref().unwrap();
		assert!(hold.metered_fallback_forbidden);
		assert_eq!(hold.dependency_scope, "acp:alice:claude_code");

		let recon = q.on_item_settled(
			"c2",
			ItemOutcome::AcpUnknownDisconnect {
				detail: "ACP pod lost mid-turn".into(),
			},
			t0(),
		);
		assert!(!recon.circuit_broken);
		assert_eq!(
			q.state.items["c2"].status,
			QueueItemStatus::NeedsReconciliation
		);
	}

	#[test]
	fn prometheus_metrics_emit_queue_gauges_and_counters() {
		let recorder = PrometheusBuilder::new().build_recorder();
		let handle = recorder.handle();
		metrics::with_local_recorder(&recorder, || {
			let doc = queued_doc();
			let caps = limits(Some(2));
			let mut runtime = teams::Runtime::default();
			sync_queues(&doc, &caps, &mut runtime).unwrap();
			let q = runtime.queues.get_mut("sections").unwrap();
			q.state
				.enqueue_wave("worker", None, vec![spec("m1")])
				.unwrap();
			let _ = q.state.next_dispatch_batch(admit());
			q.on_item_settled(
				"m1",
				ItemOutcome::TransientFailure {
					error: "429 Too Many Requests".into(),
				},
				t0(),
			);
		});
		let rendered = handle.render();
		assert!(rendered.contains("aidash_work_queue_runnable_items{queue=\"sections\"}"));
		assert!(rendered.contains("aidash_work_queue_active_concurrency{queue=\"sections\"}"));
		assert!(
			rendered
				.contains("aidash_work_queue_items_total{queue=\"sections\",status=\"retried\"}")
		);
	}

	#[test]
	fn classification_reads_the_structured_outcome_not_the_prose() {
		// A met item whose text talks about rate limits is a success.
		let met = Completion::new(
			Uuid::new_v4(),
			"a",
			"Fixed the 429 rate limit handler.".into(),
			Some(judgment(Verdict::Met, "Done")),
		);
		assert!(matches!(
			classify_outcome(&met),
			ItemOutcome::Completed {
				fold_conflict: None,
				..
			}
		));

		// An impossible Goal and an Agent that could not are logical failures,
		// whatever the text says.
		let mut impossible = completion("HTTP 429 Too Many Requests, retry-after 30");
		impossible.verdict = Some(judgment(Verdict::Impossible, "No such file"));
		assert!(matches!(
			classify_outcome(&impossible),
			ItemOutcome::LogicalFailure { .. }
		));
		let mut could_not = completion("rate limit exceeded");
		could_not.outcome = Some(TaskOutcome::CouldNot);
		could_not.outcome_reason = Some("The output directory is read-only".into());
		match classify_outcome(&could_not) {
			ItemOutcome::LogicalFailure { error } => {
				assert_eq!(error, "The output directory is read-only")
			}
			other => panic!("{other:?}"),
		}

		// Aidash ending the Task is an infrastructure failure, prose or not.
		let mut harness = completion("The Agent said hello");
		harness.harness_failure = Some("The Pod was lost".into());
		match classify_outcome(&harness) {
			ItemOutcome::TransientFailure { error } => assert_eq!(error, "The Pod was lost"),
			other => panic!("{other:?}"),
		}

		// Only the machine tokens reach the ACP outcomes.
		let mut sign_in = completion("");
		sign_in.harness_failure = Some("EXTERNAL_AGENT_SIGN_IN: expired".into());
		assert!(matches!(
			classify_outcome(&sign_in),
			ItemOutcome::AcpSignInRequired { .. }
		));
		let mut prose = completion("The subscription allowance is exhausted, shared outage");
		prose.harness_failure = Some("subscription allowance exhausted".into());
		assert!(matches!(
			classify_outcome(&prose),
			ItemOutcome::TransientFailure { .. }
		));
	}

	#[test]
	fn an_item_that_fails_for_infrastructure_three_times_ends() {
		let mut runtime = teams::Runtime::default();
		let mut doc = queued_doc();
		doc.threads[0].back[0].control = Some(topology::LoopControl::BreakContinue);
		doc.exit_points.push("worker".into());
		sync_queues(&doc, &limits(None), &mut runtime).unwrap();
		runtime.work.handoff(&doc, "start").unwrap();
		runtime.work.pass(&doc, "lead", "draft", None, 1).unwrap();
		runtime.work.bind_queue("worker", "only").unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state
			.enqueue_wave("worker", None, vec![spec("only")])
			.unwrap();
		for attempt in 1..=MAX_ITEM_ATTEMPTS {
			assert_eq!(q.state.next_dispatch_batch(admit()), vec!["only"]);
			assert_eq!(q.state.items["only"].attempts, attempt);
			q.state.bind_child_task("only", Uuid::new_v4());
			let decision = q.on_item_settled(
				"only",
				ItemOutcome::TransientFailure {
					error: "The Pod was lost".into(),
				},
				t0(),
			);
			if attempt < MAX_ITEM_ATTEMPTS {
				assert_eq!(q.state.items["only"].status, QueueItemStatus::Pending);
				assert!(decision.should_dispatch_more);
				assert!(decision.wave_completed.is_none());
				assert!(runtime.work.holds_item("worker", "only"));
			} else {
				let manifest = manifest_content(&decision.wave_completed.unwrap()).unwrap();
				let result = runtime
					.work
					.settle_queue(&doc, &q.state.items["only"], &manifest, 1)
					.unwrap();
				assert_eq!(
					result.notices,
					[Notice {
						recipient: None,
						messages: vec![manifest]
					}]
				);
				assert!(result.destinations.is_empty());
				assert!(!runtime.work.unfinished("worker"));
				assert_eq!(q.state.running_count(), 0);
			}
		}
		let item = &q.state.items["only"];
		assert_eq!(item.status, QueueItemStatus::Failed);
		assert!(
			item.error
				.as_deref()
				.is_some_and(|error| error.contains("The Pod was lost"))
		);
		assert!(q.state.next_dispatch_batch(admit()).is_empty());
		// Each settled tree stays for the next evaluation's response count.
		assert_eq!(q.settled_trees.len(), 3);
	}

	#[test]
	fn settling_items_never_moves_the_concurrency_limit() {
		let mut runtime = teams::Runtime::default();
		sync_queues(&queued_doc(), &limits(None), &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		let specs: Vec<_> = ["a", "b", "c", "d"].iter().map(|id| spec(id)).collect();
		q.state.enqueue_wave("worker", None, specs).unwrap();
		assert_eq!(q.state.next_dispatch_batch(admit()).len(), 4);
		let before = q.state.scaler.clone();
		for (id, outcome) in [
			(
				"a",
				ItemOutcome::Completed {
					summary: None,
					fold_conflict: None,
					acp: None,
				},
			),
			(
				"b",
				ItemOutcome::LogicalFailure {
					error: "bad input".into(),
				},
			),
			(
				"c",
				ItemOutcome::TransientFailure {
					error: "429 Too Many Requests".into(),
				},
			),
		] {
			q.on_item_settled(id, outcome, t0());
			assert_eq!(q.state.scaler, before);
		}
		assert_eq!(q.state.scaler.current_limit, 4);
	}
}
