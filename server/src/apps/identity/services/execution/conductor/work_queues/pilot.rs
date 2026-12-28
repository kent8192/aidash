//! The Pilot Gate of production Work Queues (ADR 0253 Section 4, #1846, #1849):
//! what a queue is configured with, the consumer's read of its sample, the
//! deadline, the exits, and the wakes of the Conductor.
//!
//! The Journal observes the queue itself (`Saved::observe_gate`). What needs more
//! than its rows happens here, in the evaluation pass: every step starts from the
//! journaled state, so a restarted host goes on where the last one stopped.

#[path = "pilot/reader.rs"]
pub(crate) mod reader;

use super::{
	Access, Error, Federation, JournalChange, QueueItemStatus, Result, Saved, WorkQueueSummary,
	deliveries, notify_run_caused, persist_state_in_tx, sync_queue, teams,
};
use crate::{
	apps::{
		execution::models::subnode_journal::batch,
		workspaces::repositories::lineage::{
			self,
			outputs::{ItemResult, item_result},
		},
	},
	authorization::identity::Actor,
	database::{native, provider_io},
	store::Store,
};
use aidash_domain::agent_result::{NoticeText, PilotCause, QueueNotice, render_texts};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::{
	ForbiddenReason, Run,
	settlement::{
		CheckFinding, ConsumerReceipt, DeliverableBinding, DeliverableId, GateOperator,
		GateOperatorKind, GateRefusal, NonEmptyReason, PilotCheck, PilotDelivery, PilotEndpoints,
		PilotExit, PilotGate, PilotGateEvent, PilotGateInput, PilotInterventionReason,
		PilotVerificationOutcome, ProofSource, QueueId, ReadPlaces, SampleProgress, Sha256Digest,
		UnverifiableReason, VerificationAuthority,
	},
	topology::{
		journal,
		team::outside_recipients,
		work_queue::{
			PilotOccasion,
			delivery::{DecisionState, Delivery, Destination},
		},
	},
};
use chrono::{DateTime, Utc};
use reader::{ConsumerReader, ConsumerRunReader, Mismatch, PilotReadOutcome, Standing};
use serde_json::json;
use uuid::Uuid;

const PILOT_TAINT_NAMESPACE: Uuid = Uuid::from_u128(0x2075_003b_0000_7000_8000_0000_0000_0001);

/// The consumer of a queue that declares no recipient outside itself (ADR 0244).
const CONDUCTOR: &str = "conductor";

/// Delivery follows by itself, so nobody is woken for it.
const NOT_DELIVERED: &str = "The pilot result has not reached its recipient yet.";

/// Who works in `queue`, who receives its results, with which Agents and models,
/// and where the results go. `None` once the queue left the document.
pub(crate) fn endpoints(state: &journal::State, queue: &str) -> Result<Option<PilotEndpoints>> {
	let Some(topology) = &state.topology else {
		return Ok(None);
	};
	let Some(entry) = topology
		.document
		.load_balancing
		.iter()
		.find(|entry| entry.queue == queue)
	else {
		return Ok(None);
	};
	let mut members: Vec<&str> = entry.members.iter().map(String::as_str).collect();
	members.sort_unstable();
	members.dedup();
	let tools: Vec<serde_json::Value> = members
		.iter()
		.map(|member| {
			let binding = topology.bindings.get(*member);
			json!({
				"member": member,
				"agent": binding.map(|binding| &binding.agent),
				"model": binding.map(|binding| &binding.model),
			})
		})
		.collect();
	let recipients = outside_recipients(&topology.document, queue);
	let consumer = if recipients.is_empty() {
		CONDUCTOR.to_owned()
	} else {
		PilotEndpoints::consumer_of(recipients.iter().map(String::as_str))
	};
	let mut endpoints = PilotEndpoints::new(
		members.join("\n"),
		consumer,
		crate::registry::digest(&json!(tools)),
		format!("queues/{queue}"),
	)?;
	let expects_files = entry.fold_verification.is_some()
		|| entry.evidence_requirements.iter().any(|req| {
			matches!(
				req,
				aidash_domain::topology::evidence::EvidenceRequirement::File { .. }
					| aidash_domain::topology::evidence::EvidenceRequirement::ReadBack { .. }
			)
		});
	if expects_files {
		endpoints = endpoints.requiring_files();
	}
	Ok(Some(endpoints))
}

/// Who opens the transactions that journal a check. The consumer never does,
/// and nobody passes in an identity to read as.
#[derive(Clone, Copy)]
pub(crate) enum Host<'a> {
	/// The Run that created the team, as for every other evaluation.
	Creator(&'a Run),
	/// Fixtures have no Grants.
	#[cfg(test)]
	Subject(&'a crate::authorization::identity::SubjectIdentity),
}

impl Host<'_> {
	async fn begin<'o>(
		self,
		outside: &'o mut aidash_application::OutsideTx,
		store: &Store,
	) -> Result<Option<native::Open<'o, Access>>> {
		match self {
			Self::Creator(run) => {
				super::super::super::access_for_run(outside, store, &run.metadata(), false).await
			}
			#[cfg(test)]
			Self::Subject(identity) => native::Open::with(outside, async |opening| {
				Access::open(&opening, store, identity).await
			})
			.await
			.map(Some),
		}
	}
}

/// The queue whose gate moves, and the time the pass runs at.
#[derive(Debug, Clone)]
pub(crate) struct GateAt {
	pub root_thread_id: Uuid,
	pub queue_name: String,
	pub now: DateTime<Utc>,
}

/// How the sample reaches its consumer, read from the journaled delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Consumer {
	/// A live Run of the consumer reads the result.
	Reads {
		role: String,
		run: Uuid,
		delivery: Option<Uuid>,
	},
	/// The recipient accepted a result that holds no file to read, or that only
	/// another Node can read (ADR 0244).
	Accepted {
		role: String,
		delivery: Uuid,
	},
	Rejected {
		role: String,
	},
	NotYet {
		reason: UnverifiableReason,
		detail: &'static str,
	},
}

impl Consumer {
	/// What a proof by this consumer rests on. `None` when it proves nothing.
	fn source(&self) -> Option<ProofSource> {
		match self {
			Self::Reads { run, delivery, .. } => Some(ProofSource::Run {
				run: *run,
				delivery: *delivery,
			}),
			Self::Accepted { delivery, .. } => Some(ProofSource::Accepted {
				delivery: *delivery,
			}),
			Self::Rejected { .. } | Self::NotYet { .. } => None,
		}
	}
}

