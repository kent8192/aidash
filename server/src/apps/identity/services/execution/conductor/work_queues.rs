//! Server Work Queue & Conductor Runtime execution layer (ADR 0193).
use super::{Access, Error, Federation, Result, Saved, plan, teams};
use crate::{
	apps::{
		execution::models::{RunInput, task_pods::SpaceBaseVersion},
		identity::repositories::subnodes::Management,
		workspaces::models::Message,
	},
	database::native,
	store::Store,
};
use aidash_application::ports::subnodes::ManageScope;
use aidash_domain::{
	Run, Task,
	subnodes::Allowance,
	topology::{
		Participant, QueueItemInput, QueueItemSpec, QueueSource, Topology,
		team::{QueuedSlot, can_enqueue, queued_slots},
		work_queue::{
			AcpItemMetadata, AcpProfileKey, AcpProfileMode, AggregatedManifest, BudgetPressure,
			WorkQueueState, WorkQueueSummary, normalize_item,
		},
	},
};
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
const DEFAULT_FAIR_SHARE_CAP: u32 = 16;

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
		fair_share_cap: u32,
		budget: BudgetPressure,
	) -> SettleDecision {
		let queue = self.state.queue.clone();
		let wave = self
			.state
			.items
			.get(item_id)
			.map(|item| item.wave.clone())
			.or_else(|| self.state.current_wave.clone())
			.unwrap_or_default();
		let prev_limit = self.state.scaler.current_limit;
		let mut emit_sign_in_prompt = false;
		let mut circuit_broken = false;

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
				self.state
					.record_success(item_id, summary, acp, fair_share_cap, budget);
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "completed"
				)
				.increment(1);
				if self.state.scaler.current_limit > prev_limit {
					metrics::counter!(
						"aidash_work_queue_scale_adjustments_total",
						"queue" => queue.clone(),
						"reason" => "aimd_increase"
					)
					.increment(1);
				}
			}
			ItemOutcome::TransientFailure { error } => {
				self.state.record_transient_failure(item_id, error);
				metrics::counter!(
					"aidash_work_queue_items_total",
					"queue" => queue.clone(),
					"status" => "retried"
				)
				.increment(1);
				if self.state.scaler.current_limit < prev_limit {
					metrics::counter!(
						"aidash_work_queue_scale_adjustments_total",
						"queue" => queue.clone(),
						"reason" => "throttle"
					)
					.increment(1);
				}
			}
			ItemOutcome::LogicalFailure { error } => {
				circuit_broken = self.state.record_logical_failure(item_id, error);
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

		emit_queue_gauges(&self.state);
		let wave_completed = (!wave.is_empty() && self.state.wave_complete(&wave))
			.then(|| self.state.manifest(&wave));
		let should_dispatch_more = self.state.runnable_count() > 0;
		SettleDecision {
			wave_completed,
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

/// Synchronize `runtime.queues` with `doc.load_balancing` and `doc.shape`.
/// `limits` is the person-owned ceiling per queue (ADR 0193): the Conductor's
/// document never carries it. A changed limit applies from the next dispatch
/// slot without cancelling running items.
pub(crate) fn sync_queues(
	doc: &Topology,
	limits: &BTreeMap<String, u32>,
	runtime: &mut teams::Runtime,
) -> Result<()> {
	let mut slots: BTreeMap<String, QueuedSlot> = queued_slots(doc)
		.into_iter()
		.map(|slot| (slot.queue.clone(), slot))
		.collect();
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

	for lb in &doc.load_balancing {
		let slot = slots.remove(&lb.queue).unwrap_or_else(|| QueuedSlot {
			queue: lb.queue.clone(),
			members: BTreeSet::new(),
			entries: BTreeSet::new(),
			exits: BTreeSet::new(),
			upstream: BTreeSet::new(),
		});
		let new_max = limits.get(&lb.queue).copied();
		if let Some(existing) = runtime.queues.get_mut(&lb.queue) {
			let prev_limit = existing.state.scaler.current_limit;
			existing.slot = slot;
			existing.state.scaler.set_max_concurrency(new_max);
			if existing.state.scaler.current_limit != prev_limit {
				metrics::counter!(
					"aidash_work_queue_scale_adjustments_total",
					"queue" => lb.queue.clone(),
					"reason" => "person_limit"
				)
				.increment(1);
			}
			emit_queue_gauges(&existing.state);
		} else {
			let created = WorkQueueRuntime::new(&lb.queue, new_max, slot);
			emit_queue_gauges(&created.state);
			runtime.queues.insert(lb.queue.clone(), created);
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
			.any(|item| item.child_task_id == Some(task_id))
			.then(|| q.slot.entries.iter().next().cloned())
			.flatten()
	})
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

	let entry_seat = {
		let queue_rt = state
			.runtime
			.queues
			.get_mut(queue_name)
			.ok_or_else(|| Error::Invalid(format!("Unknown Work Queue {queue_name:?}.")))?;
		queue_rt.waiter = Some(caller.to_owned());
		let (wave_id, added) = queue_rt
			.state
			.enqueue_wave(wave, specs)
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
		(wave_id, added, queue_rt.slot.entries.iter().next().cloned())
	};
	let (wave_id, added, entry_id) = entry_seat;
	let entry_id = entry_id.ok_or(Error::Forbidden)?;
	let dispatched = dispatch_queue_batch(
		access,
		f,
		state,
		run,
		card_thread_id,
		queue_name,
		&entry_id,
		key,
	)
	.await?;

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
				.find(|e| entry_set.contains(e.as_str()) || queue_rt.slot.upstream.is_empty())?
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
				.enqueue_wave(None, specs)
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
		let batch = dispatch_queue_batch(
			access,
			f,
			state,
			run,
			task.thread_id,
			&queue_name,
			&entry_id,
			key,
		)
		.await?;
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

#[allow(clippy::too_many_arguments)]
async fn dispatch_queue_batch(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	creator_run: &Run,
	card_thread_id: Uuid,
	queue_name: &str,
	entry_id: &str,
	key: &str,
) -> Result<Vec<Uuid>> {
	let subnode_id = state.subnode.ok_or(Error::Forbidden)?;
	let entry_team = resolve_participant_ref(&state.document, entry_id)?;
	let mut management = Management {
		access,
		federation: f,
		creator_authority: Allowance::default(),
		candidate_authority: Some(Allowance::default()),
		message_limit: 0,
	};
	let subnode = management.lock(subnode_id).await?.ok_or(Error::Forbidden)?;
	let items_to_spawn: Vec<(String, QueueItemSpec, String, u32, Option<Uuid>)> = {
		let queue_rt = state
			.runtime
			.queues
			.get_mut(queue_name)
			.ok_or(Error::Forbidden)?;
		let ids = queue_rt
			.state
			.next_dispatch_batch(DEFAULT_FAIR_SHARE_CAP, BudgetPressure::Normal);
		ids.into_iter()
			.filter_map(|id| {
				queue_rt.state.items.get(&id).map(|rec| {
					(
						id,
						rec.spec.clone(),
						rec.output_dir.clone(),
						rec.attempts,
						rec.source_task_id,
					)
				})
			})
			.collect()
	};
	if items_to_spawn.is_empty() {
		return Ok(Vec::new());
	}

	let doc_json = serde_json::to_string(&state.document)?;
	let mut spawned = Vec::with_capacity(items_to_spawn.len());
	for (item_id, spec, output_dir, attempts, source_task) in items_to_spawn {
		let instruction = item_task_instruction(
			queue_name,
			entry_id,
			&item_id,
			&output_dir,
			&spec,
			&doc_json,
		);
		let item_key = format!("{key}:wq:{queue_name}:{item_id}:a{attempts}");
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
			)
			.await?;
		if let Some(source) = source_task {
			let tenant = management.access.identity.tenant.clone();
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
	let _ = card_thread_id;
	Ok(spawned)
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
	if let Some(criteria) = &spec.completion_criteria {
		text.push_str("\nCompletion Criteria:\n");
		text.push_str(criteria);
	}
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
		return Err(Error::Invalid(format!(
			"No Scratch Space files matched Work Queue glob {pattern:?}."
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
			Error::Invalid(format!(
				"Work Queue manifest {manifest_path:?} was not found in the Scratch Space."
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

fn classify_outcome(completion_text: &str, failed: bool) -> ItemOutcome {
	if !failed {
		let fold_conflict = completion_text
			.lines()
			.filter(|line| line.starts_with("Fold conflict:"))
			.collect::<Vec<_>>();
		return ItemOutcome::Completed {
			summary: (!completion_text.trim().is_empty()).then(|| completion_text.to_owned()),
			fold_conflict: (!fold_conflict.is_empty()).then(|| fold_conflict.join("; ")),
			acp: None,
		};
	}
	if completion_text.contains("EXTERNAL_AGENT_SIGN_IN") {
		return ItemOutcome::AcpSignInRequired {
			profile: AcpProfileKey {
				requester: "requester".into(),
				harness: "external_agent".into(),
			},
			request_id: completion_text.to_owned(),
		};
	}
	let lower = completion_text.to_ascii_lowercase();
	if lower.contains("subscription allowance") || lower.contains("shared outage") {
		return ItemOutcome::AcpAllowanceExhausted {
			profile: AcpProfileKey {
				requester: "requester".into(),
				harness: "external_agent".into(),
			},
			reset_at: None,
			reason: completion_text.to_owned(),
		};
	}
	if lower.contains("unknown disconnect") || lower.contains("needs_reconciliation") {
		return ItemOutcome::AcpUnknownDisconnect {
			detail: completion_text.to_owned(),
		};
	}
	if lower.contains("429") || lower.contains("retry-after") || lower.contains("rate limit") {
		ItemOutcome::TransientFailure {
			error: completion_text.to_owned(),
		}
	} else {
		ItemOutcome::LogicalFailure {
			error: completion_text.to_owned(),
		}
	}
}

/// Settle a completed or failed child Task into its owning Work Queue inside
/// the Task completion transaction.
pub(crate) async fn settle_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	task: &Task,
	completion_text: &str,
	failed: bool,
) -> Result<()> {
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
		return Ok(());
	};
	// Lock the Card row in the same order as Conductor operations.
	let topology_val: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("topology"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
			.and_where(Expr::col("deleted_at").is_null())
			.lock(reinhardt::query::LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.flatten();
	let Some(topology_val) = topology_val else {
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
		return Ok(());
	};

	let outcome = classify_outcome(completion_text, failed);
	state.runtime.last_change_at = Some(chrono::Utc::now());
	let (decision, waiter) = {
		let queue_rt = state
			.runtime
			.queues
			.get_mut(&queue_name)
			.ok_or(Error::Forbidden)?;
		let decision = queue_rt.on_item_settled(
			&item_id,
			outcome,
			DEFAULT_FAIR_SHARE_CAP,
			BudgetPressure::Normal,
		);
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

	if let Some(manifest) = &decision.wave_completed {
		deliver_manifest_in(
			store,
			tx,
			&state,
			root_thread_id,
			waiter.as_deref(),
			manifest,
		)
		.await?;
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
	Ok(())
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
	let content = format!(
		"Work Queue {:?} wave {:?} settled:\n{}",
		manifest.queue,
		manifest.wave,
		serde_json::to_string_pretty(manifest)?
	);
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
async fn deliver_notice_in(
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
	let result: Result<()> = async {
		teams::lock_root(&mut access, root_thread_id).await?;
		let Some(mut state) = super::saved(&mut access, root_thread_id).await? else {
			return Ok(());
		};
		let pending_queues: Vec<(String, String)> = state
			.runtime
			.queues
			.iter()
			.filter(|(_, q)| q.state.runnable_count() > 0)
			.filter_map(|(name, q)| {
				q.slot
					.entries
					.iter()
					.next()
					.map(|entry| (name.clone(), entry.clone()))
			})
			.collect();
		if pending_queues.is_empty() {
			return Ok(());
		}
		for (queue_name, entry_id) in pending_queues {
			let key = format!("wq-next:{}:{queue_name}", creator_run.id);
			dispatch_queue_batch(
				&mut access,
				f,
				&mut state,
				&creator_run,
				root_thread_id,
				&queue_name,
				&entry_id,
				&key,
			)
			.await?;
		}
		native::query(
			&Query::update()
				.table(Alias::new("threads"))
				.value(Alias::new("topology"), serde_json::to_value(&state)?)
				.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **access.tx)
		.await?;
		Ok(())
	}
	.await;
	access.finish(result).await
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
	use aidash_domain::topology::{self, work_queue::QueueItemStatus};
	use metrics_exporter_prometheus::PrometheusBuilder;

	fn star_queued_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "lead", "agent": "lead@1.0.0", "why": "Coordinates waves"},
				{"id": "worker", "external_agent": "claude-code@1.0.0", "why": "Processes each item"}
			],
			"shape": {
				"star": {
					"hub": "lead",
					"spokes": [
						{"queue": "sections", "body": {"one": "worker", "why": "Independent item work"}}
					]
				},
				"why": "Lead orchestrates queued item waves"
			},
			"threads": [
				{
					"id": "dispatch",
					"participants": ["lead", "worker"],
					"writers": ["lead", "worker"],
					"ask": [["lead", "worker"]],
					"pass": [],
					"why": "Lead feeds work to worker"
				}
			],
			"entry_points": ["lead"],
			"exit_points": ["lead"],
			"why_entry_exit": "Lead owns the engagement",
			"load_balancing": [
				{
					"queue": "sections",
					"scaling": {"mode": "dynamic"},
					"why": "Dynamic scaling across sections"
				}
			]
		});
		topology::parse(&raw.to_string(), &topology::STAGE_THREE).expect("valid queued topology")
	}

	/// The person-owned ceiling for `sections`, when a test sets one.
	fn limits(max_concurrency: Option<u32>) -> BTreeMap<String, u32> {
		max_concurrency
			.map(|cap| BTreeMap::from([("sections".to_string(), cap)]))
			.unwrap_or_default()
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
	fn multi_wave_enqueue_and_manifest_generation() {
		let doc = star_queued_doc();
		let caps = limits(Some(4));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.waiter = Some("lead".into());

		let (wave1, added1) = q
			.state
			.enqueue_wave(Some("discover".into()), vec![spec("s1"), spec("s2")])
			.unwrap();
		assert_eq!(wave1, "discover");
		assert_eq!(added1, vec!["s1", "s2"]);

		let batch = q.state.next_dispatch_batch(16, BudgetPressure::Normal);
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
			16,
			BudgetPressure::Normal,
		);
		assert!(d1.wave_completed.is_none());

		let d2 = q.on_item_settled(
			"s2",
			ItemOutcome::Completed {
				summary: Some("Done s2".into()),
				fold_conflict: Some("Fold conflict: /work/shared.txt (both_modified)".into()),
				acp: None,
			},
			16,
			BudgetPressure::Normal,
		);
		let manifest = d2.wave_completed.expect("wave-1 manifest ready");
		assert_eq!(manifest.wave, "discover");
		assert_eq!(manifest.completed, 1);
		assert_eq!(manifest.fold_conflicts, 1);
		assert!(!manifest.circuit_broken);

		// Wave 2 enqueues into the same Work Queue cleanly.
		let (wave2, _) = q
			.state
			.enqueue_wave(Some("synthesize".into()), vec![spec("s3")])
			.unwrap();
		assert_eq!(wave2, "synthesize");
		assert_eq!(
			q.state.next_dispatch_batch(16, BudgetPressure::Normal),
			vec!["s3"]
		);
	}

	#[test]
	fn child_self_enqueue_refused_while_upstream_allowed() {
		let doc = star_queued_doc();
		assert!(can_enqueue(&doc, "lead", "sections"));
		assert!(!can_enqueue(&doc, "worker", "sections"));
		assert!(!can_enqueue(&doc, "unknown", "sections"));
	}

	#[test]
	fn person_limit_is_the_ceiling_and_a_lower_edit_applies_from_the_next_slot() {
		let doc = star_queued_doc();
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &limits(Some(4)), &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state.scaler.current_limit = 4;
		let specs: Vec<_> = ["a", "b", "c", "d", "e"]
			.iter()
			.map(|id| spec(id))
			.collect();
		q.state.enqueue_wave(None, specs).unwrap();
		let running = q.state.next_dispatch_batch(16, BudgetPressure::Normal);
		assert_eq!(running.len(), 4);

		// A person lowers the limit: running items keep going and the next
		// dispatch slot honours the new ceiling.
		assert!(apply_person_limit(&mut runtime, "sections", Some(2)));
		let q = runtime.queues.get_mut("sections").unwrap();
		assert_eq!(q.state.running_count(), 4);
		assert_eq!(q.state.scaler.max_concurrency, Some(2));
		assert_eq!(q.state.scaler.current_limit, 2);
		assert_eq!(
			q.state.scaler.effective_limit(16, BudgetPressure::Normal),
			2
		);
		assert!(
			q.state
				.next_dispatch_batch(16, BudgetPressure::Normal)
				.is_empty()
		);

		// Clearing the person's limit returns to unbounded-but-scaled scaling.
		assert!(apply_person_limit(&mut runtime, "sections", None));
		let q = runtime.queues.get("sections").unwrap();
		assert_eq!(q.state.scaler.max_concurrency, None);
		assert_eq!(
			q.state.scaler.effective_limit(16, BudgetPressure::Normal),
			2
		);
	}

	#[test]
	fn a_topology_replacement_keeps_the_person_limit() {
		let doc = star_queued_doc();
		let caps = limits(Some(3));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state.scaler.set_max_concurrency(Some(3));
		q.state.scaler.current_limit = 3;
		q.state
			.enqueue_wave(None, vec![spec("a"), spec("b"), spec("c")])
			.unwrap();
		let running = q.state.next_dispatch_batch(16, BudgetPressure::Normal);
		assert_eq!(running.len(), 3);

		// Re-applying the document (a Replace) must not resurrect a document
		// ceiling: the person's stored limit wins.
		sync_queues(&star_queued_doc(), &caps, &mut runtime).unwrap();
		let q = runtime.queues.get("sections").unwrap();
		assert_eq!(q.state.running_count(), 3);
		assert_eq!(q.state.scaler.max_concurrency, Some(3));
		assert_eq!(q.state.scaler.current_limit, 3);
	}

	#[test]
	fn initial_consecutive_failure_circuit_breaker_and_close() {
		let doc = star_queued_doc();
		let caps = limits(Some(2));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		let specs: Vec<_> = (1..=7).map(|i| spec(&format!("item-{i}"))).collect();
		q.state.enqueue_wave(None, specs).unwrap();

		for i in 1..=5 {
			let batch = q.state.next_dispatch_batch(16, BudgetPressure::Normal);
			assert!(!batch.is_empty());
			for id in batch {
				let decision = q.on_item_settled(
					&id,
					ItemOutcome::LogicalFailure {
						error: format!("corrupt item {i}"),
					},
					16,
					BudgetPressure::Normal,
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
		assert!(
			q.state
				.next_dispatch_batch(16, BudgetPressure::Normal)
				.is_empty()
		);

		// Also verify close cancels pending & returns running task IDs.
		let mut runtime2 = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime2).unwrap();
		let q2 = runtime2.queues.get_mut("sections").unwrap();
		q2.state
			.enqueue_wave(None, vec![spec("x1"), spec("x2"), spec("x3")])
			.unwrap();
		let batch = q2.state.next_dispatch_batch(16, BudgetPressure::Normal);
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

		let doc = star_queued_doc();
		let caps = limits(Some(4));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state
			.enqueue_wave(None, vec![spec("c1"), spec("c2"), spec("c3")])
			.unwrap();
		let _ = q.state.next_dispatch_batch(16, BudgetPressure::Normal);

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
			16,
			BudgetPressure::Normal,
		);
		assert!(first.emit_sign_in_prompt);
		let second = q.on_item_settled(
			"c2",
			ItemOutcome::AcpSignInRequired {
				profile: profile.clone(),
				request_id: "req-2".into(),
			},
			16,
			BudgetPressure::Normal,
		);
		assert!(!second.emit_sign_in_prompt);
		assert_eq!(q.state.runnable_count(), 0);

		q.state.resume_after_sign_in();
		assert_eq!(q.state.runnable_count(), 3);
		let _ = q.state.next_dispatch_batch(16, BudgetPressure::Normal);

		let outage = q.on_item_settled(
			"c1",
			ItemOutcome::AcpAllowanceExhausted {
				profile,
				reset_at: Some("2026-12-06T18:00:00Z".into()),
				reason: "Claude Code subscription allowance exhausted".into(),
			},
			16,
			BudgetPressure::Normal,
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
			16,
			BudgetPressure::Normal,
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
			let doc = star_queued_doc();
			let caps = limits(Some(2));
			let mut runtime = teams::Runtime::default();
			sync_queues(&doc, &caps, &mut runtime).unwrap();
			let q = runtime.queues.get_mut("sections").unwrap();
			q.state.enqueue_wave(None, vec![spec("m1")]).unwrap();
			let _ = q.state.next_dispatch_batch(16, BudgetPressure::Normal);
			q.on_item_settled(
				"m1",
				ItemOutcome::TransientFailure {
					error: "429 Too Many Requests".into(),
				},
				16,
				BudgetPressure::Normal,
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
}
