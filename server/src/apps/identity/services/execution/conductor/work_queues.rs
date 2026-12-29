//! Server Work Queue & Conductor Runtime execution layer (ADR 0193, ADR 0209).
#[path = "work_queues/admission.rs"]
mod admission;
#[path = "work_queues/deadlock.rs"]
pub(crate) mod deadlock;
pub(crate) use admission::PendingStarts;
use admission::continue_pending;
use aidash_domain::agent_result::{
	BreakerResume, NoticeText, Notify, QueueNotice, Said, TeamNotice, Writer, render_quoted,
	render_texts,
};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::coordination::queue::QueueRefusal;
use aidash_domain::coordination::team::TeamToolRefusal;
pub(crate) use deadlock::build_card_liveness_wait_graph as card_liveness_wait_graph;
pub(crate) use deadlock::{awaited_node, queue_outlooks};
#[path = "work_queues/deliveries.rs"]
pub(crate) mod deliveries;
#[path = "work_queues/expert.rs"]
pub(crate) mod expert;
#[path = "work_queues/files.rs"]
mod files;
#[cfg(test)]
#[path = "work_queues/fixtures.rs"]
pub(crate) mod fixtures;
#[path = "work_queues/follow_up.rs"]
pub(crate) mod follow_up;
#[path = "work_queues/image_recovery.rs"]
pub(super) mod image_recovery;
#[path = "work_queues/judge.rs"]
pub(crate) mod judge;
#[path = "work_queues/migrate.rs"]
pub(crate) mod migrate;
#[path = "work_queues/outbox.rs"]
pub(crate) mod outbox;
#[path = "work_queues/pilot.rs"]
pub(crate) mod pilot;
#[path = "work_queues/readings.rs"]
mod readings;
#[path = "work_queues/recipient.rs"]
mod recipient;
#[path = "work_queues/source.rs"]
pub(super) mod source;
#[path = "work_queues/taint.rs"]
mod taint;

use super::{
	Access, Error, ExchangeFiles, Federation, Result, Saved,
	entry_inputs::{PlanInputs, admit_to_run},
	nodes, plan, teams,
};
use crate::{
	apps::{
		execution::{
			models::{RunInput, task_pods::SpaceBaseVersion},
			repositories::{external_agent_profiles, work_queue_signals},
		},
		identity::repositories::{
			budgets,
			subnodes::{Management, lock_for_queue},
		},
		workspaces::{
			models::{Message, NewMessage, Publisher},
			repositories::goals,
		},
	},
	database::{native, sweep},
	store::Store,
};

/// Borrows `run`'s own authority, rechecked now, on the transaction `owner` holds.
/// `None` when the Run has no grant.
pub(crate) async fn borrow_run<'a>(
	owner: &'a mut Access,
	retire: &'a mut std::collections::BTreeSet<Uuid>,
	store: &'a Store,
	run: &'a Run,
) -> Result<Option<crate::authorization::access::BorrowedAccess<'a>>> {
	recipient::Recipient::Recheck(owner, retire)
		.bind(store, run)
		.await
}
pub(super) use aidash_domain::topology::journal::PendingNode;
use aidash_domain::topology::journal::{
	Change as JournalChange, ItemExecutionProgress, Outcome as JournalOutcome,
	Refusal as JournalRefusal, Route,
};
use aidash_domain::{
	Run, Task, TaskStatus, TeamActionOutcome, ToolOutcome, WorkReturnOutcome,
	budgets::Gate,
	deliverable::Completion,
	external_agent::{
		AcpProfileKey as ExternalAcpProfileKey, ExternalAgentSignal, ProfileHoldResolution,
		SecretOwnerScope, SignalRecovery,
	},
	goal::{TaskOutcome, Verdict},
	nodes::NodeAddress,
	provenance::Audience,
	registry::EntityRef,
	scratch::fold::{FoldResult, FoldScope},
	settlement::{GateRefusal, PilotGateInput},
	subnodes::Allowance,
	topology::{
		Participant, QueueItemInput, QueueItemSpec, QueueSource, Topology, ValidationMode,
		queue_items,
		team::{
			LoopChoice, Notice, PendingEntries, QueuedSlot, can_enqueue, check_queue_replacement,
			enqueue_entries, note_recipients, queued_slots, source_entries,
		},
		work_queue::{
			AcpItemMetadata, AcpProfileKey, AggregatedManifest, BreakerResumer, Congestion,
			CongestionKind, DispatchAdmission, QueueItemStatus, QueueParticipant, ScalingChange,
			ScalingSignals, WorkQueueState, WorkQueueSummary, normalize_item,
		},
	},
};
use aidash_domain::{coordination, tool::ReceiptRefusal};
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

pub(crate) use aidash_domain::topology::work_queue::QueueEvent;
#[cfg(test)]
pub(crate) use aidash_domain::topology::work_queue::execution::ItemParticipantKind;
pub(crate) use aidash_domain::topology::work_queue::execution::{
	ItemExecution, ItemParticipant, ItemParticipantStatus, ItemPhase, ItemSource, ItemSourceLink,
	OpenRequest, OpenRequestKind, PendingCrossQueue, PendingItemNotice, RoutedReply,
};

/// Durable runtime state for one Work Queue inside a Conducted Thread.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WorkQueueRuntime {
	pub state: WorkQueueState,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub waiter: Option<String>,
	/// Waiter per unique host-assigned wave ID (`Some(member)` for `queue_enqueue`,
	/// `None` for auto-populated `load_balancing.source`).
	#[serde(default)]
	pub wave_waiters: BTreeMap<String, Option<String>>,
	/// Isolated internal Topology execution state keyed by `item_id`.
	#[serde(default)]
	pub executions: BTreeMap<String, ItemExecution>,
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

/// Pre-0209 records kept the receiver on the saved queue slot only. Use
/// that slot, never the current Topology, and never guess between receivers.
pub(super) fn deserialize_queues<'de, D: serde::Deserializer<'de>>(
	deserializer: D,
) -> std::result::Result<BTreeMap<String, WorkQueueRuntime>, D::Error> {
	let mut queues = BTreeMap::<String, WorkQueueRuntime>::deserialize(deserializer)?;
	for queue in queues.values_mut() {
		for item in queue
			.state
			.items
			.values_mut()
			.filter(|item| item.entry.is_empty())
		{
			let entries = if item.entries.is_empty() {
				&queue.slot.entries
			} else {
				&item.entries
			};
			let mut candidates = entries.iter();
			let (Some(entry), None) = (candidates.next(), candidates.next()) else {
				return Err(serde::de::Error::custom(
					"Work Queue item has no unique saved receiver",
				));
			};
			item.entry.clone_from(entry);
		}
	}
	Ok(queues)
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
		profile: ExternalAcpProfileKey,
		credential_generation: u64,
	},
	AcpApiKeyRequired {
		profile: ExternalAcpProfileKey,
		reason: String,
	},
	AcpAllowanceExhausted {
		profile: ExternalAcpProfileKey,
		resets_at: Option<DateTime<Utc>>,
		reason: String,
	},
	/// A person refused what the item needs. The Circuit Breaker does not count it.
	Refused {
		reason: String,
	},
	/// The prompt may have had effects, so a person decides how to continue.
	AcpNeedsReconciliation {
		profile: ExternalAcpProfileKey,
		/// Known only when the harness itself was lost.
		exchange_id: Option<Uuid>,
		session_id: Option<String>,
		detail: String,
	},
}

impl From<ItemOutcome> for JournalOutcome {
	fn from(outcome: ItemOutcome) -> Self {
		match outcome {
			ItemOutcome::Completed {
				fold_conflict: Some(detail),
				..
			} => JournalOutcome::Conflict(detail),
			ItemOutcome::Completed { summary, acp, .. } => {
				JournalOutcome::Completed { summary, acp }
			}
			ItemOutcome::TransientFailure { error } => JournalOutcome::Retry(error),
			ItemOutcome::LogicalFailure { error } => JournalOutcome::Failed(error),
			ItemOutcome::Refused { reason } => JournalOutcome::Refused(reason),
			ItemOutcome::AcpSignInRequired {
				profile,
				credential_generation,
			} => JournalOutcome::SignIn {
				profile: AcpProfileKey {
					requester: profile.requester_subject,
					harness: profile.harness.as_str().to_owned(),
				},
				request_id: format!("gen:{credential_generation}"),
			},
			ItemOutcome::AcpApiKeyRequired { reason, .. } => JournalOutcome::Retry(reason),
			ItemOutcome::AcpAllowanceExhausted {
				profile,
				resets_at,
				reason,
			} => JournalOutcome::Outage {
				profile: AcpProfileKey {
					requester: profile.requester_subject,
					harness: profile.harness.as_str().to_owned(),
				},
				reset_at: resets_at.map(|at| at.to_rfc3339()),
				reason,
			},
			ItemOutcome::AcpNeedsReconciliation { detail, .. } => JournalOutcome::Reconcile(detail),
		}
	}
}

/// Result of settling one Work Queue item.
#[derive(Clone, Debug)]
pub(crate) struct SettleDecision {
	pub wave_completed: Option<AggregatedManifest>,
	pub emit_sign_in_prompt: bool,
	/// This settlement started a Breaker Hold (#1849).
	pub breaker_held: bool,
	/// The item waits in a Breaker Hold, so its failure is not final yet.
	pub held: bool,
	pub should_dispatch_more: bool,
}

/// Participant Tasks inside attempts are not persistent team members.
/// Expose their identity only to the same visibility pass as member Tasks.
pub(super) fn plan_participants(
	team: &Saved,
) -> impl Iterator<Item = (Uuid, String, Option<Uuid>)> + '_ {
	team.runtime
		.queues
		.values()
		.flat_map(|queue| queue.executions.values())
		.filter(|exec| !exec.phase.is_terminal())
		.flat_map(|exec| exec.participants.values())
		.filter(|participant| !participant.status.is_terminal())
		.map(|participant| (participant.task, participant.name.clone(), participant.run))
}

impl WorkQueueRuntime {
	pub(crate) fn new(queue: impl Into<String>, limit: Option<u32>, slot: QueuedSlot) -> Self {
		Self {
			state: WorkQueueState::new(queue, limit),
			waiter: None,
			wave_waiters: BTreeMap::new(),
			executions: BTreeMap::new(),
			slot,
			last_evaluated_at: None,
			capacity_waiting: false,
			settled_trees: Vec::new(),
		}
	}

	pub(crate) fn summary(&self) -> WorkQueueSummary {
		let mut summary = self.state.summary();
		if self.capacity_waiting {
			summary.capacity_waiting = true;
		}
		for entry in &mut summary.items {
			if let Some(exec) = self.executions.get(&entry.item_id) {
				if let Some(pin) = exec.pinned() {
					entry.revision = i64::try_from(pin.revision).ok();
					entry.topology = serde_json::to_value(&pin.document).ok();
				}
				entry.participants = exec
					.participants
					.values()
					.map(|p| QueueParticipant {
						id: p.name.clone(),
						task_id: Some(p.task),
						status: p.status.as_str().to_owned(),
						wait_reason: p.wait_reason.clone(),
					})
					.collect();
				entry.history = exec.history.clone();
				entry.deliveries = exec
					.deliveries
					.values()
					.filter(|d| d.delivered())
					.map(|d| d.view(d.evidence(&exec.history).status))
					.collect();
				if entry.wait_reason.is_none() {
					let active_wait = exec
						.participants
						.values()
						.find_map(|p| p.wait_reason.clone());
					entry.wait_reason = active_wait.or_else(|| match exec.phase {
						ItemPhase::ReadyToJudge | ItemPhase::AwaitingFold => {
							Some("Waiting for Goal Judge".into())
						}
						ItemPhase::Pending if self.capacity_waiting => {
							Some("Waiting for Pod capacity".into())
						}
						_ => None,
					});
				}
				outbox::annotate_summary(exec, entry);
			}
		}
		summary
	}

	fn replace_executions(&mut self, next_executions: BTreeMap<String, ItemExecution>) {
		*self = Self {
			state: self.state.clone(),
			waiter: self.waiter.clone(),
			wave_waiters: self.wave_waiters.clone(),
			executions: next_executions,
			slot: self.slot.clone(),
			last_evaluated_at: self.last_evaluated_at,
			capacity_waiting: self.capacity_waiting,
			settled_trees: self.settled_trees.clone(),
		};
	}

	pub(crate) fn update_progress<R>(
		&mut self,
		item_id: &str,
		f: impl FnOnce(&mut ItemExecutionProgress) -> R,
	) -> Option<R> {
		let exec = self.executions.get(item_id)?;
		let mut prog = ItemExecutionProgress::from_execution(exec);
		let out = f(&mut prog);
		let next_executions = self
			.executions
			.iter()
			.map(|(id, existing)| {
				let mut copy = existing.clone();
				if id == item_id {
					prog.apply_to(&mut copy);
				}
				(id.clone(), copy)
			})
			.collect();
		self.replace_executions(next_executions);
		Some(out)
	}

	pub(crate) fn map_progress(
		&mut self,
		mut f: impl FnMut(&ItemExecution, &mut ItemExecutionProgress),
	) {
		let next_executions = self
			.executions
			.iter()
			.map(|(id, existing)| {
				let mut prog = ItemExecutionProgress::from_execution(existing);
				f(existing, &mut prog);
				let mut copy = existing.clone();
				prog.apply_to(&mut copy);
				(id.clone(), copy)
			})
			.collect();
		self.replace_executions(next_executions);
	}

	pub(crate) fn ensure_execution_with_progress(
		&mut self,
		item_id: &str,
		fallback: impl FnOnce() -> ItemExecution,
		f: impl FnOnce(&mut ItemExecutionProgress),
	) {
		let mut exec = self
			.executions
			.get(item_id)
			.cloned()
			.unwrap_or_else(fallback);
		let mut prog = ItemExecutionProgress::from_execution(&exec);
		f(&mut prog);
		prog.apply_to(&mut exec);
		let mut next_executions = BTreeMap::new();
		for (id, existing) in &self.executions {
			next_executions.insert(id.clone(), existing.clone());
		}
		next_executions.insert(item_id.to_owned(), exec);
		self.replace_executions(next_executions);
	}

	pub(super) fn runnable_snapshot(&self) -> WorkQueueState {
		let mut next = self.state.clone();
		let mut next_items = next.items;
		for (id, exec) in &self.executions {
			if exec.phase == ItemPhase::WaitingForCorrection
				&& !exec.pending_notices.is_empty()
				&& let Some(rec) = next_items.get_mut(id)
			{
				rec.awaiting_correction = false;
			}
		}
		next.items = next_items;
		next
	}

	#[cfg(test)]
	pub(crate) fn on_item_settled(
		&mut self,
		item: &str,
		outcome: ItemOutcome,
		now: DateTime<Utc>,
	) -> SettleDecision {
		let outcome = JournalOutcome::from(outcome);
		let prior = self.state.sign_in_hold.clone();
		let prior_trips = self.state.circuit_breaker.trips;
		let child = self.state.items.get(item).and_then(|rec| rec.child_task_id);
		let attempts = self.state.items.get(item).map_or(0, |rec| rec.attempts);
		match &outcome {
			JournalOutcome::Failed(error) => {
				self.state.record_logical_failure(item, error.clone());
			}
			JournalOutcome::Retry(error) if attempts >= MAX_ITEM_ATTEMPTS => {
				let reason = format!("Failed {attempts} times for infrastructure reasons: {error}");
				self.state.record_logical_failure(item, reason);
			}
			other => other.settle_item(&mut self.state, item).unwrap(),
		}
		if let Some(child) = child {
			self.settled_trees.push((child, now));
		}
		settlement_effects(&self.state, item, &outcome, prior.as_ref(), prior_trips)
	}
}

fn settlement_effects(
	queue: &WorkQueueState,
	item: &str,
	outcome: &JournalOutcome,
	prior: Option<&aidash_domain::topology::work_queue::SignInHold>,
	prior_trips: u32,
) -> SettleDecision {
	let record = &queue.items[item];
	let status = match outcome {
		JournalOutcome::CapacityReturned => "capacity",
		JournalOutcome::Completed { .. } => "completed",
		JournalOutcome::Conflict(_) => "fold_conflict",
		JournalOutcome::Retry(_) if record.status != QueueItemStatus::Failed => "retried",
		JournalOutcome::Retry(_) | JournalOutcome::Failed(_) | JournalOutcome::Refused(_) => {
			"failed"
		}
		JournalOutcome::SignIn { .. } => "waiting_sign_in",
		JournalOutcome::Outage { .. } => "waiting_outage",
		JournalOutcome::Reconcile(_) => "needs_reconciliation",
	};
	metrics::counter!("aidash_work_queue_items_total","queue"=>queue.queue.clone(),"status"=>status).increment(1);
	emit_queue_gauges(queue);
	SettleDecision {
		emit_sign_in_prompt: matches!(outcome, JournalOutcome::SignIn { .. })
			&& prior != queue.sign_in_hold.as_ref(),
		breaker_held: queue.circuit_breaker.trips > prior_trips,
		held: queue.held(item),
		wave_completed: queue
			.wave_complete(&record.wave)
			.then(|| queue.manifest(&record.wave)),
		should_dispatch_more: queue.runnable_count() > 0,
	}
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push_progress_event(
	prog: &mut ItemExecutionProgress,
	operation: impl Into<String>,
	from: Option<String>,
	to: Option<String>,
	thread: Option<String>,
	round: Option<u64>,
	request_id: Option<String>,
	reason: Option<String>,
) {
	prog.next_seq = prog.next_seq.max(prog.history.len() as u64) + 1;
	let operation = operation.into();
	let reason = match operation.as_str() {
		"ask" | "work_return" | "pass" | "back_pass" | "write_note" | "host_return" => None,
		_ => reason,
	};
	prog.history.push(QueueEvent {
		judgment_run: None,
		seq: prog.next_seq,
		operation,
		from,
		to,
		thread,
		round,
		request_id,
		reason,
	});
}

pub(super) fn record_progress_output(
	prog: &mut ItemExecutionProgress,
	origin: Option<ItemSource>,
	name: &str,
	text: String,
) {
	if let Some(origin) = origin {
		prog.output_sources.insert(name.into(), origin);
	} else {
		prog.output_sources.remove(name);
		prog.final_submissions.remove(name);
	}
	prog.participant_outputs.insert(name.into(), text);
}

pub(super) fn record_progress_reply(
	prog: &mut ItemExecutionProgress,
	recipient: Option<ItemSource>,
	request: &str,
	sender: &str,
	task: Uuid,
	run: Option<Uuid>,
	text: &str,
) {
	if let Some(open) = prog
		.open_requests
		.iter()
		.find(|r| r.request_id == request && r.target == sender)
		&& let Some(recipient) = recipient
		&& recipient.task == open.asker_task
	{
		prog.routed_replies.insert(
			request.into(),
			RoutedReply {
				sender: sender.into(),
				recipient,
				task,
				run,
				text: text.into(),
			},
		);
	}
}

/// A Migration releases every seat but keeps its open Asks and the files it
/// received. Once the seat binds again, both are its new Task's: a Run that
/// ends with an Ask open waits for the reply instead of counting as finished,
/// and it reads the files its predecessor read.
fn rebind_carried_seat(prog: &mut ItemExecutionProgress, name: &str, task: Uuid) {
	for ask in prog
		.open_requests
		.iter_mut()
		.filter(|ask| ask.asker == name)
	{
		ask.asker_task = task;
	}
	requeue_seat_files(prog, name);
}

pub(super) fn replace_progress_participant(
	prog: &mut ItemExecutionProgress,
	old: Option<ItemSource>,
	name: &str,
) {
	if let Some(old) = old {
		prog.routed_replies
			.retain(|_, reply| reply.recipient != old);
	}
	prog.participant_start
		.insert(name.into(), prog.next_seq + 1);
	requeue_seat_files(prog, name);
	prog.participant_outputs.remove(name);
	prog.output_sources.remove(name);
	prog.final_submissions.remove(name);
	prog.readings.retain(|r| r.participant != name);
}

fn item_attempt(state: &Saved, queue: &str, item: &str) -> u32 {
	state
		.state
		.current_attempt(queue, item)
		.map(|a| a.attempt)
		.or_else(|| {
			state
				.state
				.queues
				.get(queue)
				.and_then(|q| q.state.items.get(item))
				.map(|r| r.attempts)
		})
		.unwrap_or(1)
}

pub(crate) async fn journal_item_phase(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue: &str,
	item: &str,
	phase: ItemPhase,
	tag: &str,
) -> Result<()> {
	if state.stream.is_none() {
		return Err(Error::Internal("Missing Subnode stream".into()));
	}
	if state
		.state
		.queues
		.get(queue)
		.and_then(|q| q.state.items.get(item))
		.is_some_and(|rec| !rec.status.is_terminal())
	{
		let attempt = item_attempt(state, queue, item);
		let seq = state.state.sequence;
		state
			.change_in(
				store,
				tx,
				JournalChange::ItemPhaseChanged {
					queue: queue.to_owned(),
					item: item.to_owned(),
					attempt,
					phase,
				},
				format!("item-phase:{queue}:{item}:a{attempt}:{tag}:{seq}"),
			)
			.await?;
		sync_queue(state, queue)?;
	}
	Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn journal_item_participant_updated(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue: &str,
	item: &str,
	participant: &str,
	status: ItemParticipantStatus,
	wait_reason: Option<String>,
	tag: &str,
) -> Result<()> {
	if state.stream.is_none() {
		return Err(Error::Internal("Missing Subnode stream".into()));
	}
	if state
		.state
		.queues
		.get(queue)
		.and_then(|q| q.state.items.get(item))
		.is_some_and(|rec| !rec.status.is_terminal())
	{
		let attempt = item_attempt(state, queue, item);
		let seq = state.state.sequence;
		state
			.change_in(
				store,
				tx,
				JournalChange::ItemParticipantUpdated {
					queue: queue.to_owned(),
					item: item.to_owned(),
					attempt,
					participant: participant.to_owned(),
					status,
					wait_reason,
				},
				format!("item-part:{queue}:{item}:a{attempt}:{participant}:{tag}:{seq}"),
			)
			.await?;
		sync_queue(state, queue)?;
	}
	Ok(())
}

fn sync_queue<'a>(saved: &'a mut Saved, name: &str) -> Result<&'a mut WorkQueueRuntime> {
	let current = saved.state.queues.get(name).ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let cached = saved
		.runtime
		.queues
		.get_mut(name)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let mut next_executions = BTreeMap::new();
	for (id, j_exec) in &current.executions {
		let mut exec = j_exec.clone();
		if let Some(cached_exec) = cached.executions.get(id) {
			ItemExecutionProgress::from_execution(cached_exec).apply_to(&mut exec);
		}
		next_executions.insert(id.clone(), exec);
	}
	for (id, cached_exec) in &cached.executions {
		if !next_executions.contains_key(id) {
			next_executions.insert(id.clone(), cached_exec.clone());
		}
	}
	*cached = WorkQueueRuntime {
		state: current.state.clone(),
		waiter: current.waiter.clone(),
		wave_waiters: cached.wave_waiters.clone(),
		executions: next_executions,
		slot: cached.slot.clone(),
		last_evaluated_at: current.last_evaluated_at,
		capacity_waiting: current.capacity_waiting,
		settled_trees: current.settled_trees.clone(),
	};
	Ok(cached)
}

pub(super) fn sync_all_after_stop(state: &mut Saved, reason: &str) {
	if state.state.deferred_stops.is_empty() {
		state.runtime.pending_nodes.clear();
	}
	state.runtime.node_tasks.clone_from(&state.state.node_tasks);
	state.runtime.stopped.clone_from(&state.state.stopped);
	state
		.runtime
		.draining_members
		.retain(|id, _| state.state.draining.contains_key(id));
	let names: Vec<String> = state.runtime.queues.keys().cloned().collect();
	let deferred = !state.state.deferred_stops.is_empty();
	for name in names {
		if let Ok(queue_rt) = sync_queue(state, &name) {
			queue_rt.map_progress(|existing, prog| {
				if existing.phase == ItemPhase::Cancelled {
					clear_cancelled_progress(prog, reason);
				} else if !deferred {
					outbox::clear_progress_on_stop(prog);
				}
			});
			emit_queue_gauges(&queue_rt.state);
		}
	}
	if deferred {
		return;
	}
	for item_id in state
		.runtime
		.queues
		.values()
		.flat_map(|q| q.state.items.keys().cloned())
		.collect::<Vec<_>>()
	{
		state.runtime.work.drop_bound_item(&item_id);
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

/// Derive the internal Participant set declared for `queue` inside `doc`.
pub(super) fn queue_members_in_doc(doc: &Topology, queue: &str) -> Option<BTreeSet<String>> {
	queued_slots(doc)
		.into_iter()
		.find(|slot| slot.queue == queue)
		.map(|slot| slot.members)
}

/// A seat name alone cannot authorize another Agent to collect a result
/// or answer an Ask issued under an earlier revision.
fn check_pinned_recipients(doc: &Topology, queue: &str, exec: &ItemExecution) -> Result<()> {
	let mut recipients = BTreeSet::new();
	if exec.phase == ItemPhase::Completed {
		outbox::collect_pending_recipients(exec, &mut recipients);
		if !exec.acceptance_met(queue)
			&& let Some(required) = exec.requirement(queue)
		{
			recipients.extend(required.recipients.iter().cloned());
		}
	} else if !exec.phase.is_terminal() {
		// An earlier revision may still route a new Ask or Pass to a
		// draining member. Reusing its name would shadow that member.
		if let Some(pinned) = exec.pinned_document()
			&& let Some(slot) = pinned.load_balancing.iter().find(|q| q.queue == queue)
		{
			for thread in &pinned.threads {
				for [from, to] in thread.ask.iter().chain(&thread.pass) {
					if slot.members.contains(from)
						&& !slot.members.contains(to)
						&& doc.participants.iter().any(|p| p.id() == to)
					{
						recipients.insert(to.clone());
					}
				}
			}
		}
		recipients.extend(
			exec.open_requests
				.iter()
				.filter(|r| r.kind == OpenRequestKind::ExternalMember)
				.map(|r| r.target.clone()),
		);
	}
	for seat in recipients {
		let previous = exec
			.pinned_document()
			.and_then(|d| d.participants.iter().find(|p| p.id() == seat));
		let next = doc.participants.iter().find(|p| p.id() == seat);
		let unchanged = previous.zip(next).is_some_and(|(prior, next)| {
			prior.same_identity(next) && prior.model() == next.model()
		});
		if !unchanged {
			return Err(Error::Conflict(format!(
				"Work Queue item {} still needs its original recipient {seat}.",
				exec.item_id
			)));
		}
	}
	Ok(())
}

pub(super) fn check_queue_update<'a>(
	doc: &'a Topology,
	runtime: &teams::Runtime,
) -> Result<BTreeSet<&'a str>> {
	let declared: BTreeSet<&str> = doc
		.load_balancing
		.iter()
		.map(|lb| lb.queue.as_str())
		.collect();

	for (name, existing) in &runtime.queues {
		if existing.state.stopped {
			continue;
		}
		if !declared.contains(name.as_str())
			&& (existing
				.state
				.items
				.values()
				.any(|item| !item.status.is_terminal())
				|| existing.executions.values().any(|exec| {
					!exec.phase.is_terminal()
						|| outbox::item_has_pending_delivery(exec)
						|| (exec.phase == ItemPhase::Completed && !exec.acceptance_met(name))
				})) {
			return Err(Error::Conflict(format!(
				"Work Queue {name:?} has unfinished items and cannot be removed."
			)));
		}
		for exec in existing.executions.values() {
			check_pinned_recipients(doc, name, exec)?;
		}
	}
	Ok(declared)
}

/// Synchronize `runtime.queues` with the declared queues and their derived interfaces.
/// `limits` is the person-owned ceiling per queue (ADR 0193): the Conductor's
/// document never carries it. A changed limit applies from the next dispatch
/// slot without cancelling running items, while in-flight items stay pinned to
/// the Topology revision they started on (ADR 0209).
pub(crate) fn sync_queues(
	doc: &Topology,
	limits: &BTreeMap<String, u32>,
	runtime: &mut teams::Runtime,
) -> Result<()> {
	let slots = queued_slots(doc);
	let declared = check_queue_update(doc, runtime)?;
	runtime
		.queues
		.retain(|name, _| declared.contains(name.as_str()));

	for slot in slots {
		let queue = slot.queue.clone();
		let new_max = limits.get(&queue).copied();
		if let Some(existing) = runtime.queues.get_mut(&queue) {
			// Verify Pending items still have valid entry routes in the new Topology;
			// already-started items continue on their pinned Topology revision.
			// A failure under a Breaker Hold counts as pending, since a resume
			// starts it again on the then current revision.
			let pending: Vec<PendingEntries> = existing
				.state
				.items
				.values()
				.filter(|item| {
					item.status == QueueItemStatus::Pending || existing.state.held(&item.item_id)
				})
				.map(|item| PendingEntries {
					entries: if item.entries.is_empty() {
						[item.entry.clone()].into_iter().collect()
					} else {
						item.entries.clone()
					},
					// Only a member's own `queue_enqueue` or Pass names a Task.
					from_source: item.source_task_id.is_none(),
				})
				.collect();
			if !pending.is_empty() {
				check_queue_replacement(doc, &queue, &pending).map_err(Error::Conflict)?;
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
#[cfg(test)]
fn apply_person_limit(runtime: &mut teams::Runtime, queue: &str, limit: Option<u32>) -> bool {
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
/// outage. An open queue with a declared source and no items has not started.
pub(crate) fn settled(document: &Topology, runtime: &teams::Runtime) -> bool {
	let started = document.load_balancing.iter().all(|lb| {
		lb.source.is_none()
			|| runtime
				.queues
				.get(&lb.queue)
				.is_some_and(|queue| queue.state.stopped || !queue.state.items.is_empty())
	});
	started
		&& runtime.queues.values().all(|queue| {
			queue
				.state
				.items
				.values()
				.all(|item| item.status.is_terminal() && !queue.state.held(&item.item_id))
				&& queue.executions.values().all(|exec| {
					exec.phase.is_terminal()
						&& (exec.phase != ItemPhase::Completed
							|| exec.acceptance_met(&queue.state.queue))
						&& !outbox::item_has_pending_delivery(exec)
				})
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

/// Set of all Participant IDs referenced by any active or draining Work Queue item execution
/// (including pinned Topology participants, open ask targets, cross-queue handoffs, and
/// active wave waiters) so Topology revisions never starve in-flight items.
pub(crate) fn referenced_member_ids(runtime: &teams::Runtime) -> BTreeSet<String> {
	let mut referenced = BTreeSet::new();
	for queue_rt in runtime.queues.values() {
		for item in queue_rt.state.items.values() {
			if item.status.is_terminal() {
				continue;
			}
			if let Some(Some(waiter)) = queue_rt.wave_waiters.get(&item.wave) {
				referenced.insert(waiter.clone());
			}
		}
		if let Some(waiter) = &queue_rt.waiter
			&& queue_rt
				.state
				.items
				.values()
				.any(|item| !item.status.is_terminal())
		{
			referenced.insert(waiter.clone());
		}
		for exec in queue_rt.executions.values() {
			outbox::collect_pending_recipients(exec, &mut referenced);
			if exec.phase.is_terminal() {
				continue;
			}
			if let Some(doc) = exec.pinned_document() {
				for p in &doc.participants {
					referenced.insert(p.id().to_owned());
				}
			}
			referenced.extend(exec.participants.keys().cloned());
			referenced.extend(exec.entries.iter().cloned());
			for req in &exec.open_requests {
				referenced.insert(req.asker.clone());
				referenced.insert(req.target.clone());
			}
			if let Some(cross) = &exec.pending_cross_queue {
				referenced.extend(cross.entries.iter().cloned());
				if let Some(source) = &cross.source_member {
					referenced.insert(source.clone());
				}
			}
		}
	}
	referenced
}

/// Collect every non-terminal Task ID owned by any Work Queue item or Participant child Task.
pub(crate) fn collect_unended_item_tasks(runtime: &teams::Runtime) -> Vec<Uuid> {
	let mut tasks = Vec::new();
	for queue in runtime.queues.values() {
		for item in queue.state.items.values() {
			if let Some(task_id) = item.child_task_id {
				tasks.push(task_id);
			}
		}
		for exec in queue.executions.values() {
			for participant in exec.participants.values() {
				tasks.push(participant.task);
			}
			for req in &exec.open_requests {
				if let Some(child_task_id) = req.child_task_id {
					tasks.push(child_task_id);
				}
			}
		}
	}
	tasks.sort_unstable();
	tasks.dedup();
	tasks
}

/// Locate `(queue_name, item_id, participant_name)` for a Participant child Task inside an Item.
pub(crate) fn participant_location(
	runtime: &teams::Runtime,
	task_id: Uuid,
) -> Option<(String, String, String)> {
	for (queue_name, queue_rt) in &runtime.queues {
		for (item_id, exec) in &queue_rt.executions {
			if let Some(participant) = exec.participants.values().find(|p| p.task == task_id) {
				return Some((
					queue_name.clone(),
					item_id.clone(),
					participant.name.clone(),
				));
			}
		}
	}
	None
}

/// Locate `(queue_name, item_id)` when `task_id` is the Item Task (`child_task_id`) itself.
pub(crate) fn item_task_location(
	runtime: &teams::Runtime,
	task_id: Uuid,
) -> Option<(String, String)> {
	runtime.queues.iter().find_map(|(q_name, q)| {
		q.state
			.items
			.iter()
			.find(|(_, rec)| rec.child_task_id == Some(task_id) && !rec.status.is_terminal())
			.map(|(item_id, _)| (q_name.clone(), item_id.clone()))
	})
}

/// What an Item Task was dispatched for.
pub(crate) struct ItemOfTask {
	/// The Thread the team's journal is on, which names the item on record. The
	/// Item Task itself is in a Thread nested in it.
	pub(crate) team: Uuid,
	pub(crate) queue: String,
	pub(crate) item: String,
}

/// The Card whose team works on `task`. A Work Queue item's Task lives in a
/// Thread nested in the Card, and a Task handed to another Node keeps the Card
/// it came from. A Task of neither kind stands for its own Thread.
pub(crate) async fn card_of_task_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	task: Uuid,
) -> Result<Option<Uuid>> {
	crate::database::native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::coalesce(vec![
				Expr::col(("tasks", "node_handoff_card_id")).into(),
				Expr::col(("threads", "card_thread_id")).into(),
				Expr::col(("tasks", "thread_id")).into(),
			]))
			.from("tasks")
			.inner_join(
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// The queue and item an Item Task was dispatched for, read from its Card's
/// journal. It stays known after the item settled or moved to another Task.
pub(crate) async fn item_of_task_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	task: Uuid,
) -> Result<Option<ItemOfTask>> {
	let Some(card) = card_of_task_in(&mut *tx, task).await? else {
		return Ok(None);
	};
	Ok(super::journal::read(tx, card).await?.and_then(|saved| {
		saved
			.state
			.item_of_task(task)
			.map(|(queue, item)| ItemOfTask {
				team: card,
				queue: queue.to_owned(),
				item: item.to_owned(),
			})
	}))
}

/// What the Fold recorded in `completion` held back, if anything.
pub(crate) fn fold_conflict(completion: &Completion) -> Option<String> {
	completion
		.fold
		.as_ref()
		.and_then(FoldResult::withheld)
		.map(str::to_owned)
}

/// Find the Participant ID owning a running Work Queue child Task, if any.
pub(crate) fn participant_for_task(runtime: &teams::Runtime, task_id: Uuid) -> Option<String> {
	if let Some((_, _, participant)) = participant_location(runtime, task_id) {
		return Some(participant);
	}
	runtime.queues.values().find_map(|q| {
		q.state
			.items
			.values()
			.find(|item| item.child_task_id == Some(task_id))
			.map(|item| item.entry.clone())
	})
}

/// Return the pinned Topology snapshot for `task_id` if it belongs to a dispatched item,
/// otherwise falling back to `saved.document`.
pub(crate) fn pinned_document_for_task(saved: &Saved, task_id: Uuid) -> &Topology {
	for queue_rt in saved.runtime.queues.values() {
		for (item_id, exec) in &queue_rt.executions {
			if exec.participants.values().any(|p| p.task == task_id)
				|| queue_rt
					.state
					.items
					.get(item_id)
					.is_some_and(|rec| rec.child_task_id == Some(task_id))
			{
				return exec.pinned_document().unwrap_or(&saved.document);
			}
		}
	}
	&saved.document
}

/// Whether `who` (typically an outside persistent Participant) holds any active open `ask`
/// request from any running Work Queue Item.
pub(crate) fn holds_external_item_request(runtime: &teams::Runtime, who: &str) -> bool {
	runtime
		.queues
		.values()
		.flat_map(|queue| queue.executions.values())
		.any(|item| item.awaits_external_reply_from(who))
}

fn group_pass_notices_by_queue(
	state: &Saved,
	notices: &[Notice],
) -> BTreeMap<String, (BTreeSet<String>, Vec<NoticeText>)> {
	let mut by_queue: BTreeMap<String, (BTreeSet<String>, Vec<NoticeText>)> = BTreeMap::new();
	for notice in notices {
		let Some(holder) = notice.recipient.as_deref() else {
			continue;
		};
		let Some((queue_name, _)) = state
			.runtime
			.queues
			.iter()
			.find(|(_, q)| q.slot.members.contains(holder))
		else {
			continue;
		};
		let entry = by_queue.entry(queue_name.clone()).or_default();
		entry.0.insert(holder.to_owned());
		entry.1.extend(notice.messages.iter().cloned());
	}
	by_queue
}

/// Group upstream `pass` notices targeting Work Queues into one item per destination queue
/// so multi-entry passes start a single isolated Item Execution rather than splitting per entry.
#[allow(clippy::too_many_arguments)]
pub(super) async fn enqueue_pass_notices(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	notices: &[Notice],
	source: Uuid,
	initial_work: Option<&aidash_domain::topology::team::Work>,
	source_link: Option<ItemSourceLink>,
	files: &[Uuid],
) -> Result<Vec<String>> {
	let by_queue = group_pass_notices_by_queue(state, notices);
	if by_queue.is_empty() {
		return Ok(Vec::new());
	}

	let mut touched_queues = Vec::with_capacity(by_queue.len());
	for (queue_name, (entries, messages)) in by_queue {
		let item_id = format!("pass-{}", Uuid::new_v4());
		let spec = QueueItemSpec {
			item_id: item_id.clone(),
			instruction: render_texts(&messages),
			inputs: vec![],
			evidence_requirements: vec![],
			completion_criteria: None,
		};
		let mut carried_files = BTreeMap::new();
		if let Some(link) = &source_link
			&& let (Some(from_queue), Some(from_item)) = (&link.from_queue, &link.from_item_id)
			&& let Some(extracted) = state.runtime.queues.get_mut(from_queue).and_then(|q| {
				q.update_progress(from_item, |prog| {
					let mut out = BTreeMap::new();
					for recipient in &entries {
						if let Some(files) = prog.files.remove(recipient) {
							out.insert(recipient.clone(), files);
						}
					}
					out
				})
			}) {
			carried_files = extracted;
		}
		let carried: Vec<Uuid> = carried_files
			.values()
			.flatten()
			.map(
				|exchange: &aidash_domain::topology::work_queue::execution::Exchange| {
					exchange.source
				},
			)
			.collect();
		let handed = Handed {
			task: source,
			files,
			messages: &carried,
		};
		// A reply to a corrective Back Pass resumes its original Goal. It
		// must not create a second successful result or restart the round limit.
		if let Some(link) = &source_link
			&& !link.is_back
			&& let (Some(from), Some(id)) = (&link.from_queue, &link.from_item_id)
			&& let Some(origin) = state
				.runtime
				.queues
				.get(from)
				.and_then(|q| q.executions.get(id))
				.and_then(|e| e.source_link.clone())
			&& origin.is_back
			&& origin.from_queue.as_ref() == Some(&queue_name)
			&& let Some(original_id) = origin.from_item_id
		{
			if initial_work.is_none() {
				state
					.runtime
					.work
					.bind_queue_entries(&entries, &item_id)
					.map_err(|e| {
						Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
					})?;
			}
			let rounds = state.runtime.work.bound_rounds(&item_id);
			state.runtime.work.drop_bound_item(&item_id);
			let q = state.runtime.queues.get_mut(&queue_name).ok_or_else(|| {
				Error::Internal("the Queue journal lacks a Work Queue it routed to".into())
			})?;
			let rec = q.state.items.get(&original_id).ok_or_else(|| {
				Error::Internal("the Queue journal lacks an item execution".into())
			})?;
			if rec.status.is_terminal() {
				continue;
			}
			let exec = q.executions.get(&original_id).ok_or_else(|| {
				Error::Internal("the Queue journal lacks an item execution".into())
			})?;
			if !rec.awaiting_correction || exec.phase != ItemPhase::WaitingForCorrection {
				return Err(Error::Conflict(
					"The item is no longer waiting for this correction.".into(),
				));
			}
			let mut corrected = aidash_domain::topology::team::Work::default();
			let notices = corrected
				.start_item_with_rounds(
					exec.pinned_document().unwrap_or(&state.document),
					&entries,
					&spec.instruction,
					rounds,
				)
				.map_err(|e| {
					Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
				})?;
			q.update_progress(&original_id, |prog| {
				prog.work = corrected;
				// The item runs again from its entries. Its new output replaces the
				// forward drafts staged before the Back Pass.
				prog.held_outside = Default::default();
				prog.files.extend(carried_files);
				prog.pending_notices
					.extend(notices.into_iter().map(|n| PendingItemNotice {
						recipient: n.recipient,
						messages: n.messages,
						pieces: n.pieces,
					}));
				push_progress_event(
					prog,
					"correction_received",
					Some(id.clone()),
					None,
					None,
					None,
					None,
					None,
				);
			});
			record_pass_lineage(tx, state, &queue_name, &original_id, &handed, false).await?;
			touched_queues.push(queue_name);
			continue;
		}
		for recipient in &entries {
			deliveries::bind_queue(&mut state.runtime, recipient, &queue_name, &item_id);
		}
		let op_name = if source_link.as_ref().is_some_and(|l| l.is_back) {
			"back_pass"
		} else {
			"pass"
		};
		let sender = source_link.as_ref().and_then(|l| l.member.clone());
		let entry_list = entries.clone();
		// Outside settlement can produce new shared work in this transaction.
		// Record it before the Journal binds all holders to the same item.
		if initial_work.is_none() {
			state.append_item_progress(&mut **tx).await?;
		}
		state
			.change_in(
				store,
				tx,
				JournalChange::QueuePassAdmitted {
					queue: queue_name.clone(),
					entries,
					item: spec,
					source,
					initial_work: initial_work.cloned().map(Box::new),
				},
				format!("queue-pass:{queue_name}:{item_id}:{}", state.state.sequence),
			)
			.await?;
		let queue_rt = sync_queue(state, &queue_name)?;
		let wave = queue_rt.state.items[&item_id].wave.clone();
		queue_rt.wave_waiters.insert(wave, None);
		queue_rt
			.update_progress(&item_id, |prog| {
				prog.source_link = source_link.clone();
				prog.files = carried_files;
				for target in &entry_list {
					push_progress_event(
						prog,
						op_name,
						sender.clone(),
						Some(target.clone()),
						None,
						None,
						None,
						None,
					);
				}
			})
			.ok_or_else(|| Error::Internal("Missing admitted pass execution".into()))?;
		emit_queue_gauges(&queue_rt.state);
		// A pass inside one queue may be the work that reads the pilot sample. A
		// pass to another queue meets that queue's own gate, which always keeps
		// one of its items moving.
		if let Some(link) = &source_link
			&& link.from_queue.as_deref() == Some(queue_name.as_str())
			&& let Some(from_item) = &link.from_item_id
			&& queue_rt.state.is_pilot_item(from_item)
		{
			let input = PilotGateInput::DesignateVerifier {
				item_id: item_id.clone(),
			};
			match pilot::decide(state, &queue_name, &input, Utc::now())? {
				Ok(events) => {
					let key = format!("pilot-verifier:{queue_name}:{from_item}:{item_id}");
					pilot::record_in(store, tx, state, &queue_name, events, key).await?;
				}
				// The sample already has its verifier, or this item cannot be
				// one: it waits like any other item.
				Err(GateRefusal::VerifierRefused | GateRefusal::Closed) => {}
				Err(refusal) => return Err(Error::Conflict(refusal.to_string())),
			}
		}
		let is_back = source_link.as_ref().is_some_and(|link| link.is_back);
		record_pass_lineage(tx, state, &queue_name, &item_id, &handed, is_back).await?;
		touched_queues.push(queue_name);
	}
	Ok(touched_queues)
}

/// What one Pass carries.
struct Handed<'a> {
	task: Uuid,
	/// Thread Attachments the Pass names.
	files: &'a [Uuid],
	/// Messages whose files travel with the Pass.
	messages: &'a [Uuid],
}

/// Pin what a Pass handed to `item`, whichever way it was made.
async fn record_pass_lineage(
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	queue: &str,
	item: &str,
	handed: &Handed<'_>,
	is_back: bool,
) -> Result<()> {
	use crate::apps::workspaces::repositories::lineage;
	let Some(stream) = &state.stream else {
		return Ok(());
	};
	let Some(root) =
		lineage::owning_root_task_id_of_thread_in(&mut **tx, &stream.tenant, stream.subnode)
			.await?
	else {
		return Ok(());
	};
	lineage::record_work_queue_pass_in(
		&mut **tx,
		&stream.tenant,
		root,
		&lineage::QueuePass {
			thread: stream.subnode,
			queue,
			item,
			source_task: handed.task,
			attachments: handed.files,
			messages: handed.messages,
			is_back,
		},
	)
	.await
}

fn is_permanent_binding_unavailability(error: &Error) -> bool {
	matches!(
		error,
		Error::NotFound(_)
			| Error::ForbiddenBecause(_)
			| Error::AuthorityRefused(_)
			| Error::Refused(_)
			| Error::ToolRefused(_)
			| Error::TaskModel(_)
			| Error::MediaRouteUnavailable { .. }
			| Error::Invalid(_)
			| Error::Unprocessable(_)
	)
}

async fn image_reader_gap(
	access: &mut Access,
	f: &Federation,
	reader: &str,
	binding: Option<&aidash_domain::topology::journal::ParticipantBinding>,
) -> Result<Option<String>> {
	let unavailable = || {
		format!(
			"Participant {reader} requires original page images. Apply a revision with an image-capable model and a current image/png route."
		)
	};
	let Some(binding) = binding else {
		return Ok(Some(unavailable()));
	};
	if let Err(error) =
		crate::authorization::catalog::resolve(access, &binding.agent, "agent", "agent.execute")
			.await
	{
		if is_permanent_binding_unavailability(&error) {
			return Ok(Some(unavailable()));
		}
		return Err(error);
	}
	if let Some(selection) = &binding.model
		&& let Err(error) = crate::authorization::catalog::resolve(
			access,
			&selection.model,
			"model",
			"registry.read",
		)
		.await
	{
		if is_permanent_binding_unavailability(&error) {
			return Ok(Some(unavailable()));
		}
		return Err(error);
	}
	let agent = match crate::apps::registry::models::Definition::read_in_unlocked(
		&mut **access.tx,
		&binding.agent.id,
		&binding.agent.version,
	)
	.await
	{
		Ok(Some(agent)) => agent,
		Ok(None) => return Ok(Some(unavailable())),
		Err(error) if is_permanent_binding_unavailability(&error) => {
			return Ok(Some(unavailable()));
		}
		Err(error) => return Err(error),
	};
	let snapshot = match super::bindings::snapshot_mode(
		&mut access.tx,
		&access.node_id,
		&agent,
		false,
		false,
		f.store.provider_credentials.is_some(),
		binding.model.as_ref(),
	)
	.await
	{
		Ok(snapshot) => snapshot,
		Err(error) if is_permanent_binding_unavailability(&error) => {
			return Ok(Some(unavailable()));
		}
		Err(error) => return Err(error),
	};
	if !snapshot.model_reads_page_images() {
		return Ok(Some(unavailable()));
	}
	Ok(None)
}

async fn require_image_reader(
	access: &mut Access,
	f: &Federation,
	reader: &str,
	binding: Option<&aidash_domain::topology::journal::ParticipantBinding>,
) -> Result<()> {
	if let Some(words) = image_reader_gap(access, f, reader, binding).await? {
		return Err(Error::ToolRefused(
			QueueRefusal::NotAccepted { words }.refused(),
		));
	}
	Ok(())
}

async fn image_items_gap(
	access: &mut Access,
	f: &Federation,
	state: &Saved,
	queue: &aidash_domain::topology::LoadBalancing,
	specs: &[QueueItemSpec],
) -> Result<Option<String>> {
	if specs.is_empty() || state.state.evidence_cutover.is_some() {
		return Ok(None);
	}
	let readers: BTreeSet<_> = queue
		.evidence_requirements
		.iter()
		.chain(specs.iter().flat_map(|spec| &spec.evidence_requirements))
		.flat_map(|requirement| requirement.page_image_readers())
		.collect();
	for reader in readers {
		let binding = state
			.state
			.topology
			.as_ref()
			.and_then(|topology| topology.bindings.get(reader));
		if let Some(words) = image_reader_gap(access, f, reader, binding).await? {
			return Ok(Some(words));
		}
	}
	Ok(None)
}

async fn validate_image_items(
	access: &mut Access,
	f: &Federation,
	state: &Saved,
	queue: &aidash_domain::topology::LoadBalancing,
	specs: &[QueueItemSpec],
) -> Result<()> {
	if let Some(words) = image_items_gap(access, f, state, queue, specs).await? {
		return Err(Error::ToolRefused(
			QueueRefusal::NotAccepted { words }.refused(),
		));
	}
	Ok(())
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
	submitted: Option<Vec<QueueItemSpec>>,
	key: &str,
) -> Result<Value> {
	if participant_for_task(&state.runtime, run.task_id).is_some() {
		return Err(Error::ToolRefused(QueueRefusal::EnqueueFromItem.refused()));
	}
	let queue_name = input["queue"]
		.as_str()
		.filter(|s| !s.trim().is_empty())
		.ok_or_else(|| Error::ToolRefused(CallRefusal::WorkQueueNameMissing.refused()))?;
	if let Some(final_val) = input.get("final").filter(|v| !v.is_null())
		&& !final_val.is_boolean()
	{
		return Err(Error::ToolRefused(CallRefusal::FinalNotBoolean.refused()));
	}
	let is_final = input.get("final").and_then(Value::as_bool).unwrap_or(false);
	if !can_enqueue(&state.document, caller, queue_name) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	if is_final && !state.runtime.work.held_by(caller) {
		return Err(Error::ToolRefused(QueueRefusal::FinalWithoutWork.refused()));
	}
	let wave = input.get("wave").and_then(Value::as_str).map(str::to_owned);
	let specs = parse_enqueue_specs(input, submitted)?;
	let queue = state
		.document
		.load_balancing
		.iter()
		.find(|lb| lb.queue == queue_name)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	for spec in &specs {
		queue
			.validate_item_evidence(&state.document, spec, ValidationMode::Admission)
			.map_err(Error::Invalid)?;
	}
	validate_image_items(access, f, state, queue, &specs).await?;
	let entries = enqueue_entries(&state.document, caller, queue_name);
	if entries.is_empty() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}

	// Validate the proposed handoff without copying every other item's history.
	let mut preview = state.runtime.work.clone();
	let release_notices = if is_final {
		if preview
			.held_requests(caller)
			.iter()
			.any(|piece| piece.asker.is_some())
		{
			return Err(Error::ToolRefused(QueueRefusal::FinalWithOpenAsk.refused()));
		}
		preview.release(&state.document, caller).map_err(|e| {
			Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
		})?
	} else {
		Vec::new()
	};
	let preview_ids: Vec<String> = specs.iter().map(|s| s.item_id.clone()).collect();
	if let Err(cycle) =
		deadlock::check_proposed_enqueue(state, &preview, caller, queue_name, &preview_ids)
	{
		let reason = format!("Enqueuing into {queue_name:?} would create a circular wait: {cycle}");
		let refusal = ReceiptRefusal::Coordination(coordination::Refusal::EnqueueCircularWait {
			words: reason.clone(),
		});
		return Ok(json!({
			"status": "refused",
			"code": "circular_wait",
			"reason": reason,
			"refusal": refusal,
		}));
	}

	if state.stream.is_none() {
		return Err(Error::Internal("Missing Subnode stream".into()));
	}
	if state.state.evidence_cutover.is_none() {
		let subnode = state
			.stream
			.as_ref()
			.map(|s| s.subnode)
			.unwrap_or(card_thread_id);
		state
			.change_in(
				&f.store,
				&mut **access.tx,
				JournalChange::EvidenceGatesRetired,
				format!("evidence-gates-retired:{subnode}"),
			)
			.await?;
		let names: Vec<String> = state.runtime.queues.keys().cloned().collect();
		for name in names {
			sync_queue(state, &name)?;
		}
	}
	let predecessors: BTreeMap<String, String> = input
		.get("predecessors")
		.and_then(Value::as_object)
		.map(|obj| {
			obj.iter()
				.filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
				.collect()
		})
		.unwrap_or_default();
	let change = if !predecessors.is_empty() {
		JournalChange::Reenqueued {
			queue: queue_name.into(),
			waiter: Some(caller.into()),
			wave,
			items: specs.clone(),
			predecessors,
		}
	} else {
		JournalChange::Enqueued {
			queue: queue_name.into(),
			waiter: Some(caller.into()),
			wave,
			items: specs.clone(),
		}
	};
	let (event, _) = state
		.append(
			&mut **access.tx,
			change,
			format!("{key}:enqueue"),
			Some(run.task_id),
			Utc::now(),
		)
		.await?;
	if let JournalChange::Refused(reason) = event.change {
		return Ok(teams::send_refusal(&reason));
	}
	let queue_rt = sync_queue(state, queue_name)?;
	let added: Vec<_> = specs.into_iter().map(|s| s.item_id).collect();
	let wave_id = queue_rt
		.state
		.current_wave
		.clone()
		.ok_or_else(|| Error::Internal("a Work Queue has no current wave".into()))?;
	queue_rt
		.wave_waiters
		.insert(wave_id.clone(), Some(caller.to_owned()));

	for item_id in &added {
		queue_rt.ensure_execution_with_progress(
			item_id,
			|| ItemExecution::new(item_id.clone(), entries.clone()),
			|prog| {
				prog.submitter_task = Some(run.task_id);
				prog.entries = entries.clone();
				for target in &entries {
					push_progress_event(
						prog,
						"enqueue",
						Some(caller.to_owned()),
						Some(target.clone()),
						None,
						None,
						None,
						None,
					);
				}
			},
		);
	}
	metrics::counter!(
		"aidash_work_queue_items_total",
		"queue" => queue_name.to_owned(),
		"status" => "enqueued"
	)
	.increment(added.len() as u64);
	emit_queue_gauges(&queue_rt.state);
	let (wave_id, added) = (wave_id, added);

	// A new wave moves the feeder's held work, so its turn-end reminders
	// start again (ADR 0216). A receipt replay never reaches this point.
	preview.enqueued(caller);
	state.runtime.work = preview;
	for (index, notice) in release_notices.into_iter().enumerate() {
		teams::deliver_queue_notice(
			&f.store,
			access.tx.native_mut(),
			state,
			notice,
			format!(
				"{}enqueue-release:{}:{index}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX,
				key
			),
			None,
		)
		.await?;
	}
	let mut dispatched = dispatch_queue_batch(access, f, state, run, queue_name, key).await?;
	retain_wave_tasks(state, queue_name, &wave_id, &mut dispatched);

	f.store
		.event(
			&mut access.tx,
			Some(card_thread_id),
			"work_queue.enqueued",
			json!({
				"queue": queue_name,
				"wave": wave_id,
				"caller": caller,
				"final": is_final,
				"items": added.len(),
				"dispatched": dispatched.len(),
			}),
		)
		.await?;

	let mut response = json!({
		"queue": queue_name,
		"wave": wave_id,
		"final": is_final,
		"enqueued": added.len(),
		"dispatched": dispatched.len(),
		"child_tasks": dispatched,
	});
	ToolOutcome::TeamAction(TeamActionOutcome::Enqueued {
		final_wave: is_final,
	})
	.write_receipt(&mut response);
	Ok(response)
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
	let mut dispatched_tasks = Vec::new();
	let targets: Vec<(String, QueueSource, BTreeSet<String>)> = state
		.document
		.load_balancing
		.iter()
		.filter_map(|lb| {
			let source = lb.source.clone()?;
			let entries = source_entries(&state.document, &lb.queue);
			if entries.is_empty() {
				return None;
			}
			Some((lb.queue.clone(), source, entries))
		})
		.collect();

	for (queue_name, source, entries) in targets {
		let mut specs = resolve_source(access, f, task.thread_id, &source).await?;
		let queue = state
			.document
			.load_balancing
			.iter()
			.find(|lb| lb.queue == queue_name)
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		for spec in &mut specs {
			queue
				.validate_item_evidence(&state.document, spec, ValidationMode::Admission)
				.map_err(Error::Invalid)?;
			spec.instruction = format!("{}\n\nContext: {}", spec.instruction, handoff_instruction);
		}
		validate_image_items(access, f, state, queue, &specs).await?;
		if state.stream.is_none() {
			return Err(Error::Internal("Missing Subnode stream".into()));
		}
		state
			.change(
				&mut **access.tx,
				JournalChange::Enqueued {
					queue: queue_name.clone(),
					waiter: None,
					wave: None,
					items: specs.clone(),
				},
				format!("{key}:source:{queue_name}"),
			)
			.await?;
		let queue_rt = sync_queue(state, &queue_name)?;
		let wave_id = queue_rt
			.state
			.current_wave
			.clone()
			.ok_or_else(|| Error::Internal("a Work Queue has no current wave".into()))?;
		let added: Vec<_> = specs.into_iter().map(|s| s.item_id).collect();
		queue_rt.wave_waiters.insert(wave_id.clone(), None);

		for item_id in &added {
			queue_rt.ensure_execution_with_progress(
				item_id,
				|| ItemExecution::new(item_id.clone(), entries.clone()),
				|prog| {
					prog.entries = entries.clone();
					for target in &entries {
						push_progress_event(
							prog,
							"enqueue",
							Some("conductor".to_owned()),
							Some(target.clone()),
							None,
							None,
							None,
							None,
						);
					}
				},
			);
		}
		metrics::counter!(
			"aidash_work_queue_items_total",
			"queue" => queue_name.clone(),
			"status" => "enqueued"
		)
		.increment(added.len() as u64);
		emit_queue_gauges(&queue_rt.state);
		let mut batch = dispatch_queue_batch(access, f, state, run, &queue_name, key).await?;
		retain_wave_tasks(state, &queue_name, &wave_id, &mut batch);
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

// Selection spans waves. Both the event and the durable operation receipt
// report only tasks admitted with this particular wave, even on a later replay.
fn retain_wave_tasks(state: &Saved, queue: &str, wave: &str, tasks: &mut Vec<Uuid>) {
	tasks.retain(|task| {
		state.state.queues[queue]
			.state
			.items
			.values()
			.any(|row| row.child_task_id == Some(*task) && row.wave == wave)
	});
}

pub(super) fn dispatch_queue_batch<'a>(
	access: &'a mut Access,
	f: &'a Federation,
	state: &'a mut Saved,
	creator_run: &'a Run,
	queue_name: &'a str,
	key: &'a str,
) -> futures_util::future::BoxFuture<'a, Result<Vec<Uuid>>> {
	Box::pin(native::borrowed(dispatch_queue_batch_inner(
		access,
		f,
		state,
		creator_run,
		queue_name,
		key,
	)))
}

async fn dispatch_queue_batch_inner(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	creator_run: &Run,
	queue_name: &str,
	key: &str,
) -> Result<Vec<Uuid>> {
	let started =
		dispatch_queue_batch_at(access, f, state, creator_run, queue_name, key, Utc::now()).await?;
	if !started.is_empty() || admission::already_started(access).await? {
		PendingStarts::remember(access, f, state, queue_name)?;
	}
	Ok(started)
}

async fn dispatch_queue_batch_at(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	creator_run: &Run,
	queue_name: &str,
	key: &str,
	now: DateTime<Utc>,
) -> Result<Vec<Uuid>> {
	let subnode_id = state
		.subnode
		.ok_or_else(|| Error::Internal("a Queue has no Subnode".into()))?;
	let Some(stream_subnode) = state.stream.as_ref().map(|stream| stream.subnode) else {
		return Err(Error::Internal("Missing Subnode stream".into()));
	};
	state.persist_in(&mut **access.tx, stream_subnode).await?;
	taint::refresh_holds(access, f, state, queue_name).await?;
	let gate = pilot::GateAt {
		root_thread_id: stream_subnode,
		queue_name: queue_name.to_owned(),
		now,
	};
	let consumer = pilot::reader::ConsumerRunReader::new(f);
	pilot::recheck_proof_in(access, f, state, &gate, &consumer).await?;
	// Ask the Budgets only when an item could start: the gate reads every
	// covering Budget.
	let wants_items = state
		.runtime
		.queues
		.get(queue_name)
		.is_some_and(|q| admission::has_work_at(q, now));
	if !wants_items
		|| state.runtime.stopped.is_some()
		|| state.state.stopped.is_some()
		|| state.state.orphaned_by.is_some()
		|| state.state.finished()
		|| admission::already_started(access).await?
	{
		return Ok(Vec::new());
	}
	if !admission::can_start(
		access,
		&state.runtime.queues[queue_name],
		creator_run.id,
		now,
	)
	.await?
	{
		return Ok(Vec::new());
	}
	let subnode = lock_for_queue(&mut **access.tx, &access.identity.tenant, subnode_id).await?;
	if subnode.state != aidash_domain::subnodes::State::Active {
		return Err(Error::Conflict("The Work Queue team has ended.".into()));
	}
	let balancing = state
		.document
		.load_balancing
		.iter()
		.find(|lb| lb.queue == queue_name)
		.ok_or_else(|| Error::Internal("a Work Queue has no load balancing".into()))?
		.clone();
	cancel_items_failing_evidence(access, f, state, queue_name, &balancing, now).await?;
	let queue_rt = &state.runtime.queues[queue_name];
	let mut proposed = queue_rt.runnable_snapshot();
	let admission = DispatchAdmission {
		budget_refused: false,
		capacity_waiting: queue_rt.capacity_waiting,
		now,
	};
	let readmit_id = proposed.next_readmittable_item(admission);
	let dispatch_id = proposed.next_dispatch_item(admission);
	let item_id = match (readmit_id, dispatch_id) {
		(Some(r), Some(d)) => Some(if r < d { r } else { d }),
		(Some(r), None) => Some(r),
		(None, d) => d,
	};
	let Some(item_id) = item_id else {
		return Ok(Vec::new());
	};
	// Reserve before creating Tasks or delivering to any recipient. All plan
	// entries and queues, including a readmission, share this transaction.
	admission::reserve_start(access).await?;
	let rec = &proposed.items[&item_id];
	let is_slot_parked = rec.slot_parked;
	let is_resume_authorized = rec.resume_authorized;
	let entries = if rec.entries.is_empty() {
		[rec.entry.clone()].into_iter().collect()
	} else {
		rec.entries.clone()
	};
	let spec = &rec.spec;
	let criteria = balancing.effective_criteria(spec);
	let output_dir = FoldScope::item_output_folder(subnode.thread_id, queue_name, &item_id);
	let attempts = rec.attempts;
	let retry_of = rec.retry_of;
	let capacity_returns = rec.capacity_returns;
	let source_task = rec.source_task_id;
	let existing_item_task = rec.child_task_id;
	// A legacy stream may still point at a Task that ended before the host
	// started recording ItemTaskEnded. Never readmit that Task.
	if let Some(id) = existing_item_task
		&& state
			.state
			.current_attempt(queue_name, &item_id)
			.is_some_and(|a| !a.item_task_ended)
	{
		let task = goals::task(&mut **access.tx, id, false).await?;
		record_item_task_end(
			&f.store,
			access.tx.native_mut(),
			state,
			queue_name,
			&item_id,
			&task,
		)
		.await?;
	}
	let (resumed_task, journal_attempts, was_recovery) = {
		let attempt_alive = state
			.state
			.current_attempt(queue_name, &item_id)
			.is_some_and(|a| !a.item_task_ended);
		let resumed_task = existing_item_task.filter(|_| attempt_alive);
		let journal_attempts = state
			.state
			.queues
			.get(queue_name)
			.and_then(|q| q.state.items.get(&item_id))
			.map_or(attempts, |rec| rec.attempts);
		let exec = state
			.runtime
			.queues
			.get(queue_name)
			.and_then(|q| q.executions.get(&item_id));
		let was_recovery = exec.is_some_and(|e| e.phase == ItemPhase::WaitingForRecovery);
		(resumed_task, journal_attempts, was_recovery)
	};

	let started = if let Some(existing_task) = resumed_task {
		if is_slot_parked && !is_resume_authorized {
			return Err(Error::Conflict(
				"Parked item requires Resume authorization before re-admission.".into(),
			));
		}
		let seq = state.state.sequence;
		let key =
			format!("readmit:{queue_name}:{item_id}:a{journal_attempts}:{existing_task}:{seq}");
		let (ev, _) = state
			.append_in(
				&f.store,
				&mut **access.tx,
				JournalChange::Readmitted {
					queue: queue_name.into(),
					item: item_id.clone(),
					attempt: journal_attempts,
					task: existing_task,
				},
				key,
				None,
				now,
			)
			.await?;
		if let JournalChange::Refused(reason) = ev.change {
			return Err(Error::Conflict(format!("Readmission refused: {reason}")));
		}
		emit_queue_gauges(&sync_queue(state, queue_name)?.state);
		if !item_eligible_for_activation(state, queue_name, &item_id) {
			return Err(Error::Conflict(
				"Work Queue item is not eligible for worker Activation.".into(),
			));
		}
		// A recovery can need a replacement Participant. Rebind it with
		// the original Item Task and attempt before committing the slot.
		if was_recovery {
			let retry: Vec<_> = state.runtime.queues[queue_name].executions[&item_id]
				.participants
				.iter()
				.filter(|(_, p)| p.status == ItemParticipantStatus::RetryPending)
				.map(|(name, _)| name.clone())
				.collect();
			for name in retry {
				retry_participant_in_item(
					access,
					f,
					state,
					creator_run,
					queue_name,
					&item_id,
					&name,
				)
				.await?;
			}
		}
		deliver_pending_item_work(access, f, state, creator_run, queue_name, &item_id).await?;
		existing_task
	} else if is_slot_parked {
		return Err(Error::Conflict(
			"Parked item cannot spawn a new Task without Work Queue re-admission.".into(),
		));
	} else {
		validate_image_items(access, f, state, &balancing, std::slice::from_ref(spec)).await?;
		// The Journal pins this same document when it records the dispatch.
		let pinned_doc = state.document.without_sources();
		let doc_json = serde_json::to_string(&pinned_doc)?;
		let primary_entry = entries.iter().next().cloned().unwrap_or_default();
		let item_instruction = item_task_instruction(
			queue_name,
			&primary_entry,
			&item_id,
			&output_dir,
			spec,
			criteria,
			&doc_json,
		);
		let item_task_id = {
			let mut management = Management {
				access,
				federation: f,
				creator_authority: Allowance::default(),
				candidate_authority: Some(Allowance::default()),
				message_limit: 0,
			};
			let item_key = item_task_key(
				key,
				queue_name,
				&item_id,
				attempts,
				capacity_returns,
				retry_of,
			);
			let title = format!("{queue_name}/{item_id}");
			management
				.create_item_task(
					&subnode,
					&creator_run.metadata(),
					&item_key,
					&title,
					&item_instruction,
					None,
					(!criteria.trim().is_empty()).then(|| criteria.to_owned()),
					source_task,
				)
				.await?
		};
		let bound_rounds = state.runtime.work.bound_rounds(&item_id);
		// ADR 0274 / ADR 0260: post-cutover dispatches never enforce retired
		// evidence_requirements or enter new Independent Reading isolation.
		let evidence_requirements = if state.state.evidence_cutover.is_some() {
			Vec::new()
		} else {
			balancing.effective_evidence(spec).map_err(|words| {
				Error::ToolRefused(QueueRefusal::NotAccepted { words }.refused())
			})?
		};

		// Reopening a failed item moves its Task from child_task_id to retry_of.
		// Clear the old work before seeding the new attempt, or a single Pass
		// will forward the result once for each attempt's piece.
		let replacing_attempt = existing_item_task.is_some() || retry_of.is_some();
		if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
			let corrected = queue_rt.state.items[&item_id].awaiting_correction;
			if replacing_attempt {
				queue_rt.update_progress(&item_id, |prog| {
					reset_attempt_progress(prog, corrected);
				});
			}
			let existing_initial_work = queue_rt
				.executions
				.get(&item_id)
				.and_then(|e| e.initial_work.clone());
			let mut work = queue_rt
				.executions
				.get(&item_id)
				.map(|e| e.work.clone())
				.unwrap_or_default();
			let notices = if corrected {
				Vec::new()
			} else if let Some(carried) = existing_initial_work {
				let mut woke = work.absorb(&pinned_doc, carried);
				if woke.is_empty() && !work.held_by(&primary_entry) {
					work.start_item(&pinned_doc, &entries, &item_instruction)
						.map_err(|e| {
							Error::ToolRefused(
								QueueRefusal::NotAccepted { words: e.into() }.refused(),
							)
						})?
				} else {
					for notice in &mut woke {
						notice.messages.splice(
							0..0,
							[
								QueueNotice::ItemStarted {
									queue: queue_name.to_string(),
									item: item_id.to_string(),
									output_folder: output_dir.to_string(),
								}
								.into(),
								NoticeText::unrecorded(criteria.to_string()),
							],
						);
					}
					woke
				}
			} else {
				work.start_item_with_rounds(&pinned_doc, &entries, &item_instruction, bound_rounds)
					.map_err(|e| {
						Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
					})?
			};
			queue_rt.ensure_execution_with_progress(
				&item_id,
				|| ItemExecution::new(item_id.clone(), entries.clone()),
				|prog| {
					prog.entries = entries.clone();
					prog.work = work;
					for notice in notices {
						prog.pending_notices.push(PendingItemNotice {
							recipient: notice.recipient,
							messages: notice.messages,
							pieces: notice.pieces,
						});
					}
					readings::stage(prog, &evidence_requirements);
					for target in &entries {
						push_progress_event(
							prog,
							"start",
							None,
							Some(target.clone()),
							None,
							None,
							None,
							Some(format!("attempt {attempts}")),
						);
					}
				},
			);
		}
		// The Journal still holds the ended attempt's progress. Replace it before
		// participants bind, since the readiness of a corrected item reads it.
		if replacing_attempt {
			state.append_item_progress(&mut **access.tx).await?;
		}
		let seq = state.state.sequence;
		let (dispatched_event, _) = state
			.append_in(
				&f.store,
				&mut **access.tx,
				JournalChange::ItemDispatched {
					queue: queue_name.into(),
					item: item_id.clone(),
					task: item_task_id,
					investigate: true,
					budget_refused: false,
					thread: Some(subnode.thread_id),
				},
				format!("dispatch:{queue_name}:{item_id}:{item_task_id}:{seq}"),
				None,
				now,
			)
			.await?;
		if let JournalChange::Refused(reason) = dispatched_event.change {
			return Err(Error::Conflict(format!("Dispatch refused: {reason}")));
		}
		emit_queue_gauges(&sync_queue(state, queue_name)?.state);

		deliver_pending_item_work(access, f, state, creator_run, queue_name, &item_id).await?;
		item_task_id
	};
	if let Some(stream) = &state.stream {
		state.persist_in(&mut **access.tx, stream.subnode).await?;
	}
	Ok(vec![started])
}

/// Only a participant with work ready to hand off needs Host Return.
/// An outstanding Ask remains live when the asker's current Run ends.
fn status_without_host_return(exec: &ItemExecution, name: &str) -> Option<ItemParticipantStatus> {
	if !exec.work.unfinished(name) {
		Some(ItemParticipantStatus::Completed)
	} else if !exec.work.waiting_for(name).is_empty() {
		Some(ItemParticipantStatus::Waiting)
	} else {
		None
	}
}

fn item_completion_key(task: Uuid, attempt: u32) -> String {
	format!("wq-item-complete:{task}:{attempt}")
}

// Message idempotency keys are unique across Threads, while queue names
// and item IDs are local to a Card. Keep the notice type prefix intact.
fn item_notice_key(card: Uuid, queue: &str, item: &str, event: &str, index: usize) -> String {
	format!(
		"{}{event}:{card}:{queue}:{item}:{index}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX
	)
}

/// A capacity return leaves `attempts` where it was, so the key also carries
/// the return count to ask for a fresh Item Task (#1503 D11).
/// A Breaker Hold retry keys on the failed Item Task it replaces (#1849).
fn item_task_key(
	key: &str,
	queue_name: &str,
	item_id: &str,
	attempts: u32,
	capacity_returns: u32,
	retry_of: Option<Uuid>,
) -> String {
	use std::fmt::Write as _;
	let mut item_key = format!("{key}:wq:{queue_name}:{item_id}:item");
	if let Some(failed) = retry_of {
		write!(item_key, ":r{failed}").expect("writing to a String");
	} else if attempts > 1 {
		write!(item_key, ":a{attempts}").expect("writing to a String");
	}
	if capacity_returns > 0 {
		write!(item_key, ":c{capacity_returns}").expect("writing to a String");
	}
	item_key
}

/// Reject newly invalid evidence only at the head of the queue. A revision
/// between two commits can change the requirements of the next item.
async fn cancel_items_failing_evidence(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	queue_name: &str,
	balancing: &aidash_domain::topology::LoadBalancing,
	now: DateTime<Utc>,
) -> Result<()> {
	let mut attempted = BTreeSet::new();
	loop {
		let Some(queue_rt) = state.runtime.queues.get(queue_name) else {
			return Ok(());
		};
		let mut proposed = queue_rt.runnable_snapshot();
		let Some(item_id) = proposed.next_dispatch_item(DispatchAdmission {
			budget_refused: false,
			capacity_waiting: queue_rt.capacity_waiting,
			now,
		}) else {
			return Ok(());
		};
		// A resumed attempt keeps the revision it pinned.
		if state
			.state
			.current_attempt(queue_name, &item_id)
			.is_some_and(|attempt| !attempt.item_task_ended)
			|| queue_rt.executions.get(&item_id).is_some_and(|exec| {
				matches!(
					exec.phase,
					ItemPhase::WaitingForRecovery | ItemPhase::WaitingForCorrection
				)
			}) {
			return Ok(());
		}
		let rec = &proposed.items[&item_id];
		let spec = rec.spec.clone();
		let entries = if rec.entries.is_empty() {
			[rec.entry.clone()].into_iter().collect()
		} else {
			rec.entries.clone()
		};
		// The queue already accepted this item. Admission-only rules added since
		// then must not cancel it, but replay-invalid evidence or loss of a
		// required page-image capability cancels only this item durably with an
		// actionable Conductor notice so unaffected siblings can proceed (#1593).
		let error = match balancing.validate_item_evidence(
			&state.document,
			&spec,
			ValidationMode::Replay,
		) {
			Err(error) => error.to_string(),
			Ok(()) => {
				match image_items_gap(access, f, state, balancing, std::slice::from_ref(&spec))
					.await?
				{
					Some(words) => words,
					None => return Ok(()),
				}
			}
		};
		if !attempted.insert(item_id.clone()) {
			// Cancellation left the item runnable; refuse as before rather than loop.
			return Err(Error::ToolRefused(
				CallRefusal::WaveNotAccepted {
					words: error.to_string(),
				}
				.refused(),
			));
		}
		let reason = format!("The current Topology rejects this item's evidence: {error}");
		if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
			queue_rt.ensure_execution_with_progress(
				&item_id,
				|| ItemExecution::new(item_id.clone(), entries),
				|_| {},
			);
		}
		// The journal stream is read from the root Thread, so its subnode is that ID.
		let root_thread_id = state.stream.as_ref().map_or(Uuid::nil(), |s| s.subnode);
		cancel_item_in_tx(
			&f.store,
			access.tx.native_mut(),
			state,
			root_thread_id,
			queue_name,
			&item_id,
			&reason,
		)
		.await?;
		if let Some(conductor) = state.runtime.conductor {
			notify_run_caused(
				&f.store,
				access.tx.native_mut(),
				conductor,
				&[
					QueueNotice::ItemEvidenceRejected {
						queue: queue_name.to_string(),
						item: item_id.to_string(),
					}
					.into(),
					NoticeText::records(error.to_string()),
				],
				item_notice_key(root_thread_id, queue_name, &item_id, "wq-item-evidence", 0),
				state.cause(),
			)
			.await?;
		}
	}
}

pub(crate) fn deliver_pending_item_work<'a>(
	access: &'a mut Access,
	f: &'a Federation,
	state: &'a mut Saved,
	creator_run: &'a Run,
	queue_name: &'a str,
	item_id: &'a str,
) -> futures_util::future::BoxFuture<'a, Result<bool>> {
	Box::pin(native::borrowed(deliver_pending_item_work_inner(
		access,
		f,
		state,
		creator_run,
		queue_name,
		item_id,
	)))
}

/// Whether `run` still makes its first reading on its own (ADR 0211). Its
/// readers are released together, in the transaction that commits the last
/// reading; the Run that commits it drops its page list only at its next save.
pub(super) fn reads_alone(team: &Saved, run: &Run) -> bool {
	run.context.is_independent_reading()
		&& !team
			.runtime
			.queues
			.values()
			.flat_map(|queue| queue.executions.values())
			.any(|exec| {
				exec.participants
					.iter()
					.any(|(who, seat)| seat.run == Some(run.id) && !readings::waiting(exec, who))
			})
}

async fn deliver_pending_item_work_inner(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	creator_run: &Run,
	queue_name: &str,
	item_id: &str,
) -> Result<bool> {
	let subnode_id = state
		.subnode
		.ok_or_else(|| Error::Internal("a Queue has no Subnode".into()))?;
	// Check all prospective image seats before consuming even the first
	// pending notice. A mismatch cannot leave half a delivery behind.
	if f.store.image_hold_recovery_enabled()
		&& let Some(rt) = state.runtime.queues.get(queue_name)
		&& rt
			.state
			.items
			.get(item_id)
			.is_some_and(|row| row.status == QueueItemStatus::Running)
		&& let Some(exec) = rt.executions.get(item_id)
		&& exec.phase == ItemPhase::Running
		&& !exec.evidence_gates_retired
		&& state.state.evidence_cutover.is_none()
		&& let Some(pin) = exec.pinned()
	{
		let readers: BTreeSet<_> = pin
			.evidence_requirements
			.iter()
			.flat_map(|req| req.page_image_readers())
			.cloned()
			.collect();
		for name in &readers {
			if exec
				.pending_notices
				.iter()
				.any(|n| n.recipient.as_ref() == Some(name))
			{
				let authorized = readings::authorized_image_evidence(access, f, exec, name).await?;
				if readings::has_unsatisfied_image_evidence_for(
					exec,
					exec.evidence_requirements(),
					&authorized,
					name,
				) && image_reader_gap(access, f, name, pin.bindings.get(name))
					.await?
					.is_some()
				{
					if let Some(fence) = image_recovery::prepare_slot_release_fence(
						access, state, queue_name, item_id, name,
					)
					.await?
					{
						let (reader, task) = (name.clone(), pin.item_task_id);
						image_recovery::hold(
							access, f, state, queue_name, item_id, &reader, task, fence,
						)
						.await?;
					}
					return Ok(false);
				}
			}
		}
	}
	let (pending, pin, spec_info, criteria) = {
		let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) else {
			return Ok(false);
		};
		let Some(rec) = queue_rt.state.items.get(item_id) else {
			return Ok(false);
		};
		if rec.status != QueueItemStatus::Running {
			// In particular, a Back Pass reply cannot bypass readmission.
			return Ok(false);
		}
		if rec.child_task_id.is_none() {
			return Ok(false);
		}
		let spec_info = (rec.output_dir.clone(), rec.spec.clone(), rec.attempts);
		let Some(exec) = queue_rt.executions.get(item_id) else {
			return Ok(false);
		};
		if exec.phase.is_terminal() || exec.pending_notices.is_empty() {
			return Ok(false);
		}
		// Every delivery of one attempt reads what its Item Task started with,
		// whatever the team was changed to since (ADR 0209).
		let pin = exec
			.pinned()
			.cloned()
			.ok_or_else(|| Error::Internal("A running item has no pinned revision".into()))?;
		let criteria = pin
			.document
			.load_balancing
			.iter()
			.find(|lb| lb.queue == queue_name)
			.map(|lb| lb.effective_criteria(&spec_info.1).to_owned())
			.unwrap_or_default();
		let pending = queue_rt
			.update_progress(item_id, |prog| std::mem::take(&mut prog.pending_notices))
			.ok_or_else(|| Error::Internal("the Queue journal lacks an item progress".into()))?;
		(pending, pin, spec_info, criteria)
	};

	let plan_inputs = PlanInputs::load(access, state.state.confirmed_inputs()).await?;
	let subnode = lock_for_queue(&mut **access.tx, &access.identity.tenant, subnode_id).await?;
	let doc_json = serde_json::to_string(&pin.document)?;
	let creator_meta = creator_run.metadata();
	let mut delivered_any = false;
	// Seats whose new Run got every text it holds with its start. A later notice of
	// this pass may repeat them.
	let mut started = BTreeSet::<String>::new();

	for notice in pending {
		let Some(recipient) = notice.recipient.clone() else {
			continue;
		};
		let exec = &state.runtime.queues[queue_name].executions[item_id];
		let assigned = readings::remaining(exec, &recipient);
		let waiting = readings::waiting(exec, &recipient);
		if waiting && assigned.is_empty() {
			// The original Reader finished. Only start ordinary successor
			// work after every replacement has independently committed.
			if let Some(queue) = state.runtime.queues.get_mut(queue_name) {
				queue.update_progress(item_id, |prog| prog.deferred_notices.push(notice));
			}
			continue;
		}
		let maybe_existing = state.runtime.queues[queue_name].executions[item_id]
			.participants
			.get(&recipient)
			.cloned();
		let mut reuse_live_run: Option<Uuid> = None;
		let mut predecessor_task: Option<Uuid> = None;
		if let Some(existing) = &maybe_existing {
			predecessor_task = Some(existing.task);
			let task_row = goals::task(&mut **access.tx, existing.task, false).await?;
			if !task_row.status.is_terminal()
				&& let Some(run_id) = existing.run
			{
				let run_row = RunInput::queue_receiver(&mut **access.tx, run_id).await?;
				if !run_row.metadata().phase.is_terminal()
					&& run_row.control != aidash_domain::RunControl::Cancelled
				{
					reuse_live_run = Some(run_id);
				}
			}
		}

		if let Some(run_id) = reuse_live_run {
			if waiting {
				let queue_rt = state
					.runtime
					.queues
					.get_mut(queue_name)
					.ok_or_else(|| Error::Internal("a queued notice lost its Queue".into()))?;
				queue_rt
					.update_progress(item_id, |prog| prog.deferred_notices.push(notice))
					.ok_or_else(|| {
						Error::Internal("the Queue journal lacks an item progress".into())
					})?;
				continue;
			}
			if !assigned.is_empty() {
				readings::release(access, run_id).await?;
			}
			if pin.document.is_entry_point(&recipient) {
				let task = predecessor_task.ok_or_else(|| {
					Error::Internal("an Entry Point delivery has no item Task".into())
				})?;
				admit_to_run(access, f, &recipient, task, run_id, &plan_inputs)
					.await?
					.require()?;
			}
			let parts = state.runtime.queues[queue_name].executions[item_id]
				.work
				.split_by_request(&recipient, notice.messages, &notice.pieces);
			for part in parts {
				if started.contains(&recipient) && (part.request.is_some() || part.author.is_some())
				{
					continue;
				}
				let (sender, publisher) =
					input_author(&mut **access.tx, f, part.author, creator_run).await?;
				deliver_item_notice_in(
					&f.store,
					access.tx.native_mut(),
					subnode.thread_id,
					run_id,
					&sender,
					&render_texts(&part.messages),
					&seat_input_key(queue_name, item_id, &recipient, part.request.as_deref()),
					Some(publisher),
					state.cause(),
				)
				.await?;
			}
			journal_item_participant_updated(
				&f.store,
				&mut **access.tx,
				state,
				queue_name,
				item_id,
				&recipient,
				ItemParticipantStatus::Working,
				None,
				"resume",
			)
			.await?;
			files::flush(
				&f.store,
				access.tx.native_mut(),
				state,
				queue_name,
				item_id,
				&recipient,
				run_id,
			)
			.await?;
			migrate::deliver_carried(
				&f.store,
				access.tx.native_mut(),
				state,
				queue_name,
				item_id,
				&recipient,
				run_id,
			)
			.await?;
			delivered_any = true;
			continue;
		}

		let participant_def = pin
			.document
			.participants
			.iter()
			.find(|p| p.id() == recipient)
			.ok_or_else(|| {
				Error::Internal("a pinned Topology lacks a Participant it routed to".into())
			})?;
		let external_seat = match participant_def {
			Participant::ExternalAgent { external_agent, .. } => {
				let reference = aidash_domain::registry::EntityRef::parse_short(external_agent)
					.filter(|r| !r.is_latest())
					.ok_or_else(|| {
						Error::Internal("a pinned Participant reference does not parse".into())
					})?;
				let entry = crate::authorization::catalog::resolve(
					access,
					&reference,
					"external_agent",
					"agent.execute",
				)
				.await?;
				let harness: aidash_domain::external_agent::Harness =
					serde_json::from_value(entry.config.get("harness").cloned().ok_or_else(
						|| Error::Internal("a pinned external Agent declares no harness".into()),
					)?)?;
				let model = entry
					.config
					.get("model")
					.and_then(Value::as_str)
					.map(str::to_owned);
				let guidance = entry
					.config
					.get("guidance")
					.and_then(Value::as_str)
					.map(str::to_owned);
				Some(aidash_domain::external_agent::ExternalAgentSnapshot {
					entry: EntityRef::from(&entry),
					harness,
					model,
					guidance,
					auth_mode:
						aidash_domain::external_agent::ExternalAgentAuthMode::for_harness_and_offering(
							harness,
							f.store.offering,
						),
					authorization:
						aidash_domain::external_agent::ExternalAgentAuthorizationBasis::DirectSeat {
							seat_id: recipient.clone(),
							topology_revision: pin.revision,
						},
				})
			}
			_ => None,
		};
		// A replacement belongs to the original attempt, even after a new
		// topology was applied. Never silently switch to its model. Skip the
		// gate only if this seat already satisfied every required page image.
		let exec_ro = &state.runtime.queues[queue_name].executions[item_id];
		if state.state.evidence_cutover.is_none() && !exec_ro.evidence_gates_retired {
			let authorized =
				readings::authorized_image_evidence(access, f, exec_ro, &recipient).await?;
			if readings::has_unsatisfied_image_evidence_for(
				exec_ro,
				exec_ro.evidence_requirements(),
				&authorized,
				&recipient,
			) {
				require_image_reader(access, f, &recipient, pin.bindings.get(&recipient)).await?;
			}
		}
		let agent_ref = resolve_participant_ref(&pin.document, &recipient)?;
		let binding = pin.bindings.get(&recipient);
		let prev_attempts = maybe_existing.as_ref().map_or(0, |p| p.attempts);
		let next_attempt = prev_attempts + 1;
		let part_key = format!(
			"wq:{queue_name}:{item_id}:{recipient}:a{next_attempt}:{}",
			Uuid::new_v4().simple()
		);
		let part_title = format!("{queue_name}/{item_id}/{recipient}");
		// Both seat kinds receive the authors' texts as separate Run
		// Inputs. A Task can only name its creator, even after a join.
		let (incoming, inputs) = seat_start(
			&state.runtime.queues[queue_name].executions[item_id].work,
			&recipient,
			notice.messages.clone(),
			&notice.pieces,
		);
		let mut request_text = participant_request(
			item_task_instruction(
				queue_name,
				&recipient,
				item_id,
				&spec_info.0,
				&spec_info.1,
				&criteria,
				&doc_json,
			),
			&incoming,
			predecessor_task.is_some(),
		);
		if let Some(written) = pin.playbook_instructions.get(&recipient) {
			let instruction = render_texts(&[
				TeamNotice::PlaybookInstruction {
					seat: recipient.clone(),
				}
				.into(),
				NoticeText::unrecorded(written.to_string()),
			]);
			request_text.push_str("\n\n");
			request_text.push_str(&instruction);
		}
		request_text.push_str(&pass_instruction(&pin.document, &recipient));
		if !assigned.is_empty() {
			// Only original source selectors cross the first-reading barrier, even on retry.
			request_text = readings::instruction(&assigned);
			predecessor_task = None;
		}
		let mut management = Management {
			access,
			federation: f,
			creator_authority: Allowance::default(),
			candidate_authority: Some(Allowance::default()),
			message_limit: 0,
		};
		// Delegation appends the child's subject. Do not make that child
		// an authority on the next participant or the next item.
		let original = (
			management.access.subjects.clone(),
			management.access.delegated_subject.clone(),
			management.access.context.clone(),
		);
		let delegated = if let Some(seat) = external_seat.as_ref() {
			management
				.task_for_in_item_external(
					&subnode,
					seat,
					&creator_meta,
					&part_key,
					&part_title,
					&request_text,
					pin.item_task_id,
					predecessor_task,
				)
				.await
		} else {
			management
				.task_for_in_item(
					&subnode,
					&agent_ref,
					&creator_meta,
					&part_key,
					&part_title,
					&request_text,
					binding.and_then(|binding| binding.model.clone()),
					pin.item_task_id,
					predecessor_task,
				)
				.await
		};
		(
			management.access.subjects,
			management.access.delegated_subject,
			management.access.context,
		) = original;
		let (child_task_id, _) = delegated?;
		let child_run: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("task_id").eq(Expr::value(child_task_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		let role_prompt = binding.and_then(|binding| binding.role_prompt.clone());
		if let Some(run_id) = child_run
			&& (role_prompt.is_some() || !assigned.is_empty())
		{
			let mut run = RunInput::queue_receiver(&mut **access.tx, run_id).await?;
			if assigned.is_empty() {
				run.context.role_prompt = role_prompt.clone();
			} else {
				run.context.role_prompt = None;
				run.context.independent_pages = assigned
					.iter()
					.map(|(source, page)| {
						Ok((
							source
								.bound()
								.ok_or_else(|| {
									Error::Internal("an assigned page has no bound source".into())
								})?
								.clone(),
							*page,
						))
					})
					.collect::<Result<Vec<_>>>()?;
			}
			let context = serde_json::to_value(&run.context)?;
			crate::database::lock_order::execute_update_for_mode(
				&mut **access.tx,
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(run_id)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(Alias::new("context"), context)
						.and_where(Expr::col("id").eq(Expr::value(run_id)));
				},
			)
			.await?;
		}

		if state.stream.is_some()
			&& state
				.state
				.queues
				.get(queue_name)
				.and_then(|q| q.state.items.get(item_id))
				.is_some_and(|rec| !rec.status.is_terminal())
		{
			let attempt = item_attempt(state, queue_name, item_id);
			let seq = state.state.sequence;
			state
				.change_in(
					&f.store,
					&mut **access.tx,
					JournalChange::ItemParticipantBound {
						queue: queue_name.to_owned(),
						item: item_id.to_owned(),
						attempt,
						participant: recipient.clone(),
						task: child_task_id,
						run: child_run,
						external_agent: external_seat.clone(),
					},
					format!(
						"part-bound:{queue_name}:{item_id}:a{attempt}:{recipient}:{child_task_id}:{seq}"
					),
				)
				.await?;
			sync_queue(state, queue_name)?;
		}
		let old_source = maybe_existing.as_ref().and_then(ItemParticipant::source);
		if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
			let has_existing = maybe_existing.is_some();
			let push_deferred = !assigned.is_empty() && !notice.messages.is_empty();
			queue_rt.update_progress(item_id, |prog| {
				if has_existing {
					replace_progress_participant(prog, old_source, &recipient);
				} else {
					rebind_carried_seat(prog, &recipient, child_task_id);
				}
				if push_deferred {
					prog.deferred_notices.push(notice);
				}
			});
		}
		if let Some(run_id) = child_run
			&& pin.document.is_entry_point(&recipient)
		{
			admit_to_run(access, f, &recipient, child_task_id, run_id, &plan_inputs)
				.await?
				.require()?;
		}
		if let Some(run_id) = child_run
			&& assigned.is_empty()
		{
			for StartingInput {
				request,
				author,
				text,
			} in inputs
			{
				let (sender, publisher) =
					input_author(&mut **access.tx, f, author, creator_run).await?;
				deliver_item_notice_in(
					&f.store,
					access.tx.native_mut(),
					subnode.thread_id,
					run_id,
					&sender,
					&text,
					&seat_input_key(queue_name, item_id, &recipient, request.as_deref()),
					Some(publisher),
					state.cause(),
				)
				.await?;
			}
			started.insert(recipient.clone());
			files::flush(
				&f.store,
				access.tx.native_mut(),
				state,
				queue_name,
				item_id,
				&recipient,
				run_id,
			)
			.await?;
			migrate::deliver_carried(
				&f.store,
				access.tx.native_mut(),
				state,
				queue_name,
				item_id,
				&recipient,
				run_id,
			)
			.await?;
		}
		delivered_any = true;
	}

	Ok(delivered_any)
}

/// The sender and the producer of an item input. The Run that wrote a text stays its
/// producer however often the host sends it, because the Read Recheck follows the
/// producer's reads (ADR 0221). The host writes everything else for the creator.
async fn input_author(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	f: &Federation,
	author: Option<Uuid>,
	creator: &Run,
) -> Result<(String, Uuid)> {
	Ok(match author {
		Some(author) => (author_subject(tx, f, author).await?, author),
		None => (
			creator
				.metadata()
				.executor_subject(f.config.deployment.as_str()),
			creator.id,
		),
	})
}

/// The subject of the Run that wrote an input. The Run may have ended since.
pub(super) async fn author_subject(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	f: &Federation,
	author: Uuid,
) -> Result<String> {
	Ok(RunInput::read_run(tx, author)
		.await?
		.metadata()
		.executor_subject(f.config.deployment.as_str()))
}

/// The key of an input for a running seat. It names the Ask the input belongs to.
fn seat_input_key(queue: &str, item: &str, recipient: &str, request: Option<&str>) -> String {
	aidash_domain::run_input::ask_notice_key(
		&format!(
			"{}wq:{queue}:{item}:{recipient}:{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			Uuid::new_v4().simple()
		),
		request,
	)
}

/// A text that a new Run of an item seat gets as an input of its own.
#[derive(Debug, PartialEq, Eq)]
struct StartingInput {
	/// The Ask the seat still has to answer, or `None` for other work.
	request: Option<String>,
	/// The Run that wrote `text`, or `None` when the host did.
	author: Option<Uuid>,
	text: String,
}

/// What a new Run of an item seat starts with: the host's words for its
/// Task, and an input for each Ask and each text that another Run wrote.
///
/// An Ask is never a part of the Task, because every turn reads the Task. Another
/// Run's text is not one either, because the Task names no producer whose reads can
/// be checked (ADR 0221). A replacement Run gets again what its predecessor was given.
fn seat_start(
	work: &aidash_domain::topology::team::Work,
	seat: &str,
	messages: Vec<NoticeText>,
	pieces: &[u64],
) -> (String, Vec<StartingInput>) {
	let mut incoming = messages;
	for given in work
		.given(seat)
		.filter(|given| pieces.contains(&given.piece))
	{
		if let Some(index) = incoming.iter().position(|text| text == given.text) {
			incoming.remove(index);
		}
	}
	let mut inputs = Vec::new();
	for given in work.given(seat) {
		if given.request.is_none() && given.author.is_none() {
			if !incoming.iter().any(|message| message == given.text) {
				incoming.push(given.text.clone());
			}
			continue;
		}
		let input = StartingInput {
			request: given.request.map(str::to_owned),
			author: given.author,
			text: render_texts(std::slice::from_ref(given.text)),
		};
		if !inputs.contains(&input) {
			inputs.push(input);
		}
	}
	if incoming.is_empty() {
		incoming.push(QueueNotice::WorkArrivesAsInputs.into());
	}
	(render_quoted(&incoming), inputs)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn deliver_item_notice_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	thread_id: Uuid,
	run_id: Uuid,
	sender: &str,
	content: &str,
	key: &str,
	publisher: Option<Uuid>,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<()> {
	// Lock AuthorizationThreads (1570) before publishing (AdvisoryRunInput 2035)
	// and before `RunInput::team_message` locks RunInboxHeads (3500) (ADR 0256).
	crate::apps::identity::models::AuthorizationRunRead::lock_source_in(
		&mut **tx, run_id, thread_id,
	)
	.await?;
	let limit = 1_048_576_usize.max(content.len().saturating_add(4096));
	let message = Message::publish_message(
		&mut **tx,
		NewMessage {
			thread: thread_id,
			sender,
			content,
			key: Some(key),
			publisher: publisher.map_or(Publisher::System, Publisher::Run),
			cause,
		},
		Audience::Run(run_id),
	)
	.await?;
	RunInput::team_message(
		&mut **tx,
		store.deployment.as_str(),
		run_id,
		&message,
		key,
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

/// Retry one failed Participant child Task inside an `ItemExecution` while retaining
/// sibling completed work and prior Task Layer via `hand_over`.
pub(crate) async fn retry_participant_in_item(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	creator_run: &Run,
	queue_name: &str,
	item_id: &str,
	participant_name: &str,
) -> Result<()> {
	let (old_task, prev_attempts, reason) = {
		let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) else {
			return Ok(());
		};
		let Some((old_task, prev_attempts, reason)) =
			queue_rt.executions.get(item_id).and_then(|exec| {
				let part = exec.participants.get(participant_name)?;
				let reason = exec
					.last_error
					.clone()
					.unwrap_or_else(|| "Transient infrastructure failure.".into());
				Some((part.task, part.attempts, reason))
			})
		else {
			return Ok(());
		};
		queue_rt.update_progress(item_id, |prog| {
			push_progress_event(
				prog,
				"retry",
				None,
				Some(participant_name.to_owned()),
				None,
				None,
				None,
				Some(format!("attempt {}: {reason}", prev_attempts + 1)),
			);
			prog.pending_notices.push(PendingItemNotice {
				recipient: Some(participant_name.to_owned()),
				messages: vec![
					QueueNotice::RetryAttempt {
						attempt: prev_attempts + 1,
						participant: participant_name.to_string(),
						queue: queue_name.to_string(),
						item: item_id.to_string(),
						reason: reason.to_string(),
					}
					.into(),
				],
				pieces: Vec::new(),
			});
		});
		(old_task, prev_attempts, reason)
	};
	let _ = (old_task, prev_attempts, reason);
	deliver_pending_item_work(access, f, state, creator_run, queue_name, item_id).await?;
	Ok(())
}

/// End every non-terminal Participant child Task under `item_task_id` before Fold. A
/// seat somebody holds is completed even when its Run has not begun: its Task may have
/// taken over the Task Layer of the seat's former one, and a Fold reads completed
/// children only. `actor` abandons a seat that nobody has taken.
pub(crate) async fn complete_item_participants_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	queue_name: &str,
	item_id: &str,
	actor: &str,
) -> Result<()> {
	let (exec_item_id, entries, participant_outputs) = {
		let Some(exec) = state
			.runtime
			.queues
			.get(queue_name)
			.and_then(|q| q.executions.get(item_id))
		else {
			return Ok(());
		};
		let entries: Vec<(String, Uuid, Option<Uuid>)> = exec
			.participants
			.values()
			.map(|p| (p.name.clone(), p.task, p.run))
			.collect();
		(
			exec.item_id.clone(),
			entries,
			exec.participant_outputs.clone(),
		)
	};
	for (name, task_id, run_opt) in entries {
		let task = goals::task(&mut **tx, task_id, false).await?;
		if task.status.is_terminal() {
			if task.status == TaskStatus::Completed {
				journal_item_participant_updated(
					store,
					&mut **tx,
					state,
					queue_name,
					item_id,
					&name,
					ItemParticipantStatus::Completed,
					None,
					"fold-part-done",
				)
				.await?;
			}
			continue;
		}
		let Some(owner) = task.owner.clone() else {
			super::journal::effects::apply_effects(
				&mut **tx,
				store,
				&[
					aidash_domain::topology::journal::Effect::CancelParticipantTask {
						task: task_id,
					},
				],
			)
			.await?;
			let cancelled = goals::task(&mut **tx, task_id, false).await?;
			store
				.abandon_task_in(
					tx,
					task_id,
					cancelled.revision,
					"The item met its goal before anybody took this seat.",
					actor,
				)
				.await?;
			journal_item_participant_updated(
				store,
				&mut **tx,
				state,
				queue_name,
				item_id,
				&name,
				ItemParticipantStatus::Completed,
				None,
				"fold-part-abandon",
			)
			.await?;
			continue;
		};
		if task.status != TaskStatus::Running {
			super::journal::effects::start_participant(&mut **tx, store, &task, &owner).await?;
		}
		let key = format!("wq-part-complete:{exec_item_id}:{name}:{task_id}");
		let text = participant_outputs
			.get(&name)
			.cloned()
			.unwrap_or_else(|| format!("Participant {name} finished item {exec_item_id}."));
		let completion = Completion::new(task_id, &key, text, None);
		store
			.complete_in(
				tx,
				task_id,
				&owner,
				&key,
				&completion,
				crate::store::Publication {
					run: run_opt,
					tracked: false,
				},
				None,
				&[],
			)
			.await?;
		if let Some(run_id) = run_opt {
			super::journal::effects::apply_effects(
				&mut **tx,
				store,
				&[aidash_domain::topology::journal::Effect::CancelRun { run: run_id }],
			)
			.await?;
		}
		journal_item_participant_updated(
			store,
			&mut **tx,
			state,
			queue_name,
			item_id,
			&name,
			ItemParticipantStatus::Completed,
			None,
			"fold-part-complete",
		)
		.await?;
	}
	Ok(())
}

/// Cancel active child Tasks/Runs before abandoning terminal children on `Verdict::Impossible`.
pub(crate) async fn cancel_item_participants_before_fold_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	queue_name: &str,
	item_id: &str,
) -> Result<()> {
	/// Participant name, its Task, and its Run when one is bound.
	type ParticipantEntry = (String, Uuid, Option<Uuid>);
	let (entries, req_tasks): (Vec<ParticipantEntry>, Vec<Uuid>) = {
		let Some(exec) = state
			.runtime
			.queues
			.get(queue_name)
			.and_then(|q| q.executions.get(item_id))
		else {
			return Ok(());
		};
		(
			exec.participants
				.values()
				.map(|p| (p.name.clone(), p.task, p.run))
				.collect(),
			exec.open_requests
				.iter()
				.filter_map(|r| r.child_task_id)
				.collect(),
		)
	};
	for (name, task_id, run_opt) in entries {
		let task = goals::task(&mut **tx, task_id, false).await?;
		let mut effects = Vec::new();
		if !task.status.is_terminal() {
			effects.push(
				aidash_domain::topology::journal::Effect::CancelParticipantTask { task: task_id },
			);
		}
		if let Some(run_id) = run_opt {
			let current = RunInput::queue_receiver(&mut **tx, run_id).await?;
			if !current.metadata().phase.is_terminal()
				&& current.control != aidash_domain::RunControl::Cancelled
				&& !(task.status.is_terminal() && current.state.failure_delivery())
			{
				effects.push(aidash_domain::topology::journal::Effect::CancelRun { run: run_id });
			}
		}
		if !effects.is_empty() {
			super::journal::effects::apply_effects(&mut **tx, store, &effects).await?;
		}
		journal_item_participant_updated(
			store,
			&mut **tx,
			state,
			queue_name,
			item_id,
			&name,
			ItemParticipantStatus::Cancelled,
			None,
			"fold-part-cancel",
		)
		.await?;
	}
	if !req_tasks.is_empty() {
		let effects: Vec<_> = req_tasks
			.into_iter()
			.map(|task| aidash_domain::topology::journal::Effect::CancelParticipantTask { task })
			.collect();
		super::journal::effects::apply_effects(&mut **tx, store, &effects).await?;
	}
	Ok(())
}

fn reset_attempt_progress(prog: &mut ItemExecutionProgress, corrected: bool) {
	prog.participant_outputs.clear();
	prog.output_sources.clear();
	prog.final_submissions.clear();
	prog.routed_replies.clear();
	prog.correction_links.clear();
	prog.readings.clear();
	prog.participant_start.clear();
	prog.deferred_notices.clear();
	prog.carried_texts.clear();
	prog.open_requests.clear();
	if !corrected {
		prog.pending_notices.clear();
		prog.work = Default::default();
	}
	prog.held_outside = Default::default();
	prog.links.clear();
	requeue_delivered_files(prog);
	prog.pending_cross_queue = None;
	prog.last_exit_participant = None;
}

/// A fresh Run cannot read exchanges delivered to the previous Run, so queue
/// them again ahead of any still undelivered.
fn requeue_delivered_files(prog: &mut ItemExecutionProgress) {
	for name in prog.delivered_files.keys().cloned().collect::<Vec<_>>() {
		requeue_seat_files(prog, &name);
	}
}

/// The same for the one seat a new Run takes. A seat that finished and starts
/// no Run keeps its files as delivered: queued again, they would wait for a
/// reader that never comes and hold the queue open.
fn requeue_seat_files(prog: &mut ItemExecutionProgress, name: &str) {
	if let Some(mut replay) = prog.delivered_files.remove(name) {
		let pending = prog.files.entry(name.to_owned()).or_default();
		replay.append(pending);
		*pending = replay;
	}
}

fn reset_progress_for_capacity_return(prog: &mut ItemExecutionProgress) {
	reset_attempt_progress(prog, false);
	prog.files.clear();
	push_progress_event(
		prog,
		"capacity_return",
		None,
		None,
		None,
		None,
		None,
		Some("capacity".into()),
	);
}

fn closes_choice_loop(doc: &Topology, who: &str) -> bool {
	doc.threads.iter().flat_map(|t| &t.back).any(|back| {
		back.pair[0] == who && back.control() == aidash_domain::topology::LoopControl::BreakContinue
	})
}

fn record_pass_routes(
	exec: &mut ItemExecutionProgress,
	pinned_doc: &Topology,
	who: &str,
	destinations: &BTreeMap<String, BTreeSet<String>>,
) -> Result<()> {
	let round_val = exec.work.item_rounds().values().copied().max();
	for (thread_id, targets) in destinations {
		let thread = pinned_doc
			.threads
			.iter()
			.find(|t| &t.id == thread_id)
			.ok_or_else(|| {
				Error::Internal("a pinned Topology lacks a Participant it routed to".into())
			})?;
		for to in targets {
			let back = thread.back.iter().any(|b| b.pair == [who, to]);
			push_progress_event(
				exec,
				if back { "back_pass" } else { "pass" },
				Some(who.into()),
				Some(to.clone()),
				Some(thread_id.clone()),
				round_val,
				None,
				None,
			);
		}
	}
	Ok(())
}

fn pass_instruction(doc: &Topology, who: &str) -> String {
	let choice = QueueNotice::LoopChoice {
		closes: closes_choice_loop(doc, who),
	};
	format!("\n\n{}", choice.notice().render())
}

fn missing_loop_choice_for_participant(
	exec: &ItemExecution,
	doc: &Topology,
	who: &str,
	max_rounds: u64,
) -> Option<&'static str> {
	if exec.phase.is_terminal() || !exec.work.held_by(who) {
		return None;
	}
	let held = exec.work.held_requests(who);
	if !held.is_empty() && held.iter().all(|req| req.asker.is_some()) {
		return None;
	}
	if !closes_choice_loop(doc, who) {
		return None;
	}
	let Err(reason) = exec.work.clone().pass(doc, who, "check", None, max_rounds) else {
		return None;
	};
	reason.contains("loop").then_some(reason)
}

// The Journal's finished predicate also becomes true after all Stop
// acknowledgements. Only an unstopped Card can send a success notice.
fn can_report_finished(state: &Saved) -> bool {
	state.runtime.stopped.is_none()
		&& state.state.stopped.is_none()
		&& state.state.orphaned_by.is_none()
		&& state.state.finished()
		&& teams::is_settled(state)
}

async fn maybe_finish_card_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	root_thread_id: Uuid,
	state: &mut Saved,
) -> Result<()> {
	if !root_thread_id.is_nil()
		&& can_report_finished(state)
		&& let Some(conductor) = state.runtime.conductor
	{
		let Some(name) = plan::subnode_name(&mut **tx, conductor, root_thread_id).await? else {
			return wake_root_conductor(store, tx, root_thread_id, state, conductor).await;
		};
		teams::complete_returned_members(store, tx, state, None).await?;
		if state.runtime.members.is_empty() && state.runtime.draining_members.is_empty() {
			notify_run_caused(
				store,
				tx,
				conductor,
				&[TeamNotice::PlanTaskFinished {
					name: name.to_string(),
				}
				.into()],
				format!(
					"{}plan-task:{name}:finished",
					aidash_domain::run_input::TEAM_NOTICE_PREFIX
				),
				state.cause(),
			)
			.await?;
		}
	}
	Ok(())
}

/// Wake the Conductor that waits for a root team once the team has settled. A
/// root team has no plan Task whose end tells the Conductor, and its last step
/// may send it nothing (#2813). A Conductor that is not waiting for the team, or
/// has something unread, sees the settled team at its next turn end.
async fn wake_root_conductor(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	root_thread_id: Uuid,
	state: &Saved,
	conductor: Uuid,
) -> Result<()> {
	let run = RunInput::read_run(&mut **tx, conductor).await?;
	let waits = run.recovery.team_wait
		&& matches!(&run.state, aidash_domain::RunState::Waiting(wait)
			if matches!(**wait, aidash_domain::WaitingState::TaskWait { .. }));
	if !waits || super::requests::unread_input(&mut **tx, &run).await? {
		return Ok(());
	}
	notify_run_caused(
		store,
		tx,
		conductor,
		&[TeamNotice::RootTeamFinished.into()],
		// A team that got more work settles again, at a later sequence.
		format!(
			"{}root-team:{root_thread_id}:{}:finished",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			state.state.sequence
		),
		state.cause(),
	)
	.await
}

/// Return a failed or cancelled item's bound parent work to its asker and
/// joins before dropping it. Dropping it alone would leave an outside
/// Participant that asked for this work waiting forever (#1542 review F2).
/// Returns whether the bound work was settled this way.
async fn settle_ended_bound_item_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	event: &str,
) -> Result<bool> {
	let ended = state.runtime.queues.get(queue_name).and_then(|queue_rt| {
		let item = queue_rt.state.items.get(item_id)?.clone();
		let manifest = queue_rt.state.manifest(&item.wave);
		Some((item, manifest))
	});
	let Some((item, manifest)) = ended.filter(|(item, _)| {
		item.status.is_terminal()
			&& item.status != QueueItemStatus::Completed
			&& state.runtime.work.holds_item(&item.entry, item_id)
	}) else {
		state.runtime.work.drop_bound_item(item_id);
		return Ok(false);
	};
	let tenant: String = if let Some(stream) = state.stream.as_ref() {
		stream.tenant.clone()
	} else if root_thread_id.is_nil() {
		state.runtime.work.drop_bound_item(item_id);
		return Ok(false);
	} else {
		native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(root_thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.ok_or_else(|| Error::Internal("the Card of a bound Work Queue item is missing".into()))?
	};
	let max_rounds = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		&mut **tx, &tenant,
	)
	.await?;
	let content = manifest_content(state, &manifest)?;
	let mut settled = state.runtime.work.clone();
	let pass = settled
		.settle_queue(&state.document, &item, &content, u64::from(max_rounds))
		.map_err(|e| Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused()))?;
	// The Journal refuses delivery into a stopped queue or to a stopped
	// Participant, and a notice needs a live seat. A stop must still
	// succeed, so drop the work as before in those cases.
	let undeliverable = |id: &String| {
		!(state.runtime.members.contains_key(id)
			|| state.runtime.draining_members.contains_key(id)
			|| state
				.document
				.participants
				.iter()
				.any(|p| p.id() == id.as_str() && matches!(p, Participant::Node { .. })))
	};
	if state.runtime.stopped.is_some()
		|| pass
			.notices
			.iter()
			.filter_map(|notice| notice.recipient.as_ref())
			.any(undeliverable)
		|| (state.stream.is_some()
			&& (state
				.state
				.queues
				.get(queue_name)
				.is_some_and(|q| q.state.stopped)
				|| pass
					.notices
					.iter()
					.filter_map(|notice| notice.recipient.as_ref())
					.any(|id| state.state.inactive_participants.contains(id))))
	{
		state.runtime.work.drop_bound_item(item_id);
		return Ok(false);
	}
	state.runtime.work = settled;
	state.runtime.work.drop_bound_item(item_id);
	if state.stream.is_some()
		&& state.state.work.holds_item(&item.entry, item_id)
		&& state
			.state
			.queues
			.get(queue_name)
			.and_then(|q| q.state.items.get(item_id))
			.is_some_and(|row| row.status.is_terminal())
	{
		let _ = state
			.change(
				&mut **tx,
				JournalChange::QueueDelivered {
					queue: queue_name.to_owned(),
					item: item_id.to_owned(),
					content: content.clone(),
					max_rounds: u64::from(max_rounds),
				},
				format!("queue-delivered:{queue_name}:{item_id}"),
			)
			.await?;
	}
	let item_producer = item_producer_run(state, queue_name, item_id);
	let q_members = queued_member_ids(&state.runtime);
	for (index, notice) in pass.notices.into_iter().enumerate() {
		if notice
			.recipient
			.as_deref()
			.is_some_and(|r| q_members.contains(r))
		{
			continue;
		}
		if notice.recipient.is_some() || state.runtime.conductor.is_some() {
			teams::deliver_queue_notice(
				store,
				tx,
				state,
				notice,
				item_notice_key(root_thread_id, queue_name, item_id, event, index),
				item_producer,
			)
			.await?;
		}
	}
	Ok(true)
}

/// Items of `queue_name` whose failure is not final yet (#1849).
fn held_items(state: &Saved, queue_name: &str) -> BTreeSet<String> {
	state
		.runtime
		.queues
		.get(queue_name)
		.map(|queue| queue.state.held_items())
		.unwrap_or_default()
}

/// Failures that were held before a change and are final after it: a success,
/// the queue running dry or a close settled them without a retry.
fn released_failures(
	state: &Saved,
	queue_name: &str,
	held_before: &BTreeSet<String>,
) -> Vec<String> {
	let Some(queue) = state.runtime.queues.get(queue_name) else {
		return Vec::new();
	};
	let held = queue.state.held_items();
	held_before
		.iter()
		.filter(|id| !held.contains(*id))
		.filter(|id| {
			queue
				.state
				.items
				.get(*id)
				.is_some_and(|item| item.status == QueueItemStatus::Failed)
		})
		.cloned()
		.collect()
}

fn wave_waiter(state: &Saved, queue_name: &str, wave: &str) -> Option<String> {
	let queue = state.runtime.queues.get(queue_name)?;
	queue
		.wave_waiters
		.get(wave)
		.cloned()
		.unwrap_or_else(|| queue.waiter.clone())
}

/// Final effects of items whose outcome became final outside their own
/// settlement (#1849): failures a Breaker Hold no longer covers, and items a
/// close ended. Their bound work returns to its asker, the waiter of a failed
/// item and the exit recipients learn it produced nothing, and each wave this
/// completes sends its manifest. The caller sends the manifest of `reported`.
/// Boxed so its four callers hold a pointer: in debug builds an inline future
/// is copied into every enclosing frame, and the queued Node handoff scenario
/// already needs more than 8 MiB of stack.
fn finalize_items<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
	state: &'a mut Saved,
	root_thread_id: Uuid,
	queue_name: &'a str,
	items: &'a [String],
	reported: &'a [&'a str],
) -> futures_util::future::BoxFuture<'a, Result<()>> {
	Box::pin(async move {
		// Each wave, and whether settled bound work already carried its manifest.
		let mut waves = BTreeMap::<String, bool>::new();
		for item_id in items {
			let Some((wave, failed, reason)) = state
				.runtime
				.queues
				.get(queue_name)
				.and_then(|queue| queue.state.items.get(item_id))
				.map(|item| {
					(
						item.wave.clone(),
						item.status == QueueItemStatus::Failed,
						item.error.clone().unwrap_or_default(),
					)
				})
			else {
				continue;
			};
			let event = if failed { "queue-fail" } else { "queue-stop" };
			let carried = settle_ended_bound_item_in_tx(
				store,
				tx,
				state,
				root_thread_id,
				queue_name,
				item_id,
				event,
			)
			.await?;
			*waves.entry(wave.clone()).or_default() |= carried;
			if failed
				&& let Some(run) = wave_waiter(state, queue_name, &wave)
					.and_then(|waiter| state.runtime.members.get(&waiter))
					.and_then(|member| member.run)
			{
				let key = format!("wq-missing-result:{root_thread_id}:{queue_name}:{item_id}");
				let notice: [NoticeText; 2] = [
					QueueNotice::ItemWithoutResult {
						queue: queue_name.to_string(),
						item: item_id.to_string(),
						wave: Some(wave.to_string()),
						pilot: false,
					}
					.into(),
					NoticeText::unrecorded(reason.to_string())
						.with_producers(item_authors(state, queue_name, item_id)),
				];
				notify_run_caused(store, tx, run, &notice, key, state.cause()).await?;
			}
			missing_result(
				store,
				tx,
				state,
				root_thread_id,
				queue_name,
				item_id,
				&reason,
			)
			.await?;
		}
		for (wave, carried) in waves {
			if reported.contains(&wave.as_str()) {
				continue;
			}
			let Some(manifest) = state
				.runtime
				.queues
				.get(queue_name)
				.filter(|queue| queue.state.wave_complete(&wave))
				.map(|queue| queue.state.manifest(&wave))
			else {
				continue;
			};
			if !carried {
				let waiter = wave_waiter(state, queue_name, &wave);
				deliver_manifest_in(store, tx, state, waiter.as_deref(), &manifest).await?;
			}
			if !root_thread_id.is_nil() {
				store
					.event(
						tx,
						Some(root_thread_id),
						"work_queue.wave_completed",
						json!(manifest),
					)
					.await?;
			}
		}
		Ok(())
	})
}

/// A missing result is a notice, never a successful piece of work.
async fn missing_result(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue: &str,
	item: &str,
	reason: &str,
) -> Result<()> {
	let Some(exec) = state
		.runtime
		.queues
		.get(queue)
		.and_then(|q| q.executions.get(item))
	else {
		return Ok(());
	};
	let doc = exec.pinned_document().unwrap_or(&state.document);
	let members = queue_members_in_doc(doc, queue).unwrap_or_default();
	let recipients = doc
		.threads
		.iter()
		.flat_map(|thread| &thread.pass)
		.filter(|[from, to]| members.contains(from) && !members.contains(to))
		.filter_map(|[_, to]| {
			state
				.runtime
				.members
				.get(to)
				.or_else(|| state.runtime.draining_members.get(to))
				.and_then(|m| m.run)
		})
		.collect::<BTreeSet<_>>();
	let notice: [NoticeText; 2] = [
		QueueNotice::ItemWithoutResult {
			queue: queue.to_string(),
			item: item.to_string(),
			wave: None,
			pilot: false,
		}
		.into(),
		NoticeText::unrecorded(reason.to_string()).with_producers(item_authors(state, queue, item)),
	];
	for receiver in recipients {
		notify_run_caused(
			store,
			tx,
			receiver,
			&notice,
			format!(
				"{}missing:{queue}:{item}:{receiver}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX
			),
			state.cause(),
		)
		.await?;
	}
	if let Some(link) = exec.source_link.clone().filter(|l| l.is_back)
		&& let (Some(origin), Some(parent)) = (link.from_queue, link.from_item_id)
		&& state
			.runtime
			.queues
			.get(&origin)
			.and_then(|q| q.state.items.get(&parent))
			.is_some_and(|rec| rec.awaiting_correction && !rec.status.is_terminal())
	{
		let failure = format!("Work Queue {queue:?} item {item:?} produced no result: {reason}");
		Box::pin(fail_item_in_tx(
			store,
			tx,
			state,
			root_thread_id,
			&origin,
			&parent,
			&failure,
			false,
		))
		.await?;
	}
	teams::complete_draining_members(store, tx, state).await
}

/// Fail an item cleanly: terminate child Tasks, fail `Item Task`, drop bound pieces,
/// record failure / missing-result notices, update queue state + circuit breaker, and wake waiters.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fail_item_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	reason: &str,
	already_settled_in_state: bool,
) -> Result<()> {
	end_failed_item_in_tx(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		JournalOutcome::Failed(reason.to_owned()),
		reason,
		already_settled_in_state,
	)
	.await
}

/// [`fail_item_in_tx`] with the outcome that the Journal records for the item.
#[allow(clippy::too_many_arguments)]
async fn end_failed_item_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	settled: JournalOutcome,
	reason: &str,
	already_settled_in_state: bool,
) -> Result<()> {
	// Bound parent work is settled back to its asker below, after the queue
	// row is terminal. Paths that stop early still drop it.
	if state.stream.is_none() {
		return Err(Error::Internal("Missing Subnode stream".into()));
	}
	let (wave_id, waiter_name, item_task_id, is_already_terminal) = {
		let Some(queue_rt) = state.runtime.queues.get(queue_name) else {
			state.runtime.work.drop_bound_item(item_id);
			return Ok(());
		};
		if !queue_rt.executions.contains_key(item_id) {
			state.runtime.work.drop_bound_item(item_id);
			return Ok(());
		}
		let already = state
			.state
			.queues
			.get(queue_name)
			.and_then(|q| q.state.items.get(item_id))
			.is_none_or(|rec| rec.status.is_terminal() && already_settled_in_state);
		let rec = queue_rt.state.items.get(item_id);
		let waiter = rec.and_then(|r| {
			queue_rt
				.wave_waiters
				.get(&r.wave)
				.cloned()
				.unwrap_or_else(|| queue_rt.waiter.clone())
		});
		(
			rec.map(|r| r.wave.clone()).unwrap_or_default(),
			waiter,
			rec.and_then(|r| r.child_task_id),
			already,
		)
	};
	if is_already_terminal {
		state.runtime.work.drop_bound_item(item_id);
		return Ok(());
	}

	let held_before = held_items(state, queue_name);
	let decision = if already_settled_in_state {
		None
	} else if let Some(item_task) = state
		.state
		.queues
		.get(queue_name)
		.and_then(|q| Some((q, q.state.items.get(item_id)?)))
		.filter(|(q, item)| {
			// A sibling's failure also ends an item that waits for a hold or for a
			// person. Its attempt is alive, so it fails and is not just stopped.
			item.status == QueueItemStatus::Running
				|| !item.status.is_terminal()
					&& q.executions
						.get(item_id)
						.is_some_and(|exec| exec.phase == ItemPhase::WaitingForRecovery)
		})
		.and_then(|(_, item)| item.child_task_id)
	{
		let prior_hold = state.state.queues[queue_name].state.sign_in_hold.clone();
		let prior_trips = state.state.queues[queue_name].state.circuit_breaker.trips;
		state
			.change_in(
				store,
				&mut **tx,
				JournalChange::Settled {
					queue: queue_name.to_owned(),
					item: item_id.to_owned(),
					task: item_task,
					outcome: settled.clone(),
				},
				format!("settled:fail:{queue_name}:{item_id}:{item_task}"),
			)
			.await?;
		state.runtime.last_change_at = state.state.last_change_at;
		sync_queue(state, queue_name)?;
		let queue_rt = &state.runtime.queues[queue_name];
		Some(settlement_effects(
			&queue_rt.state,
			item_id,
			&settled,
			prior_hold.as_ref(),
			prior_trips,
		))
	} else if let Some(rec) = state
		.state
		.queues
		.get(queue_name)
		.and_then(|q| q.state.items.get(item_id))
		.filter(|i| !i.status.is_terminal())
		.map(|i| (i.attempts, i.capacity_returns))
	{
		state
			.change_in(
				store,
				&mut **tx,
				JournalChange::Stopped {
					scope: aidash_domain::topology::journal::Stop::Item {
						queue: queue_name.to_owned(),
						item: item_id.to_owned(),
					},
					reason: reason.into(),
				},
				format!("fail-item:{queue_name}:{item_id}:a{}:c{}", rec.0, rec.1),
			)
			.await?;
		state.runtime.last_change_at = state.state.last_change_at;
		sync_queue(state, queue_name)?;
		None
	} else {
		None
	};
	after_item_failed_in_tx(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		reason,
		FailedItem {
			wave: wave_id,
			waiter: waiter_name,
			task: item_task_id,
			decision,
			held_before,
		},
	)
	.await
}

/// What a failed item looked like before its failure was journaled, and what the
/// Journal decided about it.
struct FailedItem {
	wave: String,
	waiter: Option<String>,
	task: Option<Uuid>,
	decision: Option<SettleDecision>,
	held_before: BTreeSet<String>,
}

/// Tell everyone who waits for a failed item: its asker, the Conductor, the wave
/// and the Card. The Journal already records the failure.
///
/// The reason can be an Agent's words (its `could_not` reason, its final answer,
/// an External Agent's or the judge's account) and the stored text does not say
/// whose, so a notice never quotes it as the Node's records.
#[allow(clippy::too_many_arguments)]
async fn after_item_failed_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	reason: &str,
	failed: FailedItem,
) -> Result<()> {
	let FailedItem {
		wave: wave_id,
		waiter: waiter_name,
		task: item_task_id,
		decision,
		held_before,
	} = failed;
	end_item_waits_in_tx(tx, state, root_thread_id, queue_name, item_id).await?;
	if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
		queue_rt.update_progress(item_id, |prog| {
			prog.open_requests.clear();
			prog.pending_notices.clear();
			prog.carried_texts.clear();
			prog.held_outside = Default::default();
			prog.initial_work = None;
			if !prog.history.iter().any(|e| e.operation == "fail") {
				push_progress_event(
					prog,
					"fail",
					None,
					None,
					None,
					None,
					None,
					Some(reason.to_owned()),
				);
			}
		});
	}
	// A held item may still be retried, so its failure is not final yet.
	let held = state
		.runtime
		.queues
		.get(queue_name)
		.is_some_and(|q| q.state.held(item_id));
	let bound_settled = !held
		&& settle_ended_bound_item_in_tx(
			store,
			tx,
			state,
			root_thread_id,
			queue_name,
			item_id,
			"queue-fail",
		)
		.await?;

	if let Some(conductor) = state.runtime.conductor {
		let is_pilot = state
			.runtime
			.queues
			.get(queue_name)
			.is_some_and(|q| q.state.is_pilot_item(item_id));
		// A retry fails as a new Item Task, which needs its own notice.
		let mut key = item_notice_key(root_thread_id, queue_name, item_id, "wq-item-fail", 0);
		if let Some(task) = item_task_id {
			key.push_str(&format!(":{task}"));
		}
		let notice: [NoticeText; 2] = [
			QueueNotice::ItemWithoutResult {
				queue: queue_name.to_string(),
				item: item_id.to_string(),
				wave: None,
				pilot: is_pilot,
			}
			.into(),
			NoticeText::unrecorded(reason.to_string())
				.with_producers(item_authors(state, queue_name, item_id)),
		];
		notify_run_caused(store, tx, conductor, &notice, key, state.cause()).await?;
	}
	if !held
		&& let Some(waiter) = waiter_name
		&& let Some(run_id) = state.runtime.members.get(&waiter).and_then(|m| m.run)
	{
		let key = format!("wq-missing-result:{root_thread_id}:{queue_name}:{item_id}");
		let notice: [NoticeText; 2] = [
			QueueNotice::ItemWithoutResult {
				queue: queue_name.to_string(),
				item: item_id.to_string(),
				wave: Some(wave_id.to_string()),
				pilot: false,
			}
			.into(),
			NoticeText::unrecorded(reason.to_string())
				.with_producers(item_authors(state, queue_name, item_id)),
		];
		notify_run_caused(store, tx, run_id, &notice, key, state.cause()).await?;
	}

	if let Some(decision) = &decision {
		if let Some(manifest) = &decision.wave_completed {
			let waiter = state.runtime.queues.get(queue_name).and_then(|q| {
				q.wave_waiters
					.get(&manifest.wave)
					.cloned()
					.unwrap_or_else(|| q.waiter.clone())
			});
			// Settled bound work already carried the manifest to its asker.
			if !bound_settled {
				deliver_manifest_in(store, tx, state, waiter.as_deref(), manifest).await?;
			}
			if !root_thread_id.is_nil() {
				store
					.event(
						tx,
						Some(root_thread_id),
						"work_queue.wave_completed",
						json!(manifest),
					)
					.await?;
			}
		}
		if decision.breaker_held {
			notify_breaker_hold(store, tx, state, root_thread_id, queue_name).await?;
		}
	}
	let released = released_failures(state, queue_name, &held_before);
	finalize_items(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		&released,
		&[wave_id.as_str()],
	)
	.await?;
	if held {
		return Ok(());
	}
	missing_result(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		reason,
	)
	.await
}

/// An item that ended waits for no External Agent account any more. Without this,
/// a request that nobody needs would stay open.
async fn end_item_waits_in_tx(
	tx: &mut native::Transaction,
	state: &Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
) -> Result<()> {
	let Some(stream) = state.stream.as_ref() else {
		return Ok(());
	};
	external_agent_profiles::end_item_waits(
		&mut **tx,
		&stream.tenant,
		root_thread_id,
		queue_name,
		item_id,
	)
	.await
}

/// A replay may already include the cancellation history but still
/// carry buffered work from before the stop. Preserve delivered receipts.
fn clear_cancelled_progress(prog: &mut ItemExecutionProgress, reason: &str) {
	outbox::clear_progress_on_stop(prog);
	prog.open_requests.clear();
	prog.deferred_notices.clear();
	prog.pending_cross_queue = None;
	prog.work = Default::default();
	prog.held_outside = Default::default();
	prog.initial_work = None;
	if !prog.history.iter().any(|e| e.operation == "cancel") {
		push_progress_event(
			prog,
			"cancel",
			None,
			None,
			None,
			None,
			None,
			Some(reason.to_owned()),
		);
	}
}

/// Cancel an item via Journal `Stop::Item` + effects, sync runtime, and settle bound work.
pub(crate) async fn cancel_item_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	reason: &str,
) -> Result<()> {
	if state.stream.is_none() {
		return Err(Error::Internal("Missing Subnode stream".into()));
	}
	// Bound parent work is settled back to its asker below, after the queue
	// row is terminal. Paths that stop early still drop it.
	let (wave_id, prev_status_terminal) = {
		let Some(queue_rt) = state.runtime.queues.get(queue_name) else {
			state.runtime.work.drop_bound_item(item_id);
			return Ok(());
		};
		if !queue_rt.executions.contains_key(item_id) {
			state.runtime.work.drop_bound_item(item_id);
			return Ok(());
		}
		let was_terminal = state
			.state
			.queues
			.get(queue_name)
			.and_then(|q| q.state.items.get(item_id))
			.is_none_or(|rec| rec.status.is_terminal());
		let wave = queue_rt
			.state
			.items
			.get(item_id)
			.map(|r| r.wave.clone())
			.unwrap_or_default();
		(wave, was_terminal)
	};
	if prev_status_terminal {
		state.runtime.work.drop_bound_item(item_id);
		return Ok(());
	}
	let held_before = held_items(state, queue_name);
	if let Some(rec) = state
		.state
		.queues
		.get(queue_name)
		.and_then(|q| q.state.items.get(item_id))
		.filter(|i| !i.status.is_terminal())
		.map(|i| (i.attempts, i.capacity_returns))
	{
		state
			.change_in(
				store,
				&mut **tx,
				JournalChange::Stopped {
					scope: aidash_domain::topology::journal::Stop::Item {
						queue: queue_name.to_owned(),
						item: item_id.to_owned(),
					},
					reason: reason.into(),
				},
				format!("stop-item:{queue_name}:{item_id}:a{}:c{}", rec.0, rec.1),
			)
			.await?;
		let queue_rt = sync_queue(state, queue_name)?;
		queue_rt.update_progress(item_id, |prog| clear_cancelled_progress(prog, reason));
		emit_queue_gauges(&queue_rt.state);
		end_item_waits_in_tx(tx, state, root_thread_id, queue_name, item_id).await?;
	}
	let bound_settled = settle_ended_bound_item_in_tx(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		"queue-stop",
	)
	.await?;
	// Settled bound work already carried the manifest to its asker.
	if !bound_settled
		&& let Some(queue) = state.runtime.queues.get(queue_name)
		&& queue.state.wave_complete(&wave_id)
	{
		let waiter = queue
			.wave_waiters
			.get(&wave_id)
			.cloned()
			.unwrap_or_else(|| queue.waiter.clone());
		let manifest = queue.state.manifest(&wave_id);
		deliver_manifest_in(store, tx, state, waiter.as_deref(), &manifest).await?;
	}
	missing_result(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		reason,
	)
	.await?;
	// Cancelling the last open item settles the failures that waited on it.
	let released = released_failures(state, queue_name, &held_before);
	finalize_items(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		&released,
		&[wave_id.as_str()],
	)
	.await
}

/// Propagate Task cancellation (Item Task or any Participant child Task) across the item tree.
pub(crate) fn on_task_cancelled_in_tx<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
	thread_id: Uuid,
	task_id: Uuid,
	reason: &'a str,
) -> futures_util::future::BoxFuture<'a, Result<bool>> {
	// Cancellation can re-enter the store through child termination and Fold.
	Box::pin(cancel_task_tree_in_tx(
		store, tx, thread_id, task_id, reason,
	))
}

async fn cancel_task_tree_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	thread_id: Uuid,
	task_id: Uuid,
	reason: &str,
) -> Result<bool> {
	let card_thread = super::requests::parent_card(&mut **tx, thread_id).await?;
	let Some(root_thread_id) = card_thread else {
		return Ok(false);
	};
	if super::settlement::lock_card_thread(tx, root_thread_id)
		.await?
		.is_none()
	{
		return Ok(false);
	}
	let Some(mut state) = super::journal::read(&mut **tx, root_thread_id).await? else {
		return Ok(false);
	};
	let target = item_task_location(&state.runtime, task_id)
		.or_else(|| participant_location(&state.runtime, task_id).map(|(q, i, _)| (q, i)));
	let Some((queue_name, item_id)) = target else {
		return Ok(false);
	};
	cancel_item_in_tx(
		store,
		tx,
		&mut state,
		root_thread_id,
		&queue_name,
		&item_id,
		reason,
	)
	.await?;
	maybe_finish_card_in_tx(store, tx, root_thread_id, &mut state).await?;
	persist_state_in_tx(&mut **tx, root_thread_id, &mut state).await?;
	Ok(true)
}

pub(crate) async fn persist_state_in_tx(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	root_thread_id: Uuid,
	state: &mut Saved,
) -> Result<()> {
	state.persist_in(tx, root_thread_id).await
}

/// Handle a Participant tool call (`ask`, `pass`, `work_return`, `write_note`, `topology_request`)
/// scoped inside one Work Queue Item's internal Topology.
#[allow(clippy::too_many_arguments)]
pub(super) fn participate_in_item<'a>(
	access: &'a mut Access,
	f: &'a Federation,
	state: &'a mut Saved,
	run: &'a Run,
	root: Uuid,
	task: &'a Task,
	key: &'a str,
	who: &'a str,
	op: &'a str,
	input: &'a Value,
	file_exchange: Option<&'a ExchangeFiles>,
) -> futures_util::future::BoxFuture<'a, Result<Value>> {
	Box::pin(participate_in_item_inner(
		access,
		f,
		state,
		run,
		root,
		task,
		key,
		who,
		op,
		input,
		file_exchange,
	))
}

#[allow(clippy::too_many_arguments)]
async fn participate_in_item_inner(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	root: Uuid,
	task: &Task,
	key: &str,
	who: &str,
	op: &str,
	input: &Value,
	file_exchange: Option<&ExchangeFiles>,
) -> Result<Value> {
	if op == "queue_enqueue" {
		return Err(Error::ToolRefused(QueueRefusal::EnqueueFromItem.refused()));
	}
	let Some((queue_name, item_id, _)) = participant_location(&state.runtime, run.task_id) else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	};
	let waiting_reading = {
		let exec = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.executions.get(&item_id))
			.ok_or_else(|| Error::Internal("the Queue journal lacks an item execution".into()))?;
		if exec.phase.is_terminal() {
			return Err(Error::ToolRefused(QueueRefusal::ItemEnded.refused()));
		}
		if exec
			.participants
			.get(who)
			.is_none_or(|seat| seat.run != Some(run.id))
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		readings::waiting(exec, who)
	};
	if waiting_reading
		|| input
			.get("independent_reading")
			.is_some_and(|v| !v.is_null())
	{
		let exec_ro = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.executions.get(&item_id))
			.ok_or_else(|| Error::Internal("the Queue journal lacks an item execution".into()))?
			.clone();
		let current = readings::is_current(access, run, input).await?;
		let readings::Submitted {
			receipt,
			outdated,
			page: (withdrawn_source, withdrawn_page),
		} = state
			.runtime
			.queues
			.get_mut(&queue_name)
			.and_then(|q| {
				q.update_progress(&item_id, |prog| {
					readings::submit(&exec_ro, prog, run, who, op, input, current)
				})
			})
			.ok_or_else(|| Error::Internal("the Queue journal lacks an item progress".into()))??;
		if !outdated.is_empty() {
			let subnode = lock_for_queue(
				&mut **access.tx,
				&access.identity.tenant,
				(state.subnode)
					.ok_or_else(|| Error::Internal("the queue has no Subnode".into()))?,
			)
			.await?;
			for (reader, reader_run) in outdated {
				if exec_ro
					.preserved_readers
					.get(&reader)
					.is_some_and(|origins| origins.contains_run(reader_run))
				{
					// If a live successor Run already started for an earlier
					// withdrawn page, extend its isolated independent_pages and
					// notify it directly instead of deferring a notice forever.
					let live_successor = if let Some(existing) = exec_ro.participants.get(&reader)
						&& let Some(succ_run) = existing.run
					{
						let task_row = goals::task(&mut **access.tx, existing.task, false).await?;
						if !task_row.status.is_terminal() {
							let run_row =
								RunInput::queue_receiver(&mut **access.tx, succ_run).await?;
							(!run_row.metadata().phase.is_terminal()
								&& run_row.control != aidash_domain::RunControl::Cancelled)
								.then_some(succ_run)
						} else {
							None
						}
					} else {
						None
					};
					if let Some(succ_run) = live_successor {
						readings::assign_page(access, succ_run, &withdrawn_source, withdrawn_page)
							.await?;
						let text = format!(
							"{}\n\n{}",
							QueueNotice::PageReadingWithdrawn.notice().render(),
							readings::instruction(&[(
								aidash_domain::topology::EvidenceSource::Bound(
									withdrawn_source.clone(),
								),
								withdrawn_page,
							)])
						);
						deliver_item_notice_in(
							&f.store,
							access.tx.native_mut(),
							subnode.thread_id,
							succ_run,
							"system",
							&text,
							&seat_input_key(&queue_name, &item_id, &reader, None),
							None,
							state.cause(),
						)
						.await?;
						journal_item_participant_updated(
							&f.store,
							&mut **access.tx,
							state,
							&queue_name,
							&item_id,
							&reader,
							ItemParticipantStatus::Working,
							None,
							"reading_withdrawn",
						)
						.await?;
						continue;
					}
					// The former Run is closed and no successor is live yet.
					// Re-stage only the withdrawn page under the successor's
					// own isolation barrier.
					if let Some(queue) = state.runtime.queues.get_mut(&queue_name) {
						queue.update_progress(&item_id, |prog| {
							if !prog.pending_notices.iter().any(|n| {
								n.recipient.as_ref() == Some(&reader)
									&& n.messages.is_empty() && n.pieces.is_empty()
							}) {
								prog.pending_notices.push(PendingItemNotice {
									recipient: Some(reader),
									messages: vec![],
									pieces: vec![],
								});
							}
						});
					}
					continue;
				}
				deliver_item_notice_in(
					&f.store,
					access.tx.native_mut(),
					subnode.thread_id,
					reader_run,
					"system",
					&QueueNotice::PageReadingWithdrawn.notice().render(),
					&seat_input_key(&queue_name, &item_id, &reader, None),
					None,
					state.cause(),
				)
				.await?;
				journal_item_participant_updated(
					&f.store,
					&mut **access.tx,
					state,
					&queue_name,
					&item_id,
					&reader,
					ItemParticipantStatus::Working,
					None,
					"reading_withdrawn",
				)
				.await?;
			}
		}
		if receipt != aidash_domain::media::IndependentReadingReceipt::MorePages {
			journal_item_participant_updated(
				&f.store,
				&mut **access.tx,
				state,
				&queue_name,
				&item_id,
				who,
				ItemParticipantStatus::Waiting,
				None,
				"reading_committed",
			)
			.await?;
		}
		if receipt == aidash_domain::media::IndependentReadingReceipt::AllReleased {
			// Clear the submitter's own host-owned isolation fields in DB so
			// worker Context saves that preserve host-owned `independent_pages`
			// observe the explicit release even without a deferred notice.
			readings::release_self(access, run.id).await?;
			// Readers reached through a later Pass may have no deferred notice yet.
			// Release those peers too, without manufacturing a work message.
			let exec = &state.runtime.queues[&queue_name].executions[&item_id];
			let peers: Vec<_> = exec
				.participants
				.iter()
				.filter(|(name, _)| {
					name.as_str() != who
						&& !readings::pages(exec, name).is_empty()
						&& !exec
							.pending_notices
							.iter()
							.any(|notice| notice.recipient.as_ref() == Some(*name))
				})
				.filter_map(|(_, part)| part.run)
				.collect();
			for peer in peers {
				readings::release(access, peer).await?;
			}
			deliver_pending_item_work(access, f, state, run, &queue_name, &item_id).await?;
		}
		return Ok(ToolOutcome::IndependentReading(receipt).receipt());
	}
	if matches!(op, "topology_request" | "conductor_ask") {
		// An item Participant's request goes through the Subnode Journal under
		// its item attempt and the Card Writer, like a member's (ADR 0240 §1).
		// The intake also decides what a Card under an older contract does.
		let card = super::requests::card_of_team(&mut **access.tx, root).await?;
		let (attempt, item_task, source) = {
			let queue = state
				.runtime
				.queues
				.get(&queue_name)
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
				))?;
			let row = queue
				.state
				.items
				.get(&item_id)
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
				))?;
			let (attempt, item_task) = (
				row.attempts,
				row.child_task_id.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
				))?,
			);
			let source = queue
				.executions
				.get(&item_id)
				.and_then(|execution| execution.participants.get(who))
				.and_then(ItemParticipant::source)
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
				))?;
			(attempt, item_task, source)
		};
		return super::requests::intake::participant_request(
			access,
			f,
			state,
			super::requests::intake::Intake {
				run,
				card,
				plan_root: (card != root).then_some(card),
				who,
				item: Some(super::requests::intake::ItemSeat {
					scope: aidash_domain::conductor_request::ItemScope {
						queue: queue_name.clone(),
						item: item_id.clone(),
						attempt,
					},
					source,
					item_task,
				}),
				op,
				input,
				key,
			},
		)
		.await;
	}
	let text = input
		.get("content")
		.and_then(Value::as_str)
		.filter(|s| !s.trim().is_empty())
		.ok_or_else(|| Error::ToolRefused(CallRefusal::MessageMissing.refused()))?;

	let continue_work = op == "work_return" && input["continue_work"] == true;
	if continue_work
		&& (input["result"]
			.as_str()
			.is_none_or(|name| name.trim().is_empty())
			|| input
				.get("question")
				.is_some_and(|question| !question.is_null()))
	{
		return Err(Error::ToolRefused(
			CallRefusal::ConfirmedResultMissing.refused(),
		));
	}
	if op == "work_return"
		&& let Some(question) = input.get("question").filter(|value| !value.is_null())
	{
		let mut output = super::nodes::reply(access, run, question, text, None).await?;
		ToolOutcome::TeamAction(TeamActionOutcome::NodeQuestionAnswered).write_receipt(&mut output);
		output["status"] = json!("returned");
		journal_item_participant_updated(
			&f.store,
			&mut **access.tx,
			state,
			&queue_name,
			&item_id,
			who,
			ItemParticipantStatus::Working,
			None,
			"node-question-reply",
		)
		.await?;
		return Ok(output);
	}

	let pinned_doc = pinned_document_for_task(state, run.task_id).clone();
	let all_queue_members = queued_member_ids(&state.runtime);
	let item_members = queue_members_in_doc(&pinned_doc, &queue_name).unwrap_or_default();

	// A link belongs to one execution, even when two items name the same Thread.
	let threads_to_link: Vec<String> = {
		let execution = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.executions.get(&item_id))
			.ok_or_else(|| Error::Internal("the Queue journal lacks an item execution".into()))?;
		pinned_doc
			.threads
			.iter()
			.filter(|thread| {
				thread.writers.iter().any(|id| id == who)
					&& !execution.links.contains_key(&thread.id)
					&& (op == "pass" || input["thread"].as_str() == Some(&thread.id))
			})
			.map(|thread| thread.id.clone())
			.collect()
	};
	let mut created_links = Vec::with_capacity(threads_to_link.len());
	for thread_id in threads_to_link {
		let title = format!("{queue_name}/{item_id}/{thread_id}");
		let id = teams::link(access, f, run, root, &title).await?;
		created_links.push((thread_id, id));
	}
	let item_links = state
		.runtime
		.queues
		.get_mut(&queue_name)
		.and_then(|q| {
			q.update_progress(&item_id, |prog| {
				for (tid, lid) in created_links {
					prog.links.insert(tid, lid);
				}
				prog.links.clone()
			})
		})
		.ok_or_else(|| Error::Internal("the Queue journal lacks an item progress".into()))?;
	let max_rounds = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		&mut **access.tx,
		&access.identity.tenant,
	)
	.await?;
	let sender_subject = run
		.metadata()
		.executor_subject(f.config.deployment.as_str());

	match op {
		"ask" => {
			let written = input["thread"].as_str().unwrap_or("");
			let to = input
				.get("to")
				.and_then(Value::as_str)
				.filter(|s| !s.trim().is_empty())
				.ok_or_else(|| Error::ToolRefused(CallRefusal::RecipientMissing.refused()))?;
			let target_in_same_item = item_members.contains(to);
			if !target_in_same_item && all_queue_members.contains(to) {
				return Err(Error::ToolRefused(QueueRefusal::AskAcrossQueues.refused()));
			}
			let req_id = aidash_domain::topology::team::ask_request_id(run.id, key);
			if let Err(cycle) = deadlock::check_proposed_ask(
				state,
				&queue_name,
				&item_id,
				who,
				to,
				target_in_same_item,
				&req_id,
			) {
				let notice = format!(
					"The ask from {who} to {to} on {written} in {queue_name}/{item_id} would deadlock: {cycle}"
				);
				let refusal =
					ReceiptRefusal::Coordination(coordination::Refusal::AskCircularWait {
						words: notice.clone(),
						notified: false,
					});
				return Ok(json!({
					"status": "refused",
					"code": "circular_wait",
					"reason": notice,
					"refusal": refusal,
				}));
			}

			let delivered_text = aidash_domain::topology::team::PieceOrigin::Ask {
				asker: who,
				thread: Some(written),
				request_id: Some(&req_id),
			}
			.render(text);
			let is_node = pinned_doc
				.participants
				.iter()
				.any(|p| p.id() == to && matches!(p, Participant::Node { .. }));
			let open_kind = if target_in_same_item {
				OpenRequestKind::Internal
			} else if is_node {
				OpenRequestKind::ExternalNode
			} else {
				OpenRequestKind::ExternalMember
			};
			let notices = state
				.runtime
				.queues
				.get_mut(&queue_name)
				.and_then(|q| {
					q.update_progress(&item_id, |prog| -> Result<Vec<Notice>> {
						let notices = prog
							.work
							.ask_request(&pinned_doc, who, written, to, text, &req_id)
							.map_err(|e| {
								Error::ToolRefused(
									QueueRefusal::NotAccepted { words: e.into() }.refused(),
								)
							})?;
						prog.work.record_author(1, run.id);
						prog.open_requests.push(OpenRequest {
							request_id: req_id.clone(),
							asker: who.to_owned(),
							asker_task: run.task_id,
							target: to.to_owned(),
							thread: written.to_owned(),
							kind: open_kind,
							child_task_id: None,
							files: None,
						});
						push_progress_event(
							prog,
							"ask",
							Some(who.to_owned()),
							Some(to.to_owned()),
							Some(written.to_owned()),
							None,
							Some(req_id.clone()),
							Some(text.to_owned()),
						);
						Ok(notices)
					})
				})
				.ok_or_else(|| {
					Error::Internal("the Queue journal lacks an item progress".into())
				})??;
			journal_item_participant_updated(
				&f.store,
				&mut **access.tx,
				state,
				&queue_name,
				&item_id,
				who,
				ItemParticipantStatus::Waiting,
				Some(format!("Waiting for answer from {to}")),
				"ask",
			)
			.await?;
			let link_thread = *item_links.get(written).ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
			let audience = state
				.runtime
				.queues
				.get(&queue_name)
				.and_then(|q| q.state.items.get(&item_id))
				.and_then(|rec| rec.child_task_id)
				.map(Audience::Item)
				.ok_or_else(|| {
					Error::Conflict("a started Work Queue item has no child Task".into())
				})?;
			let (post, _) = teams::post_to_thread(
				access,
				run,
				&sender_subject,
				link_thread,
				&delivered_text,
				&format!("wq-ask-post:{key}:{link_thread}"),
				state.cause(),
				audience,
			)
			.await?;
			for (idx, mut notice) in notices.into_iter().enumerate() {
				if notice.recipient.as_deref() == Some(to) && !target_in_same_item {
					// They name work of the item and not of the team that delivers it.
					notice.pieces.clear();
					if let Some(Participant::Node { node, agent, .. }) =
						pinned_doc.participants.iter().find(|p| p.id() == to)
					{
						let target = aidash_domain::nodes::NodeAddress::parse(node)?;
						let agent = agent
							.as_deref()
							.map(|raw| {
								EntityRef::parse_short(raw)
									.filter(|reference| !reference.is_latest())
									.ok_or_else(|| {
										Error::Internal(
											"a pinned Participant reference does not parse".into(),
										)
									})
							})
							.transpose()?;
						let req_key = format!("wq-node:{queue_name}:{item_id}:{key}:{idx}");
						let (node_task, _) = super::nodes::handoff(
							access,
							f,
							run,
							task,
							&target,
							&req_key,
							&render_texts(&notice.messages),
							to,
							state.revision,
							&[],
							Vec::new(),
							state.cause(),
							agent.as_ref(),
						)
						.await?;
						state.runtime.node_tasks.insert(node_task.id, to.to_owned());
						if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
							queue_rt.update_progress(&item_id, |prog| {
								if let Some(req) = prog
									.open_requests
									.iter_mut()
									.find(|r| r.request_id == req_id)
								{
									req.child_task_id = Some(node_task.id);
								}
							});
						}
					} else {
						let member = state
							.runtime
							.members
							.get(to)
							.or_else(|| state.runtime.draining_members.get(to))
							.ok_or(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							))?;
						let delivery = expert::AskDelivery::initial(
							&queue_name,
							&item_id,
							&req_id,
							to,
							member.task,
							post.id,
						);
						teams::deliver_queue_notice(
							&f.store,
							access.tx.native_mut(),
							state,
							notice,
							delivery.pending_key()?,
							Some(run.id),
						)
						.await?;
					}
				} else if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
					queue_rt.update_progress(&item_id, |prog| {
						prog.pending_notices.push(PendingItemNotice {
							recipient: notice.recipient,
							messages: notice.messages,
							pieces: notice.pieces,
						});
					});
				}
			}

			let drive_job = if let Some(prepared) = file_exchange {
				let mut exchange =
					files::archive(access, f, run, task.id, key, text, prepared, state.cause())
						.await?;
				exchange.request_id = Some(req_id.clone());
				if !target_in_same_item {
					let member = state
						.runtime
						.members
						.get(to)
						.or_else(|| state.runtime.draining_members.get(to));
					let receiver = member.and_then(|m| m.run).ok_or_else(|| {
						Error::ToolRefused(QueueRefusal::FileRecipientNotLocal.refused())
					})?;
					files::deliver(
						&f.store,
						access.tx.native_mut(),
						receiver,
						&exchange,
						state.cause(),
					)
					.await?;
					// The seat may be replaced before it answers.
					if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
						queue_rt.update_progress(&item_id, |prog| {
							if let Some(open) = prog
								.open_requests
								.iter_mut()
								.find(|open| open.request_id == req_id)
							{
								open.files = Some(exchange);
							}
						});
					}
				} else if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
					queue_rt.update_progress(&item_id, |prog| {
						prog.files
							.entry(to.to_owned())
							.or_default()
							.push(exchange.clone());
					});
				}
				Some(prepared.id)
			} else {
				None
			};
			deliver_pending_item_work(access, f, state, run, &queue_name, &item_id).await?;
			let mut out = ToolOutcome::TeamAction(TeamActionOutcome::Asked).receipt();
			out["status"] = json!("asked");
			out["request_id"] = json!(req_id);
			if let Some(job_id) = drive_job {
				out["drive_archive"] = json!({"job_id": job_id, "status": "pending"});
			}
			Ok(out)
		}
		"work_return" => {
			if continue_work {
				if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
					let origin = queue_rt
						.executions
						.get(&item_id)
						.and_then(|e| e.participants.get(who))
						.and_then(ItemParticipant::source);
					queue_rt.update_progress(&item_id, |prog| {
						record_progress_output(prog, origin, who, text.to_owned());
					});
				}
				let mut out = ToolOutcome::WorkReturn(WorkReturnOutcome::Continued).receipt();
				out["status"] = json!("continued");
				return Ok(out);
			}

			let req_id = input
				.get("request_id")
				.and_then(Value::as_str)
				.map(str::trim)
				.filter(|s| !s.is_empty());

			let (more, next_phase, reply_recipients) = {
				let queue_rt = state.runtime.queues.get_mut(&queue_name).ok_or_else(|| {
					Error::Internal("the Queue journal lacks a Work Queue it routed to".into())
				})?;
				let (exec_phase, origin) = {
					let exec = queue_rt.executions.get(&item_id).ok_or_else(|| {
						Error::Internal("the Queue journal lacks an item execution".into())
					})?;
					(
						exec.phase,
						exec.participants.get(who).and_then(ItemParticipant::source),
					)
				};
				queue_rt
					.update_progress(&item_id, |prog| -> Result<_> {
						aidash_domain::topology::team::resolve_reply(
							req_id,
							prog.work.ready_origins(who, None),
						)
						.map_err(|e| {
							Error::ToolRefused(
								QueueRefusal::NotAccepted {
									words: e.message().into(),
								}
								.refused(),
							)
						})?;
						let held = prog.work.held_requests(who);
						let reply_to = held
							.iter()
							.find(|h| req_id.is_none_or(|id| h.request_id.as_deref() == Some(id)))
							.and_then(|h| h.asker.clone());
						let notices = match req_id {
							Some(id) => prog
								.work
								.answer_request(&pinned_doc, who, id, text)
								.map_err(|e| {
									Error::ToolRefused(
										QueueRefusal::NotAccepted { words: e.into() }.refused(),
									)
								})?,
							None => prog.work.answer(&pinned_doc, who, text).map_err(|e| {
								Error::ToolRefused(
									QueueRefusal::NotAccepted { words: e.into() }.refused(),
								)
							})?,
						};
						let resolved_req = req_id
							.map(str::to_owned)
							.or_else(|| held.first().and_then(|h| h.request_id.clone()));
						if let Some(rid) = &resolved_req {
							prog.open_requests.retain(|r| r.request_id != *rid);
						} else {
							prog.open_requests.retain(|r| r.target != who);
						}
						record_progress_output(prog, origin, who, text.to_owned());
						let more = prog.work.held_by(who);
						push_progress_event(
							prog,
							"work_return",
							Some(who.to_owned()),
							reply_to,
							None,
							None,
							resolved_req,
							Some(text.to_owned()),
						);
						if notices.iter().any(|n| n.recipient.is_none()) {
							prog.last_exit_participant = Some(who.to_owned());
							prog.record_submission(who);
						}
						for notice in &notices {
							if notice.recipient.is_some() {
								prog.pending_notices.push(PendingItemNotice {
									recipient: notice.recipient.clone(),
									messages: notice.messages.clone(),
									pieces: notice.pieces.clone(),
								});
							}
						}
						let next_phase = if prog.work.is_empty()
							&& prog.open_requests.is_empty()
							&& exec_phase == ItemPhase::Running
						{
							Some(if prog.pending_cross_queue.is_some() {
								ItemPhase::ReadyForCrossQueue
							} else {
								ItemPhase::ReadyToJudge
							})
						} else {
							None
						};
						Ok((
							more,
							next_phase,
							notices
								.into_iter()
								.filter_map(|n| n.recipient)
								.collect::<BTreeSet<_>>(),
						))
					})
					.ok_or_else(|| {
						Error::Internal("the Queue journal lacks an item progress".into())
					})??
			};
			let part_status = if more {
				ItemParticipantStatus::Working
			} else {
				ItemParticipantStatus::Returned
			};
			journal_item_participant_updated(
				&f.store,
				&mut **access.tx,
				state,
				&queue_name,
				&item_id,
				who,
				part_status,
				None,
				"work-return",
			)
			.await?;
			if let Some(phase) = next_phase {
				journal_item_phase(
					&f.store,
					&mut **access.tx,
					state,
					&queue_name,
					&item_id,
					phase,
					"work-return",
				)
				.await?;
			}
			let drive_job = if let Some(prepared) = file_exchange {
				let exchange =
					files::archive(access, f, run, task.id, key, text, prepared, state.cause())
						.await?;
				if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
					queue_rt.update_progress(&item_id, |prog| {
						for recipient in reply_recipients {
							// Such a seat asks nobody. The answer only released a join
							// it waited at, so these files belong to none of its work.
							if files::is_external_seat(&pinned_doc, &recipient) {
								continue;
							}
							prog.files
								.entry(recipient)
								.or_default()
								.push(exchange.clone());
						}
					});
				}
				Some(prepared.id)
			} else {
				None
			};
			deliver_pending_item_work(access, f, state, run, &queue_name, &item_id).await?;
			// A Participant that still holds requests goes on at once (ADR 0240
			// defect #7); only one with nothing left parks on its team.
			let mut out = ToolOutcome::WorkReturn(WorkReturnOutcome::returned(more)).receipt();
			out["status"] = json!("returned");
			if let Some(job_id) = drive_job {
				out["drive_archive"] = json!({"job_id": job_id, "status": "pending"});
			}
			Ok(out)
		}
		"pass" => {
			let choice = input
				.get("loop")
				.map(|choice| {
					serde_json::from_value::<LoopChoice>(choice.clone())
						.map_err(|_| Error::ToolRefused(CallRefusal::LoopChoiceInvalid.refused()))
				})
				.transpose()?;

			let mut pass_body = String::new();
			let (pass_res, next_phase) = {
				let queue_rt = state.runtime.queues.get_mut(&queue_name).ok_or_else(|| {
					Error::Internal("the Queue journal lacks a Work Queue it routed to".into())
				})?;
				let (exec_phase, origin) = {
					let exec = queue_rt.executions.get(&item_id).ok_or_else(|| {
						Error::Internal("the Queue journal lacks an item execution".into())
					})?;
					(
						exec.phase,
						exec.participants.get(who).and_then(ItemParticipant::source),
					)
				};
				queue_rt
					.update_progress(&item_id, |prog| -> Result<_> {
						let before = prog.work.clone();
						pass_body = before.render_pass(who, text);
						let pass_res = prog
							.work
							.pass(&pinned_doc, who, text, choice, u64::from(max_rounds))
							.map_err(|e| {
								Error::ToolRefused(
									QueueRefusal::NotAccepted { words: e.into() }.refused(),
								)
							})?;
						// stage_exit keeps an open Ask in the item, so its outside
						// holder would never be told. Refuse before consuming the work.
						if let Some(holder) =
							prog.work
								.forwarded_ask_outside(&before, &item_members, &pass_res)
						{
							prog.work = before;
							return Err(Error::ToolRefused(
								QueueRefusal::PassCarriesAskOut {
									words: format!(
										"holder {holder:?}, Work Queue {queue_name:?} item {item_id:?}"
									),
								}
								.refused(),
							));
						}
						prog.work.record_author(pass_res.added, run.id);
						let outside = prog.work.stage_exit(&item_members, &pass_res, text);

						// Inspect cross-queue / downstream pass routes leaving this queue's member set.
						let mut back_routes: Vec<(String, BTreeSet<String>)> = Vec::new();
						let mut target_queues: Vec<(String, BTreeSet<String>)> = Vec::new();
						for (thread_id, chosen) in &pass_res.destinations {
							if let Some(thread) =
								pinned_doc.threads.iter().find(|t| &t.id == thread_id)
							{
								for [from, to] in &thread.pass {
									if from != who || !chosen.contains(to) {
										continue;
									}
									if !item_members.contains(to)
										&& let Some((dst_q, _)) = pinned_doc
											.load_balancing
											.iter()
											.find(|lb| lb.members.contains(to))
											.map(|lb| (lb.queue.clone(), to))
									{
										let is_back =
											thread.back.iter().any(|b| b.pair == [who, to]);
										if is_back {
											if let Some(entry) =
												back_routes.iter_mut().find(|(q, _)| q == &dst_q)
											{
												entry.1.insert(to.clone());
											} else {
												back_routes.push((
													dst_q,
													[to.clone()].into_iter().collect(),
												));
											}
										} else if let Some(entry) =
											target_queues.iter_mut().find(|(q, _)| q == &dst_q)
										{
											entry.1.insert(to.clone());
										} else {
											target_queues
												.push((dst_q, [to.clone()].into_iter().collect()));
										}
									}
								}
							}
						}

						record_progress_output(prog, origin, who, text.to_owned());
						record_pass_routes(prog, &pinned_doc, who, &pass_res.destinations)?;
						if let Some((back_q, back_entries)) = back_routes.first() {
							// Only corrective pieces leave now. Forward pieces of the
							// same Pass wait for the Goal judgment and Fold.
							let back_holders: BTreeSet<String> = back_routes
								.iter()
								.flat_map(|(_, entries)| entries.iter().cloned())
								.collect();
							let mut forward = outside.clone();
							let corrective = forward.split_holders(&back_holders);
							prog.pending_cross_queue = Some(PendingCrossQueue {
								from_queue: queue_name.clone(),
								target_queue: back_q.clone(),
								entries: back_entries.clone(),
								is_back: true,
								summary: text.to_owned(),
								report: None,
								work: corrective,
								source_member: Some(who.to_owned()),
							});
							if !forward.is_empty() {
								prog.held_outside.stage_outputs(forward);
								prog.last_exit_participant = Some(who.to_owned());
								prog.record_submission(who);
							}
						} else if !outside.is_empty() {
							// Downstream Collector, persistent member, or forward cross-queue pass stays staged
							// inside `held_outside` until Item Goal Judgment and Fold succeed.
							prog.held_outside.stage_outputs(outside.clone());
							prog.last_exit_participant = Some(who.to_owned());
							prog.record_submission(who);
						} else if pass_res.returned_links.is_some()
							|| pinned_doc.exit_points.iter().any(|e| e == who)
						{
							prog.last_exit_participant = Some(who.to_owned());
							prog.record_submission(who);
						}

						for notice in &pass_res.notices {
							if let Some(rec) = &notice.recipient
								&& item_members.contains(rec)
							{
								prog.pending_notices.push(PendingItemNotice {
									recipient: notice.recipient.clone(),
									messages: notice.messages.clone(),
									pieces: notice.pieces.clone(),
								});
							}
						}
						let next_phase = if prog.work.is_empty()
							&& prog.open_requests.is_empty()
							&& exec_phase == ItemPhase::Running
						{
							Some(if prog.pending_cross_queue.is_some() {
								ItemPhase::ReadyForCrossQueue
							} else {
								ItemPhase::ReadyToJudge
							})
						} else {
							None
						};
						Ok((pass_res, next_phase))
					})
					.ok_or_else(|| {
						Error::Internal("the Queue journal lacks an item progress".into())
					})??
			};
			journal_item_participant_updated(
				&f.store,
				&mut **access.tx,
				state,
				&queue_name,
				&item_id,
				who,
				ItemParticipantStatus::Returned,
				None,
				"pass",
			)
			.await?;
			if let Some(phase) = next_phase {
				journal_item_phase(
					&f.store,
					&mut **access.tx,
					state,
					&queue_name,
					&item_id,
					phase,
					"pass",
				)
				.await?;
			}

			let item_task_id = state
				.runtime
				.queues
				.get(&queue_name)
				.and_then(|q| q.state.items.get(&item_id))
				.and_then(|rec| rec.child_task_id);
			for (index, stop) in pass_res.ceilings_reached.iter().enumerate() {
				// Publish only the route and limit on the Card link. The held
				// output stays private until the Goal and Fold settle.
				let (thread, audience) = if let Some(&card_thread) =
					state.runtime.links.get(&stop.thread)
				{
					(card_thread, teams::card_link_audience(card_thread))
				} else if let Some(&item_thread) = item_links.get(&stop.thread) {
					(
						item_thread,
						item_task_id.map(Audience::Item).ok_or_else(|| {
							Error::Conflict("a started Work Queue item has no child Task".into())
						})?,
					)
				} else {
					return Err(Error::Internal("a routed link has no Thread".into()));
				};
				let stopped = stop.notice();
				let notice = stopped.notice().render();
				let key = format!("queue-ceiling:{root}:{queue_name}:{item_id}:{index}");
				Message::publish_message(
					&mut **access.tx,
					NewMessage {
						thread,
						sender: "system",
						content: &notice,
						key: Some(&key),
						publisher: Publisher::System,
						cause: state.cause(),
					},
					audience,
				)
				.await?;
				if let Some(conductor) = state.runtime.conductor {
					notify_run_caused(
						&f.store,
						access.tx.native_mut(),
						conductor,
						&[stopped.into()],
						format!("{}{key}", aidash_domain::run_input::TEAM_NOTICE_PREFIX),
						state.cause(),
					)
					.await?;
				}
			}
			for (thread_name, recipients) in &pass_res.destinations {
				if !recipients.iter().any(|id| item_members.contains(id)) {
					continue;
				}
				if let Some(&link_thread) = item_links.get(thread_name) {
					let audience = item_task_id.map(Audience::Item).ok_or_else(|| {
						Error::Conflict("a started Work Queue item has no child Task".into())
					})?;
					teams::post_to_thread(
						access,
						run,
						&sender_subject,
						link_thread,
						&pass_body,
						&format!("wq-pass-post:{key}:{link_thread}"),
						state.cause(),
						audience,
					)
					.await?;
				}
			}
			let drive_job = if let Some(prepared) = file_exchange {
				let exchange =
					files::archive(access, f, run, task.id, key, text, prepared, state.cause())
						.await?;
				if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
					let targets: BTreeSet<String> =
						pass_res.destinations.values().flatten().cloned().collect();
					queue_rt.update_progress(&item_id, |prog| {
						for recipient in targets {
							let copies =
								files::addressed(&pinned_doc, &pass_res, &recipient, &exchange);
							prog.files.entry(recipient).or_default().extend(copies);
						}
					});
				}
				Some(prepared.id)
			} else {
				None
			};
			deliver_pending_item_work(access, f, state, run, &queue_name, &item_id).await?;
			let mut out =
				ToolOutcome::TeamAction(TeamActionOutcome::Passed { holds_more: false }).receipt();
			out["status"] = json!("passed");
			if let Some(job_id) = drive_job {
				out["drive_archive"] = json!({"job_id": job_id, "status": "pending"});
			}
			Ok(out)
		}
		"write_note" => {
			let written = input["thread"].as_str().unwrap_or("");
			let thread = pinned_doc.threads.iter().find(|l| l.id == written).ok_or(
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
			)?;
			let named: Vec<String> =
				serde_json::from_value(input.get("named").cloned().unwrap_or_else(|| json!([])))?;
			let recipients = note_recipients(thread, who, &named).map_err(|e| {
				Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
			})?;
			if file_exchange.is_some()
				&& (recipients.is_empty() || recipients.iter().any(|id| !item_members.contains(id)))
			{
				return Err(Error::ToolRefused(
					TeamToolRefusal::FileRecipientNotRelated.refused(),
				));
			}
			if let Some(&link_thread) = item_links.get(written) {
				let audience = state
					.runtime
					.queues
					.get(&queue_name)
					.and_then(|q| q.state.items.get(&item_id))
					.and_then(|rec| rec.child_task_id)
					.map(Audience::Item)
					.ok_or_else(|| {
						Error::Conflict("a started Work Queue item has no child Task".into())
					})?;
				teams::post_to_thread(
					access,
					run,
					&sender_subject,
					link_thread,
					text,
					&format!("wq-note:{key}:{link_thread}"),
					state.cause(),
					audience,
				)
				.await?;
			}
			// Archive once. Only the recipients of this note receive a copy,
			// even when the board has other members or a reader is deferred.
			let exchange = if let Some(prepared) = file_exchange {
				Some(
					files::archive(access, f, run, task.id, key, text, prepared, state.cause())
						.await?,
				)
			} else {
				None
			};
			{
				let queue_rt = state.runtime.queues.get_mut(&queue_name).ok_or_else(|| {
					Error::Internal("the Queue journal lacks a Work Queue it routed to".into())
				})?;
				queue_rt
					.update_progress(&item_id, |prog| {
						push_progress_event(
							prog,
							"write_note",
							Some(who.to_owned()),
							(!recipients.is_empty()).then(|| recipients.join(",")),
							Some(written.to_owned()),
							None,
							None,
							Some(text.to_owned()),
						);
						for target in &recipients {
							if item_members.contains(target) {
								if let Some(exchange) = &exchange {
									prog.files
										.entry(target.clone())
										.or_default()
										.push(exchange.clone());
								}
								prog.pending_notices.push(PendingItemNotice {
									recipient: Some(target.clone()),
									messages: vec![
										TeamNotice::BoardNote {
											from: who.to_string(),
											thread: Some(written.to_string()),
										}
										.into(),
										NoticeText::agent(text.to_string()),
									],
									pieces: Vec::new(),
								});
							}
						}
					})
					.ok_or_else(|| {
						Error::Internal("the Queue journal lacks an item progress".into())
					})?;
			}
			deliver_pending_item_work(access, f, state, run, &queue_name, &item_id).await?;
			let mut out = ToolOutcome::TeamAction(TeamActionOutcome::Noted).receipt();
			out["status"] = json!("noted");
			if let Some(prepared) = file_exchange {
				out["drive_archive"] = json!({"job_id": prepared.id, "status": "pending"});
			}
			Ok(out)
		}
		_ => Err(Error::Internal(
			"a queue item operation has no handler".into(),
		)),
	}
}

/// Use the exact request resolved by the caller for the Thread and file checks.
pub(super) async fn answer_external_item_request(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	who: &str,
	target: &teams::ExternalItemTarget,
	text: &str,
) -> Result<(Value, WorkReturnOutcome)> {
	let id = &target.request_id;
	let doc = state
		.runtime
		.queues
		.get(&target.queue)
		.and_then(|q| q.executions.get(&target.item))
		.and_then(|e| e.pinned_document().cloned())
		.unwrap_or_else(|| state.document.clone());
	let queue_rt = state.runtime.queues.get_mut(&target.queue).ok_or_else(|| {
		Error::Internal("the Queue journal lacks a Work Queue it routed to".into())
	})?;
	let recipient = queue_rt
		.executions
		.get(&target.item)
		.and_then(|e| e.participants.get(who))
		.and_then(ItemParticipant::source);
	queue_rt
		.update_progress(&target.item, |prog| -> Result<()> {
			let notices = prog.work.answer_request(&doc, who, id, text).map_err(|e| {
				Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
			})?;
			record_progress_reply(prog, recipient, id, who, run.task_id, Some(run.id), text);
			prog.open_requests.retain(|r| &r.request_id != id);
			push_progress_event(
				prog,
				"work_return",
				Some(who.to_owned()),
				notices.first().and_then(|n| n.recipient.clone()),
				None,
				None,
				Some(id.clone()),
				None,
			);
			for notice in notices {
				if notice.recipient.is_some() {
					prog.pending_notices.push(PendingItemNotice {
						recipient: notice.recipient,
						messages: notice.messages,
						pieces: notice.pieces,
					});
				}
			}
			Ok(())
		})
		.ok_or_else(|| Error::Internal("the Queue journal lacks an item progress".into()))??;
	deliver_pending_item_work(access, f, state, run, &target.queue, &target.item).await?;
	let more = !state.runtime.work.held_requests(who).is_empty()
		|| holds_external_item_request(&state.runtime, who);
	let outcome = WorkReturnOutcome::returned(more);
	Ok((reply_result(id, outcome), outcome))
}

fn reply_result(request_id: &str, outcome: WorkReturnOutcome) -> Value {
	let mut output = ToolOutcome::WorkReturn(outcome).receipt();
	output["status"] = json!("returned");
	output["sent"] = json!(true);
	output["request_id"] = json!(request_id);
	output
}

/// Answer an external `Node` ask initiated by a Work Queue Item.
pub(crate) async fn answer_external_node_ask_in_item(
	state: &mut Saved,
	node_task_id: Uuid,
	seat: &str,
	text: &str,
) -> Result<bool> {
	let mut target = None;
	for (q_name, q_rt) in &state.runtime.queues {
		for (item_id, exec) in &q_rt.executions {
			if let Some(req) = exec
				.open_requests
				.iter()
				.find(|r| r.child_task_id == Some(node_task_id))
			{
				target = Some((
					q_name.clone(),
					item_id.clone(),
					req.request_id.clone(),
					exec.phase.is_terminal(),
				));
				break;
			}
		}
	}
	let Some((q_name, item_id, req_id, is_terminal)) = target else {
		return Ok(false);
	};
	if is_terminal {
		return Ok(true);
	}
	let doc = state
		.runtime
		.queues
		.get(&q_name)
		.and_then(|q| q.executions.get(&item_id))
		.and_then(|e| e.pinned_document().cloned())
		.unwrap_or_else(|| state.document.clone());
	let Some(queue_rt) = state.runtime.queues.get_mut(&q_name) else {
		return Ok(true);
	};
	let recipient = queue_rt
		.executions
		.get(&item_id)
		.and_then(|e| e.participants.get(seat))
		.and_then(ItemParticipant::source);
	let Some(res) = queue_rt.update_progress(&item_id, |prog| -> Result<()> {
		let notices = prog
			.work
			.answer_request(&doc, seat, &req_id, text)
			.map_err(|e| {
				Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
			})?;
		record_progress_reply(prog, recipient, &req_id, seat, node_task_id, None, text);
		prog.open_requests.retain(|r| r.request_id != req_id);
		push_progress_event(
			prog,
			"work_return",
			Some(seat.to_owned()),
			notices.first().and_then(|n| n.recipient.clone()),
			None,
			None,
			Some(req_id),
			Some(text.to_owned()),
		);
		for notice in notices {
			if notice.recipient.is_some() {
				prog.pending_notices.push(PendingItemNotice {
					recipient: notice.recipient,
					messages: notice.messages,
					pieces: notice.pieces,
				});
			}
		}
		Ok(())
	}) else {
		return Ok(true);
	};
	res?;
	Ok(true)
}

/// Check whether an outside persistent Member asking `to` would close a cross-boundary
/// wait cycle with any active Work Queue item.
pub(super) fn check_outside_ask(
	state: &Saved,
	from: &str,
	to: &str,
) -> std::result::Result<(), String> {
	deadlock::check_proposed_outside_ask(state, from, to, None)
}

/// Archive and describe file attachments exchanged inside a Work Queue Item operation.
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_participant_ref(
	doc: &Topology,
	participant_id: &str,
) -> Result<aidash_domain::registry::EntityRef> {
	let participant = doc
		.participants
		.iter()
		.find(|p| p.id() == participant_id)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let raw = match participant {
		Participant::Agent { agent, .. } => agent.as_str(),
		Participant::ExternalAgent { external_agent, .. } => external_agent.as_str(),
		_ => {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
	};
	aidash_domain::registry::EntityRef::parse_short(raw)
		.filter(|reference| !reference.is_latest())
		.ok_or_else(|| Error::Internal("a pinned Participant reference does not parse".into()))
}

fn participant_request(mut instruction: String, incoming: &str, replacement: bool) -> String {
	instruction.push_str("\n\nIncoming Work:\n");
	instruction.push_str(incoming);
	if replacement {
		instruction.push_str("\n\n");
		instruction.push_str(&QueueNotice::ReplacementRun.notice().render());
	}
	instruction
}

/// Words of the item, marked because Aidash's notices stand around them.
fn written(text: &str) -> String {
	Said {
		exchange: None,
		producers: Vec::new(),
		by: Writer::WorkItem,
		text: text.to_owned(),
	}
	.quoted()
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
		 Item Output Folder: {output_dir}\n\n\
		 Task Instruction:\n{}",
		written(&spec.instruction)
	);
	if !spec.inputs.is_empty() {
		text.push_str("\n\nInputs:\n");
		for input in &spec.inputs {
			text.push_str("- ");
			match input {
				aidash_domain::topology::QueueItemInputValue::Text(value) => {
					text.push_str(&written(value))
				}
				aidash_domain::topology::QueueItemInputValue::Media(source) => {
					text.push_str(&json!(source).to_string())
				}
			}
			text.push('\n');
		}
	}
	text.push_str("\nCompletion Criteria (your Goal):\n");
	text.push_str(&written(criteria));
	if !spec.evidence_requirements.is_empty() {
		text.push_str("\nAdditional required evidence for this item: ");
		text.push_str(
			&serde_json::to_string(&spec.evidence_requirements).expect("serializable requirements"),
		);
	}
	text.push_str("\n\n");
	text.push_str(&QueueNotice::ItemTaskTerms.notice().render());
	text.push_str("\n\nTeam Topology: ");
	text.push_str(topology_json);
	text
}

/// The items of a `queue_enqueue` call. `submitted` holds what [`source`] read
/// from the caller's Task Layer when the call names files.
fn parse_enqueue_specs(
	input: &Value,
	submitted: Option<Vec<QueueItemSpec>>,
) -> Result<Vec<QueueItemSpec>> {
	if let Some(items_val) = input.get("items").filter(|v| !v.is_null()) {
		let items = queue_items(items_val.clone())?;
		return listed_items(&items);
	}
	if let Some(source_val) = input.get("source").filter(|v| !v.is_null()) {
		return match serde_json::from_value(source_val.clone())? {
			QueueSource::Items { items } => listed_items(&items),
			QueueSource::Glob { .. } | QueueSource::ManifestPath { .. } => submitted
				.ok_or_else(|| Error::Internal("The Work Queue source was not read".into())),
		};
	}
	Err(Error::ToolRefused(CallRefusal::ItemsOrSource.refused()))
}

fn listed_items(items: &[QueueItemInput]) -> Result<Vec<QueueItemSpec>> {
	if items.is_empty() {
		return Err(Error::ToolRefused(CallRefusal::NoItemsToEnqueue.refused()));
	}
	Ok(items
		.iter()
		.enumerate()
		.map(|(i, item)| normalize_item(item, i))
		.collect())
}

/// Resolve a source the Topology declares, from the Space Base.
async fn resolve_source(
	access: &mut Access,
	f: &Federation,
	thread_id: Uuid,
	source: &QueueSource,
) -> Result<Vec<QueueItemSpec>> {
	match source {
		QueueSource::Items { items } => listed_items(items),
		QueueSource::Glob { glob } => {
			let manifest = load_space_manifest(access, f, thread_id).await?;
			glob_items(glob, || manifest.files().map(|(path, _)| path))
		}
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
		.ok_or_else(|| Error::ToolRefused(CallRefusal::NoScratchFilesForSource.refused()))?;
	let digest = version
		.digest
		.parse()
		.map_err(|_| Error::ToolRefused(CallRefusal::SpaceBaseDigestInvalid.refused()))?;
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
		return Err(Error::ToolRefused(CallRefusal::GlobInvalid.refused()));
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
	regex::Regex::new(&regex).map_err(|e| {
		Error::ToolRefused(
			CallRefusal::SourceUnreadable {
				words: e.to_string(),
			}
			.refused(),
		)
	})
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

/// The `/work` path a source names, without that prefix.
fn work_relative(path: &str) -> &str {
	let trimmed = path.trim().trim_start_matches('/');
	trimmed.strip_prefix("work/").unwrap_or(trimmed)
}

/// One item for each of `paths` that `pattern` matches, in path order.
fn glob_items<'a, I: Iterator<Item = &'a str>>(
	pattern: &str,
	paths: impl Fn() -> I,
) -> Result<Vec<QueueItemSpec>> {
	let regex = compile_glob(pattern)?;
	let mut matches: Vec<String> = paths()
		.filter_map(|path| {
			let rel = path.strip_prefix("work/").unwrap_or(path);
			(regex.is_match(rel) || regex.is_match(path)).then(|| rel.to_owned())
		})
		.collect();
	matches.sort();
	matches.dedup();
	if matches.is_empty() {
		let last = pattern.rsplit('/').next().unwrap_or(pattern);
		let hint = match compile_glob(last) {
			Ok(name) => did_you_mean(paths(), |n| name.is_match(n)),
			Err(_) => String::new(),
		};
		return Err(Error::ToolRefused(
			CallRefusal::GlobMatchesNothing {
				words: format!("{pattern:?} {hint}"),
			}
			.refused(),
		));
	}
	Ok(matches
		.into_iter()
		.enumerate()
		.map(|(i, path)| normalize_item(&QueueItemInput::Shorthand(path), i))
		.collect())
}

fn manifest_missing<'a>(manifest_path: &str, paths: impl Iterator<Item = &'a str>) -> Error {
	let wanted = work_relative(manifest_path);
	let name = wanted.rsplit('/').next().unwrap_or(wanted);
	let hint = did_you_mean(paths, |n| n == name);
	Error::ToolRefused(
		CallRefusal::ManifestNotFound {
			words: format!("{manifest_path:?} {hint}"),
		}
		.refused(),
	)
}

fn manifest_too_large() -> Error {
	Error::ToolRefused(CallRefusal::ManifestTooLarge.refused())
}

/// The items a manifest file lists.
fn manifest_items(bytes: &[u8]) -> Result<Vec<QueueItemSpec>> {
	let raw: Value = serde_json::from_slice(bytes)?;
	let inputs = if raw.is_array() {
		queue_items(raw)?
	} else if let Some(items) = raw.get("items") {
		queue_items(items.clone())?
	} else {
		return Err(Error::ToolRefused(CallRefusal::ManifestNotArray.refused()));
	};
	if inputs.is_empty() {
		return Err(Error::ToolRefused(CallRefusal::ManifestEmpty.refused()));
	}
	listed_items(&inputs)
}

async fn resolve_manifest_path(
	access: &mut Access,
	f: &Federation,
	thread_id: Uuid,
	manifest_path: &str,
) -> Result<Vec<QueueItemSpec>> {
	let relative = work_relative(manifest_path);
	let manifest = load_space_manifest(access, f, thread_id).await?;
	let digest = manifest
		.files()
		.find(|(path, _)| *path == relative)
		.or_else(|| {
			manifest
				.files()
				.find(|(path, _)| path.strip_prefix("work/") == Some(relative))
		})
		.map(|(_, d)| d)
		.ok_or_else(|| manifest_missing(manifest_path, manifest.files().map(|(path, _)| path)))?;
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
		return Err(manifest_too_large());
	}
	manifest_items(&bytes)
}

fn reconciliation_outcome(signal: &ExternalAgentSignal) -> ItemOutcome {
	let (exchange_id, session_id, detail) = match signal {
		ExternalAgentSignal::UnknownDisconnect {
			exchange_id,
			session_id,
			detail,
			..
		} => (Some(*exchange_id), session_id.clone(), detail.clone()),
		ExternalAgentSignal::SignInRequired { .. } => (
			None,
			None,
			"External Agent requires sign-in, but its prompt may already have run.".into(),
		),
		ExternalAgentSignal::ApiKeyRequired { reason, .. }
		| ExternalAgentSignal::ApiKeyRejected { reason, .. }
		| ExternalAgentSignal::AllowanceExhausted { reason, .. }
		| ExternalAgentSignal::SignInDeclined { reason, .. }
		| ExternalAgentSignal::RateLimited { reason, .. } => (
			None,
			None,
			format!("The External Agent's prompt may already have run: {reason}"),
		),
	};
	ItemOutcome::AcpNeedsReconciliation {
		profile: signal.profile().clone(),
		exchange_id,
		session_id,
		detail,
	}
}

/// How a child Task ended, from what the completion recorded: the typed
/// [`ExternalAgentSignal`], the Goal judge's verdict, the Agent's declared
/// outcome, the Harness failure, and the result of the Fold, never the
/// completion's prose or string failure tokens (ADR 0252, ADR 0227 §6).
///
/// - A completion carrying an `external_agent_signal` maps exhaustively to a
///   typed profile-hold, rejection, rate-limit, or disconnect outcome. One whose
///   prompt may have been sent always needs reconciliation, because releasing a
///   hold and retrying both run the prompt again (ADR 0252 §4).
/// - A completion that did not fail carries a terminal Goal verdict `met` (the
///   completion path refuses it otherwise): confirmed success.
/// - A Goal verdict `impossible` or an Agent `could_not` is a logical failure.
/// - A Task Aidash itself ended as failed (`harness_failure`) is an
///   infrastructure failure: the item is retried, up to `MAX_ITEM_ATTEMPTS`.
///
/// ACP allowance outages are driven exclusively from typed
/// [`aidash_domain::WaitingState::ExternalAgentAllowance`] transitions via
/// [`allowance_outage_outcome`].
fn classify_outcome(completion: &Completion) -> ItemOutcome {
	if let Some(signal) = completion.external_agent_signal.as_ref() {
		if signal.recovery() == SignalRecovery::Reconcile {
			return reconciliation_outcome(signal);
		}
		return match signal {
			ExternalAgentSignal::SignInRequired {
				profile,
				credential_generation,
				..
			} => ItemOutcome::AcpSignInRequired {
				profile: profile.clone(),
				credential_generation: *credential_generation,
			},
			ExternalAgentSignal::ApiKeyRequired {
				profile, reason, ..
			} => ItemOutcome::AcpApiKeyRequired {
				profile: profile.clone(),
				reason: reason.clone(),
			},
			ExternalAgentSignal::ApiKeyRejected {
				secret_name,
				owner_scope,
				reason,
				..
			} => {
				let scope = match owner_scope {
					SecretOwnerScope::Personal => "personal",
					SecretOwnerScope::Tenant => "tenant",
				};
				ItemOutcome::LogicalFailure {
					error: format!(
						"External Agent API key '{secret_name}' ({scope}) was rejected: {reason}"
					),
				}
			}
			ExternalAgentSignal::AllowanceExhausted {
				profile,
				resets_at,
				reason,
				..
			} => ItemOutcome::AcpAllowanceExhausted {
				profile: profile.clone(),
				resets_at: *resets_at,
				reason: reason.clone(),
			},
			ExternalAgentSignal::RateLimited {
				retry_after,
				reason,
				..
			} => ItemOutcome::TransientFailure {
				error: match retry_after {
					Some(at) => format!("External Agent rate limited until {at}: {reason}"),
					None => format!("External Agent rate limited: {reason}"),
				},
			},
			ExternalAgentSignal::SignInDeclined { reason, .. } => ItemOutcome::Refused {
				reason: reason.clone(),
			},
			ExternalAgentSignal::UnknownDisconnect { detail, .. } => {
				ItemOutcome::TransientFailure {
					error: format!("External Agent disconnected before the prompt: {detail}"),
				}
			}
		};
	}
	let text = completion.text.as_str();
	if !completion.failed() {
		return ItemOutcome::Completed {
			summary: (!text.trim().is_empty()).then(|| text.to_owned()),
			fold_conflict: fold_conflict(completion),
			acp: None,
		};
	}
	let failure = completion
		.harness_failure
		.as_deref()
		.filter(|reason| !reason.trim().is_empty())
		.unwrap_or(text);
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

/// Derives a typed ACP allowance outage outcome directly from canonical Run state
/// rather than sniffing Completion prose or failure strings (ADR 0227 §6).
pub(crate) fn allowance_outage_outcome(
	profile: ExternalAcpProfileKey,
	state: &aidash_domain::RunState,
	reason: String,
) -> Option<ItemOutcome> {
	match state {
		aidash_domain::RunState::Waiting(wait) => match wait.as_ref() {
			aidash_domain::WaitingState::ExternalAgentAllowance { resets_at, .. } => {
				Some(ItemOutcome::AcpAllowanceExhausted {
					profile,
					resets_at: *resets_at,
					reason,
				})
			}
			_ => None,
		},
		_ => None,
	}
}

/// True only when the item actively holds a Work Queue slot and is eligible for
/// worker Activation (ADR 0226 §4 Prop 4, ADR 0227 §6).
pub(crate) fn item_eligible_for_activation(state: &Saved, queue: &str, item: &str) -> bool {
	state
		.state
		.queues
		.get(queue)
		.is_some_and(|q| !q.state.is_ineligible_for_activation(item))
}

fn outer_edges_policy(store: &Store) -> aidash_domain::topology::journal::AdmissionPolicy {
	aidash_domain::topology::journal::AdmissionPolicy {
		conductor_requests: store.conductor_requests_enabled(),
		image_hold_recovery: store.image_hold_recovery_enabled(),
		journal_outer_edges: store.journal_outer_edges_enabled(),
	}
}

async fn latest_run_for_task(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	task_id: Uuid,
) -> Result<Option<Run>> {
	let run_id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
			.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
			.order_by(Alias::new("id"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	match run_id {
		Some(id) => RunInput::read_run(&mut *tx, id).await.map(Some),
		None => Ok(None),
	}
}

/// Intervention transition delivered by the Card Writer before locking
/// `card_intervention_requests` (preserving ADR 0256 lock order:
/// CardHeads -> TaskExecutions -> SubnodeJournalEvents -> CardInterventionRequests).
pub(crate) struct CardInterventionTransition {
	pub(crate) run_id: Uuid,
	pub(crate) intervention_id: Uuid,
	pub(crate) generation: i64,
	pub(crate) kind: Option<aidash_domain::intervention::Kind>,
	pub(crate) change_kind: String,
	pub(crate) reason: String,
}

fn queue_item_for_run(
	state: &Saved,
	run_id: Uuid,
	task_id: Uuid,
	include_terminal: bool,
) -> Option<(String, String)> {
	for (queue_name, q) in &state.state.queues {
		for (item_id, item) in &q.state.items {
			if !include_terminal && item.status.is_terminal() {
				continue;
			}
			let matches_attempt = q
				.attempts
				.get(item_id)
				.and_then(|m| m.get(&item.attempts))
				.is_some_and(|attempt| attempt.runs.contains_key(&run_id));
			if matches_attempt || item.child_task_id == Some(task_id) {
				return Some((queue_name.clone(), item_id.clone()));
			}
		}
	}
	None
}

fn queue_has_unresolved_system_intervention(
	q: &aidash_domain::topology::work_queue::WorkQueueState,
) -> bool {
	q.items.values().any(|i| {
		!i.status.is_terminal()
			&& i.parked_intervention_id.is_some()
			&& i.parked_intervention_kind.is_some_and(
				aidash_domain::topology::work_queue::InterventionHold::counts_toward_hold,
			) && (!i.slot_parked || !i.resume_authorized)
	})
}

async fn attempt_has_pending_external_operation(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
	attempt_rec: Option<&aidash_domain::topology::journal::AttemptRecord>,
) -> Result<bool> {
	let mut attempt_runs = BTreeSet::from([run_id]);
	if let Some(rec) = attempt_rec {
		attempt_runs.extend(rec.runs.keys().copied());
	}
	let attempt_runs: Vec<Uuid> = attempt_runs.into_iter().collect();
	has_pending_external_operation(tx, &attempt_runs).await
}

/// Lifts the separate Intervention queue hold without cancelling pending items (ADR 0227 §6).
pub(crate) async fn clear_intervention_hold_in_tx(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	reason: String,
) -> Result<()> {
	if !store.journal_outer_edges_enabled() {
		return Ok(());
	}
	let seq = state.state.sequence;
	state
		.change_in_with_policy(
			store,
			tx,
			JournalChange::InterventionHoldCleared {
				queue: queue_name.to_owned(),
				reason,
			},
			format!("intervention-hold-cleared:{queue_name}:{seq}"),
			outer_edges_policy(store),
		)
		.await?;
	let q = sync_queue(state, queue_name)?;
	emit_queue_gauges(&q.state);
	Ok(())
}

/// Synchronizes persisted Run Intervention transitions from the Card Writer into
/// the Subnode Journal: parks safely fenced running items, records distinct
/// Resume authorization on resolved Interventions, and clears the separate
/// Intervention queue hold once no blocking system Intervention remains.
pub(crate) async fn sync_card_interventions_in_tx(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	card: Uuid,
	transitions: &[CardInterventionTransition],
) -> Result<()> {
	if !store.journal_outer_edges_enabled() || transitions.is_empty() {
		return Ok(());
	}
	let Some(mut state) = super::journal::read(&mut *tx, card).await? else {
		return Ok(());
	};
	let mut changed = false;
	for tr in transitions {
		let run = match RunInput::read_run(&mut *tx, tr.run_id).await {
			Ok(run) => run,
			Err(Error::NotFound(_)) => continue,
			Err(err) => return Err(err),
		};
		let include_terminal = tr.change_kind == "resolved";
		let Some((queue_name, item_id)) =
			queue_item_for_run(&state, tr.run_id, run.task_id, include_terminal)
		else {
			continue;
		};
		let Some(item_snapshot) = state
			.state
			.queues
			.get(&queue_name)
			.and_then(|q| q.state.items.get(&item_id))
			.cloned()
		else {
			continue;
		};
		if tr.change_kind == "open" {
			let Some(kind) = tr.kind else {
				continue;
			};
			let trackable = item_snapshot.status == QueueItemStatus::Running
				|| (item_snapshot.status == QueueItemStatus::Pending && item_snapshot.slot_parked);
			let same_intervention = item_snapshot.parked_intervention_id
				== Some(tr.intervention_id)
				&& item_snapshot.parked_intervention_generation == Some(tr.generation);
			let should_park = if !trackable {
				false
			} else if !same_intervention {
				true
			} else if !item_snapshot.slot_parked {
				// Reevaluate safety once leases/ops/siblings clear without
				// emitting duplicate journal events while still unsafe.
				let attempt_rec = state
					.state
					.queues
					.get(&queue_name)
					.and_then(|q| q.attempts.get(&item_id))
					.and_then(|m| m.get(&item_snapshot.attempts))
					.cloned();
				let external_op_pending =
					attempt_has_pending_external_operation(&mut *tx, run.id, attempt_rec.as_ref())
						.await?;
				aidash_domain::topology::journal::evaluate_slot_parking_safety(
					&run,
					&item_snapshot,
					attempt_rec.as_ref(),
					external_op_pending,
					run.lease_owner.is_none(),
				)
				.all_hold()
			} else {
				false
			};
			if should_park {
				let _ = park_paused_item_in_tx(
					store,
					&mut *tx,
					&mut state,
					&queue_name,
					&item_id,
					&run,
					tr.intervention_id,
					tr.generation,
					kind,
					tr.reason.clone(),
					run.lease_owner.is_none(),
				)
				.await?;
				changed = true;
			}
		} else if tr.change_kind == "resolved" {
			if !item_snapshot.status.is_terminal()
				&& item_snapshot.parked_intervention_id == Some(tr.intervention_id)
				&& item_snapshot.parked_intervention_generation == Some(tr.generation)
				&& (!item_snapshot.slot_parked || !item_snapshot.resume_authorized)
			{
				authorize_paused_item_resume_in_tx(
					store,
					&mut *tx,
					&mut state,
					&queue_name,
					&item_id,
					tr.intervention_id,
					tr.generation,
				)
				.await?;
				changed = true;
			}
			let should_clear = state.state.queues.get(&queue_name).is_some_and(|q| {
				q.state.intervention_hold.held
					&& !queue_has_unresolved_system_intervention(&q.state)
			});
			if should_clear {
				clear_intervention_hold_in_tx(
					store,
					&mut *tx,
					&mut state,
					&queue_name,
					format!("Intervention {} resolved", tr.intervention_id),
				)
				.await?;
				changed = true;
			}
		}
	}
	if changed {
		persist_state_in_tx(&mut *tx, card, &mut state).await?;
	}
	Ok(())
}

async fn has_pending_external_operation(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_ids: &[Uuid],
) -> Result<bool> {
	if run_ids.is_empty() {
		return Ok(false);
	}
	use reinhardt::query::{BinOper, Cond, Func, types::PgBinOper};
	let proof = |field: &str| {
		Func::coalesce(vec![
			Expr::col("result")
				.binary(
					BinOper::PgOperator(PgBinOper::JsonGetByIndex),
					Expr::value(field),
				)
				.eq(Expr::value(serde_json::json!(true))),
			Expr::value(false).into(),
		])
	};
	let stopped = proof("termination_confirmed").and(proof("runner_acknowledged"));
	// orm-query-exception: checks JSON result proof fields alongside typed OperationState
	let found: Option<i32> = native::query_scalar(
		&Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("run_id").is_in(run_ids.iter().copied().map(Expr::value)))
			.cond_where(
				Cond::any()
					.add(
						Expr::col("state").is_in(
							[
								aidash_domain::capabilities::operations::OperationState::Prepared,
								aidash_domain::capabilities::operations::OperationState::Submitted,
								aidash_domain::capabilities::operations::OperationState::Running,
								aidash_domain::capabilities::operations::OperationState::Cancelling,
							]
							.map(aidash_domain::capabilities::operations::OperationState::as_str),
						),
					)
					.add(
						Expr::col("state")
							.eq(
								aidash_domain::capabilities::operations::OperationState::Uncertain
									.as_str(),
							)
							.and(stopped.not()),
					),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	if found.is_some() {
		return Ok(true);
	}
	let calls =
		crate::apps::execution::models::Invocation::without_outcome(&mut *tx, run_ids).await?;
	for call in calls {
		if call.outcome == crate::apps::execution::models::LostOutcome::Uncertain
			&& crate::apps::execution::models::HumanRequest::confirmed_outcome(&mut *tx, &call.key)
				.await?
				.is_none()
		{
			return Ok(true);
		}
	}
	Ok(false)
}

/// Records an Intervention on a running Work Queue item, returning its slot
/// ONLY when all four ADR 0227 §6 safety invariants hold. Otherwise keeps the
/// slot occupied while still surfacing the Intervention and feeding the
/// separate system Intervention queue hold.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn park_paused_item_in_tx(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	item_id: &str,
	run: &Run,
	intervention_id: Uuid,
	generation: i64,
	kind: aidash_domain::intervention::Kind,
	reason: String,
	side_effects_fenced: bool,
) -> Result<bool> {
	if !store.journal_outer_edges_enabled() {
		return Ok(false);
	}
	let item = state
		.state
		.queues
		.get(queue_name)
		.and_then(|q| q.state.items.get(item_id))
		.ok_or(Error::NotFound("work queue item".into()))?
		.clone();
	let attempt_rec = state
		.state
		.queues
		.get(queue_name)
		.and_then(|q| q.attempts.get(item_id))
		.and_then(|m| m.get(&item.attempts))
		.cloned();
	let external_op_pending =
		attempt_has_pending_external_operation(tx, run.id, attempt_rec.as_ref()).await?;
	let safety = aidash_domain::topology::journal::evaluate_slot_parking_safety(
		run,
		&item,
		attempt_rec.as_ref(),
		external_op_pending,
		side_effects_fenced,
	);
	let task = item.child_task_id.ok_or(Error::Conflict(
		"Work Queue item has no bound child Task.".into(),
	))?;
	let seq = state.state.sequence;
	state
		.change_in_with_policy(
			store,
			tx,
			JournalChange::InterventionParked {
				queue: queue_name.to_owned(),
				item: item_id.to_owned(),
				attempt: item.attempts,
				task,
				intervention_id,
				generation,
				kind,
				reason,
				safety,
			},
			format!("intervention-park:{queue_name}:{item_id}:g{generation}:{seq}"),
			outer_edges_policy(store),
		)
		.await?;
	let q = sync_queue(state, queue_name)?;
	emit_queue_gauges(&q.state);
	Ok(q.state
		.items
		.get(item_id)
		.is_some_and(|rec| rec.slot_parked))
}

/// Records human Resume authorization for a parked item without allocating a
/// slot or activating the worker (ADR 0227 §6, ADR 0226 §4 Prop 4).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn authorize_paused_item_resume_in_tx(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	item_id: &str,
	intervention_id: Uuid,
	generation: i64,
) -> Result<()> {
	if !store.journal_outer_edges_enabled() {
		return Ok(());
	}
	let item = state
		.state
		.queues
		.get(queue_name)
		.and_then(|q| q.state.items.get(item_id))
		.ok_or(Error::NotFound("work queue item".into()))?
		.clone();
	let task = item.child_task_id.ok_or(Error::Conflict(
		"Work Queue item has no bound child Task.".into(),
	))?;
	let seq = state.state.sequence;
	state
		.change_in_with_policy(
			store,
			tx,
			JournalChange::InterventionResumeAuthorized {
				queue: queue_name.to_owned(),
				item: item_id.to_owned(),
				attempt: item.attempts,
				task,
				intervention_id,
				generation,
			},
			format!("intervention-resume-auth:{queue_name}:{item_id}:g{generation}:{seq}"),
			outer_edges_policy(store),
		)
		.await?;
	let q = sync_queue(state, queue_name)?;
	emit_queue_gauges(&q.state);
	Ok(())
}

/// Releases a single item from a scoped ACP `SharedOutageHold`, preserving
/// ADR 0187 reset-vs-new-Task-input continuation semantics.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn release_acp_outage_in_tx(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	item_id: &str,
	attempt: u32,
	dependency_scope: String,
	generation: u64,
	continuation: aidash_domain::topology::work_queue::OutageContinuation,
) -> Result<()> {
	if !store.journal_outer_edges_enabled() {
		return Ok(());
	}
	let seq = state.state.sequence;
	state
		.change_in_with_policy(
			store,
			tx,
			JournalChange::HoldReleased {
				queue: queue_name.to_owned(),
				sign_in: false,
				dependency_scope: Some(dependency_scope),
				item: Some(item_id.to_owned()),
				attempt: Some(attempt),
				generation: Some(generation),
				continuation: Some(continuation),
			},
			format!("hold-released:{queue_name}:{item_id}:a{attempt}:g{generation}:{seq}"),
			outer_edges_policy(store),
		)
		.await?;
	let q = sync_queue(state, queue_name)?;
	emit_queue_gauges(&q.state);
	Ok(())
}

/// Lock order: Card, Run, profile, wait rows. A hold's outcome is told to the
/// Conductor in the same transaction, so its Run is locked before the others.
async fn lock_conductor_run(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &Saved,
) -> Result<()> {
	let Some(conductor) = state.runtime.conductor else {
		return Ok(());
	};
	match crate::apps::execution::models::HumanRequest::require_active_run(tx, conductor).await {
		// An ended Conductor needs no lock: nothing is told to it.
		Ok(()) | Err(Error::Conflict(_)) => Ok(()),
		Err(error) => Err(error),
	}
}

/// What became of a refused item when the Card Writer turned to its account.
enum ProfileHoldOpening {
	/// The item waits on the Journal.
	Held(Box<aidash_domain::topology::work_queue::ProfileHoldRecord>),
	/// The refusal is out of date, so the item runs again.
	Renewed,
	/// A person already declined the sign-in the item asked for.
	Declined { reason: String },
}

/// Register a Work Queue item/participant wait with the Profile Coordinator
/// and append a non-destructive `JournalChange::ProfileHoldOpened` under the
/// caller's Card lock without cancelling healthy sibling Participants (ADR 0252).
///
/// `seat_run` is the refused Run, which may have joined a sign-in already.
#[allow(clippy::too_many_arguments)]
async fn open_acp_profile_hold_in_tx(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	participant: Option<&str>,
	seat_run: Option<Uuid>,
	outcome: &ItemOutcome,
) -> Result<ProfileHoldOpening> {
	use external_agent_profiles::{
		SignInHoldJoin, WaitSubscriptionTarget, open_or_join_allowance_outage,
		open_or_join_api_key_hold, open_or_join_sign_in,
	};
	if state.stream.is_none() {
		return Err(Error::Internal("Missing Subnode stream".into()));
	}
	lock_conductor_run(&mut **tx, state).await?;
	if let ItemOutcome::AcpSignInRequired { profile, .. } = outcome
		&& let Some(run) = seat_run
	{
		use aidash_domain::external_agent::ProfileHoldResolution;
		match external_agent_profiles::take_seat_sign_in(&mut **tx, profile, run).await? {
			Some(ProfileHoldResolution::Declined { reason }) => {
				return Ok(ProfileHoldOpening::Declined { reason });
			}
			Some(ProfileHoldResolution::Released { .. } | ProfileHoldResolution::Trial { .. }) => {
				return Ok(ProfileHoldOpening::Renewed);
			}
			Some(ProfileHoldResolution::Expired { .. }) | None => {}
		}
	}
	let run_id = seat_run.or(state.runtime.conductor);
	let attempt = item_attempt(state, queue_name, item_id);
	let target = WaitSubscriptionTarget {
		run_id,
		card_thread_id: Some(root_thread_id),
		queue_name: Some(queue_name.to_owned()),
		item_id: Some(item_id.to_owned()),
		attempt: Some(attempt),
		participant: participant.map(str::to_owned),
		..WaitSubscriptionTarget::default()
	};
	let external_agent_profiles::HoldJoin {
		hold,
		is_new_hold,
		subscription,
	} = match outcome {
		ItemOutcome::AcpSignInRequired {
			profile,
			credential_generation,
		} => match open_or_join_sign_in(&mut **tx, profile, *credential_generation, target).await? {
			SignInHoldJoin::StaleGeneration { .. } => return Ok(ProfileHoldOpening::Renewed),
			SignInHoldJoin::Opened(joined) => joined,
		},
		ItemOutcome::AcpApiKeyRequired {
			profile, reason, ..
		} => open_or_join_api_key_hold(&mut **tx, profile, reason, target).await?,
		ItemOutcome::AcpAllowanceExhausted {
			profile,
			resets_at,
			reason,
		} => {
			open_or_join_allowance_outage(&mut **tx, profile, *resets_at, reason, run_id, target)
				.await?
		}
		_ => return Ok(ProfileHoldOpening::Renewed),
	};
	state
		.change_in(
			store,
			&mut **tx,
			JournalChange::ProfileHoldOpened {
				queue: queue_name.to_owned(),
				hold: hold.clone(),
				item: Some(item_id.to_owned()),
				attempt: Some(attempt),
				participant: participant.map(str::to_owned),
			},
			format!(
				"profile-hold-opened:{}:{}:{queue_name}:{item_id}:a{attempt}:{}:{subscription}",
				hold.hold_id,
				hold.hold_generation,
				participant.unwrap_or("item")
			),
		)
		.await?;
	state.runtime.last_change_at = state.state.last_change_at;
	let _ = sync_queue(state, queue_name)?;
	if is_new_hold {
		store
			.event(
				tx,
				Some(root_thread_id),
				"work_queue.profile_hold_opened",
				json!({
					"queue": queue_name,
					"item_id": item_id,
					"hold_id": hold.hold_id,
					"hold_generation": hold.hold_generation,
					"kind": hold.kind,
					"profile": hold.profile,
					"reason": hold.reason,
					"resets_at": hold.resets_at,
				}),
			)
			.await?;
	}
	Ok(ProfileHoldOpening::Held(Box::new(hold)))
}

/// The place of a direct External Agent seat in its Work Queue item, under the
/// Card lock.
pub(crate) struct SeatItem {
	root: Uuid,
	state: Saved,
	queue: String,
	item: String,
	participant: String,
}

impl SeatItem {
	/// `None` for a seat that works outside a Work Queue.
	pub(crate) async fn lock(access: &mut Access, run: &Run) -> Result<Option<Self>> {
		let Some(root) = teams::parent_thread(access, run.thread_id).await? else {
			return Ok(None);
		};
		teams::require_open_root(access, root).await?;
		let Some(state) = super::saved(access, root).await? else {
			return Ok(None);
		};
		Ok(
			participant_location(&state.runtime, run.task_id).map(|(queue, item, participant)| {
				Self {
					root,
					state,
					queue,
					item,
					participant,
				}
			}),
		)
	}

	/// The Run waits for a person, who has to say what happened to its last prompt.
	/// The item gives its slot back, unless another participant still works, so other
	/// items go on meanwhile (ADR 0252 §4).
	pub(crate) async fn wait_for_reconciliation(
		mut self,
		store: &Store,
		access: &mut Access,
		request: Uuid,
		reason: &str,
	) -> Result<()> {
		let change = JournalChange::ItemReconciliationOpened {
			queue: self.queue.clone(),
			item: self.item.clone(),
			attempt: item_attempt(&self.state, &self.queue, &self.item),
			participant: self.participant.clone(),
			request,
			reason: reason.to_owned(),
		};
		self.save(store, access, change, format!("reconcile-opened:{request}"))
			.await
	}

	/// A person answered `request`. Returns whether the item has its slot: only then
	/// may the Run go on. Otherwise the queue lets the item in again like any other
	/// waiting item, so its concurrency limit holds.
	pub(crate) async fn reconciled(
		mut self,
		store: &Store,
		access: &mut Access,
		request: Uuid,
	) -> Result<bool> {
		let waits = self
			.state
			.state
			.queues
			.get(&self.queue)
			.and_then(|queue| queue.state.items.get(&self.item))
			.is_some_and(|item| item.unreconciled.contains(&request));
		if waits {
			let change = JournalChange::ItemReconciliationClosed {
				queue: self.queue.clone(),
				item: self.item.clone(),
				attempt: item_attempt(&self.state, &self.queue, &self.item),
				request,
			};
			self.save(store, access, change, format!("reconcile-closed:{request}"))
				.await?;
		}
		Ok(self
			.state
			.runtime
			.queues
			.get(&self.queue)
			.and_then(|queue| queue.state.items.get(&self.item))
			.is_some_and(|item| {
				// A sibling that still works kept the slot, also while others wait.
				item.status == QueueItemStatus::Running || item.keeps_slot
			}))
	}

	async fn save(
		&mut self,
		store: &Store,
		access: &mut Access,
		change: JournalChange,
		key: String,
	) -> Result<()> {
		self.state
			.change_in(store, &mut **access.tx, change, key)
			.await?;
		self.state.runtime.last_change_at = self.state.state.last_change_at;
		emit_queue_gauges(&sync_queue(&mut self.state, &self.queue)?.state);
		persist_state_in_tx(&mut **access.tx, self.root, &mut self.state).await
	}
}

/// The account signed in again while the item ran, so no hold opens and nobody
/// would wake the item. It is retried like any other unsent work.
fn credentials_renewed() -> ItemOutcome {
	ItemOutcome::TransientFailure {
		error: "The External Agent account signed in again; retrying the item.".into(),
	}
}

/// Before the worker fences its final answer, return an omitted loop decision
/// as a new input. Settlement rechecks the choice against the Journal.
pub(crate) async fn request_missing_pass(
	store: &Store,
	tx: &mut native::Transaction,
	run: &Run,
) -> Result<bool> {
	let Some(item_root) = work_queue_signals::queue_item_root(tx, run.task_id).await? else {
		return expert::request_missing_replies(store, tx, run).await;
	};
	let card = super::requests::parent_card(&mut **tx, run.thread_id).await?;
	let Some(card) = card else {
		return Ok(false);
	};
	let Some(state) = super::journal::read(&mut **tx, card).await? else {
		return Ok(false);
	};
	let tenant = &state
		.stream
		.as_ref()
		.ok_or_else(|| Error::Internal("a Work Queue has no Work Stream".into()))?
		.tenant;
	let max_rounds = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		&mut **tx, tenant,
	)
	.await?;

	// Case A (#1536): Participant child Task inside an isolated ItemExecution.
	if let Some((queue_name, item_id, participant_name)) =
		participant_location(&state.runtime, run.task_id)
	{
		let Some(queue_rt) = state.runtime.queues.get(&queue_name) else {
			return Ok(false);
		};
		let Some(exec) = queue_rt.executions.get(&item_id) else {
			return Ok(false);
		};
		if queue_rt
			.state
			.items
			.get(&item_id)
			.is_some_and(|item| item.status.is_terminal())
		{
			return Ok(false);
		}
		let pinned_doc = exec.pinned_document().unwrap_or(&state.document);
		if missing_loop_choice_for_participant(
			exec,
			pinned_doc,
			&participant_name,
			u64::from(max_rounds),
		)
		.is_none()
		{
			return Ok(false);
		}
		deliver_item_notice_in(
			store,
			tx,
			run.thread_id,
			run.id,
			"system",
			&QueueNotice::LoopChoiceOwed.notice().render(),
			&format!(
				"{}queue-choice:{}:{}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX,
				run.id,
				run.observed_input_seq
			),
			None,
			state.cause(),
		)
		.await?;
		return Ok(true);
	}

	// Case B (legacy single-task item): Item Task itself holds a Run.
	if item_root != run.task_id {
		return Ok(false);
	}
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
	if state
		.runtime
		.work
		.check_queue_pass(
			&state.document,
			&item.entry,
			&item.item_id,
			None,
			u64::from(max_rounds),
		)
		.is_ok()
	{
		return Ok(false);
	}
	deliver_item_notice_in(
		store,
		tx,
		run.thread_id,
		run.id,
		"system",
		&QueueNotice::LoopChoiceOwed.notice().render(),
		&format!(
			"{}queue-choice:{}:{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			run.id,
			run.observed_input_seq
		),
		None,
		state.cause(),
	)
	.await?;
	Ok(true)
}

async fn return_item_for_capacity_in_tx(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	trigger_task_id: Uuid,
) -> Result<()> {
	use crate::apps::execution::repositories::task_pods::waits;

	let item_task = state.state.queues[queue_name].state.items[item_id]
		.child_task_id
		.ok_or_else(|| Error::Conflict("Work Queue capacity return lost its Item Task".into()))?;
	let mut tasks_to_clear = vec![trigger_task_id, item_task];
	if let Some(exec) = state
		.runtime
		.queues
		.get(queue_name)
		.and_then(|q| q.executions.get(item_id))
	{
		tasks_to_clear.extend(exec.participants.values().map(|p| p.task));
		tasks_to_clear.extend(exec.open_requests.iter().filter_map(|r| r.child_task_id));
	}
	tasks_to_clear.sort_unstable();
	tasks_to_clear.dedup();
	for id in tasks_to_clear {
		waits::clear(tx, id).await?;
	}

	if state.stream.is_none() {
		return Err(Error::Internal("Missing Subnode stream".into()));
	}
	state
		.change_in(
			store,
			&mut **tx,
			JournalChange::Settled {
				queue: queue_name.to_owned(),
				item: item_id.to_owned(),
				task: item_task,
				outcome: JournalOutcome::CapacityReturned,
			},
			format!("settled:{trigger_task_id}"),
		)
		.await?;
	state.runtime.last_change_at = state.state.last_change_at;
	emit_queue_gauges(&sync_queue(state, queue_name)?.state);
	if let Some(queue_rt) = state.runtime.queues.get_mut(queue_name) {
		queue_rt.update_progress(item_id, reset_progress_for_capacity_return);
	}
	store
		.event(
			tx,
			Some(root_thread_id),
			"work_queue.item_capacity_returned",
			json!({
				"queue": queue_name,
				"item_id": item_id,
				"task_id": trigger_task_id,
			}),
		)
		.await?;
	persist_state_in_tx(&mut **tx, root_thread_id, state).await?;
	Ok(())
}

/// Erase the future across the recursive boundary where a completed Task
/// can complete another Task belonging to the same Card.
pub(crate) fn settle_in_tx<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
	task: &'a Task,
	completion: Option<&'a Completion>,
) -> futures_util::future::BoxFuture<'a, Result<()>> {
	Box::pin(settle_in_tx_inner(store, tx, task, completion))
}

// During Fold the judge owns all child completions on the current Journal
// sequence. The Item Task must still settle and deliver downstream.
fn settlement_already_owned(phase: ItemPhase, participant: bool) -> bool {
	phase.is_terminal() || (participant && phase == ItemPhase::AwaitingFold)
}

async fn record_item_task_end(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	queue: &str,
	item: &str,
	task: &Task,
) -> Result<()> {
	if task.status.is_terminal()
		&& let Some(current) = state.state.current_attempt(queue, item)
		&& current.item_task == task.id
		&& !current.item_task_ended
	{
		let attempt = current.attempt;
		state
			.change_in(
				store,
				tx,
				JournalChange::ItemTaskEnded {
					queue: queue.into(),
					item: item.into(),
					attempt,
					task: task.id,
				},
				format!("item-task-ended:{}", task.id),
			)
			.await?;
	}
	Ok(())
}

struct WaveSource<'a> {
	root_thread_id: Uuid,
	queue_name: &'a str,
	item_id: &'a str,
	task_id: Uuid,
}

async fn publish_wave_pass(
	store: &Store,
	tx: &mut native::Transaction,
	state: &mut Saved,
	source: WaveSource<'_>,
	content: &[NoticeText],
	pass: aidash_domain::topology::team::PassResult,
) -> Result<()> {
	let WaveSource {
		root_thread_id,
		queue_name,
		item_id,
		task_id,
	} = source;
	let pass_producer = item_producer_run(state, queue_name, item_id);
	for link in pass.destinations.keys() {
		let thread = *state
			.runtime
			.links
			.get(link)
			.ok_or_else(|| Error::Internal("a routed link has no Thread".into()))?;
		let pass_key = format!("queue-pass:{root_thread_id}:{queue_name}:{item_id}:{thread}");
		Message::publish_message(
			&mut **tx,
			NewMessage {
				thread,
				sender: "system",
				content: &render_texts(content),
				key: Some(&pass_key),
				publisher: Publisher::notice(content, pass_producer),
				cause: state.cause(),
			},
			teams::card_link_audience(thread),
		)
		.await?;
	}
	for (i, stop) in pass.ceilings_reached.into_iter().enumerate() {
		let thread = *state
			.runtime
			.links
			.get(&stop.thread)
			.ok_or_else(|| Error::Internal("a routed link has no Thread".into()))?;
		let stopped = stop.notice();
		let notice = stopped.notice().render();
		let key = format!("queue-wave-ceiling:{root_thread_id}:{queue_name}:{item_id}:{i}");
		Message::publish_message(
			&mut **tx,
			NewMessage {
				thread,
				sender: "system",
				content: &notice,
				key: Some(&key),
				publisher: Publisher::System,
				cause: state.cause(),
			},
			teams::card_link_audience(thread),
		)
		.await?;
		if let Some(conductor) = state.runtime.conductor {
			notify_run_caused(
				store,
				tx,
				conductor,
				&[stopped.into()],
				format!("{}{key}", aidash_domain::run_input::TEAM_NOTICE_PREFIX),
				state.cause(),
			)
			.await?;
		}
	}
	let _ = enqueue_pass_notices(store, tx, state, &pass.notices, task_id, None, None, &[]).await?;
	outbox::deliver_or_defer_pass_notices(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		pass.notices,
	)
	.await
}

async fn settle_in_tx_inner(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	task: &Task,
	completion: Option<&Completion>,
) -> Result<()> {
	use crate::apps::execution::repositories::task_pods::waits;
	if completion.is_none() && waits::returned_reason(tx, task.id).await?.is_none() {
		return Ok(());
	}
	let card_thread = super::requests::parent_card(&mut **tx, task.thread_id).await?;
	// The Subnode of an Item Task and the Threads of its Participants are all
	// nested in the Thread that has the team's journal. Only an Item Task that
	// is in that Thread itself has no `card_thread_id` to follow.
	let root_thread_id = if let Some(card) = card_thread {
		card
	} else if work_queue_signals::queue_item_root(tx, task.id).await? == Some(task.id) {
		task.thread_id
	} else {
		waits::clear(tx, task.id).await?;
		return Ok(());
	};
	// Capacity return can enter without Store::complete_in's Card guard.
	if super::settlement::lock_card_thread(tx, root_thread_id)
		.await?
		.is_none()
	{
		waits::clear(tx, task.id).await?;
		return Ok(());
	}
	let Some(mut state) = super::journal::read(&mut **tx, root_thread_id).await? else {
		waits::clear(tx, task.id).await?;
		return Ok(());
	};
	if follow_up::on_task_settled(store, tx, &mut state, root_thread_id, task, completion).await? {
		waits::clear(tx, task.id).await?;
		return Ok(());
	}
	let participant_loc = participant_location(&state.runtime, task.id);
	let item_loc = if participant_loc.is_none() {
		item_task_location(&state.runtime, task.id)
	} else {
		None
	};
	let Some((queue_name, item_id)) = participant_loc
		.as_ref()
		.map(|(q, i, _)| (q.clone(), i.clone()))
		.or(item_loc)
	else {
		waits::clear(tx, task.id).await?;
		return Ok(());
	};

	// A returned attempt can still appear in the execution projection
	// until the next dispatch. A late callback may only affect its own seat.
	if let Some((_, _, participant)) = &participant_loc
		&& !state
			.state
			.current_attempt(&queue_name, &item_id)
			.is_some_and(|attempt| {
				state.state.queues[&queue_name].state.items[&item_id].child_task_id
					== Some(attempt.item_task)
					&& attempt
						.participants
						.get(participant)
						.is_some_and(|seat| seat.task == task.id)
			}) {
		waits::clear(tx, task.id).await?;
		return Ok(());
	}
	let item_already_terminal = state
		.runtime
		.queues
		.get(&queue_name)
		.and_then(|q| q.state.items.get(&item_id))
		.is_none_or(|rec| rec.status.is_terminal());
	let skip_callback = state
		.runtime
		.queues
		.get(&queue_name)
		.and_then(|q| q.executions.get(&item_id))
		.is_some_and(|exec| {
			exec.held_image_reader.is_some()
				|| settlement_already_owned(exec.phase, participant_loc.is_some())
		});
	if item_already_terminal || skip_callback {
		waits::clear(tx, task.id).await?;
		return Ok(());
	}

	if participant_loc.is_none() {
		Box::pin(record_item_task_end(
			store,
			tx,
			&mut state,
			&queue_name,
			&item_id,
			task,
		))
		.await?;
	}

	// The Task waited out the Pod capacity deadline: its item goes back to the
	// queue as "capacity" without counting an attempt or tripping the circuit
	// breaker, and its next dispatch works on a fresh Task (#1503 decision 11).
	let row = &state.state.queues[&queue_name].state.items[&item_id];
	let may_return = row.child_task_id.is_some()
		&& (row.status == QueueItemStatus::Running
			|| state
				.state
				.current_attempt(&queue_name, &item_id)
				.is_some_and(|a| a.can_return_delivery_capacity(row, Some(task.id))));
	if task.status != TaskStatus::Cancelled
		&& waits::take_returned(tx, task.id).await?
		&& may_return
	{
		Box::pin(return_item_for_capacity_in_tx(
			store,
			tx,
			&mut state,
			root_thread_id,
			&queue_name,
			&item_id,
			task.id,
		))
		.await?;
		return Ok(());
	}

	let Some(completion) = completion else {
		waits::clear(tx, task.id).await?;
		return Ok(());
	};

	// Case A: A Participant child Task inside an Item Execution finished or failed.
	if let Some((_, _, participant_name)) = participant_loc {
		// A repeated terminal transition must not consume the next attempt
		// before the evaluator has replaced the failed Task.
		if state.runtime.queues[&queue_name].executions[&item_id].participants[&participant_name]
			.status == ItemParticipantStatus::RetryPending
		{
			return Ok(());
		}
		state.runtime.last_change_at = Some(Utc::now());
		let mut outcome = classify_outcome(completion);
		if let Some(
			signal @ ExternalAgentSignal::AllowanceExhausted {
				profile, reason, ..
			},
		) = completion.external_agent_signal.as_ref()
			&& signal.recovery() != SignalRecovery::Reconcile
			&& let Some(run_id) = state
				.runtime
				.queues
				.get(&queue_name)
				.and_then(|q| q.executions.get(&item_id))
				.and_then(|e| e.participants.get(&participant_name))
				.and_then(|p| p.run)
		{
			match RunInput::read_run(&mut **tx, run_id).await {
				Ok(run) => {
					if let Some(typed) =
						allowance_outage_outcome(profile.clone(), &run.state, reason.clone())
					{
						outcome = typed;
					}
				}
				Err(Error::NotFound(_)) => {}
				Err(err) => return Err(err),
			}
		}

		if completion.failed() {
			let cancelled = task.status == TaskStatus::Cancelled
				|| completion
					.harness_failure
					.as_deref()
					.is_some_and(|r| r.to_ascii_lowercase().contains("cancel"));
			if cancelled {
				Box::pin(cancel_item_in_tx(
					store,
					tx,
					&mut state,
					root_thread_id,
					&queue_name,
					&item_id,
					"Item Participant task was cancelled.",
				))
				.await?;
			} else {
				match outcome {
					ItemOutcome::TransientFailure { error } => {
						let part_attempts = state
							.runtime
							.queues
							.get(&queue_name)
							.and_then(|q| q.executions.get(&item_id))
							.and_then(|e| e.participants.get(&participant_name))
							.map_or(MAX_ITEM_ATTEMPTS, |p| p.attempts);
						if part_attempts < MAX_ITEM_ATTEMPTS {
							let wait_reason = Some(format!(
								"Retrying after transient failure ({part_attempts}/{MAX_ITEM_ATTEMPTS})"
							));
							journal_item_participant_updated(
								store,
								&mut **tx,
								&mut state,
								&queue_name,
								&item_id,
								&participant_name,
								ItemParticipantStatus::RetryPending,
								wait_reason,
								"transient-retry",
							)
							.await?;
							if let Some(queue_rt) = state.runtime.queues.get_mut(&queue_name) {
								queue_rt.update_progress(&item_id, |prog| {
									push_progress_event(
										prog,
										"retry_scheduled",
										Some(participant_name),
										None,
										None,
										None,
										None,
										Some(error),
									);
								});
							}
						} else {
							Box::pin(fail_item_in_tx(
								store,
								tx,
								&mut state,
								root_thread_id,
								&queue_name,
								&item_id,
								&format!(
									"Item failed after {part_attempts} attempts at {participant_name}: {error}"
								),
								false,
							))
							.await?;
						}
					}
					acp @ (ItemOutcome::AcpSignInRequired { .. }
					| ItemOutcome::AcpApiKeyRequired { .. }
					| ItemOutcome::AcpAllowanceExhausted { .. }) => {
						let participant_run = state
							.runtime
							.queues
							.get(&queue_name)
							.and_then(|q| q.executions.get(&item_id))
							.and_then(|e| e.participants.get(&participant_name))
							.and_then(|p| p.run);
						let opened = Box::pin(open_acp_profile_hold_in_tx(
							store,
							tx,
							&mut state,
							root_thread_id,
							&queue_name,
							&item_id,
							Some(&participant_name),
							participant_run,
							&acp,
						))
						.await?;
						match opened {
							ProfileHoldOpening::Held(hold) => {
								if let Some(conductor) = state.runtime.conductor {
									notify_run_caused(
										store,
										tx,
										conductor,
										&[
											QueueNotice::ProfileHold {
												queue: queue_name.to_string(),
												item: item_id.to_string(),
												profile: hold.profile.scope_key().to_string(),
											}
											.into(),
											NoticeText::unrecorded(hold.reason.to_string()),
										],
										format!(
											"{}profile-hold:{}:{}",
											aidash_domain::run_input::TEAM_NOTICE_PREFIX,
											hold.hold_id,
											hold.hold_generation
										),
										state.cause(),
									)
									.await?;
								}
							}
							ProfileHoldOpening::Renewed => {
								journal_item_participant_updated(
									store,
									&mut **tx,
									&mut state,
									&queue_name,
									&item_id,
									&participant_name,
									ItemParticipantStatus::RetryPending,
									Some(
										"Credential generation already advanced; retrying item."
											.into(),
									),
									"acp-stale-generation",
								)
								.await?;
							}
							ProfileHoldOpening::Declined { reason } => {
								Box::pin(end_failed_item_in_tx(
									store,
									tx,
									&mut state,
									root_thread_id,
									&queue_name,
									&item_id,
									JournalOutcome::Refused(reason.clone()),
									&reason,
									false,
								))
								.await?;
							}
						}
					}
					acp @ ItemOutcome::AcpNeedsReconciliation { .. } => {
						let reason = match &acp {
							ItemOutcome::AcpNeedsReconciliation {
								profile,
								exchange_id,
								session_id,
								detail,
							} => {
								tracing::warn!(
									?exchange_id,
									?session_id,
									harness = profile.harness.as_str(),
									requester = %profile.requester_subject,
									"External Agent failed with uncertain outcome; awaiting reconciliation"
								);
								detail.clone()
							}
							_ => unreachable!(),
						};
						if state.stream.is_none() {
							return Err(Error::Internal("Missing Subnode stream".into()));
						}
						if let Some(item_task) = state
							.state
							.queues
							.get(&queue_name)
							.and_then(|q| q.state.items.get(&item_id))
							.filter(|rec| rec.status == QueueItemStatus::Running)
							.and_then(|rec| rec.child_task_id)
						{
							state
								.change_in(
									store,
									&mut **tx,
									JournalChange::Settled {
										queue: queue_name.clone(),
										item: item_id.clone(),
										task: item_task,
										outcome: JournalOutcome::from(acp),
									},
									format!("settled:acp:{queue_name}:{item_id}:{}", task.id),
								)
								.await?;
							state.runtime.last_change_at = state.state.last_change_at;
							let _ = sync_queue(&mut state, &queue_name)?;
						}
						journal_item_phase(
							store,
							&mut **tx,
							&mut state,
							&queue_name,
							&item_id,
							ItemPhase::WaitingForRecovery,
							"acp-recovery",
						)
						.await?;
						journal_item_participant_updated(
							store,
							&mut **tx,
							&mut state,
							&queue_name,
							&item_id,
							&participant_name,
							ItemParticipantStatus::RetryPending,
							Some(reason.clone()),
							"acp-recovery",
						)
						.await?;
						if let Some(conductor) = state.runtime.conductor {
							notify_run_caused(
								store,
								tx,
								conductor,
								&[
									QueueNotice::RecoveryNeeded {
										queue: queue_name.to_string(),
										item: item_id.to_string(),
									}
									.into(),
									NoticeText::unrecorded(reason.to_string()).with_producers(
										item_authors(&state, &queue_name, &item_id),
									),
								],
								format!(
									"{}reconcile:{}",
									aidash_domain::run_input::TEAM_NOTICE_PREFIX,
									task.id
								),
								state.cause(),
							)
							.await?;
						}
					}
					ItemOutcome::LogicalFailure { error } => {
						Box::pin(fail_item_in_tx(
							store,
							tx,
							&mut state,
							root_thread_id,
							&queue_name,
							&item_id,
							&error,
							false,
						))
						.await?;
					}
					ItemOutcome::Refused { reason } => {
						Box::pin(end_failed_item_in_tx(
							store,
							tx,
							&mut state,
							root_thread_id,
							&queue_name,
							&item_id,
							JournalOutcome::Refused(reason.clone()),
							&reason,
							false,
						))
						.await?;
					}
					ItemOutcome::Completed { .. } => {}
				}
			}
		} else {
			// Normal Participant Run completion: check if Host Return (#1524) applies.
			let tenant = &state
				.stream
				.as_ref()
				.ok_or_else(|| Error::Internal("a Work Queue has no Work Stream".into()))?
				.tenant;
			let max_rounds =
				crate::apps::identity::repositories::execution_settings::topology_max_rounds(
					&mut **tx, tenant,
				)
				.await?;
			let pinned_doc = state
				.runtime
				.queues
				.get(&queue_name)
				.and_then(|q| q.executions.get(&item_id))
				.and_then(|e| e.pinned_document().cloned())
				.unwrap_or_else(|| state.document.clone());
			let members = queue_members_in_doc(&pinned_doc, &queue_name).unwrap_or_default();

			let mut host_return_error: Option<String> = None;
			let mut part_update: Option<(ItemParticipantStatus, Option<String>)> = None;
			let mut next_phase: Option<ItemPhase> = None;
			let exec_ro = state
				.runtime
				.queues
				.get(&queue_name)
				.and_then(|q| q.executions.get(&item_id))
				.cloned();
			if let Some(exec_ro) = exec_ro {
				if readings::waiting(&exec_ro, &participant_name) {
					// A normal completion can never publish or replace a missing private draft.
					part_update = Some((ItemParticipantStatus::RetryPending, None));
				} else if let Some(status) = status_without_host_return(&exec_ro, &participant_name)
				{
					if status == ItemParticipantStatus::Completed
						&& let Some(queue) = state.runtime.queues.get_mut(&queue_name)
					{
						let source = exec_ro
							.participants
							.get(&participant_name)
							.and_then(ItemParticipant::source);
						queue.update_progress(&item_id, |prog| {
							prog.record_closing_words(source, &participant_name, &completion.text);
						});
					}
					let wait_reason = (status != ItemParticipantStatus::Completed)
						.then(|| {
							exec_ro
								.participants
								.get(&participant_name)
								.and_then(|p| p.wait_reason.clone())
						})
						.flatten();
					part_update = Some((status, wait_reason));
				} else if completion.text.trim().is_empty() {
					host_return_error = Some(format!(
						"Participant {participant_name} ended without returning/passing work and produced empty output."
					));
				} else {
					let origin = exec_ro
						.participants
						.get(&participant_name)
						.and_then(ItemParticipant::source);
					let author = exec_ro
						.participants
						.get(&participant_name)
						.and_then(|participant| participant.run);
					let (err_out, upd_out) = state
						.runtime
						.queues
						.get_mut(&queue_name)
						.and_then(|q| {
							q.update_progress(&item_id, |prog| {
								let mut host_err: Option<String> = None;
								let mut part_upd: Option<(ItemParticipantStatus, Option<String>)> =
									None;
								let held = prog.work.held_requests(&participant_name);
								if matches!(aidash_domain::topology::team::resolve_reply(None,prog.work.ready_origins(&participant_name,None)),Err(aidash_domain::topology::team::ReplyRefusal::Ambiguous)) {
									host_err = Some(format!(
										"Ambiguous Host Return for {participant_name}: holds multiple open requests without request_id."
									));
								} else if held.first().is_some_and(|h|h.asker.is_some()) {
									match prog.work.answer(
										&pinned_doc,
										&participant_name,
										&completion.text,
									) {
										Ok(notices) => {
											let rid = held[0].request_id.clone();
											if let Some(id) = &rid {
												prog.open_requests.retain(|r| r.request_id != *id);
											} else {
												prog.open_requests
													.retain(|r| r.target != participant_name);
											}
											record_progress_output(
												prog,
												origin,
												&participant_name,
												completion.text.clone(),
											);
											push_progress_event(
												prog,
												"host_return",
												Some(participant_name.clone()),
												held[0].asker.clone(),
												None,
												None,
												rid,
												Some(completion.text.clone()),
											);
											for mut notice in notices {
												if notice.recipient.is_some() {
													notice
														.messages
														.extend(completion.report_delivery());
													prog.pending_notices.push(PendingItemNotice {
														recipient: notice.recipient,
														messages: notice.messages,
														pieces: notice.pieces,
													});
												}
											}
											part_upd =
												Some((ItemParticipantStatus::Completed, None));
										}
										Err(e) => host_err = Some(e.to_owned()),
									}
								} else {
									let has_pass_route = pinned_doc.threads.iter().any(|t| {
										t.pass.iter().any(|[from, _]| from == &participant_name)
									});
									if has_pass_route {
										let before = prog.work.clone();
										match prog.work.pass(
											&pinned_doc,
											&participant_name,
											&completion.text,
											None,
											u64::from(max_rounds),
										) {
											// An open Ask handed outside the item could never be
											// answered there; fail the Host Return like a refused Pass.
											Ok(pass_res)
												if prog
													.work
													.forwarded_ask_outside(
														&before,
														&members,
														&pass_res,
													)
													.is_some() =>
											{
												let holder = prog
													.work
													.forwarded_ask_outside(
														&before,
														&members,
														&pass_res,
													)
													.unwrap_or_default();
												prog.work = before;
												host_err = Some(format!(
													"The Host Return would hand an open Ask to {holder:?}, outside the Work Queue item. Its answer could not return into the item."
												));
											}
											Ok(pass_res) => {
												if let Some(run) = author {
													prog.work.record_author(pass_res.added, run);
												}
												let mut outside = prog.work.stage_exit(
													&members,
													&pass_res,
													&completion.text,
												);
												if let Some(report) = completion.report_delivery() {
													outside.annotate(&report);
												}
												let mut back_target: Option<(
													String,
													BTreeSet<String>,
												)> = None;
												for (thread_id, chosen) in &pass_res.destinations {
													if let Some(thread) = pinned_doc
														.threads
														.iter()
														.find(|t| &t.id == thread_id)
													{
														for [from, to] in &thread.pass {
															if from == &participant_name
																&& chosen.contains(to)
																&& !members.contains(to)
																&& thread.back.iter().any(|b| {
																	b.pair
																		== [
																			participant_name
																				.as_str(),
																			to.as_str(),
																		]
																}) && let Some(dst_q) = pinned_doc
																.load_balancing
																.iter()
																.find(|lb| lb.members.contains(to))
																.map(|lb| lb.queue.clone())
															{
																let entry = back_target
																	.get_or_insert_with(|| {
																		(dst_q, BTreeSet::new())
																	});
																entry.1.insert(to.clone());
															}
														}
													}
												}
												let mut submitted = pass_res.returned_links.is_some()
                                                    || pinned_doc.exit_points.contains(&participant_name);
                                                if let Some((back_q, back_entries)) = back_target {
													// Forward pieces of the same Pass wait for
													// the Goal judgment and Fold.
													let mut forward = outside;
													let corrective =
														forward.split_holders(&back_entries);
													prog.pending_cross_queue =
														Some(PendingCrossQueue {
															from_queue: queue_name.clone(),
															target_queue: back_q,
															entries: back_entries,
															is_back: true,
															summary: completion.text.clone(),
															report: completion.report_delivery(),
															work: corrective,
															source_member: Some(
																participant_name.clone(),
															),
														});
													if !forward.is_empty() {
                                                    submitted = true;
														prog.held_outside.stage_outputs(forward);
													}
												} else if !outside.is_empty() {
                                                    submitted = true;
													prog.held_outside.stage_outputs(outside);
												}
												prog.last_exit_participant =
													Some(participant_name.clone());
												record_progress_output(
													prog,
													origin,
													&participant_name,
													completion.text.clone(),
												);
												if submitted { prog.record_submission(&participant_name); }
                                                push_progress_event(
													prog,
													"host_return",
													Some(participant_name.clone()),
													pass_res
														.destinations
														.values()
														.flat_map(|s| s.iter().cloned())
														.next(),
													pass_res.destinations.keys().next().cloned(),
													prog.work.item_rounds().values().copied().max(),
													None,
													Some(completion.text.clone()),
												);
												for mut notice in pass_res.notices {
													if let Some(rec) = &notice.recipient
														&& members.contains(rec)
													{
														notice
															.messages
															.extend(completion.report_delivery());
														prog.pending_notices.push(
															PendingItemNotice {
																recipient: notice.recipient,
																messages: notice.messages,
																pieces: notice.pieces,
															},
														);
													}
												}
												part_upd =
													Some((ItemParticipantStatus::Completed, None));
											}
											Err(e) => {
												host_err = Some(format!(
													"Ambiguous Host Return for {participant_name}: {e}"
												));
											}
										}
									} else if pinned_doc
										.exit_points
										.iter()
										.any(|e| e == &participant_name)
									{
										match prog.work.release(&pinned_doc, &participant_name) {
											Ok(_) => {
												prog.last_exit_participant =
													Some(participant_name.clone());
												record_progress_output(
													prog,
													origin,
													&participant_name,
													completion.text.clone(),
												);
												prog.record_submission(&participant_name);
                                                push_progress_event(
													prog,
													"host_return",
													Some(participant_name.clone()),
													None,
													None,
													None,
													None,
													Some(completion.text.clone()),
												);
												part_upd =
													Some((ItemParticipantStatus::Completed, None));
											}
											Err(e) => host_err = Some(e.to_owned()),
										}
									} else {
										host_err = Some(format!(
											"Participant {participant_name} finished without a valid pass or Exit Point return."
										));
									}
								}
								(host_err, part_upd)
							})
						})
						.ok_or_else(|| Error::Internal("a Participant Run has no item progress".into()))?;
					host_return_error = err_out;
					part_update = upd_out;
				}

				if host_return_error.is_none()
					&& let Some(exec_now) = state
						.runtime
						.queues
						.get(&queue_name)
						.and_then(|q| q.executions.get(&item_id))
					&& exec_now.phase == ItemPhase::Running
					&& exec_now.work.is_empty()
					&& exec_now.open_requests.is_empty()
					&& !exec_now.participants.iter().any(|(n, p)| {
						let status = if n == &participant_name {
							part_update.as_ref().map_or(p.status, |(s, _)| *s)
						} else {
							p.status
						};
						matches!(
							status,
							ItemParticipantStatus::Working | ItemParticipantStatus::RetryPending
						)
					}) {
					next_phase = Some(if exec_now.pending_cross_queue.is_some() {
						ItemPhase::ReadyForCrossQueue
					} else {
						ItemPhase::ReadyToJudge
					});
				}
			}

			if let Some((status, wait_reason)) = part_update {
				journal_item_participant_updated(
					store,
					&mut **tx,
					&mut state,
					&queue_name,
					&item_id,
					&participant_name,
					status,
					wait_reason,
					"part-complete",
				)
				.await?;
			}
			if let Some(phase) = next_phase {
				journal_item_phase(
					store,
					&mut **tx,
					&mut state,
					&queue_name,
					&item_id,
					phase,
					"part-complete",
				)
				.await?;
			}

			if let Some(err) = host_return_error {
				Box::pin(fail_item_in_tx(
					store,
					tx,
					&mut state,
					root_thread_id,
					&queue_name,
					&item_id,
					&err,
					false,
				))
				.await?;
			}
		}

		Box::pin(maybe_finish_card_in_tx(
			store,
			tx,
			root_thread_id,
			&mut state,
		))
		.await?;
		persist_state_in_tx(&mut **tx, root_thread_id, &mut state).await?;
		waits::clear(tx, task.id).await?;
		return Ok(());
	}

	// Case B: The Item Task (`child_task_id`) itself completed or failed (via Judge/Fold/Cancel).
	let mut outcome = classify_outcome(completion);
	if let Some(
		signal @ ExternalAgentSignal::AllowanceExhausted {
			profile, reason, ..
		},
	) = completion.external_agent_signal.as_ref()
		&& signal.recovery() != SignalRecovery::Reconcile
	{
		match latest_run_for_task(&mut **tx, task.id).await {
			Ok(Some(run)) => {
				if let Some(typed) =
					allowance_outage_outcome(profile.clone(), &run.state, reason.clone())
				{
					outcome = typed;
				}
			}
			Ok(None) | Err(Error::NotFound(_)) => {}
			Err(err) => return Err(err),
		}
	}
	let sampled = pilot::sampled(&state, &queue_name, &item_id);
	state.runtime.last_change_at = Some(chrono::Utc::now());

	// Older items have no execution. Only an execution takes the immediate
	// cancellation path, before checking the stream or recording settlement.
	let execution_queue = state
		.runtime
		.queues
		.get(&queue_name)
		.filter(|queue| queue.executions.contains_key(&item_id));
	if execution_queue.is_some()
		&& (task.status == TaskStatus::Cancelled
			|| completion
				.harness_failure
				.as_deref()
				.is_some_and(|r| r.to_ascii_lowercase().contains("cancel")))
	{
		Box::pin(cancel_item_in_tx(
			store,
			tx,
			&mut state,
			root_thread_id,
			&queue_name,
			&item_id,
			"Work Queue Item task was cancelled.",
		))
		.await?;
		Box::pin(maybe_finish_card_in_tx(
			store,
			tx,
			root_thread_id,
			&mut state,
		))
		.await?;
		persist_state_in_tx(&mut **tx, root_thread_id, &mut state).await?;
		waits::clear(tx, task.id).await?;
		return Ok(());
	}

	let held_before = held_items(&state, &queue_name);
	let execution = execution_queue.map(|queue| {
		let item = queue.state.items.get(&item_id);
		let wave = item.map(|item| item.wave.clone()).unwrap_or_default();
		let entry = item.map(|item| item.entry.clone()).unwrap_or_default();
		let waiter = queue
			.wave_waiters
			.get(&wave)
			.cloned()
			.unwrap_or_else(|| queue.waiter.clone());
		let (conflict, failure) = match &outcome {
			ItemOutcome::Completed { fold_conflict, .. } => (fold_conflict.clone(), None),
			ItemOutcome::AcpSignInRequired { .. } => {
				(None, Some("External Agent requires sign-in.".into()))
			}
			ItemOutcome::LogicalFailure { error }
			| ItemOutcome::TransientFailure { error }
			| ItemOutcome::AcpApiKeyRequired { reason: error, .. }
			| ItemOutcome::AcpAllowanceExhausted { reason: error, .. }
			| ItemOutcome::Refused { reason: error }
			| ItemOutcome::AcpNeedsReconciliation { detail: error, .. } => (None, Some(error.clone())),
		};
		(wave, waiter, entry, conflict, failure)
	});
	if state.stream.is_none() {
		return Err(Error::Internal("Missing Subnode stream".into()));
	}
	if !state
		.state
		.queues
		.get(&queue_name)
		.and_then(|q| q.state.items.get(&item_id))
		.is_some_and(|i| i.status == QueueItemStatus::Running && i.child_task_id == Some(task.id))
	{
		waits::clear(tx, task.id).await?;
		return Ok(());
	}
	if matches!(
		outcome,
		ItemOutcome::AcpSignInRequired { .. }
			| ItemOutcome::AcpApiKeyRequired { .. }
			| ItemOutcome::AcpAllowanceExhausted { .. }
	) {
		let opened = Box::pin(open_acp_profile_hold_in_tx(
			store,
			tx,
			&mut state,
			root_thread_id,
			&queue_name,
			&item_id,
			None,
			None,
			&outcome,
		))
		.await?;
		outcome = match opened {
			ProfileHoldOpening::Held(_) => {
				persist_state_in_tx(&mut **tx, root_thread_id, &mut state).await?;
				waits::clear(tx, task.id).await?;
				return Ok(());
			}
			ProfileHoldOpening::Renewed => credentials_renewed(),
			ProfileHoldOpening::Declined { reason } => ItemOutcome::Refused { reason },
		};
	}
	let decision = {
		let prior_hold = state.state.queues[&queue_name].state.sign_in_hold.clone();
		let prior_trips = state.state.queues[&queue_name].state.circuit_breaker.trips;
		let settled = JournalOutcome::from(outcome.clone());
		state
			.change_in(
				store,
				&mut **tx,
				JournalChange::Settled {
					queue: queue_name.clone(),
					item: item_id.clone(),
					task: task.id,
					outcome: settled.clone(),
				},
				format!("settled:{}", task.id),
			)
			.await?;
		state.runtime.last_change_at = state.state.last_change_at;
		sync_queue(&mut state, &queue_name)?;
		let queue_rt = &state.runtime.queues[&queue_name];
		settlement_effects(
			&queue_rt.state,
			&item_id,
			&settled,
			prior_hold.as_ref(),
			prior_trips,
		)
	};

	let source = WaveSource {
		root_thread_id,
		queue_name: &queue_name,
		item_id: &item_id,
		task_id: task.id,
	};
	let Some((wave, waiter, entry_primary, conflict_msg, fail_msg)) = execution else {
		let (pilot_status, pilot_detail) = match &outcome {
			ItemOutcome::Completed {
				fold_conflict: None,
				..
			} => (
				"completed",
				"Pilot item settled; ready for consumer verification.",
			),
			ItemOutcome::Completed {
				fold_conflict: Some(detail),
				..
			} => ("fold_conflict", detail.as_str()),
			ItemOutcome::LogicalFailure { error } | ItemOutcome::TransientFailure { error } => {
				("failed", error.as_str())
			}
			ItemOutcome::AcpSignInRequired { .. } => {
				("waiting_sign_in", "External Agent requires sign-in.")
			}
			ItemOutcome::AcpApiKeyRequired { reason, .. } => ("waiting_api_key", reason.as_str()),
			ItemOutcome::AcpAllowanceExhausted { reason, .. } => {
				("waiting_outage", reason.as_str())
			}
			ItemOutcome::AcpNeedsReconciliation { detail, .. } => {
				("needs_reconciliation", detail.as_str())
			}
			ItemOutcome::Refused { reason } => ("failed", reason.as_str()),
		};
		if let Some(epoch) = sampled {
			pilot::notify_pilot_progress(
				store,
				tx,
				&state,
				root_thread_id,
				&queue_name,
				&item_id,
				epoch,
				pilot_status,
				pilot_detail,
			)
			.await?;
		}
		if decision.breaker_held {
			notify_breaker_hold(store, tx, &state, root_thread_id, &queue_name).await?;
		}
		let reported_wave = decision
			.wave_completed
			.as_ref()
			.map(|manifest| manifest.wave.as_str());
		if let Some(manifest) = &decision.wave_completed {
			let queue_rt = &state.runtime.queues[&queue_name];
			let item = &queue_rt.state.items[&item_id];
			let w_waiter = queue_rt
				.wave_waiters
				.get(&item.wave)
				.cloned()
				.unwrap_or_else(|| queue_rt.waiter.clone());
			if state.runtime.work.holds_item(&item.entry, &item_id) {
				let tenant = &state
					.stream
					.as_ref()
					.ok_or_else(|| Error::Internal("a Work Queue has no Work Stream".into()))?
					.tenant;
				let max_rounds =
					crate::apps::identity::repositories::execution_settings::topology_max_rounds(
						&mut **tx, tenant,
					)
					.await?;
				let mut content = manifest_content(&state, manifest)?;
				if item.status == QueueItemStatus::Completed
					&& let Some(pass) = &item.pass
				{
					content.push(NoticeText::agent(pass.content.clone()));
				}
				let item = item.clone();
				let pass = state
					.runtime
					.work
					.settle_queue(&state.document, &item, &content, u64::from(max_rounds))
					.map_err(|e| {
						Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
					})?;
				state.runtime.work.drop_bound_item(&item_id);
				if state.stream.is_some()
					&& state.state.work.holds_item(&item.entry, &item_id)
					&& state
						.state
						.queues
						.get(&queue_name)
						.and_then(|q| q.state.items.get(&item_id))
						.is_some_and(|row| row.status.is_terminal())
				{
					let _ = state
						.change(
							&mut **tx,
							JournalChange::QueueDelivered {
								queue: queue_name.clone(),
								item: item_id.clone(),
								content: content.clone(),
								max_rounds: u64::from(max_rounds),
							},
							format!("queue-delivered:{queue_name}:{item_id}"),
						)
						.await?;
				}
				Box::pin(publish_wave_pass(
					store, tx, &mut state, source, &content, pass,
				))
				.await?;
			} else {
				Box::pin(deliver_manifest_in(
					store,
					tx,
					&state,
					w_waiter.as_deref(),
					manifest,
				))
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
		let released = released_failures(&state, &queue_name, &held_before);
		Box::pin(finalize_items(
			store,
			tx,
			&mut state,
			root_thread_id,
			&queue_name,
			&released,
			reported_wave.as_slice(),
		))
		.await?;
		Box::pin(teams::complete_draining_members(store, tx, &mut state)).await?;
		Box::pin(maybe_finish_card_in_tx(
			store,
			tx,
			root_thread_id,
			&mut state,
		))
		.await?;
		persist_state_in_tx(&mut **tx, root_thread_id, &mut state).await?;
		waits::clear(tx, task.id).await?;
		return Ok(());
	};

	let (cross_queue, held_outside, pinned_doc, had_fold_conflict) = {
		store
			.event(
				tx,
				Some(root_thread_id),
				"work_queue.item_settled",
				json!({
					"queue": queue_name,
					"item_id": item_id,
					"task_id": task.id,
					"breaker_held": decision.breaker_held,
					"emit_sign_in_prompt": decision.emit_sign_in_prompt,
					"should_dispatch_more": decision.should_dispatch_more,
				}),
			)
			.await?;
		if decision.breaker_held {
			notify_breaker_hold(store, tx, &state, root_thread_id, &queue_name).await?;
		}

		let queue_rt = state.runtime.queues.get_mut(&queue_name).ok_or_else(|| {
			Error::Internal("the Queue journal lacks a Work Queue it routed to".into())
		})?;
		// A retry keeps its parent binding and carried inputs. Reporting a
		// missing result here would close the work before its next attempt.
		if !queue_rt.state.items[&item_id].status.is_terminal() {
			persist_state_in_tx(&mut **tx, root_thread_id, &mut state).await?;
			waits::clear(tx, task.id).await?;
			return Ok(());
		}
		let pilot_status_label = match &outcome {
			ItemOutcome::Completed {
				fold_conflict: None,
				..
			} => "completed",
			ItemOutcome::Completed {
				fold_conflict: Some(_),
				..
			} => "fold_conflict",
			ItemOutcome::LogicalFailure { .. }
			| ItemOutcome::TransientFailure { .. }
			| ItemOutcome::Refused { .. } => "failed",
			ItemOutcome::AcpSignInRequired { .. } => "waiting_sign_in",
			ItemOutcome::AcpApiKeyRequired { .. } => "waiting_api_key",
			ItemOutcome::AcpAllowanceExhausted { .. } => "waiting_outage",
			ItemOutcome::AcpNeedsReconciliation { .. } => "needs_reconciliation",
		};
		let pilot_detail = fail_msg
			.as_deref()
			.or(conflict_msg.as_deref())
			.unwrap_or("Pilot item settled; ready for consumer verification.");
		if let Some(epoch) = sampled {
			pilot::notify_pilot_progress(
				store,
				tx,
				&state,
				root_thread_id,
				&queue_name,
				&item_id,
				epoch,
				pilot_status_label,
				pilot_detail,
			)
			.await?;
		}
		let queue_rt = state.runtime.queues.get_mut(&queue_name).ok_or_else(|| {
			Error::Internal("the Queue journal lacks a Work Queue it routed to".into())
		})?;
		let exec_snapshot = queue_rt.executions[&item_id].clone();
		let pinned_doc = exec_snapshot
			.pinned_document()
			.unwrap_or(&state.document)
			.clone();
		let (cross_queue, held_outside) = queue_rt
			.update_progress(&item_id, |prog| {
				if let Some(conflict) = &conflict_msg {
					prog.held_outside = Default::default();
					prog.pending_cross_queue = None;
					prog.initial_work = None;
					push_progress_event(
						prog,
						"fold_conflict",
						None,
						None,
						None,
						None,
						None,
						Some(conflict.clone()),
					);
					(None, Default::default())
				} else if let Some(err) = &fail_msg {
					prog.held_outside = Default::default();
					prog.pending_cross_queue = None;
					prog.initial_work = None;
					push_progress_event(
						prog,
						"fail",
						None,
						None,
						None,
						None,
						None,
						Some(err.clone()),
					);
					(None, Default::default())
				} else {
					prog.initial_work = None;
					push_progress_event(prog, "complete", None, None, None, None, None, None);
					deliveries::label(&exec_snapshot, prog);
					(
						prog.pending_cross_queue.take(),
						std::mem::take(&mut prog.held_outside),
					)
				}
			})
			.unwrap_or_default();

		(
			cross_queue,
			held_outside,
			pinned_doc,
			conflict_msg.or(fail_msg),
		)
	};

	if let Some(err) = had_fold_conflict {
		// A held item may still be retried and deliver to its asker.
		if !decision.held {
			state.runtime.work.drop_bound_item(&item_id);
		}
		if let Some(conductor) = state.runtime.conductor {
			notify_run_caused(
				store,
				tx,
				conductor,
				&[
					QueueNotice::ItemNotSettled {
						queue: queue_name.to_string(),
						item: item_id.to_string(),
					}
					.into(),
					NoticeText::unrecorded(err.to_string()),
				],
				format!(
					"wq-fold-fail:{root_thread_id}:{queue_name}:{item_id}:{}",
					task.id
				),
				state.cause(),
			)
			.await?;
		}
		if let Some(manifest) = &decision.wave_completed {
			deliver_manifest_in(store, tx, &state, waiter.as_deref(), manifest).await?;
			store
				.event(
					tx,
					Some(root_thread_id),
					"work_queue.wave_completed",
					json!(manifest),
				)
				.await?;
		}
		if !decision.held {
			Box::pin(missing_result(
				store,
				tx,
				&mut state,
				root_thread_id,
				&queue_name,
				&item_id,
				&err,
			))
			.await?;
		}
		let released = released_failures(&state, &queue_name, &held_before);
		Box::pin(finalize_items(
			store,
			tx,
			&mut state,
			root_thread_id,
			&queue_name,
			&released,
			&[wave.as_str()],
		))
		.await?;
		Box::pin(maybe_finish_card_in_tx(
			store,
			tx,
			root_thread_id,
			&mut state,
		))
		.await?;
		persist_state_in_tx(&mut **tx, root_thread_id, &mut state).await?;
		waits::clear(tx, task.id).await?;
		return Ok(());
	}

	// Fold succeeded! Release staged cross-queue / outside deliverables immediately per item.
	if let Some(cross) = cross_queue {
		let notices: Vec<Notice> = cross
			.entries
			.iter()
			.map(|entry| Notice {
				recipient: Some(entry.clone()),
				messages: cross.messages(),
				pieces: Vec::new(),
			})
			.collect();
		let _ = enqueue_pass_notices(
			store,
			tx,
			&mut state,
			&notices,
			task.id,
			Some(&cross.work),
			Some(ItemSourceLink {
				from_queue: Some(queue_name.clone()),
				from_item_id: Some(item_id.clone()),
				member: cross.source_member,
				is_back: cross.is_back,
			}),
			&[],
		)
		.await?;
	} else if !held_outside.is_empty() {
		let notices = state
			.runtime
			.work
			.settle_outside(&pinned_doc, &item_id, held_outside);
		let _ = enqueue_pass_notices(
			store,
			tx,
			&mut state,
			&notices,
			task.id,
			None,
			Some(ItemSourceLink {
				from_queue: Some(queue_name.clone()),
				from_item_id: Some(item_id.clone()),
				member: None,
				is_back: false,
			}),
			&[],
		)
		.await?;
		outbox::deliver_or_defer_item_notices(
			store,
			tx,
			&mut state,
			root_thread_id,
			&queue_name,
			&item_id,
			notices,
		)
		.await?;
	}

	if let Some(manifest) = &decision.wave_completed {
		if state.runtime.work.holds_item(&entry_primary, &item_id) {
			let tenant = &state
				.stream
				.as_ref()
				.ok_or_else(|| Error::Internal("a Work Queue has no Work Stream".into()))?
				.tenant;
			let max_rounds =
				crate::apps::identity::repositories::execution_settings::topology_max_rounds(
					&mut **tx, tenant,
				)
				.await?;
			let item = state.runtime.queues[&queue_name].state.items[&item_id].clone();
			let mut content = if completion.text.trim().is_empty() {
				let mut content = manifest_content(&state, manifest)?;
				content.extend(completion.report_delivery());
				content
			} else {
				vec![completion.delivery()]
			};
			if item.status == QueueItemStatus::Completed
				&& let Some(pass) = &item.pass
			{
				content.push(NoticeText::agent(pass.content.clone()));
			}
			let pass = state
				.runtime
				.work
				.settle_queue(&pinned_doc, &item, &content, u64::from(max_rounds))
				.map_err(|e| {
					Error::ToolRefused(QueueRefusal::NotAccepted { words: e.into() }.refused())
				})?;
			state.runtime.work.drop_bound_item(&item_id);
			if state.stream.is_some()
				&& state.state.work.holds_item(&item.entry, &item_id)
				&& state
					.state
					.queues
					.get(&queue_name)
					.and_then(|q| q.state.items.get(&item_id))
					.is_some_and(|row| row.status.is_terminal())
			{
				let _ = state
					.change(
						&mut **tx,
						JournalChange::QueueDelivered {
							queue: queue_name.clone(),
							item: item_id.clone(),
							content: content.clone(),
							max_rounds: u64::from(max_rounds),
						},
						format!("queue-delivered:{queue_name}:{item_id}"),
					)
					.await?;
			}
			publish_wave_pass(store, tx, &mut state, source, &content, pass).await?;
		} else {
			state.runtime.work.drop_bound_item(&item_id);
			deliver_manifest_in(store, tx, &state, waiter.as_deref(), manifest).await?;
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

	// A success makes the failures that waited on it final.
	let released = released_failures(&state, &queue_name, &held_before);
	finalize_items(
		store,
		tx,
		&mut state,
		root_thread_id,
		&queue_name,
		&released,
		&[wave.as_str()],
	)
	.await?;

	// Clean up draining members that no active item references anymore.
	teams::complete_draining_members(store, tx, &mut state).await?;

	// The last item may end the planned Task.
	maybe_finish_card_in_tx(store, tx, root_thread_id, &mut state).await?;

	persist_state_in_tx(&mut **tx, root_thread_id, &mut state).await?;
	// The Task ended, so any capacity wait left for it is stale.
	waits::clear(tx, task.id).await?;
	Ok(())
}

/// A summary or failure may combine several seats' prose. The Journal keeps
/// every Run of this attempt, even after the seat got a replacement. Include
/// pinned sources too, since a migrated item can keep earlier results.
fn item_authors(state: &Saved, queue: &str, item: &str) -> BTreeSet<Uuid> {
	let mut runs = BTreeSet::new();
	if let Some(attempt) = state.state.current_attempt(queue, item) {
		runs.extend(attempt.runs.keys().copied());
	}
	if let Some(exec) = state
		.runtime
		.queues
		.get(queue)
		.and_then(|q| q.executions.get(item))
	{
		runs.extend(exec.output_sources.values().map(|source| source.run));
		runs.extend(exec.participants.values().filter_map(|seat| seat.run));
		runs.extend(exec.readings.iter().map(|reading| reading.origin.run));
		runs.extend(exec.routed_replies.values().filter_map(|reply| reply.run));
	}
	runs
}

fn manifest_content(state: &Saved, manifest: &AggregatedManifest) -> Result<Vec<NoticeText>> {
	let runs = manifest
		.items
		.iter()
		.flat_map(|entry| item_authors(state, &manifest.queue, &entry.item_id));
	Ok(vec![
		QueueNotice::WaveSettled {
			queue: manifest.queue.to_string(),
			wave: manifest.wave.to_string(),
		}
		.into(),
		NoticeText::unrecorded(serde_json::to_string_pretty(manifest)?).with_producers(runs),
	])
}

async fn deliver_manifest_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	waiter: Option<&str>,
	manifest: &AggregatedManifest,
) -> Result<()> {
	// A Pass has a source Task but no submitter awaiting a manifest.
	// Its result already follows the declared routes. A source wave has
	// neither a waiter nor a source Task and belongs to the Conductor.
	if waiter.is_none()
		&& let Some(queue) = state.runtime.queues.get(&manifest.queue)
		&& manifest.items.iter().any(|item| {
			queue
				.state
				.items
				.get(&item.item_id)
				.is_some_and(|record| record.source_task_id.is_some())
		}) {
		return Ok(());
	}
	let target_run = match waiter {
		Some(id) => state
			.runtime
			.members
			.get(id)
			.and_then(|m| m.run)
			.or_else(|| state.runtime.draining_members.get(id).and_then(|m| m.run)),
		None => state.runtime.conductor,
	};
	let Some(run_id) = target_run else {
		return Ok(());
	};
	let content = manifest_content(state, manifest)?;
	let key = format!(
		"{}{}:wq:{}:{}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
		run_id,
		manifest.queue,
		manifest.wave
	);
	notify_run_caused(store, tx, run_id, &content, key, state.cause()).await
}

/// Put the notice into the receiver's Thread and admit it to the input ledger
/// of `run_id`, which a team wait treats as a reason to wake.
#[cfg(test)]
pub(crate) async fn notify_run(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	run_id: Uuid,
	texts: &[NoticeText],
	key: String,
) -> Result<()> {
	notify_run_caused(store, tx, run_id, texts, key, None).await
}

pub(super) async fn notify_run_caused(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	run_id: Uuid,
	texts: &[NoticeText],
	key: String,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<()> {
	notify_run_if_open(store, tx, run_id, texts, key, cause)
		.await
		.map(|_| ())
}

/// [`notify_run_caused`], reporting whether the Run's input ledger holds the
/// notice. A Run that is ending receives nothing and answers `false`.
async fn notify_run_if_open(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	run_id: Uuid,
	texts: &[NoticeText],
	key: String,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<bool> {
	let receiver = RunInput::read_run(&mut **tx, run_id).await?;
	if crate::apps::execution::services::input_ledger::closing(&receiver) {
		return Ok(false);
	}
	let thread = notice_thread(&mut **tx, store.deployment.as_str(), &receiver).await?;
	let content = &render_texts(texts);
	// Lock AuthorizationThreads (1570) before publishing (AdvisoryRunInput 2035)
	// and before `RunInput::team_message` locks RunInboxHeads (3500) (ADR 0256).
	crate::apps::identity::models::AuthorizationRunRead::lock_source_in(&mut **tx, run_id, thread)
		.await?;
	let limit = 1_048_576_usize.max(content.len().saturating_add(4096));
	let message = Message::publish_message(
		&mut **tx,
		NewMessage {
			thread,
			sender: "system",
			content,
			key: Some(&key),
			publisher: Publisher::notice(texts, None),
			cause,
		},
		Audience::Run(run_id),
	)
	.await?;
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
	Ok(true)
}

/// [`notify_run_caused`] for a text that `producer` wrote. The receiver's
/// access is rechecked along that Run (ADR 0221).
pub(super) async fn relay_run_text(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	run_id: Uuid,
	texts: &[NoticeText],
	key: String,
	producer: Uuid,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<()> {
	let receiver = RunInput::read_run(&mut **tx, run_id).await?;
	if crate::apps::execution::services::input_ledger::closing(&receiver) {
		return Ok(());
	}
	deliver_notice_in(store, &mut **tx, run_id, texts, key, Some(producer), cause).await
}

/// The Thread where a system notice for `run` must live so the Run can read
/// it (#1530). A local Run reads its own Thread. A remote Run's Thread belongs
/// to another Deployment, so its notices go to the local Thread that admitted
/// it. A Card or member Thread is never a valid destination for another Run.
pub(super) async fn notice_thread(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	deployment: &str,
	run: &aidash_domain::Run,
) -> Result<Uuid> {
	if run.is_local(deployment) {
		return Ok(run.thread_id);
	}
	native::query_scalar(
		&Query::select()
			.column("id")
			.from("threads")
			.and_where(Expr::col("incoming_admission").eq(Expr::value(run.id)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
}

/// Producer Run for a Work Queue Item Delivery (ADR 0212 / ADR 0221).
pub(super) fn item_producer_run(state: &Saved, queue_name: &str, item_id: &str) -> Option<Uuid> {
	let exec = state
		.runtime
		.queues
		.get(queue_name)?
		.executions
		.get(item_id)?;
	if let Some(last) = exec.last_exit_participant.as_deref() {
		if let Some(src) = exec.output_sources.get(last) {
			return Some(src.run);
		}
		if let Some(run) = exec.participants.get(last).and_then(|p| p.run) {
			return Some(run);
		}
	}
	exec.output_sources
		.values()
		.next_back()
		.map(|src| src.run)
		.or_else(|| exec.participants.values().rev().find_map(|p| p.run))
}

/// Put a system notice into the receiving Run's Thread and admit it to the
/// input ledger of `run_id`, which a team wait treats as a reason to wake.
pub(crate) async fn deliver_notice_in(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
	texts: &[NoticeText],
	key: String,
	producer: Option<Uuid>,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<()> {
	let receiver = RunInput::read_run(&mut *tx, run_id).await?;
	let thread = notice_thread(&mut *tx, store.deployment.as_str(), &receiver).await?;
	// Lock AuthorizationThreads (1570) before publishing (AdvisoryRunInput 2035)
	// and before `RunInput::team_message` locks RunInboxHeads (3500) (ADR 0256).
	crate::apps::identity::models::AuthorizationRunRead::lock_source_in(&mut *tx, run_id, thread)
		.await?;
	let content = &render_texts(texts);
	let message = Message::publish_message(
		&mut *tx,
		NewMessage {
			thread,
			sender: "system",
			content,
			key: Some(&key),
			publisher: Publisher::notice(texts, producer),
			cause,
		},
		Audience::Run(run_id),
	)
	.await?;
	admit_notice_message(store, tx, run_id, &message, &key).await
}

/// Leave a notice for `conductor`, whose Run takes no more input, on its Thread. The
/// Run keeps its ID when a person resumes or reopens its Task, and reads the notice then.
pub(super) async fn leave_notice_in(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	conductor: &Run,
	texts: &[NoticeText],
	key: &str,
	producer: Option<Uuid>,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<()> {
	let thread = notice_thread(&mut *tx, store.deployment.as_str(), conductor).await?;
	Message::publish_message(
		&mut *tx,
		NewMessage {
			thread,
			sender: "system",
			content: &render_texts(texts),
			key: Some(key),
			publisher: Publisher::notice(texts, producer),
			cause,
		},
		Audience::Run(conductor.id),
	)
	.await?;
	Ok(())
}

/// Admit a stored notice to the input ledger of `run_id`. A second call changes nothing.
pub(super) async fn admit_notice_message(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
	message: &aidash_domain::Message,
	key: &str,
) -> Result<()> {
	let limit = 1_048_576_usize.max(message.content.len().saturating_add(4096));
	RunInput::team_message(
		&mut *tx,
		store.deployment.as_str(),
		run_id,
		message,
		key,
		limit,
	)
	.await?;
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		run_id,
		message.thread_id,
		&[("message".into(), message.id)],
	)
	.await?;
	Ok(())
}

/// Reserve the source Task and its exact executor before contacting the peer.
/// A retry reuses both, even if the peer already accepted the grant.
async fn prepare_node_deliveries(
	access: &mut Access,
	f: &Federation,
	creator: &Run,
	card: Uuid,
	state: &mut Saved,
) -> Result<BTreeMap<String, PendingNode>> {
	if state.runtime.pending_nodes.is_empty() || state.runtime.stopped.is_some() {
		return Ok(BTreeMap::new());
	}
	let root = crate::apps::workspaces::repositories::conducted::latest_root(access, card)
		.await?
		.ok_or_else(|| Error::Internal("the Card of a bound Work Queue item is missing".into()))?;
	for (key, delivery) in state.runtime.pending_nodes.clone() {
		let PendingNode::Notice {
			seat,
			target,
			content,
		} = delivery
		else {
			continue;
		};
		let Some(Participant::Node { node, agent, .. }) =
			state.document.participants.iter().find(|p| p.id() == seat)
		else {
			return Err(Error::Internal(
				"a Node delivery does not match the pinned Topology".into(),
			));
		};
		if NodeAddress::parse(node)? != target {
			return Err(Error::Internal(
				"a Node delivery does not match the pinned Topology".into(),
			));
		}
		let agent = agent
			.as_deref()
			.map(|raw| {
				EntityRef::parse_short(raw)
					.filter(|reference| !reference.is_latest())
					.ok_or_else(|| {
						Error::Internal("a pinned Participant reference does not parse".into())
					})
			})
			.transpose()?;
		// A Host Return reaching a Node pins each Completion Message and its
		// files (ADR 0216). Read them before NodeBound marks the pieces sent.
		let inputs = state.runtime.work.node_inputs(&seat, Some(&key), &[]);
		let (task, model) = nodes::handoff(
			access,
			f,
			creator,
			&root,
			&target,
			&key,
			&render_texts(&content),
			&seat,
			state.revision,
			&inputs,
			deliveries::node_references(&state.runtime, &key),
			state.cause(),
			agent.as_ref(),
		)
		.await?;
		deliveries::reserve_node(&mut state.runtime, &key, task.id);
		state
			.change(
				&mut **access.tx,
				JournalChange::Routed(Route::NodeBound {
					participant: seat,
					task: task.id,
					queue_key: Some(key.clone()),
				}),
				format!("node-bound:{}", task.id),
			)
			.await?;
		state
			.change(
				&mut **access.tx,
				JournalChange::NodeDelivery {
					key,
					delivery: Some(Box::new(PendingNode::Dispatch {
						task: task.id,
						target,
						model,
						agent: agent.unwrap_or_else(nodes::executor),
					})),
				},
				format!("queue-node-dispatch:{}", task.id),
			)
			.await?;
	}
	state.persist_in(&mut **access.tx, card).await?;
	Ok(std::mem::take(&mut state.runtime.pending_nodes))
}

async fn dispatch_node(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	creator: &Run,
	card: Uuid,
	key: String,
	delivery: PendingNode,
	evaluating: bool,
) -> Result<()> {
	let PendingNode::Dispatch {
		task,
		target,
		model,
		agent,
	} = delivery
	else {
		return Err(Error::Internal(
			"a dispatched delivery is not a Node delivery".into(),
		));
	};
	let metadata = creator.metadata();
	let open = super::super::DeliveryGuard::begin(outside, f, &metadata);
	let guard = during_pass(evaluating, open).await?;
	let result = async {
		let authority = guard
			.local_authority()
			.ok_or_else(|| Error::Internal("a dispatch guard holds no local authority".into()))?;
		authority
			.delegate_selected(
				outside,
				f,
				creator,
				task,
				&target.to_string(),
				&agent,
				model.as_ref(),
			)
			.await?;
		// The peer call held no transaction. Only acknowledge the same grant
		// in a fresh Journal view, leaving concurrent deliveries intact.
		let mut phase = authority.phase(outside).await?;
		let acknowledged = async {
			let access: &mut Access = &mut phase;
			if teams::lock_open_root(access, card).await?
				&& let Some(mut state) = super::saved(access, card).await?
				&& let Some(PendingNode::Dispatch { task: id, .. }) =
					state.runtime.pending_nodes.get(&key)
				&& *id == task
			{
				deliveries::acknowledge_node(&mut state.runtime, &key, task);
				state.persist_in(&mut **access.tx, card).await?;
				state
					.change(
						&mut **access.tx,
						JournalChange::NodeDelivery {
							key,
							delivery: None,
						},
						format!("queue-node-ack:{task}"),
					)
					.await?;
			}
			Ok(())
		}
		.await;
		phase.finish(acknowledged).await
	}
	.await;
	guard.finish(result).await
}

/// Dispatch any remaining `Pending` items after a child Task settles and frees
/// concurrency slots.
pub(crate) fn dispatch_pending_for_thread<'a>(
	outside: &'a mut aidash_application::OutsideTx,
	f: &'a Federation,
	scope: &'a aidash_application::tenancy::TenancyScope,
	thread_id: Uuid,
) -> futures_util::future::BoxFuture<'a, Result<()>> {
	Box::pin(dispatch_pending_for_thread_inner(
		outside, f, scope, thread_id,
	))
}

async fn dispatch_pending_for_thread_inner(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &aidash_application::tenancy::TenancyScope,
	thread_id: Uuid,
) -> Result<()> {
	outside
		.require_disposed("work queue dispatch")
		.map_err(crate::database::limits::refused_after_unconfirmed)?;
	outside.assert_current_task("work queue dispatch");
	crate::database::provider_io::require_no_transaction("work queue dispatch");
	let (card_thread, subnode_creator): (Option<Uuid>, Option<Uuid>) = f
		.store
		.pool
		.scoped_with(outside, scope, async |tx| {
			let card = super::requests::parent_card(&mut **tx, thread_id).await?;
			let creator = if card.is_some() {
				native::query_scalar(
					&Query::select()
						.column(Alias::new("creator_run_id"))
						.from(Alias::new("subnodes"))
						.and_where(Expr::col("thread_id").eq(Expr::value(thread_id)))
						.and_where(Expr::col("state").eq("active"))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?
			} else {
				None
			};
			Ok((card, creator))
		})
		.await?;
	let (Some(root_thread_id), Some(creator_run_id)) = (card_thread, subnode_creator) else {
		return Ok(());
	};
	Box::pin(card_pass(
		outside,
		f,
		scope,
		root_thread_id,
		creator_run_id,
		None,
	))
	.await
}

/// Limit only evaluator transactions. Keep external provider calls and
/// receipt writes on their own durability and retry protocol.
async fn during_pass<F: std::future::Future>(evaluating: bool, work: F) -> F::Output {
	if evaluating {
		sweep::bounded(work).await
	} else {
		work.await
	}
}

/// The authority of a pass that writes the Card `root`, whose head and Thread
/// are already held.
async fn with_pass_access<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	creator: &Run,
	root: Uuid,
	evaluating: bool,
	deadline: Option<tokio::time::Instant>,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<Option<T>> {
	let metadata = creator.metadata();
	let Some(grant) = super::super::grant(outside, store, &metadata).await? else {
		return Ok(None);
	};
	Access::scoped_with_setup(
		outside,
		async |opening| {
			during_pass(
				evaluating,
				super::super::access_for_card_pass(
					&opening, store, &metadata, grant, root, deadline,
				),
			)
			.await
			.map(Some)
		},
		work,
	)
	.await
}

/// Commit observations and outbox repair before any delivery or admission.
/// An error after that commit belongs to its own transaction. Keep the first
/// busy start out of this activation while independent siblings settle.
async fn card_pass(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &aidash_application::tenancy::TenancyScope,
	root_thread_id: Uuid,
	creator_run_id: Uuid,
	evaluate_at: Option<DateTime<Utc>>,
) -> Result<()> {
	use crate::apps::execution::models::subnode_journal::batch;
	let prepared = batch::retry!(outside; async {
		Box::pin(subnode_pass_once(
			outside,
			f,
			scope,
			root_thread_id,
			creator_run_id,
			evaluate_at,
		))
		.await
	})
	.await;
	let admission = match prepared {
		Ok(None) => return Ok(()),
		Ok(Some((creator, dispatches, pending))) => {
			async {
				for (key, delivery) in dispatches {
					Box::pin(dispatch_node(
						outside,
						f,
						&creator,
						root_thread_id,
						key,
						delivery,
						evaluate_at.is_some(),
					))
					.await?;
				}
				if pending {
					Box::pin(admission::fill(
						outside,
						f,
						scope,
						root_thread_id,
						creator_run_id,
						evaluate_at,
					))
					.await?;
				}
				Ok(())
			}
			.await
		}
		// An earlier delivery may need a busy receiver. The Journal retains
		// that intent even if another ready item can finish in the meantime.
		Err(error) if outside.is_usable() && error.has_database_code("55P03") => Err(error),
		Err(error) => return Err(error),
	};
	Box::pin(judge::drive_settlement(
		outside,
		f,
		scope,
		root_thread_id,
		evaluate_at.is_some(),
		admission.err(),
	))
	.await
}

async fn subnode_pass_once(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &aidash_application::tenancy::TenancyScope,
	root_thread_id: Uuid,
	creator_run_id: Uuid,
	evaluate_at: Option<DateTime<Utc>>,
) -> Result<Option<(Run, BTreeMap<String, PendingNode>, bool)>> {
	use crate::apps::execution::models::subnode_journal::batch;
	let creator_run = match f.store.run(outside, scope, creator_run_id).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => return Ok(None),
		Err(e) => return Err(e),
	};
	// Scaling changes are counted only once the pass commits (#1455).
	let mut changes: Vec<(String, ScalingChange)> = Vec::new();
	let mut pending = false;
	let mut retire = BTreeSet::new();
	let evaluating = evaluate_at.is_some();
	let result = with_pass_access(
		outside,
		&f.store,
		&creator_run,
		root_thread_id,
		evaluating,
		None,
		async |access| {
			let work = crate::database::native::borrowed(async {
				batch::begin(&mut **access.tx).await?;
				if !teams::lock_open_root(access, root_thread_id).await? {
					return Ok(BTreeMap::new());
				}
				let Some(mut state) = super::saved(access, root_thread_id).await? else {
					return Ok(BTreeMap::new());
				};
				if state.runtime.stopped.is_some() || state.state.stopped.is_some() {
					return Ok(BTreeMap::new());
				}
				park_blocked_deliveries(&f.store, &mut **access.tx, &mut state).await?;
				let outbox_changed =
					outbox::reconcile(access, &f.store, root_thread_id, &mut state).await?;
				let follow_up_changed = follow_up::reconcile(
					access,
					f,
					root_thread_id,
					&mut state,
					evaluate_at.unwrap_or_else(Utc::now),
				)
				.await?;
				if let Some(now) = evaluate_at {
					deliveries::recheck(access, f, &mut retire, &mut state).await?;
					let tenant = access.identity.tenant.clone();
					let mut observations = Vec::new();
					for queue_rt in state.runtime.queues.values_mut() {
						let (change, signals) =
							evaluate_queue(access.tx.native_mut(), &tenant, queue_rt, now).await?;
						if let Some(signals) = signals {
							observations.push(JournalChange::Evaluated {
								queue: queue_rt.state.queue.clone(),
								signals,
								capacity_waiting: queue_rt.capacity_waiting,
							});
						}
						changes.push((queue_rt.state.queue.clone(), change));
					}
					for observation in observations {
						let key = format!("evaluate:{}:{}", now, state.state.sequence);
						let (event, _) = state
							.append(&mut **access.tx, observation, key, None, now)
							.await?;
						if matches!(event.change, JournalChange::Refused(_)) {
							return Err(Error::Conflict("Work Queue evaluation raced".into()));
						}
					}
				}
				if outbox_changed || follow_up_changed || !state.runtime.queues.is_empty() {
					expert::recheck(access, f, &mut state, root_thread_id).await?;
					// The final RunEnded or delivery can arrive after the last Fold.
					// Reuse the same notice key on restart and after a late acknowledgement.
					maybe_finish_card_in_tx(
						&f.store,
						access.tx.native_mut(),
						root_thread_id,
						&mut state,
					)
					.await?;
					persist_state_in_tx(&mut **access.tx, root_thread_id, &mut state).await?;
				}
				if evaluate_at.is_some() {
					// A waiver or a new taint changes what may start although no item did.
					let queues: Vec<String> = state.runtime.queues.keys().cloned().collect();
					for queue in queues {
						taint::refresh_holds(access, f, &mut state, &queue).await?;
					}
				}
				pending = state.runtime.queues.values().any(admission::has_work);
				prepare_node_deliveries(access, f, &creator_run, root_thread_id, &mut state).await
			});
			let result: Result<BTreeMap<String, PendingNode>> = during_pass(evaluating, work).await;
			batch::finish(&mut **access.tx, result).await
		},
	)
	.await;
	let result = match result {
		Ok(None) => return Ok(None),
		Ok(Some(dispatches)) => Ok(dispatches),
		Err(error) => Err(error),
	};
	let dispatches = recipient::retire_bindings(outside, &f.store, retire, result).await?;
	for (queue, change) in changes {
		emit_scale_change(&queue, change);
	}
	Ok(Some((creator_run, dispatches, pending)))
}

/// How often the server evaluates the Work Queues that have items to scale or
/// start (#1403 decision 18).
pub(crate) const EVALUATION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// The longest a pass reads back, however long a queue went unevaluated.
const MAX_EVALUATION_LOOKBACK: chrono::Duration = chrono::Duration::seconds(60);

fn active_trees(queue_rt: &WorkQueueRuntime) -> Vec<Uuid> {
	let mut trees: Vec<Uuid> = queue_rt
		.state
		.items
		.values()
		.filter(|item| !item.status.is_terminal())
		.filter_map(|item| item.child_task_id)
		.collect();
	for exec in queue_rt.executions.values() {
		if !exec.phase.is_terminal() {
			trees.extend(exec.participants.values().map(|p| p.task));
		}
	}
	trees
}

/// Run under the Card lock. A delivery cannot execute another step, even
/// after Resume. Keep the seat and Task bound until settlement or RunEnded
/// closes reconciliation. A retry then competes for normal readmission.
async fn park_blocked_deliveries(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
) -> Result<()> {
	let policy = outer_edges_policy(store);
	let mut seats = BTreeMap::new();
	for (name, q) in &state.state.queues {
		for (id, row) in &q.state.items {
			if !policy.may_reconcile_blocked_delivery(row) {
				continue;
			}
			let Some(attempt) = state
				.state
				.current_attempt(name, id)
				.filter(|a| Some(a.item_task) == row.child_task_id && !a.item_task_ended)
			else {
				continue;
			};
			for (participant, seat) in &attempt.participants {
				if let Some(run) = seat.run
					&& !seat.ended && seat.reconciling.is_none()
					&& attempt
						.runs
						.get(&run)
						.is_some_and(|r| r.task == seat.task && r.is_live())
				{
					seats.insert(
						run,
						(
							name.clone(),
							id.clone(),
							attempt.attempt,
							participant.clone(),
							seat.task,
						),
					);
				}
			}
		}
	}
	if seats.is_empty() {
		return Ok(());
	}
	// Inspect only durable refusals. A transient wait or an authority pause
	// must never be mistaken for a blocked outcome.
	let rows = native::query(
		&Query::select()
			.columns([("task_executions", "id"), ("task_executions", "task_id")])
			.from("task_executions")
			.inner_join(
				"run_interventions",
				Expr::col(("run_interventions", "run_id")).equals(("task_executions", "id")),
			)
			.and_where(
				Expr::col(("task_executions", "id")).is_in(seats.keys().copied().map(Expr::value)),
			)
			.and_where(Expr::col(("task_executions", "control")).eq("PAUSED"))
			.and_where(Expr::col(("task_executions", "phase")).eq("WAITING"))
			.and_where(Expr::cust(
				"pending -> 'data' ->> 'reason' = 'failure_delivery'",
			))
			.and_where(Expr::col(("run_interventions", "state")).eq("open"))
			.and_where(Expr::col(("run_interventions", "kind")).eq("repeat_pause"))
			.order_by(("task_executions", "id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	for row in rows {
		let run: Uuid = row.try_get("id")?;
		let Some((queue, item, attempt, participant, task)) = seats.remove(&run) else {
			continue;
		};
		if row.try_get::<Uuid>("task_id")? != task {
			continue;
		}
		state
			.change_in(
				store,
				tx,
				JournalChange::ItemReconciliationOpened {
					queue: queue.clone(),
					item,
					attempt,
					participant,
					request: run,
					reason: format!(
						"Failure delivery blocked. Check the Home Task and team assignment, then Resume Run {run}."
					),
				},
				format!("failure-delivery-hold:{run}"),
			)
			.await?;
		sync_queue(state, &queue)?;
	}
	Ok(())
}

/// Read what a queue's item Task trees did since the previous pass and move its
/// concurrency window (#1403 decisions 1-9). Never cancels a running item.
async fn evaluate_queue(
	tx: &mut native::Transaction,
	tenant: &str,
	queue_rt: &mut WorkQueueRuntime,
	now: DateTime<Utc>,
) -> Result<(ScalingChange, Option<ScalingSignals>)> {
	let active = queue_rt.state.items.values().any(|item| {
		matches!(
			item.status,
			QueueItemStatus::Pending | QueueItemStatus::Running
		)
	});
	if queue_rt.state.stopped || !active || queue_rt.last_evaluated_at.is_some_and(|at| at >= now) {
		return Ok((ScalingChange::Unchanged, None));
	}
	let since = queue_rt.last_evaluated_at.map_or(
		now - chrono::Duration::from_std(EVALUATION_INTERVAL).unwrap_or_default(),
		|at| at.max(now - MAX_EVALUATION_LOOKBACK),
	);
	let mut trees = active_trees(queue_rt);
	trees.extend(queue_rt.settled_trees.iter().map(|(task, _)| *task));
	trees.sort_unstable();
	trees.dedup();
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
	let signals = ScalingSignals {
		responses: read.responses,
		congestion,
		window_full: queue_rt.state.window_full(),
	};
	let change = queue_rt.state.evaluate(signals, now);
	queue_rt.capacity_waiting = read.capacity_waiting;
	queue_rt.last_evaluated_at = Some(now);
	// A tree that settled before `since` has given all its responses.
	queue_rt
		.settled_trees
		.retain(|(_, at)| now - *at < SETTLED_TREE_KEEP);
	emit_queue_gauges(&queue_rt.state);
	Ok((change, Some(signals)))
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

/// Move every due profile hold on, then hand its outcomes to the waiting Cards.
/// Card locks are taken only here, never inside a Profile Coordinator change
/// (ADR 0252 §6). A Run of its own is activated by the change that wakes it.
pub(crate) async fn drain_external_agent_profile_wakes(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	now: DateTime<Utc>,
) -> Result<()> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	const PAGE: u64 = 64;
	const PASS: &str = "external_agent_profile_wakes";
	let _pass = sweep::Pass::start(PASS);
	let scope = TenancyScope::Deployment(DeploymentScopeReason::WorkQueueEvaluation);
	// One profile or Card that fails must not keep the others waiting.
	let report = |id: Uuid, result: Result<()>| {
		sweep::record(PASS, id, &result);
		match result {
			Ok(()) => {}
			Err(error) if error.is_transient_database() => {
				tracing::debug!(%id, %error, "External Agent profile wake skipped this tick");
			}
			Err(error) => tracing::warn!(%id, %error, "External Agent profile wake failed"),
		}
	};

	let mut after = None;
	loop {
		let mut tx = f.store.pool.begin_with(outside, &scope).await?;
		let due = external_agent_profiles::due_profiles(tx.as_mut(), now, after, PAGE).await?;
		tx.commit().await?;
		let Some((due_at, id, _)) = due.last() else {
			break;
		};
		after = Some((*due_at, *id));
		for (_, id, tenant) in due {
			report(
				id,
				external_agent_profiles::tick(outside, &f.store, &tenant, id, now).await,
			);
		}
	}

	let mut after = None;
	loop {
		let mut tx = f.store.pool.begin_with(outside, &scope).await?;
		let cards =
			external_agent_profiles::list_ready_cards(tx.as_mut(), after.as_ref(), PAGE).await?;
		tx.commit().await?;
		let Some(last) = cards.last() else {
			break;
		};
		after = Some(last.clone());
		for (tenant, card) in cards {
			let federation = f.clone();
			let result = crate::database::provider_io::try_isolated_root(move |outside| {
				Box::pin(async move {
					drain_card_profile_wakes(outside, &federation, &tenant, card, now).await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?;
			report(card, result);
		}
	}
	Ok(())
}

async fn drain_card_profile_wakes(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	root_thread_id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	use crate::apps::execution::models::subnode_journal::batch;
	use external_agent_profiles::SeenWait;
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let creator: Option<Uuid> = {
		let mut tx = f.store.pool.begin_with(outside, &scope).await?;
		let subnode = super::journal::read(&mut **tx, root_thread_id)
			.await?
			.and_then(|s| s.subnode);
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
				.scalar_optional(&mut **tx)
				.await?
			}
			None => None,
		};
		tx.commit().await?;
		creator
	};
	let Some(creator_run_id) = creator else {
		let mut tx = f.store.pool.begin_with(outside, &scope).await?;
		let waits =
			external_agent_profiles::ready_waits_for_card(tx.as_mut(), tenant, root_thread_id)
				.await?;
		let seen: Vec<SeenWait> = waits.iter().map(SeenWait::from).collect();
		external_agent_profiles::mark_waits_delivered(tx.as_mut(), tenant, &seen, now).await?;
		tx.commit().await?;
		return Ok(());
	};
	let creator_run = match f.store.run(outside, &scope, creator_run_id).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => return Ok(()),
		Err(e) => return Err(e),
	};
	let should_dispatch = batch::retry!(outside; async {
		let held = with_pass_access(outside, &f.store, &creator_run, root_thread_id, true
, None, async |access|
{
		let mut dispatch = false;
		let work = native::borrowed(async {
			batch::begin(&mut **access.tx).await?;
			if !teams::lock_open_root(access, root_thread_id).await? {
				let waits = external_agent_profiles::ready_waits_for_card(
					&mut **access.tx,
					tenant,
					root_thread_id,
				)
				.await?;
				let seen: Vec<SeenWait> = waits.iter().map(SeenWait::from).collect();
				external_agent_profiles::mark_waits_delivered(
					&mut **access.tx,
					tenant,
					&seen,
					now,
				)
				.await?;
				return Ok(());
			}
			let Some(mut state) = super::saved(access, root_thread_id).await? else {
				return Ok(());
			};
			lock_conductor_run(&mut **access.tx, &state).await?;
			let waits = external_agent_profiles::ready_waits_for_card(
				&mut **access.tx,
				tenant,
				root_thread_id,
			)
			.await?;
			if waits.is_empty() {
				return Ok(());
			}
			let mut delivered: Vec<SeenWait> = Vec::with_capacity(waits.len());
			let mut changed = false;
			for wait in waits {
				let seen = SeenWait::from(&wait);
				let Some(queue_name) = wait.queue_name.clone() else {
					delivered.push(seen);
					continue;
				};
				let Some(resolution_json) = wait.resolution.as_ref().map(|r| &r.0) else {
					continue;
				};
				let resolution: ProfileHoldResolution =
					serde_json::from_value(resolution_json.clone())?;
				let kind = external_agent_profiles::parse_hold_kind(&wait.hold_kind)?;
				let Some(profile) = external_agent_profiles::profile_key_for_scope(
					&mut **access.tx,
					tenant,
					&wait.scope_key,
				)
				.await?
				else {
					delivered.push(seen);
					continue;
				};
				let hold_generation = u64::try_from(wait.hold_generation.max(1)).unwrap_or(1);
				let released = matches!(
					resolution,
					ProfileHoldResolution::Released { .. } | ProfileHoldResolution::Trial { .. }
				);
				let declined = match &resolution {
					ProfileHoldResolution::Declined { reason } => Some(reason.clone()),
					_ => None,
				};
				let held_before = held_items(&state, &queue_name);
				let prior_trips = state
					.state
					.queues
					.get(&queue_name)
					.map_or(0, |q| q.state.circuit_breaker.trips);
				let refused: Vec<String> = declined
					.iter()
					.flat_map(|_| state.state.queues.get(&queue_name))
					.flat_map(|q| q.state.items.values())
					.filter(|item| {
						!item.status.is_terminal() && item.held_by_hold_ids.contains(&wait.hold_id)
					})
					.map(|item| item.item_id.clone())
					.collect();
				// An item that tried and was refused subscribes again under the same
				// hold, so the key names the subscription and what happened to it.
				let key = format!(
					"profile-hold-resolved:{}:{hold_generation}:{}:{}:{}",
					wait.hold_id,
					wait.id,
					wait.created_at.timestamp_micros(),
					wait.status
				);
				// A decline ends the item's live work, so its effects must run here.
				let (event, _) = state
					.append_in(
						&f.store,
						&mut **access.tx,
						JournalChange::ProfileHoldResolved {
							queue: queue_name.clone(),
							hold_id: wait.hold_id,
							hold_generation,
							profile,
							kind,
							resolution,
							item: wait.item_id.clone(),
							attempt: wait.attempt.and_then(|a| u32::try_from(a).ok()),
							participant: wait.participant.clone(),
						},
						key,
						None,
						now,
					)
					.await?;
				match event.change {
					JournalChange::Refused(
						JournalRefusal::StaleHolder
						| JournalRefusal::Ended
						| JournalRefusal::Stopped
						| JournalRefusal::UnknownQueue
						| JournalRefusal::UnknownItem,
					) => {
						delivered.push(seen);
					}
					JournalChange::Refused(other) => {
						tracing::debug!(card = %root_thread_id, wait = %wait.id, ?other, "ProfileHoldResolved deferred");
					}
					_ => {
						delivered.push(seen);
						changed = true;
						if released {
							dispatch = true;
						}
						sync_queue(&mut state, &queue_name)?;
						if released
							&& kind == aidash_domain::external_agent::ProfileHoldKind::AllowanceOutage
							&& f.store.journal_outer_edges_enabled()
							&& let Some(item_id) = wait.item_id.as_deref()
							&& let Some(scope) = state
								.state
								.queues
								.get(&queue_name)
								.and_then(|q| q.state.items.get(item_id))
								.and_then(|item| item.outage_scope.clone())
						{
							release_acp_outage_in_tx(
								&f.store,
								&mut **access.tx,
								&mut state,
								&queue_name,
								item_id,
								scope.attempt,
								scope.dependency_scope,
								scope.generation,
								aidash_domain::topology::work_queue::OutageContinuation::Reset,
							)
							.await?;
						}
						if let Some(reason) = declined {
							let mut finished_waves = BTreeSet::new();
							for item in refused {
								let queue = &state.runtime.queues[&queue_name];
								let Some(row) = queue
									.state
									.items
									.get(&item)
									.filter(|row| row.status == QueueItemStatus::Failed)
								else {
									continue;
								};
								let mut decision = settlement_effects(
									&queue.state,
									&item,
									&JournalOutcome::Failed(reason.clone()),
									queue.state.sign_in_hold.as_ref(),
									prior_trips,
								);
								// One decline can end several items of a wave at once.
								if !finished_waves.insert(row.wave.clone()) {
									decision.wave_completed = None;
								}
								let failed = FailedItem {
									wave: row.wave.clone(),
									waiter: wave_waiter(&state, &queue_name, &row.wave),
									task: row.child_task_id,
									decision: Some(decision),
									held_before: held_before.clone(),
								};
								after_item_failed_in_tx(
									&f.store,
									access.tx.native_mut(),
									&mut state,
									root_thread_id,
									&queue_name,
									&item,
									&reason,
									failed,
								)
								.await?;
							}
						}
					}
				}
			}
			if changed {
				maybe_finish_card_in_tx(&f.store, access.tx.native_mut(), root_thread_id, &mut state)
					.await?;
				persist_state_in_tx(&mut **access.tx, root_thread_id, &mut state).await?;
			}
			external_agent_profiles::mark_waits_delivered(
				&mut **access.tx,
				tenant,
				&delivered,
				now,
			)
			.await?;
			Ok(())
		});
		let result: Result<()> = during_pass(true, work).await;
		let result = batch::finish(&mut **access.tx, result).await;
		result.map(|()| dispatch)
		})
		.await?;
		// Without current access nothing was read and nothing is dispatched.
		Ok(held.unwrap_or(false))
	})
	.await?;
	if should_dispatch {
		dispatch_pending_for_thread(outside, f, &scope, root_thread_id).await?;
	}
	Ok(())
}

/// The server loop of #1403 decision 18: evaluate every open Card whose Work
/// Queues have pending or running items or a Node delivery awaiting acknowledgement.
pub(crate) async fn evaluation_pass(f: &Federation) -> Result<()> {
	evaluation_pass_at(f, Utc::now()).await
}

pub(crate) async fn evaluation_pass_at(f: &Federation, now: DateTime<Utc>) -> Result<()> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	const PAGE: u64 = 64;
	let _pass = sweep::Pass::start("queue_evaluation");
	let scope = TenancyScope::Deployment(DeploymentScopeReason::WorkQueueEvaluation);
	let mut seen_cards = std::collections::HashSet::new();
	let mut after: Option<Uuid> = None;
	crate::database::run_owner(crate::database::run_root(async |outside| {
		loop {
			let mut query = Query::select();
			query
				.columns(["id", "tenant"].map(Alias::new))
				.from(Alias::new("threads"))
				.and_where(Expr::col("deleted_at").is_null())
				.and_where(Expr::col("closed_at").is_null())
				.and_where(Expr::col("archived_at").is_null())
				.and_where(Expr::exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new("subnode_journal_items"))
						.and_where(Expr::col("subnode").eq(Expr::col(("threads", "id"))))
						.and_where(Expr::col("status").is_in([
							"pending",
							"running",
							"delivery_check",
						]))
						.to_owned(),
				))
				.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
				.limit(PAGE);
			if let Some(after) = after {
				query.and_where(Expr::col("id").gt(Expr::value(after)));
			}
			let rows = native::query(&query.to_string(PostgresQueryBuilder))
				.fetch_all(f.store.pool.in_scope_with(outside, &scope))
				.await?;
			let more = rows.len() as u64 == PAGE;
			for row in rows {
				let id: Uuid = row.try_get("id")?;
				let tenant: String = row.try_get("tenant")?;
				seen_cards.insert(id);
				after = Some(id);
				evaluate_one(outside, f, &tenant, id, now).await?;
			}
			if !more {
				for (id, tenant, sequence) in Box::pin(outbox::legacy_recovery_cards(
					outside,
					&f.store,
					&scope,
					&seen_cards,
				))
				.await?
				{
					if evaluate_one(outside, f, &tenant, id, now).await? {
						outbox::mark_legacy_checked(id, sequence);
					}
				}
				Box::pin(drain_external_agent_profile_wakes(outside, f, now)).await?;
				return Ok(());
			}
		}
	}))
	.await
}

/// Current projections and legacy recovery both retry on the next tick.
/// In particular, never advance the legacy cursor on a transient refusal.
/// Fails only when `outside` may not evaluate another Card.
async fn evaluate_one(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	let result = Box::pin(evaluate_card(outside, f, tenant, id, now)).await;
	sweep::record("queue_evaluation", id, &result);
	let Err(error) = result else {
		return Ok(true);
	};
	if error.is_transient_database() {
		tracing::debug!(card = %id, %error, "Work Queue evaluation skipped this tick");
	} else {
		tracing::warn!(card = %id, %error, "Work Queue evaluation failed");
	}
	outside.continue_after(error)?;
	Ok(false)
}

/// Evaluate one Card's queues in the Card's Tenant scope.
async fn evaluate_card(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	root_thread_id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let (creator, gates): (Option<Uuid>, bool) = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let saved = super::journal::read(&mut **tx, root_thread_id).await?;
			let gates = saved
				.as_ref()
				.is_some_and(|state| !pilot::live_gates(state).is_empty());
			let subnode = saved.and_then(|s| s.subnode);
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
					.scalar_optional(&mut **tx)
					.await?
				}
				None => None,
			};
			Ok((creator, gates))
		})
		.await?;

	let Some(creator_run_id) = creator else {
		return Ok(());
	};
	let passed = Box::pin(card_pass(
		outside,
		f,
		&scope,
		root_thread_id,
		creator_run_id,
		Some(now),
	))
	.await;
	// An item that cannot settle must not stop the queue's pilot as well.
	if gates {
		Box::pin(pilot::verify_samples(
			outside,
			f,
			&scope,
			root_thread_id,
			creator_run_id,
			now,
		))
		.await?;
	}
	passed
}

/// Tell the Conductor that a queue entered a Breaker Hold, which items
/// failed and how to go on (#1849). The hold only a person may resume also
/// goes to the Card's Thread, the person's only notice of it.
async fn notify_breaker_hold(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &Saved,
	root_thread_id: Uuid,
	queue_name: &str,
) -> Result<()> {
	let Some(queue) = state.runtime.queues.get(queue_name).map(|q| &q.state) else {
		return Ok(());
	};
	let Some(hold) = queue.breaker_hold() else {
		return Ok(());
	};
	let trip = queue.circuit_breaker.trips;
	// A Conductor pinned before `queue_resume` cannot resume, so its holds are
	// the person's from the start.
	let pinned = !conductor_may_resume(tx, state.runtime.conductor).await?;
	let person = hold.person_required || pinned;
	let failures = hold
		.failed_items
		.iter()
		.map(|id| {
			let error = queue.items.get(id).and_then(|item| item.error.as_deref());
			format!("- {id}: {}", error.unwrap_or("no reason recorded"))
		})
		.collect::<Vec<_>>()
		.join("\n");
	let resume = if !person {
		BreakerResume::Conductor {
			left: hold.conductor_resumes_left,
		}
	} else if hold.person_required {
		BreakerResume::ResumesUsed
	} else {
		BreakerResume::NotPermitted
	};
	let notice: [NoticeText; 2] = [
		QueueNotice::BreakerHold {
			queue: queue_name.to_owned(),
			resume,
		}
		.into(),
		NoticeText::unrecorded(format!("{}\nFailed items:\n{failures}", hold.reason))
			.with_producers(
				hold.failed_items
					.iter()
					.flat_map(|id| item_authors(state, queue_name, id)),
			),
	];
	if let Some(conductor) = state.runtime.conductor {
		let key = format!(
			"{}wq-breaker-hold:{root_thread_id}:{queue_name}:{trip}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX
		);
		notify_run_caused(store, tx, conductor, &notice, key, state.cause()).await?;
	}
	if person && !root_thread_id.is_nil() {
		let why = if hold.person_required {
			"the Conductor has used its resumes"
		} else {
			"only a person can resume it"
		};
		let content = format!(
			"Work Queue {queue_name:?} stopped starting items after repeated failures, and {why}. Resume or close it next to its concurrency limit on this Card.\n{}\nFailed items:\n{failures}",
			hold.reason
		);
		let key = format!("wq-breaker-person:{root_thread_id}:{queue_name}:{trip}");
		Message::publish_message(
			&mut **tx,
			NewMessage {
				thread: root_thread_id,
				sender: "system",
				content: &content,
				key: Some(&key),
				publisher: Publisher::notice(&notice, None),
				cause: state.cause(),
			},
			teams::card_link_audience(root_thread_id),
		)
		.await?;
	}
	Ok(())
}

/// Whether the team's Conductor Run may call `queue_resume`.
pub(crate) async fn conductor_may_resume(
	tx: &mut crate::database::native::Transaction,
	conductor: Option<Uuid>,
) -> Result<bool> {
	let Some(run) = conductor else {
		return Ok(false);
	};
	let mut agent = Vec::with_capacity(2);
	for column in ["agent_id", "agent_version"] {
		let value: Option<String> = native::query_scalar(
			&Query::select()
				.column(Alias::new(column))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		agent.extend(value);
	}
	Ok(matches!(agent.as_slice(), [id, version]
	if aidash_domain::tool::conductor::permits(
		id,
		version,
		aidash_domain::tool::conductor::BREAKER_RESUME
	)))
}

/// Resume one queue's Breaker Hold (#1849). The Conductor's `queue_resume`, a
/// person's Card button and the API all resume through this. The refusal is
/// checked before the Journal append, so a retried call cannot spend a second
/// Conductor resume and the caller reads why.
pub(crate) async fn resume_breaker(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	by: aidash_domain::topology::journal::LiftBy,
	key: String,
) -> Result<WorkQueueSummary> {
	if !state.state.seen.contains_key(&key) {
		let resumer = match by {
			aidash_domain::topology::journal::LiftBy::Agent => BreakerResumer::Conductor,
			aidash_domain::topology::journal::LiftBy::Person { .. } => BreakerResumer::Person,
		};
		let mut check = state
			.state
			.queues
			.get(queue_name)
			.ok_or_else(|| Error::NotFound("queue unavailable".into()))?
			.state
			.clone();
		check
			.resume_breaker(resumer)
			.map_err(|refusal| Error::Conflict(refusal.message().into()))?;
		state
			.change(
				tx,
				JournalChange::BreakerResumed {
					queue: queue_name.to_owned(),
					by,
				},
				key,
			)
			.await?;
	}
	let queue = sync_queue(state, queue_name)?;
	emit_queue_gauges(&queue.state);
	Ok(queue.summary())
}

/// A person closes one Work Queue, typically one in a Breaker Hold: its
/// failures become final, pending items are cancelled, the Runs of items under
/// way are cancelled, bound work returns to its askers and each wave that ends
/// sends its manifest. The journal records the close, so a re-read keeps the
/// queue closed.
pub(crate) async fn close_queue(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	root_thread_id: Uuid,
	state: &mut Saved,
	queue_name: &str,
	reason: &str,
	key: String,
) -> Result<WorkQueueSummary> {
	let queue_rt = state
		.runtime
		.queues
		.get(queue_name)
		.ok_or_else(|| Error::NotFound("queue unavailable".into()))?;
	if queue_rt.state.stopped {
		return Ok(queue_rt.summary());
	}
	if queue_rt.state.circuit_breaker.hold.is_none() {
		return Err(Error::Conflict(
			"Work Queue is no longer in a Breaker Hold".into(),
		));
	}
	let mut ended = queue_rt.state.held_items();
	ended.extend(
		queue_rt
			.state
			.items
			.values()
			.filter(|item| !item.status.is_terminal())
			.map(|item| item.item_id.clone()),
	);
	let ended: Vec<String> = ended.into_iter().collect();
	state
		.change_in(
			store,
			&mut **tx,
			JournalChange::QueueClosed {
				queue: queue_name.to_owned(),
				reason: reason.to_owned(),
			},
			key,
		)
		.await?;
	let queue_rt = sync_queue(state, queue_name)?;
	emit_queue_gauges(&queue_rt.state);
	finalize_items(store, tx, state, root_thread_id, queue_name, &ended, &[]).await?;
	persist_state_in_tx(&mut **tx, root_thread_id, state).await?;
	Ok(state.runtime.queues[queue_name].summary())
}

#[cfg(test)]
#[path = "work_queues/receiver_contention.rs"]
mod receiver_contention;

#[cfg(test)]
#[path = "work_queues/pass_tests.rs"]
pub(crate) mod pass_tests;

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::agent_result::HostNotice;
	use aidash_domain::{
		deliverable::Completion,
		goal::Judgment,
		topology::{
			self,
			team::can_enqueue,
			work_queue::{
				QueueItemStatus,
				execution::{ItemParticipantKind, PinnedRevision},
			},
		},
	};
	use metrics_exporter_prometheus::PrometheusBuilder;

	#[test]
	fn replacement_separates_prior_feedback_from_current_evidence() {
		let feedback = "You already read the image. Use the previous reading.";
		let first = participant_request("Read once.".into(), feedback, false);
		assert_eq!(first, format!("Read once.\n\nIncoming Work:\n{feedback}"));

		let next = participant_request("Read once.".into(), feedback, true);
		assert!(next.starts_with(&first));
		assert!(next.ends_with("External effects of the previous Run already happened."));
		assert!(next.contains("new Run"));
		assert!(next.contains("A required read counts"));
		assert!(next.contains("item limits"));
	}

	#[test]
	fn an_ask_and_its_files_reach_an_external_agent_seat_under_the_hosts_request_key() {
		let mut doc = external_agent_queued_doc();
		doc.threads[0].ask.push(["lead".into(), "worker".into()]);
		let mut work = aidash_domain::topology::team::Work::default();
		work.handoff(&doc, "start").unwrap();
		let notices = work
			.ask_request(&doc, "lead", "dispatch", "worker", "q1", "req-1")
			.unwrap();
		let author = Uuid::from_u128(7);
		work.record_author(1, author);
		// The Task never shows the Ask, because every turn reads the Task.
		let (incoming, asks) = seat_start(
			&work,
			"worker",
			notices[0].messages.clone(),
			&notices[0].pieces,
		);
		assert!(!incoming.contains("q1"));
		assert_eq!(
			asks,
			[StartingInput {
				request: Some("req-1".into()),
				author: Some(author),
				text: NoticeText::Work {
					aidash: vec![HostNotice::Team(TeamNotice::AskRequest {
						request_id: "req-1".into(),
					})],
					words: vec![aidash_domain::agent_result::Said {
						exchange: None,
						producers: Vec::new(),
						by: aidash_domain::agent_result::Writer::Unrecorded,
						text: "q1".into(),
					}],
				}
				.render(),
			}]
		);
		// A replacement Run is asked again although its notice is only the retry text.
		let retry = "Retry attempt 2".to_owned();
		assert_eq!(
			seat_start(
				&work,
				"worker",
				vec![NoticeText::records(retry.clone())],
				&[]
			),
			(render_quoted(&[NoticeText::records(retry)]), asks)
		);
		// Two Runs that passed the same text on are both named, also without an Ask.
		let mut passed = aidash_domain::topology::team::Work::default();
		let authors = [Uuid::from_u128(8), Uuid::from_u128(9)];
		let (mut messages, mut pieces) = (Vec::new(), Vec::new());
		for author in authors {
			passed.handoff(&doc, "start").unwrap();
			let pass = passed.pass(&doc, "lead", "same", None, 1).unwrap();
			passed.record_author(pass.added, author);
			messages.extend(pass.notices[0].messages.clone());
			pieces.extend(pass.notices[0].pieces.clone());
		}
		let (incoming, inputs) = seat_start(&passed, "worker", messages, &pieces);
		assert!(!incoming.contains("same"));
		// An Aidash Agent replacement receives the same complete attribution,
		// even if its pending notice contains no authored pieces.
		let (_, replay) = seat_start(&passed, "worker", vec![], &[]);
		assert_eq!(replay, inputs);
		// A note with that text is no work of the seat, so it stays the host's.
		let (noted, again) = seat_start(&passed, "worker", vec![NoticeText::agent("same")], &[]);
		assert_eq!(
			(noted, &again),
			(render_quoted(&[NoticeText::agent("same")]), &inputs)
		);
		assert_eq!(
			inputs,
			authors.map(|author| StartingInput {
				request: None,
				author: Some(author),
				text: render_quoted(&[NoticeText::agent("same")]),
			})
		);
		// The same per-author starting-input separation and replacement replay
		// must hold for an Aidash Agent queue seat, never leaking authored text
		// into the Task description (#2205).
		let aidash_doc = queued_doc();
		let mut aidash_work = aidash_domain::topology::team::Work::default();
		let (mut aidash_messages, mut aidash_pieces) = (Vec::new(), Vec::new());
		for author in authors {
			aidash_work.handoff(&aidash_doc, "start").unwrap();
			let pass = aidash_work
				.pass(&aidash_doc, "lead", "same", None, 1)
				.unwrap();
			aidash_work.record_author(pass.added, author);
			aidash_messages.extend(pass.notices[0].messages.clone());
			aidash_pieces.extend(pass.notices[0].pieces.clone());
		}
		let (aidash_incoming, aidash_inputs) =
			seat_start(&aidash_work, "worker", aidash_messages, &aidash_pieces);
		assert!(
			!aidash_incoming.contains("same"),
			"Aidash seat Task description must not contain authored text: {aidash_incoming}"
		);
		assert_eq!(aidash_inputs, inputs);
		let (_, aidash_replay) = seat_start(&aidash_work, "worker", vec![], &[]);
		assert_eq!(aidash_replay, aidash_inputs);
		assert!(
			seat_input_key("pages", "p1", "worker", Some("req-1"))
				.starts_with("team-notice:seat-ask:req-1:wq:pages:p1:worker:")
		);

		let exchange = aidash_domain::topology::work_queue::execution::Exchange {
			source: Uuid::from_u128(1),
			thread: Uuid::from_u128(2),
			publisher: Uuid::from_u128(3),
			sender: "agent:lead".into(),
			request_id: None,
			files: 0,
		};
		let pass = aidash_domain::topology::team::PassResult {
			notices: Vec::new(),
			destinations: BTreeMap::new(),
			requests: ["worker", "collector"]
				.map(|to| {
					let carried = [None, Some("req-1".to_owned())];
					(to.to_owned(), BTreeSet::from(carried))
				})
				.into(),
			added: 0,
			returned_links: None,
			ceilings_reached: BTreeSet::new(),
		};
		let requests = |recipient: &str| {
			files::addressed(&doc, &pass, recipient, &exchange)
				.into_iter()
				.map(|copy| copy.request_id)
				.collect::<Vec<_>>()
		};
		// Only the seat keeps its Asks apart. The Pass held no notice back.
		assert_eq!(requests("worker"), [None, Some("req-1".to_owned())]);
		assert_eq!(requests("collector"), [None]);
	}

	#[test]
	fn sync_all_after_stop_syncs_cancelled_items_without_direct_host_mutation() {
		let doc = multi_member_queue_doc();
		let mut saved = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			pending_stop_effects: false,
			runtime: teams::Runtime::default(),
		};
		sync_queues(&doc, &limits(Some(2)), &mut saved.runtime).unwrap();
		let mut q_state = WorkQueueState::new("pages", Some(2));
		q_state
			.enqueue_wave("reader", Some("BatchA".into()), vec![spec("p1")])
			.unwrap();
		q_state.items.get_mut("p1").unwrap().status = QueueItemStatus::Cancelled;
		q_state.stopped = true;
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["reader".to_owned()]));
		exec.phase = ItemPhase::Cancelled;
		exec.last_error = Some("Stopped".into());
		exec.work
			.start_item(&doc, &exec.entries, "Read this page")
			.unwrap();
		exec.initial_work = Some(exec.work.clone());
		exec.deferred_notices.push(PendingItemNotice {
			recipient: Some("reviewer".into()),
			messages: vec![NoticeText::agent("late")],
			pieces: Vec::new(),
		});
		exec.participant_outputs
			.insert("reader".into(), "partial".into());
		let mut executions = BTreeMap::new();
		executions.insert("p1".into(), exec);
		saved.state.queues.insert(
			"pages".into(),
			aidash_domain::topology::journal::Queue {
				state: q_state,
				executions,
				attempts: Default::default(),
				wave_waiters: Default::default(),
				waiter: None,
				capacity_waiting: false,
				last_evaluated_at: None,
				settled_trees: vec![],
			},
		);
		saved.state.stopped = Some("Stopped".into());
		sync_all_after_stop(&mut saved, "Stopped");
		assert!(saved.state.is_stop_settled() && saved.state.finished());
		assert!(!can_report_finished(&saved));
		let rt = &saved.runtime.queues["pages"];
		assert!(rt.state.stopped);
		assert_eq!(rt.state.items["p1"].status, QueueItemStatus::Cancelled);
		assert_eq!(rt.executions["p1"].phase, ItemPhase::Cancelled);
		sync_all_after_stop(&mut saved, "Repeated stop");
		let cancelled = &saved.runtime.queues["pages"].executions["p1"];
		assert!(cancelled.work.is_empty());
		assert!(cancelled.initial_work.is_none());
		assert!(cancelled.deferred_notices.is_empty());
		assert_eq!(cancelled.participant_outputs["reader"], "partial");
		assert_eq!(
			cancelled
				.history
				.iter()
				.filter(|e| e.operation == "cancel")
				.count(),
			1
		);
	}

	#[test]
	fn repeated_page_names_are_independent_across_cards() {
		let first = Uuid::from_u128(1);
		let second = Uuid::from_u128(2);
		assert_eq!(
			item_completion_key(first, 1),
			format!("wq-item-complete:{first}:1")
		);
		assert_ne!(
			item_completion_key(first, 1),
			item_completion_key(second, 1)
		);
		assert_ne!(item_completion_key(first, 1), item_completion_key(first, 2));
		let notice = |card, kind| item_notice_key(card, "pages", "page-1", kind, 0);
		for kind in ["wq-item-fail", "queue", "queue-wave", "queue-cancel"] {
			assert!(notice(first, kind).starts_with(aidash_domain::run_input::TEAM_NOTICE_PREFIX));
			assert_eq!(
				notice(first, kind),
				format!("team-notice:{kind}:{first}:pages:page-1:0")
			);
			assert_ne!(notice(first, kind), notice(second, kind));
		}
		assert_ne!(notice(first, "queue"), notice(first, "queue-wave"));
		assert_ne!(
			notice(first, "queue"),
			item_notice_key(first, "pages", "page-1", "queue", 1)
		);
	}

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

	/// A Feeder's own Layer lists `threads/…`; a Space Base may hold `work/…`.
	#[test]
	fn a_glob_makes_one_item_per_file_from_either_listing() {
		let ids = |paths: &[&str], pattern: &str| {
			glob_items(pattern, || paths.iter().copied())
				.map(|items| items.into_iter().map(|i| i.instruction).collect::<Vec<_>>())
				.map_err(|error| error.words())
		};
		let layer = ids(
			&["shared/b.md", "shared/a.md", "notes.txt"],
			"/work/shared/*.md",
		);
		assert_eq!(
			layer,
			ids(&["work/shared/a.md", "work/shared/b.md"], "shared/*.md")
		);
		assert_eq!(layer.unwrap().len(), 2);
		let missing = ids(&["shared/a.md"], "threads/x/*.md").unwrap_err();
		assert!(missing.contains("shared/a.md"), "{missing}");
	}

	#[test]
	fn a_named_source_is_refused_unless_it_was_read_beforehand() {
		let input = json!({"source": {"manifest_path": "shared/items.json"}});
		assert!(parse_enqueue_specs(&input, None).is_err());
		let read = manifest_items(br#"{"items":["Read page one."]}"#).unwrap();
		assert_eq!(parse_enqueue_specs(&input, Some(read)).unwrap().len(), 1);
	}

	fn queued_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "lead", "agent": "lead@1.0.0", "why": "Coordinates waves"},
				{"id": "worker", "agent": "worker@1.0.0", "why": "Processes each item"}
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

	fn external_agent_queued_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "lead", "agent": "lead@1.0.0", "why": "Coordinates waves"},
				{"id": "worker", "external_agent": "claude-code@1.0.0", "why": "Processes each item"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collects completed manifests"}
			],
			"threads": [
				{
					"id": "dispatch",
					"participants": ["lead", "worker"],
					"writers": ["lead", "worker"],
					"ask": [],
					"pass": [["lead", "worker"]],
					"why": "Lead feeds work to External Agent worker"
				},
				{
					"id": "collect",
					"participants": ["worker", "collector"],
					"writers": ["worker", "collector"],
					"ask": [],
					"pass": [["worker", "collector"]],
					"why": "External Agent worker hands completed items to collector"
				}
			],
			"entry_points": ["lead"],
			"exit_points": ["collector"],
			"why_entry_exit": "Lead enqueues waves and collector gathers completed External Agent outputs",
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
			.expect("valid external agent queued topology")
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
		let (unmet_criterion, correction) = if verdict == Verdict::NotYet {
			(Some("Criterion unmet".into()), Some(reason.into()))
		} else {
			(None, None)
		};
		Judgment {
			verdict,
			reason: reason.into(),
			unmet_criterion,
			correction,
		}
	}

	fn spec(id: &str) -> QueueItemSpec {
		QueueItemSpec {
			item_id: id.into(),
			instruction: format!("Author section {id}"),
			inputs: vec![aidash_domain::topology::QueueItemInputValue::Text(format!(
				"inputs/{id}.md"
			))],
			evidence_requirements: vec![],
			completion_criteria: Some("Verified markdown deliverable".into()),
		}
	}

	#[test]
	fn legacy_items_recover_only_an_unambiguous_saved_receiver() {
		let mut runtime = teams::Runtime::default();
		sync_queues(&queued_doc(), &limits(Some(1)), &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state
			.enqueue_wave("worker", None, vec![spec("first"), spec("second")])
			.unwrap();
		assert_eq!(q.state.next_dispatch_batch(admit()), ["first"]);
		let child = Uuid::new_v4();
		q.state.bind_child_task("first", child, None);
		let mut wire = serde_json::to_value(runtime).unwrap();
		let item = wire["queues"]["sections"]["state"]["items"]["first"]
			.as_object_mut()
			.unwrap();
		item.remove("entry");
		item.remove("entries");
		let restored: teams::Runtime = serde_json::from_value(wire.clone()).unwrap();
		let items = &restored.queues["sections"].state.items;
		assert_eq!(items["first"].entry, "worker");
		assert_eq!(items["first"].child_task_id, Some(child));
		assert_eq!(items["second"].entry, "worker");
		let saved = serde_json::to_value(restored).unwrap();
		assert_eq!(
			saved["queues"]["sections"]["state"]["items"]["first"]["entry"],
			"worker"
		);

		for entries in [
			serde_json::json!([]),
			serde_json::json!(["worker", "another"]),
		] {
			wire["queues"]["sections"]["slot"]["entries"] = entries;
			assert!(serde_json::from_value::<teams::Runtime>(wire.clone()).is_err());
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
			queue.state.bind_child_task(expected, task, None);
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
		assert!(Uuid::parse_str(&wave1).is_ok());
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
		assert_eq!(manifest.wave, wave1);
		assert!(
			manifest
				.items
				.iter()
				.all(|item| item.wave_name.as_deref() == Some("discover"))
		);
		assert_eq!(manifest.completed, 1);
		assert_eq!(manifest.fold_conflicts, 1);
		assert!(!manifest.circuit_broken);

		// Wave 2 enqueues into the same Work Queue cleanly.
		let (wave2, _) = q
			.state
			.enqueue_wave("worker", Some("synthesize".into()), vec![spec("s3")])
			.unwrap();
		assert_ne!(wave2, wave1);
		let authors = [1, 2, 3].map(Uuid::from_u128);
		for (item, run) in ["s1", "s2", "s3"].into_iter().zip(authors) {
			let mut exec = ItemExecution::new(item, BTreeSet::new());
			exec.output_sources.insert(
				"worker".into(),
				ItemSource {
					task: Uuid::new_v4(),
					run,
					attempt: 1,
				},
			);
			q.executions.insert(item.into(), exec);
		}
		let mut saved = Saved {
			document: doc,
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			pending_stop_effects: false,
			runtime,
		};
		let notice = manifest_content(&saved, &manifest).unwrap();
		assert_eq!(
			notice
				.iter()
				.flat_map(NoticeText::producers)
				.collect::<Vec<_>>(),
			authors[..2]
		);
		let q = saved.runtime.queues.get_mut("sections").unwrap();
		assert_eq!(q.state.items["s3"].wave_name.as_deref(), Some("synthesize"));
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
				if q.state.circuit_breaker.hold.is_some() {
					assert!(decision.breaker_held);
					break;
				}
			}
			if q.state.circuit_breaker.hold.is_some() {
				break;
			}
		}
		assert!(q.state.breaker_hold().is_some());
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
		q2.state.bind_child_task(&batch[0], t1, None);
		q2.state.bind_child_task(&batch[1], t2, None);
		let to_cancel = q2.state.close("User clicked Stop this flow");
		assert_eq!(to_cancel, vec![t1, t2]);
		assert_eq!(q2.state.items["x3"].status, QueueItemStatus::Cancelled);
	}

	#[test]
	fn acp_profile_snapshot_signin_coalescing_and_shared_outage() {
		use aidash_application::external_agent::observations::RunnerCapabilities;
		use aidash_domain::external_agent::AcpProfileMode;
		let caps_full = RunnerCapabilities {
			profile_modes: vec![
				AcpProfileMode::EphemeralSnapshot,
				AcpProfileMode::MasterSerialized,
			],
			snapshot_strategy: "external_storage".into(),
			structured_failures: true,
			credential_generation: true,
			gateway_ephemeral_profile: true,
			direct_control: true,
			snapshot_harnesses: Vec::new(),
		};
		assert_eq!(
			caps_full.preferred_profile_mode(&json!({"operation": "prompt"}), false),
			AcpProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			caps_full.preferred_profile_mode(&json!({"operation": "authenticate"}), false),
			AcpProfileMode::MasterSerialized
		);

		let doc = external_agent_queued_doc();
		let caps = limits(Some(4));
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &caps, &mut runtime).unwrap();
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state
			.enqueue_wave("worker", None, vec![spec("c1"), spec("c2"), spec("c3")])
			.unwrap();
		let _ = q.state.next_dispatch_batch(admit());

		let profile = ExternalAcpProfileKey::new(
			"acme",
			"alice",
			aidash_domain::external_agent::Harness::ClaudeCode,
		)
		.unwrap();
		let first = q.on_item_settled(
			"c1",
			ItemOutcome::AcpSignInRequired {
				profile: profile.clone(),
				credential_generation: 1,
			},
			t0(),
		);
		assert!(first.emit_sign_in_prompt);
		let second = q.on_item_settled(
			"c2",
			ItemOutcome::AcpSignInRequired {
				profile: profile.clone(),
				credential_generation: 1,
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
				profile: profile.clone(),
				resets_at: Some(
					DateTime::parse_from_rfc3339("2026-12-06T18:00:00Z")
						.unwrap()
						.into(),
				),
				reason: "Claude Code subscription allowance exhausted".into(),
			},
			t0(),
		);
		assert!(!outage.breaker_held);
		assert!(q.state.circuit_breaker.hold.is_none());
		let hold = q.state.outage_hold.as_ref().unwrap();
		assert!(hold.metered_fallback_forbidden);
		assert_eq!(hold.dependency_scope, "acp:alice:claude_code");

		let recon = q.on_item_settled(
			"c2",
			ItemOutcome::AcpNeedsReconciliation {
				profile,
				exchange_id: Some(Uuid::from_u128(10)),
				session_id: Some("sess-1".into()),
				detail: "ACP pod lost mid-turn".into(),
			},
			t0(),
		);
		assert!(!recon.breaker_held);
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

		// Only typed ExternalAgentSignal values reach ACP outcomes; prose and
		// legacy string tokens are plain infrastructure failures (ADR 0252, ADR 0227 §6).
		let profile = ExternalAcpProfileKey::new(
			"acme",
			"alice",
			aidash_domain::external_agent::Harness::ClaudeCode,
		)
		.unwrap();
		use aidash_domain::external_agent::DispatchProof;
		let dispatch = DispatchProof::ProvenUnqueued;
		let mut sign_in = completion("");
		sign_in.external_agent_signal = Some(ExternalAgentSignal::SignInRequired {
			profile: profile.clone(),
			credential_generation: 2,
			dispatch,
		});
		assert!(matches!(
			classify_outcome(&sign_in),
			ItemOutcome::AcpSignInRequired {
				credential_generation: 2,
				..
			}
		));
		let mut api_key_missing = completion("");
		api_key_missing.external_agent_signal = Some(ExternalAgentSignal::ApiKeyRequired {
			profile: profile.clone(),
			secret_name: aidash_domain::external_agent::CLAUDE_API_KEY_SECRET.into(),
			reason: "missing secret".into(),
			dispatch,
		});
		assert!(matches!(
			classify_outcome(&api_key_missing),
			ItemOutcome::AcpApiKeyRequired { .. }
		));
		let mut api_key_rejected = completion("");
		api_key_rejected.external_agent_signal = Some(ExternalAgentSignal::ApiKeyRejected {
			profile: profile.clone(),
			secret_name: aidash_domain::external_agent::CLAUDE_API_KEY_SECRET.into(),
			owner_scope: SecretOwnerScope::Personal,
			reason: "401".into(),
			dispatch,
		});
		match classify_outcome(&api_key_rejected) {
			ItemOutcome::LogicalFailure { error } => {
				assert!(error.contains("anthropic_api_key"));
				assert!(error.contains("personal"));
			}
			other => panic!("{other:?}"),
		}
		let mut rate_limited = completion("");
		rate_limited.external_agent_signal = Some(ExternalAgentSignal::RateLimited {
			profile: profile.clone(),
			retry_after: Some(t0()),
			reason: "429".into(),
			dispatch,
		});
		assert!(matches!(
			classify_outcome(&rate_limited),
			ItemOutcome::TransientFailure { .. }
		));
		let mut allowance = completion("");
		allowance.external_agent_signal = Some(ExternalAgentSignal::AllowanceExhausted {
			profile: profile.clone(),
			resets_at: Some(t0()),
			reason: "quota".into(),
			dispatch,
		});
		assert!(matches!(
			classify_outcome(&allowance),
			ItemOutcome::AcpAllowanceExhausted {
				resets_at: Some(_),
				..
			}
		));
		let mut declined = completion("");
		declined.outcome = Some(TaskOutcome::CouldNot);
		declined.external_agent_signal = Some(ExternalAgentSignal::SignInDeclined {
			profile: profile.clone(),
			reason: "declined".into(),
			dispatch,
		});
		assert!(matches!(
			classify_outcome(&declined),
			ItemOutcome::Refused { reason } if reason == "declined"
		));
		let mut disconnect = completion("");
		disconnect.external_agent_signal = Some(ExternalAgentSignal::UnknownDisconnect {
			profile,
			exchange_id: Uuid::from_u128(5),
			session_id: Some("sess-5".into()),
			detail: "eof".into(),
			dispatch,
		});
		assert!(matches!(
			classify_outcome(&disconnect),
			ItemOutcome::TransientFailure { .. }
		));
		// The same failures after the prompt may have left the host.
		for sent in [DispatchProof::Queued, DispatchProof::Unknown] {
			for completion in [
				&sign_in,
				&api_key_missing,
				&api_key_rejected,
				&rate_limited,
				&allowance,
				&disconnect,
			] {
				let mut wire = serde_json::to_value(completion).unwrap();
				wire["external_agent_signal"]["dispatch"] = json!(sent);
				let completion: Completion = serde_json::from_value(wire).unwrap();
				let outcome = classify_outcome(&completion);
				assert!(
					matches!(outcome, ItemOutcome::AcpNeedsReconciliation { .. }),
					"{sent:?}: {outcome:?}"
				);
			}
		}
		let mut prose = completion("The subscription allowance is exhausted, shared outage");
		prose.harness_failure = Some("subscription allowance exhausted".into());
		assert!(matches!(
			classify_outcome(&prose),
			ItemOutcome::TransientFailure { .. }
		));
		// Only typed WaitingState::ExternalAgentAllowance drives allowance_outage_outcome.
		let profile = ExternalAcpProfileKey::new(
			"acme",
			"alice",
			aidash_domain::external_agent::Harness::ClaudeCode,
		)
		.unwrap();
		let reset = chrono::Utc::now();
		let typed = allowance_outage_outcome(
			profile.clone(),
			&aidash_domain::RunState::Waiting(Box::new(
				aidash_domain::WaitingState::ExternalAgentAllowance {
					resets_at: Some(reset),
					resume: Default::default(),
				},
			)),
			"subscription window exhausted".into(),
		);
		assert!(matches!(
			typed,
			Some(ItemOutcome::AcpAllowanceExhausted {
				profile: p,
				resets_at: Some(_),
				..
			}) if p == profile
		));
		assert!(
			allowance_outage_outcome(
				profile,
				&aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Timer {
					wake_at: reset,
					resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState::default()),
				})),
				"not allowance".into(),
			)
			.is_none()
		);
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
			q.state.bind_child_task("only", Uuid::new_v4(), None);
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
				let saved = Saved {
					document: doc.clone(),
					revision: 1,
					subnode: None,
					stream: None,
					state: Default::default(),
					pending_stop_effects: false,
					runtime: teams::Runtime::default(),
				};
				let manifest = manifest_content(&saved, &decision.wave_completed.unwrap()).unwrap();
				let result = runtime
					.work
					.settle_queue(&doc, &q.state.items["only"], &manifest, 1)
					.unwrap();
				assert_eq!(
					result.notices,
					[Notice {
						recipient: None,
						messages: manifest,
						pieces: Vec::new(),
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

	fn multi_member_queue_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Prepares and enqueues work"},
				{"id": "reader", "agent": "reader@1.0.0", "why": "Processes queue item entry"},
				{"id": "planner", "agent": "planner@1.0.0", "why": "Second branch entry"},
				{"id": "reviewer", "agent": "reviewer@1.0.0", "why": "Reviews queue item output"},
				{"id": "expert", "agent": "expert@1.0.0", "why": "Shared outside expert"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Aggregates completed items"},
			],
			"threads": [
				{
					"id": "intake",
					"why": "Feeder passes waves into queue entries",
					"participants": ["feeder", "reader", "planner"],
					"writers": ["feeder"],
					"pass": [["feeder", "reader"], ["feeder", "planner"]],
					"ask": [],
				},
				{
					"id": "internal_review",
					"why": "Internal work and optional review inside queue",
					"participants": ["reader", "planner", "reviewer"],
					"writers": ["reader", "planner", "reviewer"],
					"ask": [["reader", "reviewer"]],
					"pass": [["reader", "reviewer"], ["planner", "reviewer"]],
				},
				{
					"id": "expert_consult",
					"why": "Queue exit consults outside expert",
					"participants": ["reviewer", "expert"],
					"writers": ["reviewer"],
					"ask": [["reviewer", "expert"]],
					"pass": [],
				},
				{
					"id": "out",
					"why": "Queue exit hands settled item to collector",
					"participants": ["reviewer", "collector"],
					"writers": ["reviewer"],
					"pass": [["reviewer", "collector"]],
					"ask": [],
				},
			],
			"load_balancing": [
				{
					"queue": "pages",
					"why": "Keep each page and its review together.",
					"members": ["reader", "planner", "reviewer"],
					"completion_criteria": "Extract and review page.",
				}
			],
			"entry_points": ["feeder"],
			"exit_points": ["collector"],
			"why_entry_exit": "The feeder submits pages and the collector returns results.",
		});
		serde_json::from_value(raw).unwrap()
	}

	#[test]
	fn an_asker_finishing_before_its_reviewer_keeps_the_request_open() {
		let mut doc = multi_member_queue_doc();
		// The review is an Ask, not a join with a second branch.
		doc.threads
			.iter_mut()
			.find(|t| t.id == "internal_review")
			.unwrap()
			.pass
			.truncate(1);
		let entries = BTreeSet::from(["reader".to_owned()]);
		let mut exec = ItemExecution::new("page", entries.clone());
		exec.work
			.start_item(&doc, &entries, "Check this page")
			.unwrap();
		exec.work
			.ask_request(
				&doc,
				"reader",
				"internal_review",
				"reviewer",
				"Check the figures",
				"check-1",
			)
			.unwrap();
		assert_eq!(
			status_without_host_return(&exec, "reader"),
			Some(ItemParticipantStatus::Waiting)
		);
		assert!(exec.work.held_by("reviewer"));
		assert!(!exec.work.held_by("reader"));
		assert_eq!(status_without_host_return(&exec, "reviewer"), None);
		let notices = exec
			.work
			.answer_request(&doc, "reviewer", "check-1", "Verified")
			.unwrap();
		assert_eq!(notices.len(), 1);
		assert_eq!(notices[0].recipient.as_deref(), Some("reader"));
		assert!(exec.work.held_by("reader"));
		assert_eq!(status_without_host_return(&exec, "reader"), None);
		assert_eq!(
			status_without_host_return(&exec, "reviewer"),
			Some(ItemParticipantStatus::Completed)
		);
	}

	#[test]
	fn item_execution_round_trips_and_projects_manifest_history_and_participants() {
		let doc = multi_member_queue_doc();
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &limits(Some(2)), &mut runtime).unwrap();
		let entries: BTreeSet<String> = ["reader".into(), "planner".into()].into_iter().collect();
		let q = runtime.queues.get_mut("pages").unwrap();
		let (wave_id, added) = q
			.state
			.enqueue_entries(entries.clone(), Some("BatchA".into()), vec![spec("p1")])
			.unwrap();
		q.wave_waiters.insert(wave_id, Some("feeder".into()));

		let mut exec = ItemExecution::new("p1", entries);
		fixtures::start(
			&mut exec,
			PinnedRevision {
				revision: 3,
				..fixtures::pin(&doc)
			},
		);
		exec.phase = ItemPhase::Running;
		let reader_task = Uuid::new_v4();
		exec.participants.insert(
			"reader".into(),
			ItemParticipant {
				name: "reader".into(),
				kind: ItemParticipantKind::Agent,
				task: reader_task,
				run: Some(Uuid::new_v4()),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: Some("Waiting for answer from reviewer".into()),
				role_prompt: None,
				external_agent: None,
			},
		);
		exec.push_event(
			"ask",
			Some("reader".into()),
			Some("reviewer".into()),
			Some("internal_review".into()),
			Some(1),
			Some("req-1".into()),
			Some("Verify totals".into()),
		);
		q.executions.insert(added[0].clone(), exec);

		let roundtrip: teams::Runtime =
			serde_json::from_value(serde_json::to_value(&runtime).unwrap()).unwrap();
		assert_eq!(
			participant_for_task(&roundtrip, reader_task).as_deref(),
			Some("reader")
		);
		assert_eq!(
			participant_location(&roundtrip, reader_task),
			Some(("pages".into(), "p1".into(), "reader".into()))
		);
		let summary = roundtrip.queues["pages"].summary();
		assert_eq!(summary.items.len(), 1);
		let item = &summary.items[0];
		assert_eq!(item.wave_name.as_deref(), Some("BatchA"));
		assert_eq!(item.revision, Some(3));
		assert!(item.topology.is_some());
		assert_eq!(item.participants.len(), 1);
		assert_eq!(item.participants[0].id, "reader");
		assert_eq!(item.participants[0].status, "running");
		assert_eq!(
			item.wait_reason.as_deref(),
			Some("Waiting for answer from reviewer")
		);
		assert_eq!(item.history.len(), 1);
		assert_eq!(item.history[0].operation, "ask");
		assert_eq!(item.history[0].reason, None);
		assert_eq!(item.history[0].request_id.as_deref(), Some("req-1"));
	}

	#[test]
	fn same_name_waves_keep_unique_wave_ids_and_per_wave_waiters() {
		let doc = multi_member_queue_doc();
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &limits(Some(2)), &mut runtime).unwrap();
		let entries: BTreeSet<String> = ["reader".into()].into_iter().collect();
		let q = runtime.queues.get_mut("pages").unwrap();

		let (w1, _) = q
			.state
			.enqueue_entries(entries.clone(), Some("SharedName".into()), vec![spec("a1")])
			.unwrap();
		q.wave_waiters.insert(w1.clone(), Some("feeder".into()));
		let (w2, _) = q
			.state
			.enqueue_entries(entries, Some("SharedName".into()), vec![spec("b1")])
			.unwrap();
		q.wave_waiters.insert(w2.clone(), None);

		assert_ne!(w1, w2);
		assert_eq!(q.wave_waiters[&w1].as_deref(), Some("feeder"));
		assert_eq!(q.wave_waiters[&w2], None);
	}

	#[test]
	fn cross_boundary_deadlock_detector_finds_ask_waiter_cycle() {
		let doc = multi_member_queue_doc();
		let mut state = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			pending_stop_effects: false,
			runtime: teams::Runtime::default(),
		};
		sync_queues(&doc, &limits(Some(2)), &mut state.runtime).unwrap();
		let entries = BTreeSet::from(["reader".to_owned(), "reviewer".to_owned()]);
		let q = state.runtime.queues.get_mut("pages").unwrap();
		let (wave_id, _) = q
			.state
			.enqueue_entries(entries.clone(), Some("W".into()), vec![spec("p1")])
			.unwrap();
		// Wave waiter is `expert` (waiting on item p1).
		q.wave_waiters.insert(wave_id, Some("expert".into()));

		let mut exec = ItemExecution::new("p1", entries);
		fixtures::start(&mut exec, fixtures::pin(&doc));
		exec.phase = ItemPhase::Running;
		exec.work
			.start_item(
				&doc,
				&BTreeSet::from(["reviewer".to_owned()]),
				"Check expert",
			)
			.unwrap();
		exec.work
			.ask_request(
				&doc,
				"reviewer",
				"expert_consult",
				"expert",
				"Need info",
				"req-x",
			)
			.unwrap();
		q.executions.insert("p1".into(), exec);

		let cycles = deadlock::detect_runtime_cycles(&state);
		assert!(
			!cycles.is_empty(),
			"expected cycle between expert and pages/p1"
		);
		assert!(
			cycles
				.iter()
				.any(|(_, items)| items.contains(&("pages".into(), "p1".into())))
		);
	}

	#[test]
	fn only_the_recorded_fold_result_withholds_an_item_and_revisions_are_pinned() {
		let done = Completion {
			attachments: vec![],
			deliverable: Default::default(),
			// Words about a conflict, such as a quoted report, decide nothing.
			text: "The other report said: Fold conflict: src/lib.rs".into(),
			report: Vec::new(),
			message_id: Uuid::new_v4(),
			verdict: Some(judgment(Verdict::Met, "ok")),
			outcome: Some(TaskOutcome::Done),
			outcome_reason: None,
			harness_failure: None,
			fold: None,
			external_agent_signal: None,
		};
		let withheld = |fold| match classify_outcome(&Completion {
			fold,
			..done.clone()
		}) {
			ItemOutcome::Completed { fold_conflict, .. } => fold_conflict,
			other => panic!("{other:?}"),
		};
		assert_eq!(withheld(None), None);
		assert_eq!(withheld(Some(FoldResult::Published)), None);
		// Work whose files did not all reach the Space is not released as done.
		for result in [
			FoldResult::Conflict,
			FoldResult::Refused,
			FoldResult::ParticipantFailed,
		] {
			assert_eq!(withheld(Some(result("why".into()))).as_deref(), Some("why"));
		}

		let doc_v1 = multi_member_queue_doc();
		let mut doc_v2 = doc_v1.clone();
		doc_v2.participants.retain(|p| p.id() != "planner");
		for t in &mut doc_v2.threads {
			t.participants.retain(|id| id != "planner");
			t.pass.retain(|[a, b]| a != "planner" && b != "planner");
		}
		doc_v2.load_balancing[0].members.retain(|m| m != "planner");

		let mut saved = Saved {
			document: doc_v2.clone(),
			revision: 2,
			subnode: None,
			stream: None,
			state: Default::default(),
			pending_stop_effects: false,
			runtime: teams::Runtime::default(),
		};
		sync_queues(&doc_v1, &limits(Some(2)), &mut saved.runtime).unwrap();
		let planner_task = Uuid::new_v4();
		let mut exec = ItemExecution::new("p-run", BTreeSet::from(["planner".into()]));
		fixtures::start(&mut exec, fixtures::pin(&doc_v1));
		exec.phase = ItemPhase::Running;
		exec.participants.insert(
			"planner".into(),
			ItemParticipant {
				name: "planner".into(),
				kind: ItemParticipantKind::Agent,
				task: planner_task,
				run: None,
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		);
		let q = saved.runtime.queues.get_mut("pages").unwrap();
		q.executions.insert("p-run".into(), exec);

		// Running item stays pinned to v1 (which contains `planner`), while Pending item
		// using removed `planner` entry must be rejected by sync_queues.
		let pinned = pinned_document_for_task(&saved, planner_task);
		assert!(pinned.participants.iter().any(|p| p.id() == "planner"));
		assert!(referenced_member_ids(&saved.runtime).contains("collector"));
		sync_queues(&doc_v2, &limits(Some(2)), &mut saved.runtime).unwrap();

		// Now add a Pending item targeting removed `planner`: sync_queues must reject.
		let q = saved.runtime.queues.get_mut("pages").unwrap();
		q.state
			.enqueue_entries(
				BTreeSet::from(["planner".into()]),
				None,
				vec![spec("p-pending")],
			)
			.unwrap();
		let err = sync_queues(&doc_v2, &limits(Some(2)), &mut saved.runtime).unwrap_err();
		assert!(matches!(err, Error::Conflict(_)));
	}

	#[test]
	fn capacity_return_bumps_item_task_key_and_resets_progress_while_preserving_initial_work() {
		let doc = multi_member_queue_doc();
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &limits(Some(2)), &mut runtime).unwrap();
		let q = runtime.queues.get_mut("pages").unwrap();
		let entries = BTreeSet::from(["reader".to_owned()]);
		q.state
			.enqueue_entries(entries.clone(), None, vec![spec("p1")])
			.unwrap();
		assert_eq!(q.state.next_dispatch_batch(admit()), vec!["p1"]);
		assert_eq!(
			item_task_key("k", "pages", "p1", 1, 0, None),
			"k:wq:pages:p1:item"
		);
		let failed = Uuid::from_u128(9);
		assert_eq!(
			item_task_key("k", "pages", "p1", 1, 1, Some(failed)),
			format!("k:wq:pages:p1:item:r{failed}:c1")
		);

		let mut exec = ItemExecution::new("p1", entries);
		exec.phase = ItemPhase::Running;
		let mut initial = aidash_domain::topology::team::Work::default();
		initial
			.start_item(&doc, &BTreeSet::from(["reader".to_owned()]), "carried")
			.unwrap();
		exec.initial_work = Some(initial);
		exec.participant_outputs
			.insert("reader".into(), "partial".into());

		q.state.record_capacity_return("p1");
		let mut progress = ItemExecutionProgress::from_execution(&exec);
		reset_progress_for_capacity_return(&mut progress);

		let rec = &q.state.items["p1"];
		assert_eq!(rec.status, QueueItemStatus::Pending);
		assert_eq!(rec.error.as_deref(), Some("capacity"));
		assert_eq!(rec.attempts, 0);
		assert_eq!(rec.capacity_returns, 1);
		assert!(rec.child_task_id.is_none());
		assert_eq!(
			item_task_key("k", "pages", "p1", 1, rec.capacity_returns, None),
			"k:wq:pages:p1:item:c1"
		);
		assert!(progress.participant_outputs.is_empty());
		assert!(progress.initial_work.is_some());
		assert_eq!(
			progress.history.last().map(|e| e.operation.as_str()),
			Some("capacity_return")
		);
	}

	#[test]
	fn a_breaker_hold_keeps_pending_and_held_bound_work_for_a_resume() {
		let mut doc = queued_doc();
		doc.threads[0].back[0].control = Some(topology::LoopControl::BreakContinue);
		doc.exit_points.push("worker".into());
		let mut runtime = teams::Runtime::default();
		sync_queues(&doc, &limits(Some(1)), &mut runtime).unwrap();

		let mut ids = Vec::new();
		for i in 1..=6 {
			let id = format!("review-{i}");
			runtime.work.handoff(&doc, "start").unwrap();
			runtime.work.pass(&doc, "lead", "draft", None, 1).unwrap();
			runtime.work.bind_queue("worker", &id).unwrap();
			let q = runtime.queues.get_mut("sections").unwrap();
			q.state
				.enqueue_wave("worker", None, vec![spec(&id)])
				.unwrap();
			let mut exec = ItemExecution::new(id.clone(), BTreeSet::from(["worker".to_owned()]));
			fixtures::start(&mut exec, fixtures::pin(&doc));
			q.executions.insert(id.clone(), exec);
			ids.push(id);
		}

		for (idx, id) in ids.iter().take(5).enumerate() {
			let q = runtime.queues.get_mut("sections").unwrap();
			assert_eq!(q.state.next_dispatch_batch(admit()), vec![id.clone()]);
			q.state.bind_child_task(id, Uuid::new_v4(), None);
			q.executions.get_mut(id).unwrap().phase = ItemPhase::Failed;
			let decision = q.on_item_settled(
				id,
				ItemOutcome::LogicalFailure {
					error: "missing source".into(),
				},
				t0(),
			);
			assert_eq!(decision.breaker_held, idx == 4, "{id}");
			// Nothing has succeeded and review-6 is still open, so every
			// failure may join the hold: none is final yet.
			assert!(decision.held, "{id}");
		}

		let q = runtime.queues.get_mut("sections").unwrap();
		assert_eq!(q.state.items["review-6"].status, QueueItemStatus::Pending);
		for id in ids.iter().take(5) {
			assert!(runtime.work.holds_item("worker", id), "{id}");
		}
		assert!(!settled(&doc, &runtime));
		let q = runtime.queues.get_mut("sections").unwrap();
		q.state.resume_breaker(BreakerResumer::Person).unwrap();
		assert_eq!(q.state.runnable_count(), 6);
		for id in ids.iter().take(5) {
			assert_eq!(q.state.items[id].status, QueueItemStatus::Pending, "{id}");
			assert!(q.state.items[id].retry_of.is_some(), "{id}");
		}
	}

	#[test]
	fn mixed_pass_records_one_direction_per_thread_destination() {
		let mut doc = queued_doc();
		doc.threads[0]
			.pass
			.push(["worker".into(), "collector".into()]);
		let mut exec =
			ItemExecutionProgress::from_execution(&ItemExecution::new("item", BTreeSet::new()));
		let destinations = BTreeMap::from([(
			"dispatch".into(),
			BTreeSet::from(["lead".into(), "collector".into()]),
		)]);
		record_pass_routes(&mut exec, &doc, "worker", &destinations).unwrap();
		let routes: Vec<_> = exec
			.history
			.iter()
			.map(|e| (e.thread.as_deref(), e.to.as_deref(), e.operation.as_str()))
			.collect();
		assert_eq!(
			routes,
			vec![
				(Some("dispatch"), Some("collector"), "pass"),
				(Some("dispatch"), Some("lead"), "back_pass")
			]
		);
	}
	#[test]
	fn pass_instruction_matches_the_receiving_participants_back_pass() {
		let ordinary = pass_instruction(&multi_member_queue_doc(), "reader");
		assert!(ordinary.contains("the loop argument does not apply"));

		let mut doc = queued_doc();
		assert_eq!(pass_instruction(&doc, "worker"), ordinary);
		doc.threads[0].back[0].control = Some(topology::LoopControl::BreakContinue);
		doc.exit_points.push("worker".into());
		assert_eq!(pass_instruction(&doc, "lead"), ordinary);
		let closer = pass_instruction(&doc, "worker");
		assert!(closer.contains("continue or break"));
		assert!(!closer.contains("the loop argument does not apply"));
	}

	#[test]
	fn missing_loop_choice_for_participant_detects_break_continue_only_when_needed() {
		let mut doc = queued_doc();
		doc.threads[0].back[0].control = Some(topology::LoopControl::BreakContinue);
		doc.exit_points.push("worker".into());
		let mut exec = ItemExecution::new("item-1", BTreeSet::from(["worker".to_owned()]));
		exec.phase = ItemPhase::Running;
		exec.work
			.start_item(&doc, &BTreeSet::from(["worker".to_owned()]), "Check draft")
			.unwrap();

		let reason = missing_loop_choice_for_participant(&exec, &doc, "worker", 1)
			.expect("loop choice should be required before finalizing");
		assert!(reason.contains("loop"));

		exec.work
			.pass(&doc, "worker", "Done", Some(LoopChoice::Break), 1)
			.unwrap();
		assert!(missing_loop_choice_for_participant(&exec, &doc, "worker", 1).is_none());
	}

	#[test]
	fn journal_outcome_conversion_preserves_all_variants() {
		let profile = ExternalAcpProfileKey::new(
			"acme",
			"alice",
			aidash_domain::external_agent::Harness::ClaudeCode,
		)
		.unwrap();
		assert!(matches!(
			JournalOutcome::from(ItemOutcome::Completed {
				summary: Some("ok".into()),
				fold_conflict: Some("conflict".into()),
				acp: None,
			}),
			JournalOutcome::Conflict(detail) if detail == "conflict"
		));
		assert!(matches!(
			JournalOutcome::from(ItemOutcome::Completed {
				summary: Some("ok".into()),
				fold_conflict: None,
				acp: None,
			}),
			JournalOutcome::Completed { summary: Some(s), acp: None } if s == "ok"
		));
		assert!(matches!(
			JournalOutcome::from(ItemOutcome::TransientFailure {
				error: "pod lost".into(),
			}),
			JournalOutcome::Retry(err) if err == "pod lost"
		));
		assert!(matches!(
			JournalOutcome::from(ItemOutcome::LogicalFailure {
				error: "bad input".into(),
			}),
			JournalOutcome::Failed(err) if err == "bad input"
		));
		assert!(matches!(
			JournalOutcome::from(ItemOutcome::AcpSignInRequired {
				profile: profile.clone(),
				credential_generation: 3,
			}),
			JournalOutcome::SignIn { request_id, .. } if request_id == "gen:3"
		));
		assert!(matches!(
			JournalOutcome::from(ItemOutcome::AcpApiKeyRequired {
				profile: profile.clone(),
				reason: "missing".into(),
			}),
			JournalOutcome::Retry(err) if err == "missing"
		));
		assert!(matches!(
			JournalOutcome::from(ItemOutcome::AcpAllowanceExhausted {
				profile: profile.clone(),
				resets_at: Some(DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z").unwrap().into()),
				reason: "quota".into(),
			}),
			JournalOutcome::Outage { reason, .. } if reason == "quota"
		));
		assert!(matches!(
			JournalOutcome::from(ItemOutcome::AcpNeedsReconciliation {
				profile,
				exchange_id: Some(Uuid::from_u128(11)),
				session_id: None,
				detail: "disconnected".into(),
			}),
			JournalOutcome::Reconcile(detail) if detail == "disconnected"
		));
	}

	#[test]
	fn profile_hold_open_and_fenced_resolve_preserve_siblings_and_concurrency_cap() {
		let mut q = WorkQueueState::new("pages", Some(1));
		let _ = q
			.enqueue_wave("worker", None, vec![spec("p1"), spec("p2")])
			.unwrap();
		assert_eq!(q.next_dispatch_batch(admit()), vec!["p1"]);
		let profile = ExternalAcpProfileKey::new(
			"acme",
			"alice",
			aidash_domain::external_agent::Harness::ClaudeCode,
		)
		.unwrap();
		let hold_id = Uuid::from_u128(901);
		let hold = aidash_domain::topology::work_queue::ProfileHoldRecord {
			hold_id,
			profile: profile.clone(),
			kind: aidash_domain::external_agent::ProfileHoldKind::SignIn,
			hold_generation: 2,
			credential_generation: 1,
			reason: "Sign in required".into(),
			resets_at: None,
			expired: false,
		};
		assert!(q.open_profile_hold(hold, Some("p1")));
		assert_eq!(q.summary().profile_holds.len(), 1);
		assert_eq!(q.items["p1"].status, QueueItemStatus::WaitingSignIn);
		assert_eq!(q.items["p2"].status, QueueItemStatus::Pending);
		// The hold belongs to p1. p2 takes the free slot.
		assert_eq!(q.next_dispatch_batch(admit()), vec!["p2"]);

		let stale = q.resolve_profile_hold(
			hold_id,
			1,
			&ProfileHoldResolution::Released {
				credential_generation: 2,
			},
		);
		assert!(!stale.applied);
		assert_eq!(q.items["p1"].status, QueueItemStatus::WaitingSignIn);

		let resolved = q.resolve_profile_hold(
			hold_id,
			2,
			&ProfileHoldResolution::Released {
				credential_generation: 2,
			},
		);
		assert!(resolved.applied);
		assert_eq!(resolved.released_items, vec!["p1"]);
		assert_eq!(q.items["p1"].status, QueueItemStatus::Pending);
		// The limit of one still applies while p2 runs.
		assert!(q.next_dispatch_batch(admit()).is_empty());
		q.record_success("p2", None, None);
		assert_eq!(q.next_dispatch_batch(admit()), vec!["p1"]);
	}

	#[test]
	fn sync_queue_preserves_multi_entry_and_correction_state_while_syncing_journal_state() {
		let doc = multi_member_queue_doc();
		let mut saved = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			pending_stop_effects: false,
			runtime: teams::Runtime::default(),
		};
		sync_queues(&doc, &limits(Some(2)), &mut saved.runtime).unwrap();

		let entries = BTreeSet::from(["reader".to_owned(), "planner".to_owned()]);
		let mut journal_queue_state = WorkQueueState::new("pages", Some(2));
		journal_queue_state
			.enqueue_entries(entries.clone(), Some("BatchA".into()), vec![spec("p1")])
			.unwrap();
		journal_queue_state
			.items
			.get_mut("p1")
			.unwrap()
			.awaiting_correction = true;
		let mut journal_execs = BTreeMap::new();
		let mut journal_exec = ItemExecution::new("p1", entries.clone());
		journal_exec.phase = ItemPhase::WaitingForCorrection;
		journal_execs.insert("p1".into(), journal_exec);
		saved.state.queues.insert(
			"pages".into(),
			aidash_domain::topology::journal::Queue {
				state: journal_queue_state,
				executions: journal_execs,
				attempts: Default::default(),
				wave_waiters: Default::default(),
				waiter: Some("feeder".into()),
				capacity_waiting: true,
				last_evaluated_at: Some(t0()),
				settled_trees: vec![],
			},
		);

		let cached = saved.runtime.queues.get_mut("pages").unwrap();
		let mut exec = ItemExecution::new("p1", entries.clone());
		exec.pending_notices.push(PendingItemNotice {
			recipient: Some("reader".into()),
			messages: vec![NoticeText::agent("Revise")],
			pieces: Vec::new(),
		});
		cached.executions.insert("p1".into(), exec);

		let synced = sync_queue(&mut saved, "pages").unwrap();
		assert!(synced.capacity_waiting);
		assert_eq!(synced.waiter.as_deref(), Some("feeder"));
		assert_eq!(synced.last_evaluated_at, Some(t0()));
		assert_eq!(synced.state.items["p1"].entries, entries);
		assert!(synced.state.items["p1"].awaiting_correction);
		assert_eq!(
			synced.executions["p1"].phase,
			ItemPhase::WaitingForCorrection
		);
		assert_eq!(synced.executions["p1"].pending_notices.len(), 1);
	}
	#[test]
	fn judge_owns_only_child_callbacks_during_fold() {
		assert!(settlement_already_owned(ItemPhase::AwaitingFold, true));
		assert!(!settlement_already_owned(ItemPhase::AwaitingFold, false));
		assert!(!settlement_already_owned(ItemPhase::Running, true));
		assert!(settlement_already_owned(ItemPhase::Completed, false));
	}
}