/// One started check with everything the host resolved for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sample {
	pub check: PilotCheck,
	pub result: Option<ItemResult>,
	/// The result's text, as the Journal and the delivery notice hold it.
	pub text: String,
	pub consumer: Consumer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PilotVerificationStepResult {
	Verified {
		receipt: Box<ConsumerReceipt>,
	},
	/// The sample ended without proof.
	RepairableFailure {
		attempts: u32,
		taint_recorded: bool,
		intervention: Option<PilotInterventionReason>,
	},
	Unverifiable {
		reason: UnverifiableReason,
		deadline_at: Option<DateTime<Utc>>,
		intervention: Option<PilotInterventionReason>,
	},
	/// The check is no longer the gate's: its sample, result or configuration
	/// changed during the read, or a taint reached it. No conclusion was recorded.
	Stale,
}

fn mismatch_source_event_id(check: &PilotCheck, observed: &Sha256Digest) -> Uuid {
	Uuid::new_v5(
		&PILOT_TAINT_NAMESPACE,
		format!(
			"{}:{}:{}",
			check.route.queue.root_thread_id(),
			check.sequence,
			observed.as_str()
		)
		.as_bytes(),
	)
}

fn refused(refusal: GateRefusal) -> Error {
	match refusal {
		GateRefusal::Unauthorized => Error::ForbiddenBecause(ForbiddenReason::PolicyDenied),
		GateRefusal::Invalid => Error::ToolRefused(
			CallRefusal::PilotNotAccepted {
				words: refusal.to_string(),
			}
			.refused(),
		),
		_ => Error::Conflict(refusal.to_string()),
	}
}

fn queue_id(state: &Saved, queue_name: &str) -> Result<QueueId> {
	let stream = state
		.stream
		.as_ref()
		.ok_or_else(|| Error::NotFound("Conducted Card not found".into()))?;
	Ok(QueueId::new(
		stream.tenant.clone(),
		stream.subnode,
		queue_name,
	)?)
}

fn gate<'a>(state: &'a Saved, queue_name: &str) -> Result<Option<&'a PilotGate>> {
	Ok(state
		.state
		.queues
		.get(queue_name)
		.ok_or_else(|| Error::NotFound("Work Queue not found".into()))?
		.state
		.pilot_gate
		.as_ref())
}

/// Decide one gate input on the journaled queue. Changes nothing.
pub(crate) fn decide(
	state: &Saved,
	queue_name: &str,
	input: &PilotGateInput,
	now: DateTime<Utc>,
) -> Result<std::result::Result<Vec<PilotGateEvent>, GateRefusal>> {
	let queue = queue_id(state, queue_name)?;
	Ok(state
		.state
		.queues
		.get(queue_name)
		.ok_or_else(|| Error::NotFound("Work Queue not found".into()))?
		.decide_pilot(&queue, input, now))
}

/// Journal what a fact that already happened means to the gate. A queue without
/// a live gate takes no notice. Any other refusal fails the transaction: the
/// fact and the gate would disagree about the queue.
pub(crate) async fn observe_in(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	input: &PilotGateInput,
	now: DateTime<Utc>,
) -> Result<()> {
	if gate(state, queue_name)?.is_none_or(|gate| !gate.is_active() || gate.is_closed()) {
		return Ok(());
	}
	let events = decide(state, queue_name, input, now)?.map_err(refused)?;
	let key = format!("pilot:{queue_name}:{}", state.state.sequence);
	record_in(store, tx, state, queue_name, events, key).await
}

/// Journal decided gate events and refresh the queue the dispatcher reads.
pub(crate) async fn record_in(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	events: Vec<PilotGateEvent>,
	key: String,
) -> Result<()> {
	if events.is_empty() {
		return Ok(());
	}
	let gate = queue_id(state, queue_name)?;
	state
		.change_in(
			store,
			tx,
			JournalChange::PilotGateRecorded {
				queue: queue_name.to_owned(),
				gate,
				events,
			},
			key,
		)
		.await?;
	sync_queue(state, queue_name)?;
	Ok(())
}

/// The item whose finished work is the current sample, and its Item Task.
fn finished_sample(state: &Saved, queue_name: &str) -> Option<(String, SampleProgress, Uuid)> {
	let queue = &state.state.queues.get(queue_name)?.state;
	let gate = queue.pilot_gate.as_ref()?;
	let progress = gate.sample_progress()?;
	let item = gate.sample_item()?;
	let task = queue.items.get(item)?.child_task_id?;
	matches!(progress, SampleProgress::Finished(_)).then(|| (item.to_owned(), progress, task))
}

/// How often the recipients decided about the item. It only ever grows, so it
/// is the version of what the item delivered.
fn delivery_version(state: &Saved, queue_name: &str, item: &str) -> u64 {
	state
		.runtime
		.queues
		.get(queue_name)
		.and_then(|queue| queue.executions.get(item))
		.map_or(0, |exec| {
			exec.deliveries.values().map(|d| d.version()).sum()
		})
}

/// Tell the gate what the finished sample delivered, or that a recipient changed
/// its decision since: the earlier proof is of another version then.
pub(crate) async fn refresh_delivery_in(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &mut Saved,
	queue_name: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let Some((item_id, SampleProgress::Finished(attempt_id), task)) =
		finished_sample(state, queue_name)
	else {
		return Ok(());
	};
	let delivery_version = delivery_version(state, queue_name, &item_id);
	let known = gate(state, queue_name)?.and_then(PilotGate::sample_delivery);
	if known.is_some_and(|known| known.delivery_version == delivery_version) {
		return Ok(());
	}
	let Some(result) = result_in(&mut *tx, state, task).await? else {
		return Ok(());
	};
	let delivery = PilotDelivery {
		item_id,
		attempt_id,
		deliverable_id: result.deliverable,
		delivery_version,
		digest: result.digest,
	};
	let input = PilotGateInput::DeliveryRecorded(delivery);
	observe_in(store, tx, state, queue_name, &input, now).await
}

async fn result_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &Saved,
	item_task: Uuid,
) -> Result<Option<ItemResult>> {
	let Some(stream) = &state.stream else {
		return Ok(None);
	};
	let Some(root) =
		lineage::owning_root_task_id_of_thread_in(&mut *tx, &stream.tenant, stream.subnode).await?
	else {
		return Ok(None);
	};
	let graph = lineage::load_graph_in(&mut *tx, &stream.tenant, root).await?;
	Ok(item_result(&graph, item_task))
}

/// Who reads the sample, from the journaled deliveries and the live team.
fn consumer_of(state: &Saved, check: &PilotCheck, result: Option<&ItemResult>) -> Consumer {
	let has_files = result.is_some_and(|result| !result.files.is_empty());
	let endpoints = &check.route.endpoints;
	if endpoints.consumer() == CONDUCTOR {
		return match state.runtime.conductor {
			Some(run) if has_files => Consumer::Reads {
				role: CONDUCTOR.into(),
				run,
				delivery: None,
			},
			Some(_) => Consumer::NotYet {
				reason: UnverifiableReason::Undelivered,
				detail: "The pilot item handed over no file, so nothing proves its result. Its Item Output Folder holds what it wrote. Where the text alone is the wanted result, pilot_decide waives the gate once the gate asks for a decision.",
			},
			None => Consumer::NotYet {
				reason: UnverifiableReason::ConsumerAbsent,
				detail: "The team has no Conductor that could read the pilot result.",
			},
		};
	}
	let delivered: Vec<_> = state
		.runtime
		.queues
		.get(check.route.queue.queue())
		.and_then(|queue| queue.executions.get(&check.item_id))
		.into_iter()
		.flat_map(|exec| &exec.deliveries)
		.filter(|(_, delivery)| delivery.delivered() && endpoints.is_consumer(&delivery.recipient))
		.collect();
	let decided = |wanted| {
		delivered
			.iter()
			.find(|(_, delivery)| delivery.state() == wanted)
	};
	if let Some((_, rejected)) = decided(DecisionState::Rejected) {
		return Consumer::Rejected {
			role: rejected.recipient.clone(),
		};
	}
	if has_files
		&& let Some((id, delivery, run)) = delivered.iter().find_map(|(id, delivery)| {
			Some((
				*id,
				*delivery,
				deliveries::current_run(&state.runtime, delivery)?,
			))
		}) {
		return Consumer::Reads {
			role: delivery.recipient.clone(),
			run,
			delivery: Some(*id),
		};
	}
	fn on_node(delivery: &Delivery) -> bool {
		matches!(delivery.destination, Destination::Node { .. })
	}
	// Files that lie here are read. Accepting them proves nothing about the read.
	if let Some((id, accepted)) = delivered.iter().find(|(_, delivery)| {
		delivery.state() == DecisionState::Accepted && (!has_files || on_node(delivery))
	}) {
		return Consumer::Accepted {
			role: accepted.recipient.clone(),
			delivery: **id,
		};
	}
	let remote = delivered.iter().any(|(_, delivery)| on_node(delivery));
	let (reason, detail) = if delivered.is_empty() {
		(UnverifiableReason::Undelivered, NOT_DELIVERED)
	} else if remote {
		(
			UnverifiableReason::SilentNode,
			"The recipient on another Node has not decided about the pilot result yet.",
		)
	} else if has_files {
		(
			UnverifiableReason::ConsumerAbsent,
			"No Run of the recipient can read the pilot result now.",
		)
	} else {
		(
			UnverifiableReason::PendingDecision,
			"The pilot item handed over no file its recipient can read. The recipient has to accept the result with queue_delivery_decide.",
		)
	};
	Consumer::NotYet { reason, detail }
}

/// Resolve everything the check reads from the state of this transaction.
async fn sample_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &Saved,
	queue_name: &str,
	check: PilotCheck,
) -> Result<Sample> {
	let row = state
		.state
		.queues
		.get(queue_name)
		.and_then(|queue| queue.state.items.get(&check.item_id));
	let text = row.and_then(|row| row.summary.clone()).unwrap_or_default();
	let result = match row.and_then(|row| row.child_task_id) {
		Some(task) => result_in(tx, state, task).await?,
		None => None,
	};
	Ok(Sample {
		consumer: consumer_of(state, &check, result.as_ref()),
		check,
		result,
		text,
	})
}

/// Tell the Conductor how a pilot goes on. Ordinary items complete silently
/// (ADR 0215); a pilot never does, because the whole queue waits for it. The key
/// names the content, so a repeated pass says nothing twice.
#[allow(clippy::too_many_arguments)]
async fn notify_conductor(
	store: &Store,
	tx: &mut native::Transaction,
	state: &Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	status_label: &str,
	detail: &str,
	occasion: &str,
) -> Result<()> {
	let Some(conductor) = state.runtime.conductor else {
		return Ok(());
	};
	let notice: [NoticeText; 1] = [QueueNotice::PilotStatus {
		queue: queue_name.to_owned(),
		item: item_id.to_owned(),
		status: status_label.to_owned(),
		detail: detail.to_owned(),
	}
	.into()];
	let key = format!(
		"{}wq-pilot:{root_thread_id}:{queue_name}:{occasion}:{}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
		crate::registry::digest(&json!(render_texts(&notice))),
	);
	notify_run_caused(store, tx, conductor, &notice, key, state.cause()).await
}

/// The gate's epoch when `item_id` is the current sample. Ask before the change
/// that ends the item: the same change already names the next sample.
pub(crate) fn sampled(state: &Saved, queue_name: &str, item_id: &str) -> Option<u64> {
	let queue = &state.state.queues.get(queue_name)?.state;
	queue
		.is_pilot_item(item_id)
		.then(|| queue.pilot_gate.as_ref().and_then(PilotGate::epoch))
		.flatten()
}

/// Notify the Conductor about the attempt of an item that was the sample in
/// `epoch`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn notify_pilot_progress(
	store: &Store,
	tx: &mut native::Transaction,
	state: &Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	item_id: &str,
	epoch: u64,
	status_label: &str,
	detail: &str,
) -> Result<()> {
	notify_conductor(
		store,
		tx,
		state,
		root_thread_id,
		queue_name,
		item_id,
		status_label,
		detail,
		&format!("e{epoch}:{item_id}"),
	)
	.await
}

/// Tell the Conductor about an open Intervention and how to end it.
async fn notify_intervention(
	store: &Store,
	tx: &mut native::Transaction,
	state: &Saved,
	root_thread_id: Uuid,
	queue_name: &str,
) -> Result<()> {
	let Some(view) = gate(state, queue_name)?.and_then(PilotGate::view) else {
		return Ok(());
	};
	let (Some(reason), Some(conductor)) = (view.intervention, state.runtime.conductor) else {
		return Ok(());
	};
	let cause = match reason {
		PilotInterventionReason::RepairBudgetExhausted => PilotCause::RepairBudgetExhausted {
			samples: view.repair_attempts_used,
		},
		PilotInterventionReason::UnverifiableDeadlineExceeded => PilotCause::Unverifiable,
	};
	let notice: [NoticeText; 1] = [QueueNotice::PilotIntervention {
		queue: queue_name.to_owned(),
		team: root_thread_id,
		epoch: view.epoch,
		cause,
		last_failure: view.reason.map(|reason| reason.to_string()),
	}
	.into()];
	let key = format!(
		"{}wq-pilot-intervention:{root_thread_id}:{queue_name}:{}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
		view.epoch
	);
	notify_run_caused(store, tx, conductor, &notice, key, state.cause()).await
}

/// Run `$work` on the Card's journaled state in one retried transaction of the
/// host and persist it. `None` when the Card is closed or its team ended.
macro_rules! journaled {
	($outside:expr, $f:expr, $host:expr, $at:expr, |$access:ident, $state:ident| $work:expr) => {
		batch::retry!(async {
			let Some(mut access) = $host.begin($outside, &$f.store).await? else {
				return Ok(None);
			};
			batch::begin(&mut **access.tx).await?;
			let result = native::borrowed(async {
				if !teams::lock_open_root(&mut access, $at.root_thread_id).await? {
					return Ok(None);
				}
				let Some(mut state) = super::super::saved(&mut access, $at.root_thread_id).await?
				else {
					return Ok(None);
				};
				if state.runtime.stopped.is_some() || state.state.stopped.is_some() {
					return Ok(None);
				}
				let ($access, $state) = (&mut access, &mut state);
				let value = $work.await?;
				persist_state_in_tx(&mut **access.tx, $at.root_thread_id, &mut state).await?;
				Ok(Some(value))
			})
			.await;
			let result = batch::finish(&mut **access.tx, result).await;
			access.finish(result).await
		})
		.await
	};
}

/// Why a sample proves nothing any more.
enum Lost {
	/// Its consumer may not read the result.
	Authority,
	/// A confirmed Deliverable Taint reaches the result.
	Tainted(DeliverableId),
	/// The result is no longer where the consumer read it, or goes to another
	/// Run than the one that read it.
	Changed,
	/// Somebody is publishing into the Space of the result, or has since the read,
	/// so nobody can tell.
	Busy,
}

/// Whether what a read of `sample` at `places` showed still holds in this
/// transaction. Its consumer's access and the taints change without any row of
/// the queue.
async fn lost_in(
	access: &mut Access,
	at: &GateAt,
	sample: &Sample,
	places: Option<&ReadPlaces>,
	reader: &dyn ConsumerReader,
) -> Result<Option<Lost>> {
	if let Some(delivery) = &sample.check.delivery {
		let tenant = access.identity.tenant.clone();
		let root_task = owning_root_task(access, at.root_thread_id).await?;
		let graph = lineage::load_graph_in(&mut **access.tx, &tenant, root_task).await?;
		let inputs = lineage::work_queue_inputs_in(
			&mut **access.tx,
			&tenant,
			root_task,
			&graph,
			at.root_thread_id,
			&at.queue_name,
			std::slice::from_ref(&sample.check.item_id),
		)
		.await?
		.remove(&sample.check.item_id)
		.unwrap_or_default();
		if graph.has_unaccepted_taint(delivery.deliverable_id, &inputs) {
			return Ok(Some(Lost::Tainted(delivery.deliverable_id)));
		}
	}
	let Consumer::Reads { run, .. } = &sample.consumer else {
		return Ok(None);
	};
	let standing = reader
		.standing_in(access.tx.native_mut(), sample, *run, places)
		.await?;
	Ok(match standing {
		Standing::Unchanged => None,
		Standing::Denied => Some(Lost::Authority),
		Standing::Changed => Some(Lost::Changed),
		Standing::Busy => Some(Lost::Busy),
	})
}

/// Whether it is open that a file read at `places` is gone or has other content:
/// somebody published into the Space of the result, or the consumer may no longer
/// look. Anything else that changed since the read leaves the fact as it is.
async fn unsettled_in(
	access: &mut Access,
	sample: &Sample,
	places: Option<&ReadPlaces>,
	reader: &dyn ConsumerReader,
) -> Result<Option<Lost>> {
	let Consumer::Reads { run, .. } = &sample.consumer else {
		return Ok(None);
	};
	let standing = reader
		.standing_in(access.tx.native_mut(), sample, *run, places)
		.await?;
	Ok(match standing {
		Standing::Busy => Some(Lost::Busy),
		Standing::Denied => Some(Lost::Authority),
		Standing::Unchanged | Standing::Changed => None,
	})
}

/// The sample whose proof lets the waiting items of `queue` start.
async fn proved_in(access: &mut Access, state: &Saved, queue: &str) -> Result<Option<Sample>> {
	let Some(current) = gate(state, queue)?.filter(|gate| gate.is_active() && !gate.is_closed())
	else {
		return Ok(None);
	};
	let Some(PilotVerificationOutcome::Verified { receipt }) = current.verification() else {
		return Ok(None);
	};
	let waits = state.state.queues[queue]
		.state
		.items
		.values()
		.any(|item| item.status == QueueItemStatus::Pending);
	if !waits {
		return Ok(None);
	}
	let binding = receipt.binding();
	let check = PilotCheck {
		sequence: current.check_sequence().unwrap_or_default(),
		route: binding.route.clone(),
		item_id: binding.delivery.item_id.clone(),
		attempt_id: binding.delivery.attempt_id,
		delivery: Some(binding.delivery.clone()),
	};
	sample_in(&mut **access.tx, state, queue, check)
		.await
		.map(Some)
}

/// End a proof that no longer holds before anything starts on it. Runs in the
/// transaction that starts the items, so no change comes between the two.
pub(super) async fn recheck_proof_in(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	at: &GateAt,
	reader: &dyn ConsumerReader,
) -> Result<()> {
	let queue = &at.queue_name;
	if !state.state.queues.contains_key(queue) {
		return Ok(());
	}
	let Some(proved) = proved_in(access, state, queue).await? else {
		return Ok(());
	};
	let proof = gate(state, queue)?
		.and_then(PilotGate::proved_by)
		.map(|(source, places)| (source, places.cloned()));
	let lost = match proof {
		Some((source, places)) if proved.consumer.source() == Some(source) => {
			lost_in(access, at, &proved, places.as_ref(), reader).await?
		}
		_ => Some(Lost::Changed),
	};
	let input = match lost {
		None => return Ok(()),
		Some(Lost::Authority) => PilotGateInput::ConsumerAuthorityRevoked,
		Some(Lost::Tainted(id)) => PilotGateInput::DeliverableTainted(id),
		// Nothing may start on a proof nobody can confirm. Waiting for the Space
		// here would have no end; the next check has a deadline.
		Some(Lost::Changed | Lost::Busy) => PilotGateInput::DeliveryChanged,
	};
	observe_in(&f.store, &mut **access.tx, state, queue, &input, at.now).await
}

/// Bring the gate up to date, wake the Conductor about an Intervention, and
/// start the check of the current sample, which has to be read next. A check
/// whose reader was lost is taken over: reading again is harmless and only the
/// first conclusion counts.
async fn advance(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	host: Host<'_>,
	at: &GateAt,
	reader: &dyn ConsumerReader,
) -> Result<Option<Sample>> {
	let next: Result<Option<Option<Sample>>> =
		journaled!(outside, f, host, at, |access, state| advance_in(
			f, access, state, at, reader
		));
	Ok(next?.flatten())
}

async fn advance_in(
	f: &Federation,
	access: &mut Access,
	state: &mut Saved,
	at: &GateAt,
	reader: &dyn ConsumerReader,
) -> Result<Option<Sample>> {
	let queue = &at.queue_name;
	let live = |gate: &PilotGate| gate.is_active() && !gate.is_closed();
	if !state.state.queues.contains_key(queue) || !gate(state, queue)?.is_some_and(live) {
		return Ok(None);
	}
	// The deadline passes although no row changes.
	state
		.observe_gate(&mut **access.tx, queue, PilotOccasion::default(), at.now)
		.await?;
	refresh_delivery_in(&f.store, &mut **access.tx, state, queue, at.now).await?;
	let current = gate(state, queue)?.ok_or_else(|| refused(GateRefusal::NotActivated))?;
	match current.verification() {
		Some(PilotVerificationOutcome::InterventionRequired { .. }) => {
			notify_intervention(
				&f.store,
				access.tx.native_mut(),
				state,
				at.root_thread_id,
				queue,
			)
			.await?;
			return Ok(None);
		}
		Some(PilotVerificationOutcome::Verified { .. }) => {
			recheck_proof_in(access, f, state, at, reader).await?;
			if matches!(
				gate(state, queue)?.and_then(PilotGate::verification),
				Some(PilotVerificationOutcome::Verified { .. })
			) {
				return Ok(None);
			}
			// Items wait on the proof that just ended, so read again at once.
		}
		_ => {}
	}
	let check = match gate(state, queue)?.and_then(PilotGate::pending_check) {
		Some(check) => check.clone(),
		None => {
			let events = match decide(state, queue, &PilotGateInput::StartCheck, at.now)? {
				Ok(events) => events,
				Err(GateRefusal::CheckNotReady) => return Ok(None),
				Err(refusal) => return Err(refused(refusal)),
			};
			let Some(check) = events.iter().find_map(|event| match event {
				PilotGateEvent::CheckStarted(check) => Some(check.clone()),
				_ => None,
			}) else {
				return Ok(None);
			};
			let key = format!("pilot-check:{queue}:{}:start", check.sequence);
			record_in(&f.store, &mut **access.tx, state, queue, events, key).await?;
			check
		}
	};
	sample_in(&mut **access.tx, state, queue, check)
		.await
		.map(Some)
}

/// What the consumer's access shows, and what the gate makes of it.
async fn inspect(
	outside: &mut aidash_application::OutsideTx,
	sample: &Sample,
	reader: &dyn ConsumerReader,
) -> PilotReadOutcome {
	match &sample.consumer {
		Consumer::Reads { run, .. } => reader.read(outside, sample, *run).await,
		Consumer::Accepted { .. } => match &sample.result {
			Some(result) => PilotReadOutcome::Read {
				observed: result.digest.clone(),
				mismatched: Vec::new(),
				places: None,
			},
			None => PilotReadOutcome::Unverifiable {
				reason: UnverifiableReason::Undelivered,
				detail: "The pilot sample has no recorded result yet.".into(),
			},
		},
		Consumer::Rejected { role } => PilotReadOutcome::MissingExpectedOutput {
			detail: format!("The recipient {role:?} rejected the pilot result."),
			places: None,
		},
		Consumer::NotYet { reason, detail } => PilotReadOutcome::Unverifiable {
			reason: *reason,
			detail: (*detail).to_owned(),
		},
	}
}

struct Finding {
	finding: CheckFinding,
	mismatched: Vec<Mismatch>,
	/// Where the consumer looked for each file. `None` when it looked itself for none.
	places: Option<ReadPlaces>,
	detail: String,
}

fn finding(sample: &Sample, outcome: PilotReadOutcome) -> Result<Finding> {
	let (finding, mismatched, places, detail) = match outcome {
		PilotReadOutcome::Read {
			observed,
			mismatched,
			places,
		} => {
			let (Consumer::Reads { role, .. } | Consumer::Accepted { role, .. }, Some(source)) =
				(&sample.consumer, sample.consumer.source())
			else {
				return Err(Error::Internal("a pilot result was read by nobody".into()));
			};
			let authority = VerificationAuthority::IntendedConsumerRole { role: role.clone() };
			(
				CheckFinding::Read {
					observed,
					authority,
					source,
					places: places.clone(),
				},
				mismatched,
				places,
				"The consumer read the pilot result.".to_owned(),
			)
		}
		PilotReadOutcome::MissingExpectedOutput { detail, places } => (
			CheckFinding::Missing {
				reason: NonEmptyReason::parse(detail.clone())?,
			},
			Vec::new(),
			places,
			detail,
		),
		PilotReadOutcome::Unverifiable { reason, detail } => {
			let finding = CheckFinding::Unverifiable { reason };
			(finding, Vec::new(), None, detail)
		}
	};
	Ok(Finding {
		finding,
		mismatched,
		places,
		detail,
	})
}

/// Take the gate of one queue one step further: journal the check, read outside
/// any DB transaction as the consumer the host resolved, then conclude against
/// the live gate in a short write transaction (ADR 0219, ADR 0234, ADR 0253
/// Section 4).
pub(crate) async fn step(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	host: Host<'_>,
	at: &GateAt,
	reader: &dyn ConsumerReader,
) -> Result<PilotVerificationStepResult> {
	provider_io::require_no_transaction("pilot gate verification");
	let Some(sample) = advance(outside, f, host, at, reader).await? else {
		return Ok(PilotVerificationStepResult::Stale);
	};
	let outcome = inspect(outside, &sample, reader).await;
	let found = finding(&sample, outcome)?;
	let result: Result<Option<PilotVerificationStepResult>> =
		journaled!(outside, f, host, at, |access, state| conclude_in(
			f, access, state, at, &sample, &found, reader
		));
	Ok(result?.unwrap_or(PilotVerificationStepResult::Stale))
}

#[allow(clippy::too_many_arguments)]
async fn conclude_in(
	f: &Federation,
	access: &mut Access,
	state: &mut Saved,
	at: &GateAt,
	sample: &Sample,
	found: &Finding,
	reader: &dyn ConsumerReader,
) -> Result<PilotVerificationStepResult> {
	let queue = &at.queue_name;
	let check = &sample.check;
	if !state.state.queues.contains_key(queue) {
		return Ok(PilotVerificationStepResult::Stale);
	}
	// The read took time, and a clearance needs what still holds here. A file that
	// is gone or differs stays a fact, but not for another consumer, which has to
	// read for itself, not for one that lost its access, and not while a publication
	// may bring the file.
	let places = found.places.as_ref();
	let lost = match (&found.finding, &check.delivery) {
		_ if consumer_of(state, check, sample.result.as_ref()) != sample.consumer => {
			Some(Lost::Changed)
		}
		(CheckFinding::Read { observed, .. }, Some(delivery)) if *observed == delivery.digest => {
			lost_in(access, at, sample, places, reader).await?
		}
		(CheckFinding::Read { .. } | CheckFinding::Missing { .. }, _) => {
			unsettled_in(access, sample, places, reader).await?
		}
		_ => None,
	};
	// Nothing is known about what is there now, which the next check finds out.
	// Recording that keeps the first deadline, however often it happens.
	let unknown = |reason, detail: &str| {
		finding(
			sample,
			PilotReadOutcome::Unverifiable {
				reason,
				detail: detail.into(),
			},
		)
	};
	let replaced;
	let found = match lost {
		None => found,
		Some(Lost::Changed) => {
			replaced = unknown(
				UnverifiableReason::DestinationChanged,
				"The delivered result or its consumer changed during the read.",
			)?;
			&replaced
		}
		Some(Lost::Busy) => {
			replaced = unknown(
				UnverifiableReason::PublicationInProgress,
				"The Space of the delivered result was published into during the check.",
			)?;
			&replaced
		}
		Some(Lost::Tainted(id)) => {
			let input = PilotGateInput::DeliverableTainted(id);
			observe_in(&f.store, &mut **access.tx, state, queue, &input, at.now).await?;
			return Ok(PilotVerificationStepResult::Stale);
		}
		Some(Lost::Authority) => {
			replaced = unknown(
				UnverifiableReason::PermissionPending,
				"The consumer may no longer read the delivered result.",
			)?;
			&replaced
		}
	};
	let input = PilotGateInput::ConcludeCheck {
		check: Box::new(check.clone()),
		finding: found.finding.clone(),
	};
	let events = match decide(state, queue, &input, at.now)? {
		Ok(events) => events,
		Err(GateRefusal::Stale | GateRefusal::Closed | GateRefusal::Conflict) => {
			return Ok(PilotVerificationStepResult::Stale);
		}
		Err(refusal) => return Err(refused(refusal)),
	};
	if events.is_empty() {
		// Another reader already recorded this conclusion.
		return step_result(state, queue, &found.finding, false);
	}
	let failure = events.iter().find_map(|event| match event {
		PilotGateEvent::SampleFailed { reason } => Some(reason.clone()),
		_ => None,
	});
	let mut taint_recorded = false;
	if let Some(receipt) = events.iter().find_map(|event| match event {
		PilotGateEvent::ClearanceGranted(receipt) => Some(receipt.clone()),
		_ => None,
	}) {
		bind_receipt_in(access, state, at, sample, receipt).await?;
	} else if let (CheckFinding::Read { observed, .. }, Some(delivery), Some(reason)) =
		(&found.finding, &check.delivery, &failure)
	{
		taint_mismatch_in(access, at, sample, found, observed, delivery, reason).await?;
		taint_recorded = true;
	}
	let key = format!("pilot-check:{queue}:{}:conclude", check.sequence);
	record_in(&f.store, &mut **access.tx, state, queue, events, key).await?;
	if taint_recorded && let Some(delivery) = &check.delivery {
		// The same result delivered again must not become a sample.
		let tainted = PilotGateInput::DeliverableTainted(delivery.deliverable_id);
		observe_in(&f.store, &mut **access.tx, state, queue, &tainted, at.now).await?;
	}

	let result = step_result(state, queue, &found.finding, taint_recorded)?;
	let detail = failure
		.as_ref()
		.map_or(found.detail.as_str(), NonEmptyReason::as_str);
	report_in(f, access, state, at, check, &result, detail).await?;
	Ok(result)
}

/// Taint exactly the files whose content the consumer found changed.
async fn taint_mismatch_in(
	access: &mut Access,
	at: &GateAt,
	sample: &Sample,
	found: &Finding,
	observed: &Sha256Digest,
	delivery: &PilotDelivery,
	reason: &NonEmptyReason,
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let root_task_id = owning_root_task(access, at.root_thread_id).await?;
	let whole = [Mismatch {
		deliverable: delivery.deliverable_id,
		expected: delivery.digest.clone(),
		observed: observed.clone(),
	}];
	let mismatched = if found.mismatched.is_empty() {
		&whole[..]
	} else {
		&found.mismatched
	};
	for mismatch in mismatched {
		lineage::record_digest_mismatch_taint_in(
			&mut **access.tx,
			&tenant,
			root_task_id,
			mismatch_source_event_id(&sample.check, &mismatch.observed),
			mismatch.deliverable,
			mismatch.expected.clone(),
			mismatch.observed.clone(),
			reason,
			at.now,
		)
		.await?;
	}
	Ok(())
}

/// Wake the Conductor about the outcome of a check and record it as an event.
async fn report_in(
	f: &Federation,
	access: &mut Access,
	state: &Saved,
	at: &GateAt,
	check: &PilotCheck,
	result: &PilotVerificationStepResult,
	detail: &str,
) -> Result<()> {
	let queue = &at.queue_name;
	let root = at.root_thread_id;
	let (label, event, attempts) = match result {
		PilotVerificationStepResult::Verified { .. } => {
			(Some("verified"), Some("work_queue.pilot_verified"), 0)
		}
		PilotVerificationStepResult::RepairableFailure {
			attempts,
			intervention,
			..
		} => (
			Some("repair_required"),
			intervention.map(|_| "work_queue.pilot_intervention"),
			*attempts,
		),
		PilotVerificationStepResult::Unverifiable { intervention, .. } => (
			(detail != NOT_DELIVERED).then_some("not verified yet"),
			intervention.map(|_| "work_queue.pilot_intervention"),
			0,
		),
		PilotVerificationStepResult::Stale => return Ok(()),
	};
	if let Some(label) = label {
		notify_conductor(
			&f.store,
			access.tx.native_mut(),
			state,
			root,
			queue,
			&check.item_id,
			label,
			detail,
			&check.attempt_id.as_uuid().to_string(),
		)
		.await?;
	}
	if let Some(event) = event {
		f.store
			.event(
				access.tx.native_mut(),
				Some(root),
				event,
				json!({
					"queue": queue,
					"item_id": check.item_id,
					"deliverable_id": check.delivery.as_ref().map(|d| d.deliverable_id),
					"config_generation": check.route.config_generation,
					"attempts": attempts,
				}),
			)
			.await?;
	}
	notify_intervention(&f.store, access.tx.native_mut(), state, root, queue).await
}

async fn owning_root_task(access: &mut Access, root_thread_id: Uuid) -> Result<Uuid> {
	lineage::owning_root_task_id_of_thread_in(
		&mut **access.tx,
		&access.identity.tenant,
		root_thread_id,
	)
	.await?
	.ok_or_else(|| Error::NotFound("Owning Root Task not found".into()))
}

/// Bind the proof to the Delivery it was read through and to the lineage of the
/// Deliverable, without waiting for a wave manifest.
async fn bind_receipt_in(
	access: &mut Access,
	state: &mut Saved,
	at: &GateAt,
	sample: &Sample,
	receipt: ConsumerReceipt,
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let root_task_id = owning_root_task(access, at.root_thread_id).await?;
	let delivery = match &sample.consumer {
		Consumer::Reads { delivery, .. } => *delivery,
		Consumer::Accepted { delivery, .. } => Some(*delivery),
		Consumer::Rejected { .. } | Consumer::NotYet { .. } => None,
	};
	if let Some(delivery) = delivery {
		let item = &sample.check.item_id;
		let binding = state
			.runtime
			.queues
			.get_mut(&at.queue_name)
			.and_then(|queue| {
				queue.update_progress(item, |progress| {
					progress.deliveries.get_mut(&delivery).map(|delivery| {
						delivery.bind_consumer_receipt(&at.queue_name, item, receipt.clone())
					})
				})
			})
			.flatten()
			.ok_or_else(|| Error::NotFound("Work Queue Delivery not found".into()))?
			.map_err(|why| Error::Conflict(why.into()))?;
		lineage::record_binding_in(&mut **access.tx, &tenant, root_task_id, &binding).await?;
	}
	lineage::record_binding_in(
		&mut **access.tx,
		&tenant,
		root_task_id,
		&DeliverableBinding::ConsumerVerified {
			receipt: Box::new(receipt),
		},
	)
	.await
}

/// Report where the gate stands after the conclusion.
fn step_result(
	state: &Saved,
	queue_name: &str,
	finding: &CheckFinding,
	taint_recorded: bool,
) -> Result<PilotVerificationStepResult> {
	let Some(gate) = gate(state, queue_name)? else {
		return Ok(PilotVerificationStepResult::Stale);
	};
	let verification = gate.verification();
	let intervention = match &verification {
		Some(PilotVerificationOutcome::InterventionRequired { reason }) => Some(*reason),
		_ => None,
	};
	Ok(match (verification, finding) {
		(Some(PilotVerificationOutcome::Verified { receipt }), _) => {
			PilotVerificationStepResult::Verified { receipt }
		}
		(_, CheckFinding::Unverifiable { reason }) => PilotVerificationStepResult::Unverifiable {
			reason: *reason,
			deadline_at: gate.unverifiable_window().map(|window| window.deadline_at),
			intervention,
		},
		_ => PilotVerificationStepResult::RepairableFailure {
			attempts: gate.repair_attempts_used().unwrap_or_default(),
			taint_recorded,
			intervention,
		},
	})
}

/// The queues of `state` whose gate is live, for the evaluation pass.
pub(crate) fn live_gates(state: &Saved) -> Vec<String> {
	state
		.state
		.queues
		.iter()
		.filter(|(_, queue)| {
			!queue.state.stopped
				&& queue
					.state
					.pilot_gate
					.as_ref()
					.is_some_and(|gate| gate.is_active() && !gate.is_closed())
		})
		.map(|(name, _)| name.clone())
		.collect()
}

/// The evaluation pass of a Card's Pilot Gates. A queue that fails here does not
/// keep the others from their step; the next pass repeats it.
pub(crate) async fn verify_samples(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &aidash_application::tenancy::TenancyScope,
	root_thread_id: Uuid,
	creator_run_id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let creator = match f.store.run(outside, scope, creator_run_id).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => return Ok(()),
		Err(error) => return Err(error),
	};
	let queues = {
		let mut tx = f.store.pool.begin_with(outside, scope).await?;
		let state = super::super::journal::read(&mut **tx, root_thread_id).await?;
		tx.commit().await?;
		state.as_ref().map(live_gates).unwrap_or_default()
	};
	let reader = ConsumerRunReader::new(f);
	for queue_name in queues {
		let at = GateAt {
			root_thread_id,
			queue_name,
			now,
		};
		if let Err(error) = Box::pin(step(outside, f, Host::Creator(&creator), &at, &reader)).await
		{
			tracing::warn!(card = %root_thread_id, queue = at.queue_name, %error, "Pilot Gate step failed this tick");
		}
	}
	Ok(())
}

/// The exit somebody takes and why.
pub(crate) struct Decision {
	pub exit: PilotExit,
	pub reason: NonEmptyReason,
}

impl Decision {
	/// The exits that do not end the queue. Closing it is the queue's own
	/// operation, and only a person has it (ADR 0244).
	pub(crate) fn parse(decision: &str, reason: &str) -> Result<Self> {
		let reason = NonEmptyReason::parse(reason)
			.map_err(|_| Error::ToolRefused(CallRefusal::ReasonMissing.refused()))?;
		let exit = match decision {
			"retry" => PilotExit::Retry,
			"waive" => PilotExit::Waive {
				reason: reason.clone(),
			},
			_ => {
				return Err(Error::ToolRefused(
					CallRefusal::PilotChoiceMissing.refused(),
				));
			}
		};
		Ok(Self { exit, reason })
	}
}

/// Record one exit of the gate. `operator` comes from the caller's own access,
/// read in this transaction. `expected_epoch` is the state it decided about.
#[allow(clippy::too_many_arguments)]
async fn operate_in(
	store: &Store,
	access: &mut Access,
	state: &mut Saved,
	root_thread_id: Uuid,
	queue_name: &str,
	operator: GateOperator,
	expected_epoch: u64,
	decision: &Decision,
) -> Result<WorkQueueSummary> {
	let input = PilotGateInput::Operator {
		epoch: expected_epoch,
		operator: operator.clone(),
		exit: decision.exit.clone(),
	};
	let events = decide(state, queue_name, &input, Utc::now())?.map_err(refused)?;
	record_in(
		store,
		&mut **access.tx,
		state,
		queue_name,
		events,
		format!("pilot-exit:{queue_name}:e{expected_epoch}"),
	)
	.await?;
	let event = match decision.exit {
		PilotExit::Retry => "work_queue.pilot_retried",
		PilotExit::Waive { .. } => "work_queue.pilot_waived",
		PilotExit::Close => "work_queue.pilot_closed",
	};
	store
		.event(
			access.tx.native_mut(),
			Some(root_thread_id),
			event,
			json!({
				"queue": queue_name,
				"epoch": expected_epoch,
				"decided_by": operator.subject,
				"reason": decision.reason.as_str(),
			}),
		)
		.await?;
	persist_state_in_tx(&mut **access.tx, root_thread_id, state).await?;
	let queue = &state.runtime.queues[queue_name];
	super::emit_queue_gauges(&queue.state);
	Ok(queue.summary())
}

/// `pilot_decide`: the live Conductor retries or waives a Pilot Gate of its own
/// team or of a team its Task Plan started. Queues of two teams may share a name,
/// so `team` names the one it means, and `epoch` the state it saw: a decision
/// that comes late never ends a gate it is not about.
pub(crate) async fn decide_as_conductor(
	access: &mut Access,
	f: &Federation,
	run: &aidash_domain::Run,
	input: &serde_json::Value,
) -> Result<serde_json::Value> {
	let queue = input["queue"]
		.as_str()
		.ok_or_else(|| Error::ToolRefused(CallRefusal::WorkQueueNameMissing.refused()))?;
	let team = input["team"]
		.as_str()
		.and_then(|team| Uuid::parse_str(team).ok())
		.ok_or_else(|| Error::ToolRefused(CallRefusal::PilotTeamMissing.refused()))?;
	let epoch = input["epoch"]
		.as_u64()
		.ok_or_else(|| Error::ToolRefused(CallRefusal::PilotEpochMissing.refused()))?;
	let decision = Decision::parse(
		input["decision"].as_str().unwrap_or_default(),
		input["reason"].as_str().unwrap_or_default(),
	)?;
	super::super::taint::conducted_root(access, run).await?;
	let mut state = super::super::named_team(access, run, team, queue).await?;
	let operator = GateOperator {
		kind: GateOperatorKind::Conductor,
		subject: format!("conductor:{}", run.id),
		authority_current: true,
	};
	match operate_in(
		&f.store, access, &mut state, team, queue, operator, epoch, &decision,
	)
	.await
	{
		Ok(summary) => Ok(json!({"status":"recorded","queue":summary})),
		// The Conductor reads why, as for a Breaker Hold it may not resume.
		Err(Error::Conflict(reason)) => {
			let refusal = aidash_domain::coordination::Refusal::PilotDecisionRefused {
				words: reason.clone(),
			};
			let mut output = refusal.receipt("refused");
			output["reason"] = json!(reason);
			Ok(output)
		}
		Err(error) => Err(error),
	}
}

/// A person takes an exit of the Pilot Gate they saw at `expected_epoch`. Their
/// access to the Card is read again in the transaction that records it, and the
/// Conductor hears of it.
pub(crate) async fn decide_as_person(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	actor: Actor,
	root_thread_id: Uuid,
	queue_name: &str,
	expected_epoch: u64,
	decision: &Decision,
) -> Result<WorkQueueSummary> {
	batch::retry!(outside; async {
		crate::apps::workspaces::access::Lease::scoped(
			outside,
			&f.store,
			actor.clone(),
			root_thread_id,
			"message.create",
			async |lease| {
		batch::begin(&mut **lease.access_mut().tx).await?;
		let result = native::borrowed(async {
			let access = lease.access_mut();
			crate::apps::identity::services::person::require_person(access).await?;
			let own_words = crate::apps::identity::services::person::wrote_as_person(access).await?;
			teams::require_open_root(access, root_thread_id).await?;
			let mut state = super::super::saved(access, root_thread_id)
				.await?
				.filter(|state| state.runtime.queues.contains_key(queue_name))
				.ok_or_else(|| Error::NotFound("queue unavailable".into()))?;
			let subject = access.identity.subject.clone();
			let summary = operate_in(
				&f.store,
				access,
				&mut state,
				root_thread_id,
				queue_name,
				GateOperator {
					kind: GateOperatorKind::Person,
					subject: subject.clone(),
					authority_current: true,
				},
				expected_epoch,
				decision,
			)
			.await?;
			if let Some(conductor) = state.runtime.conductor {
				let taken = match decision.exit {
					PilotExit::Retry => "started a new round of",
					PilotExit::Waive { .. } => "waived",
					PilotExit::Close => "closed",
				};
				notify_run_caused(
					&f.store,
					access.tx.native_mut(),
					conductor,
					&[
						QueueNotice::PilotDecided {
							queue: queue_name.to_string(),
							by: subject.to_string(),
							exit: taken.to_owned(),
						}
						.into(),
						if own_words {
							NoticeText::person(decision.reason.as_str().to_owned())
						} else {
							NoticeText::unrecorded(decision.reason.as_str().to_owned())
						},
					],
					format!(
						"{}wq-pilot-exit:{root_thread_id}:{queue_name}:e{expected_epoch}",
						aidash_domain::run_input::TEAM_NOTICE_PREFIX
					),
					state.cause(),
				)
				.await?;
			}
			Ok(summary)
		})
		.await;
		batch::finish(&mut **lease.access_mut().tx, result).await
			},
		)
		.await
	})
	.await
}

#[cfg(test)]
#[path = "pilot/tests.rs"]
mod tests;
