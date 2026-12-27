//! Recovery, reminder, and idempotent redelivery for Work Queue Item Asks whose
//! persistent external team seat ended (#1607).
//!
//! When an Item inside a Work Queue asks an outside team seat (`OpenRequestKind::ExternalMember`)
//! and that expert Run ends before answering every open `request_id`:
//! - Preserve every `OpenRequest` address verbatim; never broadcast one reply across
//!   requests or synthesize implicit `work_return` answers.
//! - Never fail completed requests, sibling items, or unaffected Card participants.
//! - Classify liveness solely from terminal Run/Task states (`Completed`, `Failed`,
//!   `Cancelled`, or removed seat); never treat an expired lease as terminal.
//! - Remind the outside expert once per unanswered `request_id` on clean completion so
//!   ignored requests do not trap it in an infinite completion loop.
//! - Surface per-request recovery state to callers, waiters, `plan::view`, and the
//!   Conductor wake ledger, and idempotently redeliver open requests to an
//!   authorized restarted Run under full read checks.

use super::super::{Access, Error, Federation, Result, Saved, journal, recipient_subjects, teams};
use super::{
	ItemParticipant, ItemParticipantStatus, OpenRequest, OpenRequestKind, files, notify_run_caused,
};
use crate::apps::execution::models::RunInput;
use crate::apps::identity::models::AuthorizationRunRead;
use crate::apps::workspaces::models::Message;
use crate::apps::workspaces::repositories::goals;
use crate::apps::workspaces::serializers::entities::Message as MessageContract;
use crate::database::Record as _;
use crate::database::native;
use crate::store::Store;
use aidash_domain::Run;
use aidash_domain::agent_result::{NoticeText, QueueNotice};
use aidash_domain::intervention::{Kind as InterventionKind, Summary as InterventionSummary};
use aidash_domain::run_input::{
	EXTERNAL_ASK_AGAIN_KEY as REDELIVER_KEY_PART, EXTERNAL_ASK_KEY,
	EXTERNAL_ASK_REMINDER_KEY as REMINDER_KEY_PART, TEAM_NOTICE_PREFIX,
};
use aidash_domain::run_state::contracts::{
	EndingState, ExecutionLifecycle, InputAdmission, ProgressContext, ProgressContract,
	derive_progress,
};
use aidash_domain::topology::work_queue::QueueEvent;
use aidash_domain::topology::work_queue::delivery::EvidenceStatus;
use reinhardt::Model;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::QueryStatementBuilder;
use reinhardt::query::{
	Alias, ColumnRef, Condition, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const ENDED_KEY_PART: &str = "wq-expert-ended";
const INTERVENTION_KEY_PART: &str = "wq-expert-intervention";
const REFUSED_KEY_PART: &str = "wq-expert-refused";
const OP_EXPERT_ENDED: &str = "expert_ended";
const OP_EXPERT_INTERVENTION: &str = "expert_intervention";
const OP_EXPERT_REDELIVERED: &str = "expert_redelivered";
const OP_EXPERT_REDELIVERY_REFUSED: &str = "expert_redelivery_refused";
const MAX_NOTICE_LIMIT: usize = 1_048_576;

/// Liveness classification of a persistent external seat (`OpenRequestKind::ExternalMember`).
///
/// Derived from PR 2's six-axis typed contracts (`ExecutionLifecycle`, `InputAdmission`,
/// `ProgressContract`). A `PAUSED` Run stays non-terminal with open Asks intact and
/// without re-delivery. Leases (`lease_owner` and `run_leases`) are intentionally ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SeatLiveness {
	Live {
		task_id: Uuid,
		run_id: Uuid,
	},
	Paused {
		task_id: Uuid,
		run_id: Uuid,
		kind: InterventionKind,
		intervention: Option<InterventionSummary>,
		input_admission: InputAdmission,
	},
	Pending {
		task_id: Uuid,
	},
	Ended {
		task_id: Option<Uuid>,
		run_id: Option<Uuid>,
		phase: Option<String>,
		control: Option<String>,
	},
}

impl SeatLiveness {
	fn marker(&self) -> String {
		match self {
			Self::Ended {
				run_id: Some(run), ..
			} => format!("run:{run}"),
			Self::Ended {
				task_id: Some(task),
				..
			} => format!("task:{task}"),
			Self::Ended { .. } => "removed".to_owned(),
			Self::Paused {
				intervention: Some(summary),
				..
			} => format!("intervention:{}", summary.intervention_id),
			Self::Paused { run_id, kind, .. } => {
				let label = serde_json::to_value(kind)
					.ok()
					.and_then(|v| v.as_str().map(str::to_owned))
					.unwrap_or_else(|| "paused".into());
				format!("paused:{run_id}:{label}")
			}
			Self::Live { run_id, .. } => format!("live:{run_id}"),
			Self::Pending { task_id } => format!("pending:{task_id}"),
		}
	}

	fn phase_summary(&self) -> &str {
		match self {
			Self::Ended {
				phase: Some(phase), ..
			} => phase.as_str(),
			Self::Ended {
				control: Some(control),
				..
			} => control.as_str(),
			Self::Ended { .. } => "ENDED",
			Self::Paused { .. } => "PAUSED",
			Self::Live { .. } => "LIVE",
			Self::Pending { .. } => "PENDING",
		}
	}
}

/// Per-request recovery payload surfaced to the Conductor on plan refresh and wake notices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExpertRecovery {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub entry_id: Option<String>,
	pub card: Uuid,
	pub queue: String,
	pub item_id: String,
	pub seat: String,
	pub request_id: String,
	pub asker: String,
	pub asker_task: Uuid,
	pub thread: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ended_run: Option<Uuid>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ended_task: Option<Uuid>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub phase: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub control: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub refused_run: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub intervention: Option<InterventionSummary>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub input_admission: Option<String>,
	pub reason: String,
}

/// Aggregated expert recoveries across a plan's readable Card Threads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PlanRecoveries {
	pub entries: BTreeMap<String, Vec<ExpertRecovery>>,
	pub all: Vec<ExpertRecovery>,
	pub silent_node: Option<String>,
}

#[derive(Clone, Debug)]
struct OpenExternalAsk {
	card: Uuid,
	queue: String,
	item_id: String,
	request: OpenRequest,
	cause: Option<(i64, String, Uuid)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingWake {
	key: String,
	notice: QueueNotice,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RedeliveryReadCheck {
	Allowed,
	Refused(String),
}

struct RunSnapshot {
	run: Run,
	tenant_deletion: Option<Uuid>,
}

/// Returns `true` only when `ExecutionLifecycle` reached a terminal outcome or
/// an explicit cancellation request. A `PAUSED` Run stays `ExecutionLifecycle::Active`
/// and is never classified as terminal (ADR 0227 §2, §6).
pub(crate) fn seat_lifecycle_ended(lifecycle: ExecutionLifecycle) -> bool {
	matches!(
		lifecycle,
		ExecutionLifecycle::Terminal(_) | ExecutionLifecycle::Ending(EndingState::CancelRequested)
	)
}

fn input_admission_label(admission: InputAdmission) -> &'static str {
	match admission {
		InputAdmission::Accept => "accept",
		InputAdmission::Defer(_) => "defer",
		InputAdmission::Refuse(_) => "refuse",
	}
}

/// Classifies an expert seat Run via PR 2's six-axis typed contracts, separating
/// `ExecutionLifecycle` (liveness), `InputAdmission` (message acceptance), and
/// `ProgressContract` (processing progress / Intervention).
pub(crate) fn classify_seat_run(
	run: &Run,
	task_terminal: bool,
	open_intervention: Option<&InterventionSummary>,
	tenant_deletion: Option<Uuid>,
	conducted_child: bool,
) -> SeatLiveness {
	if seat_lifecycle_ended(run.execution_lifecycle()) {
		return SeatLiveness::Ended {
			task_id: Some(run.task_id),
			run_id: Some(run.id),
			phase: Some(run.phase().as_str().to_owned()),
			control: Some(run.control.as_str().to_owned()),
		};
	}
	let input_admission = run.input_admission(
		task_terminal,
		run.ledger_worker_ready,
		run.lease_owner.is_some(),
	);
	let progress = derive_progress(
		&run.state,
		&run.recovery,
		run.control,
		run.control_source,
		tenant_deletion,
		open_intervention.map(|s| s.kind),
		ProgressContext {
			conducted_child,
			..ProgressContext::default()
		},
	);
	if let ProgressContract::NeedsIntervention { kind, .. } = progress {
		return SeatLiveness::Paused {
			task_id: run.task_id,
			run_id: run.id,
			kind,
			intervention: open_intervention.cloned(),
			input_admission,
		};
	}
	SeatLiveness::Live {
		task_id: run.task_id,
		run_id: run.id,
	}
}

fn task_status_is_terminal(status: &str) -> bool {
	matches!(status, "COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED")
}

fn intervention_wake_key(seat: &str, marker: &str) -> String {
	format!("{TEAM_NOTICE_PREFIX}{INTERVENTION_KEY_PART}:{seat}:{marker}")
}

fn paused_wait_reason_prefix(seat: &str) -> String {
	format!("External expert seat `{seat}` is paused pending Intervention")
}

fn is_paused_wait_reason_for(reason: &str, seat: &str) -> bool {
	reason.starts_with(&paused_wait_reason_prefix(seat))
}

fn paused_wait_reason(
	queue: &str,
	item_id: &str,
	req: &OpenRequest,
	kind: InterventionKind,
	input_admission: InputAdmission,
) -> String {
	let kind_label = serde_json::to_value(kind)
		.ok()
		.and_then(|v| v.as_str().map(str::to_owned))
		.unwrap_or_else(|| "paused".into());
	let admission_note = if input_admission == InputAdmission::Accept {
		"input admission remains open"
	} else {
		"input admission currently deferred or refused"
	};
	format!(
		"External expert seat `{}` is paused pending Intervention ({kind_label}; {admission_note}) before answering request `{}` on queue `{}` item `{}`; open Ask kept intact without re-delivery.",
		req.target, req.request_id, queue, item_id
	)
}

fn event_has_intervention_marker(history: &[QueueEvent], seat: &str, marker: &str) -> bool {
	let marker_prefix = format!("marker={marker};");
	history.iter().any(|e| {
		e.operation == OP_EXPERT_INTERVENTION
			&& e.to.as_deref() == Some(seat)
			&& e.reason
				.as_deref()
				.is_some_and(|r| r.starts_with(&marker_prefix))
	})
}

/// Records an idempotent Intervention observation for a paused external expert seat.
/// Keeps open Asks intact, never re-delivers them, and wakes the Conductor once per Intervention.
fn apply_paused_expert_to_item(
	card: Uuid,
	queue: &str,
	item_id: &str,
	participants: &BTreeMap<String, ItemParticipant>,
	prog: &mut super::ItemExecutionProgress,
	req: &OpenRequest,
	liveness: &SeatLiveness,
) -> (bool, Option<(String, String)>, Option<PendingWake>) {
	let SeatLiveness::Paused {
		run_id,
		kind,
		intervention,
		input_admission,
		..
	} = liveness
	else {
		return (false, None, None);
	};
	let wait = paused_wait_reason(queue, item_id, req, *kind, *input_admission);
	let wait_update = pending_asker_wait_reason(participants, &req.asker, wait.clone());
	let marker = liveness.marker();
	if event_has_intervention_marker(&prog.history, &req.target, &marker) {
		return (false, wait_update, None);
	}
	super::push_progress_event(
		prog,
		OP_EXPERT_INTERVENTION,
		Some(req.asker.clone()),
		Some(req.target.clone()),
		Some(req.thread.clone()),
		None,
		Some(req.request_id.clone()),
		Some(ended_event_reason(&marker, &wait)),
	);
	let fields = json!({
		"card": card,
		"queue": queue,
		"item_id": item_id,
		"seat": req.target,
		"request_id": req.request_id,
		"asker": req.asker,
		"asker_task": req.asker_task,
		"thread": req.thread,
		"run_id": run_id,
		"intervention_kind": kind,
		"intervention": intervention,
		"input_admission": input_admission_label(*input_admission),
	});
	let wake = PendingWake {
		key: intervention_wake_key(&req.target, &marker),
		notice: QueueNotice::ExpertIntervention {
			fields,
			state: wait,
		},
	};
	(true, wait_update, Some(wake))
}

fn reminder_key(run_id: Uuid, request_id: &str) -> String {
	format!("{TEAM_NOTICE_PREFIX}{REMINDER_KEY_PART}:{run_id}:{request_id}")
}

fn ended_wake_key(
	queue: &str,
	item_id: &str,
	seat: &str,
	request_id: &str,
	marker: &str,
) -> String {
	format!("{TEAM_NOTICE_PREFIX}{ENDED_KEY_PART}:{queue}:{item_id}:{seat}:{request_id}:{marker}")
}

pub(crate) fn redeliver_key(queue: &str, item_id: &str, request_id: &str, run_id: Uuid) -> String {
	format!("{TEAM_NOTICE_PREFIX}{REDELIVER_KEY_PART}:{queue}:{item_id}:{request_id}:{run_id}")
}

fn refused_wake_key(
	queue: &str,
	item_id: &str,
	seat: &str,
	request_id: &str,
	run_id: Uuid,
) -> String {
	format!("{TEAM_NOTICE_PREFIX}{REFUSED_KEY_PART}:{queue}:{item_id}:{seat}:{request_id}:{run_id}")
}

fn ended_wait_reason(
	queue: &str,
	item_id: &str,
	req: &OpenRequest,
	liveness: &SeatLiveness,
) -> String {
	format!(
		"External expert seat `{}` ended ({}) before answering request `{}` on queue `{}` item `{}`; awaiting authorized Conductor recovery or seat restart.",
		req.target,
		liveness.phase_summary(),
		req.request_id,
		queue,
		item_id
	)
}

fn refused_wait_reason(
	queue: &str,
	item_id: &str,
	req: &OpenRequest,
	run_id: Uuid,
	why: &str,
) -> String {
	format!(
		"Redelivery of request `{}` on queue `{}` item `{}` to restarted seat `{}` Run `{run_id}` was refused by read checks: {why}",
		req.request_id, queue, item_id, req.target
	)
}

fn redelivered_wait_reason(seat: &str) -> String {
	format!("Waiting for answer from `{seat}`.")
}

fn ended_event_reason(marker: &str, summary: &str) -> String {
	format!("marker={marker}; {summary}")
}

fn refused_event_reason(run_id: Uuid, why: &str) -> String {
	format!("run={run_id}; {why}")
}

fn event_has_ended_marker(history: &[QueueEvent], request_id: &str, marker: &str) -> bool {
	let marker_prefix = format!("marker={marker};");
	if marker == "removed" {
		// If the seat was later restarted & redelivered, a subsequent removal is new.
		return history
			.iter()
			.rev()
			.filter(|e| e.request_id.as_deref() == Some(request_id))
			.find(|e| {
				matches!(
					e.operation.as_str(),
					OP_EXPERT_ENDED | OP_EXPERT_REDELIVERED
				)
			})
			.is_some_and(|e| {
				e.operation == OP_EXPERT_ENDED
					&& e.reason
						.as_deref()
						.is_some_and(|r| r.starts_with(&marker_prefix))
			});
	}
	history.iter().any(|e| {
		e.operation == OP_EXPERT_ENDED
			&& e.request_id.as_deref() == Some(request_id)
			&& e.reason
				.as_deref()
				.is_some_and(|r| r.starts_with(&marker_prefix))
	})
}

fn has_unresolved_ended_event(history: &[QueueEvent], request_id: &str) -> bool {
	history
		.iter()
		.rev()
		.filter(|e| e.request_id.as_deref() == Some(request_id))
		.find(|e| {
			matches!(
				e.operation.as_str(),
				OP_EXPERT_ENDED | OP_EXPERT_REDELIVERED
			)
		})
		.is_some_and(|e| e.operation == OP_EXPERT_ENDED)
}

fn latest_ended_run_from_history(history: &[QueueEvent], request_id: &str) -> Option<Uuid> {
	history
		.iter()
		.rev()
		.find(|e| e.operation == OP_EXPERT_ENDED && e.request_id.as_deref() == Some(request_id))
		.and_then(|e| {
			let reason = e.reason.as_deref()?;
			let rest = reason.strip_prefix("marker=run:")?;
			let raw = rest.split(';').next()?;
			Uuid::parse_str(raw.trim()).ok()
		})
}

fn has_redelivery_refusal(
	history: &[QueueEvent],
	request_id: &str,
	run_id: Uuid,
) -> Option<String> {
	let run_prefix = format!("run={run_id};");
	history.iter().rev().find_map(|e| {
		if e.operation == OP_EXPERT_REDELIVERY_REFUSED
			&& e.request_id.as_deref() == Some(request_id)
			&& e.reason
				.as_deref()
				.is_some_and(|r| r.starts_with(&run_prefix))
		{
			e.reason
				.as_deref()
				.and_then(|r| r.strip_prefix(&run_prefix))
				.map(|s| s.trim().to_owned())
		} else {
			None
		}
	})
}

fn pending_asker_wait_reason(
	participants: &BTreeMap<String, ItemParticipant>,
	asker: &str,
	reason: String,
) -> Option<(String, String)> {
	let participant = participants.get(asker)?;
	if participant.status != ItemParticipantStatus::Waiting {
		return None;
	}
	if participant.wait_reason.as_deref() == Some(reason.as_str()) {
		return None;
	}
	Some((asker.to_owned(), reason))
}

/// Applies ended-expert status for a single open external request on an item execution,
/// returning an optional participant wait-reason update and idempotent Conductor wake payload.
#[allow(clippy::too_many_arguments)]
fn apply_ended_expert_to_item(
	card: Uuid,
	queue: &str,
	item_id: &str,
	participants: &BTreeMap<String, ItemParticipant>,
	prog: &mut super::ItemExecutionProgress,
	req: &OpenRequest,
	liveness: &SeatLiveness,
) -> (bool, Option<(String, String)>, Option<PendingWake>) {
	let wait = ended_wait_reason(queue, item_id, req, liveness);
	let wait_update = pending_asker_wait_reason(participants, &req.asker, wait.clone());
	let marker = liveness.marker();
	if event_has_ended_marker(&prog.history, &req.request_id, &marker) {
		return (false, wait_update, None);
	}
	super::push_progress_event(
		prog,
		OP_EXPERT_ENDED,
		Some(req.asker.clone()),
		Some(req.target.clone()),
		Some(req.thread.clone()),
		None,
		Some(req.request_id.clone()),
		Some(ended_event_reason(&marker, &wait)),
	);

	let (ended_run, ended_task, phase, control) = match liveness {
		SeatLiveness::Ended {
			task_id,
			run_id,
			phase,
			control,
		} => (*run_id, *task_id, phase.clone(), control.clone()),
		_ => (None, None, None, None),
	};
	let fields = json!({
		"card": card,
		"queue": queue,
		"item_id": item_id,
		"seat": req.target,
		"request_id": req.request_id,
		"asker": req.asker,
		"asker_task": req.asker_task,
		"thread": req.thread,
		"ended_run": ended_run,
		"ended_task": ended_task,
		"phase": phase,
		"control": control,
	});
	let wake = PendingWake {
		key: ended_wake_key(queue, item_id, &req.target, &req.request_id, &marker),
		notice: QueueNotice::ExpertEnded {
			fields,
			state: wait,
		},
	};
	(true, wait_update, Some(wake))
}

/// Records an idempotent read-check refusal for a restarted expert Run without failing
/// the item, siblings, or unaffected requests.
#[allow(clippy::too_many_arguments)]
fn apply_redelivery_refusal_to_item(
	card: Uuid,
	queue: &str,
	item_id: &str,
	participants: &BTreeMap<String, ItemParticipant>,
	prog: &mut super::ItemExecutionProgress,
	req: &OpenRequest,
	run_id: Uuid,
	why: &str,
) -> (bool, Option<(String, String)>, Option<PendingWake>) {
	let wait = refused_wait_reason(queue, item_id, req, run_id, why);
	let wait_update = pending_asker_wait_reason(participants, &req.asker, wait.clone());
	if has_redelivery_refusal(&prog.history, &req.request_id, run_id).is_some() {
		return (false, wait_update, None);
	}
	super::push_progress_event(
		prog,
		OP_EXPERT_REDELIVERY_REFUSED,
		Some(req.asker.clone()),
		Some(req.target.clone()),
		Some(req.thread.clone()),
		None,
		Some(req.request_id.clone()),
		Some(refused_event_reason(run_id, why)),
	);

	let fields = json!({
		"evidence": EvidenceStatus::Unverifiable,
		"card": card,
		"queue": queue,
		"item_id": item_id,
		"seat": req.target,
		"request_id": req.request_id,
		"asker": req.asker,
		"asker_task": req.asker_task,
		"thread": req.thread,
		"restarted_run": run_id,
	});
	let wake = PendingWake {
		key: refused_wake_key(queue, item_id, &req.target, &req.request_id, run_id),
		notice: QueueNotice::ExpertRedeliveryRefused {
			fields,
			why: why.to_owned(),
		},
	};
	(true, wait_update, Some(wake))
}

fn mark_redelivered_on_item(
	participants: &BTreeMap<String, ItemParticipant>,
	prog: &mut super::ItemExecutionProgress,
	req: &OpenRequest,
	run_id: Uuid,
) -> (bool, Option<(String, String)>) {
	let wait_update = pending_asker_wait_reason(
		participants,
		&req.asker,
		redelivered_wait_reason(&req.target),
	);
	let marker = format!("redelivered to run {run_id}");
	let already_logged = prog.history.iter().any(|e| {
		e.operation == OP_EXPERT_REDELIVERED
			&& e.request_id.as_deref() == Some(req.request_id.as_str())
			&& e.reason.as_deref() == Some(marker.as_str())
	});
	if !already_logged {
		super::push_progress_event(
			prog,
			OP_EXPERT_REDELIVERED,
			Some(req.asker.clone()),
			Some(req.target.clone()),
			Some(req.thread.clone()),
			None,
			Some(req.request_id.clone()),
			Some(marker),
		);
		return (true, wait_update);
	}
	(false, wait_update)
}

#[derive(Debug, PartialEq, Eq)]
enum Redelivery {
	Skip,
	Retry,
	CheckPriorLedger,
}

/// Consult older Runs only when the Journal has no unresolved end event.
fn redelivery_for_run(
	history: &[QueueEvent],
	request_id: &str,
	run_id: Uuid,
	received: bool,
) -> Redelivery {
	if received || has_redelivery_refusal(history, request_id, run_id).is_some() {
		Redelivery::Skip
	} else if has_unresolved_ended_event(history, request_id) {
		Redelivery::Retry
	} else {
		Redelivery::CheckPriorLedger
	}
}

/// Collects per-request recovery records from a Card's queues given pre-inspected seat liveness.
fn collect_recoveries_from_runtime(
	runtime: &teams::Runtime,
	entry_id: Option<&str>,
	card: Uuid,
	liveness_by_seat: &BTreeMap<String, SeatLiveness>,
) -> Vec<ExpertRecovery> {
	let mut recoveries = Vec::new();
	for (queue_name, queue_rt) in &runtime.queues {
		for (item_id, exec) in &queue_rt.executions {
			if exec.phase.is_terminal() {
				continue;
			}
			for req in &exec.open_requests {
				if req.kind != OpenRequestKind::ExternalMember {
					continue;
				}
				let Some(liveness) = liveness_by_seat.get(&req.target) else {
					continue;
				};
				match liveness {
					SeatLiveness::Ended {
						task_id,
						run_id,
						phase,
						control,
					} => {
						recoveries.push(ExpertRecovery {
							entry_id: entry_id.map(str::to_owned),
							card,
							queue: queue_name.clone(),
							item_id: item_id.clone(),
							seat: req.target.clone(),
							request_id: req.request_id.clone(),
							asker: req.asker.clone(),
							asker_task: req.asker_task,
							thread: req.thread.clone(),
							ended_run: *run_id,
							ended_task: *task_id,
							phase: phase.clone(),
							control: control.clone(),
							refused_run: None,
							intervention: None,
							input_admission: None,
							reason: ended_wait_reason(queue_name, item_id, req, liveness),
						});
					}
					SeatLiveness::Paused {
						task_id,
						run_id,
						kind,
						intervention,
						input_admission,
					} => {
						recoveries.push(ExpertRecovery {
							entry_id: entry_id.map(str::to_owned),
							card,
							queue: queue_name.clone(),
							item_id: item_id.clone(),
							seat: req.target.clone(),
							request_id: req.request_id.clone(),
							asker: req.asker.clone(),
							asker_task: req.asker_task,
							thread: req.thread.clone(),
							ended_run: None,
							ended_task: Some(*task_id),
							phase: Some("PAUSED".into()),
							control: Some("PAUSED".into()),
							refused_run: None,
							intervention: intervention.clone(),
							input_admission: Some(input_admission_label(*input_admission).into()),
							reason: paused_wait_reason(
								queue_name,
								item_id,
								req,
								*kind,
								*input_admission,
							),
						});
						let _ = run_id;
					}
					SeatLiveness::Live { run_id, .. } => {
						if let Some(why) =
							has_redelivery_refusal(&exec.history, &req.request_id, *run_id)
						{
							recoveries.push(ExpertRecovery {
								entry_id: entry_id.map(str::to_owned),
								card,
								queue: queue_name.clone(),
								item_id: item_id.clone(),
								seat: req.target.clone(),
								request_id: req.request_id.clone(),
								asker: req.asker.clone(),
								asker_task: req.asker_task,
								thread: req.thread.clone(),
								ended_run: latest_ended_run_from_history(
									&exec.history,
									&req.request_id,
								),
								ended_task: None,
								phase: None,
								control: None,
								refused_run: Some(*run_id),
								intervention: None,
								input_admission: None,
								reason: refused_wait_reason(
									queue_name, item_id, req, *run_id, &why,
								),
							});
						}
					}
					SeatLiveness::Pending { .. } => {}
				}
			}
		}
	}
	recoveries
}

/// Filters `open` requests down to those that have not already been reminded on `run_id`.
fn select_unreminded_requests(
	run_id: Uuid,
	open: Vec<OpenExternalAsk>,
	existing_inputs: &[aidash_domain::run_input::RunInput],
) -> Vec<OpenExternalAsk> {
	let prefix = format!("{TEAM_NOTICE_PREFIX}{REMINDER_KEY_PART}:{run_id}:");
	let reminded: BTreeSet<&str> = existing_inputs
		.iter()
		.filter_map(|input| input.idempotency_key.strip_prefix(&prefix))
		.collect();
	open.into_iter()
		.filter(|item| !reminded.contains(item.request.request_id.as_str()))
		.collect()
}

fn missing_reply_reminder(item: &OpenExternalAsk) -> QueueNotice {
	QueueNotice::ExternalReplyOwed {
		queue: item.queue.clone(),
		item: item.item_id.clone(),
		asker: item.request.asker.clone(),
		thread: item.request.thread.clone(),
		request_id: item.request.request_id.clone(),
		seat: item.request.target.clone(),
	}
}

async fn candidate_subnodes_for_run(
	tx: &mut crate::database::native::Transaction,
	run: &Run,
) -> Result<BTreeSet<Uuid>> {
	let mut candidates = BTreeSet::new();
	let participant_subnodes: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("subnode"))
			.from(Alias::new("subnode_journal_participants"))
			.and_where(Expr::col("member_task").eq(Expr::value(run.task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	candidates.extend(participant_subnodes);

	let card = super::super::requests::parent_card(&mut **tx, run.thread_id).await?;
	if let Some(card) = card {
		candidates.insert(card);
		let item_subnodes: Vec<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("subnode"))
				.distinct()
				.from(Alias::new("subnode_journal_items"))
				.and_where(Expr::col("card").eq(Expr::value(card)))
				.and_where(Expr::col("status").eq("running"))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **tx)
		.await?;
		candidates.extend(item_subnodes);
	} else {
		candidates.insert(run.thread_id);
	}
	Ok(candidates)
}

fn matching_external_seats(
	runtime: &teams::Runtime,
	task_id: Uuid,
	run_id: Uuid,
) -> BTreeSet<String> {
	runtime
		.members
		.iter()
		.chain(runtime.draining_members.iter())
		.filter(|(_, member)| member.task == task_id || member.run == Some(run_id))
		.map(|(seat, _)| seat.clone())
		.collect()
}

/// Reminds a persistent outside team expert before final completion when it holds open
/// Work Queue item `ask` requests (`OpenRequestKind::ExternalMember`).
///
/// Sends at most one reminder per `(run.id, request_id)` so an expert that finishes again
/// after receiving the reminder (or after answering only a subset of requests) is never
/// trapped in an infinite loop.
pub(crate) fn request_missing_replies<'a>(
	store: &'a Store,
	tx: &'a mut crate::database::native::Transaction,
	run: &'a Run,
) -> futures_util::future::BoxFuture<'a, Result<bool>> {
	Box::pin(request_missing_replies_inner(store, tx, run))
}

async fn request_missing_replies_inner(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	run: &Run,
) -> Result<bool> {
	let candidates = candidate_subnodes_for_run(tx, run).await?;
	let mut open = Vec::new();
	for subnode in candidates {
		let exists: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(subnode)))
				.and_where(Expr::col("deleted_at").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		if exists.is_none() {
			continue;
		}
		let Some(state) = journal::read(&mut **tx, subnode).await? else {
			continue;
		};
		if state.runtime.queues.is_empty() {
			continue;
		}
		let seats = matching_external_seats(&state.runtime, run.task_id, run.id);
		if seats.is_empty() {
			continue;
		}
		let cause = state
			.cause()
			.map(|(seq, key, trace)| (seq, key.to_owned(), trace));
		for (queue_name, queue_rt) in &state.runtime.queues {
			for (item_id, exec) in &queue_rt.executions {
				if exec.phase.is_terminal() {
					continue;
				}
				for req in &exec.open_requests {
					if req.kind == OpenRequestKind::ExternalMember && seats.contains(&req.target) {
						open.push(OpenExternalAsk {
							card: subnode,
							queue: queue_name.clone(),
							item_id: item_id.clone(),
							request: req.clone(),
							cause: cause.clone(),
						});
					}
				}
			}
		}
	}
	if open.is_empty() {
		return Ok(false);
	}
	open.sort_by(|a, b| {
		(a.card, &a.queue, &a.item_id, &a.request.request_id).cmp(&(
			b.card,
			&b.queue,
			&b.item_id,
			&b.request.request_id,
		))
	});

	let inputs = RunInput::for_run(&mut **tx, run.id).await?;
	let unreminded = select_unreminded_requests(run.id, open, &inputs);
	if unreminded.is_empty() {
		return Ok(false);
	}
	for item in &unreminded {
		let key = reminder_key(run.id, &item.request.request_id);
		let content: [NoticeText; 1] = [missing_reply_reminder(item).into()];
		let cause = item
			.cause
			.as_ref()
			.map(|(seq, dedup, trace)| (*seq, dedup.as_str(), *trace));
		notify_run_caused(store, tx, run.id, &content, key.clone(), cause).await?;
		if RunInput::for_run(&mut **tx, run.id)
			.await?
			.iter()
			.any(|input| input.idempotency_key == key)
		{
			AskDelivery {
				queue: item.queue.clone(),
				item: item.item_id.clone(),
				request_id: item.request.request_id.clone(),
				participant: item.request.target.clone(),
				task: run.task_id,
				source: None,
				delivery_kind: DeliveryKind::Reminder,
			}
			.record(&mut **tx, run.id, &key)
			.await?;
		}
	}
	Ok(true)
}

async fn load_run_snapshot(
	tx: &mut dyn TransactionExecutor,
	run_id: Uuid,
) -> Result<Option<RunSnapshot>> {
	let Some(model) = crate::apps::execution::models::Run::objects()
		.filter(crate::apps::execution::models::Run::field_id().eq(run_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
	else {
		return Ok(None);
	};
	let pending = model.pending.0.clone();
	let run: Run = model.try_into()?;
	let (_, _, tenant_deletion) =
		aidash_domain::run_state::decode_with_deletion(run.phase(), pending)?;
	Ok(Some(RunSnapshot {
		run,
		tenant_deletion,
	}))
}

async fn load_task_runs(
	tx: &mut dyn TransactionExecutor,
	task_id: Uuid,
) -> Result<Vec<RunSnapshot>> {
	let models = crate::apps::execution::models::Run::objects()
		.filter(crate::apps::execution::models::Run::field_task_id().eq(task_id))
		.order_by(&["-id"])
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	let mut snapshots = Vec::with_capacity(models.len());
	for model in models {
		let pending = model.pending.0.clone();
		let run: Run = model.try_into()?;
		let (_, _, tenant_deletion) =
			aidash_domain::run_state::decode_with_deletion(run.phase(), pending)?;
		snapshots.push(RunSnapshot {
			run,
			tenant_deletion,
		});
	}
	Ok(snapshots)
}

async fn generation_pending_for_task(
	tx: &mut dyn TransactionExecutor,
	task_id: Uuid,
) -> Result<bool> {
	native::query_scalar(
		&Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from(Alias::new("generation_requests"))
					.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
					.and_where(Expr::col("status").is_in(["QUEUED", "PENDING_APPROVAL", "ACTIVE"]))
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
}

async fn task_terminal_status(
	tx: &mut dyn TransactionExecutor,
	task_id: Uuid,
) -> Result<Option<String>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("status"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
}

async fn inspect_seat_liveness(
	tx: &mut dyn TransactionExecutor,
	runtime: &teams::Runtime,
	seat: &str,
) -> Result<SeatLiveness> {
	let Some(member) = runtime
		.members
		.get(seat)
		.or_else(|| runtime.draining_members.get(seat))
	else {
		return Ok(SeatLiveness::Ended {
			task_id: None,
			run_id: None,
			phase: Some("REMOVED".into()),
			control: None,
		});
	};

	let task_terminal = task_terminal_status(tx, member.task)
		.await?
		.is_some_and(|status| task_status_is_terminal(&status));
	if let Some(run_id) = member.run
		&& let Some(snapshot) = load_run_snapshot(tx, run_id).await?
	{
		let open_intervention =
			crate::apps::execution::repositories::interventions::summaries(tx, &[snapshot.run.id])
				.await?
				.remove(&snapshot.run.id);
		return Ok(classify_seat_run(
			&snapshot.run,
			task_terminal,
			open_intervention.as_ref(),
			snapshot.tenant_deletion,
			true,
		));
	}

	let task_runs = load_task_runs(tx, member.task).await?;
	if let Some(live) = task_runs
		.iter()
		.find(|snap| !seat_lifecycle_ended(snap.run.execution_lifecycle()))
	{
		let open_intervention =
			crate::apps::execution::repositories::interventions::summaries(tx, &[live.run.id])
				.await?
				.remove(&live.run.id);
		return Ok(classify_seat_run(
			&live.run,
			task_terminal,
			open_intervention.as_ref(),
			live.tenant_deletion,
			true,
		));
	}
	if generation_pending_for_task(tx, member.task).await? {
		return Ok(SeatLiveness::Pending {
			task_id: member.task,
		});
	}
	if let Some(ended) = task_runs.first() {
		return Ok(SeatLiveness::Ended {
			task_id: Some(ended.run.task_id),
			run_id: Some(ended.run.id),
			phase: Some(ended.run.phase().as_str().to_owned()),
			control: Some(ended.run.control.as_str().to_owned()),
		});
	}
	if task_terminal {
		let status = task_terminal_status(tx, member.task).await?;
		return Ok(SeatLiveness::Ended {
			task_id: Some(member.task),
			run_id: None,
			phase: status,
			control: None,
		});
	}
	Ok(SeatLiveness::Pending {
		task_id: member.task,
	})
}

async fn inspect_open_seats(
	tx: &mut dyn TransactionExecutor,
	state: &Saved,
) -> Result<BTreeMap<String, SeatLiveness>> {
	let mut seats = BTreeSet::new();
	for queue_rt in state.runtime.queues.values() {
		for exec in queue_rt.executions.values() {
			if exec.phase.is_terminal() {
				continue;
			}
			for req in &exec.open_requests {
				if req.kind == OpenRequestKind::ExternalMember {
					seats.insert(req.target.clone());
				}
			}
		}
	}
	let mut liveness = BTreeMap::new();
	for seat in seats {
		let status = inspect_seat_liveness(tx, &state.runtime, &seat).await?;
		liveness.insert(seat, status);
	}
	Ok(liveness)
}

/// Run, input sequence and message ID are the columns of the owning RunInput.
/// The source is the original item Thread post, even for reference-only inputs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AskDelivery {
	queue: String,
	item: String,
	request_id: String,
	participant: String,
	task: Uuid,
	source: Option<Uuid>,
	delivery_kind: DeliveryKind,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum DeliveryKind {
	Initial,
	Redeliver,
	Reminder,
}

impl AskDelivery {
	pub(super) fn initial(
		queue: &str,
		item: &str,
		id: &str,
		participant: &str,
		task: Uuid,
		source: Uuid,
	) -> Self {
		Self {
			queue: queue.into(),
			item: item.into(),
			request_id: id.into(),
			participant: participant.into(),
			task,
			source: Some(source),
			delivery_kind: DeliveryKind::Initial,
		}
	}
	// The pending member journal retains the host key until Run binding.
	pub(super) fn pending_key(&self) -> Result<String> {
		Ok(format!(
			"{TEAM_NOTICE_PREFIX}{EXTERNAL_ASK_KEY}{}",
			serde_json::to_string(self)?
		))
	}
	pub(crate) async fn bind_initial(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
		task: Uuid,
	) -> Result<()> {
		if let Some(payload) = key.strip_prefix(&format!("{TEAM_NOTICE_PREFIX}{EXTERNAL_ASK_KEY}"))
		{
			let delivery: Self = serde_json::from_str(payload)?;
			if delivery.task != task || delivery.delivery_kind != DeliveryKind::Initial {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			delivery.record(tx, run, key).await?;
		}
		Ok(())
	}
	async fn record(&self, tx: &mut dyn TransactionExecutor, run: Uuid, key: &str) -> Result<()> {
		RunInput::bind_ask_delivery(tx, run, key, serde_json::to_value(self)?).await
	}
}

#[derive(Default)]
struct DeliveryProof {
	received: bool,
	sources: BTreeSet<Uuid>,
	legacy: bool,
}

impl DeliveryProof {
	fn observe(
		&mut self,
		delivery: &AskDelivery,
		current: bool,
		queue: &str,
		item: &str,
		req: &OpenRequest,
		task: Uuid,
	) {
		if delivery.queue != queue
			|| delivery.item != item
			|| delivery.request_id != req.request_id
			|| delivery.participant != req.target
			|| delivery.task != task
			|| delivery.delivery_kind == DeliveryKind::Reminder
		{
			return;
		}
		if let Some(source) = delivery.source {
			self.sources.insert(source);
			self.received |= current;
		}
	}
	fn status(&self) -> EvidenceStatus {
		match self.sources.len() {
			1 if self.received => EvidenceStatus::Verified,
			0 if self.legacy => EvidenceStatus::Unverifiable,
			0 | 1 => EvidenceStatus::Absent,
			_ => EvidenceStatus::Unverifiable,
		}
	}
	fn source(&self) -> Option<Uuid> {
		if self.sources.len() == 1 {
			self.sources.first().copied()
		} else {
			None
		}
	}
}

/// The source of a delivery the legacy writer left without a structured record:
/// every delivery before ADR 0239 and, during phase 1 of its upgrade, every new one.
/// Only keys link it to the Ask, never message content. An initial notice
/// `wq-ext-ask:<operation>:<index>` names the asker's operation, whose request ID
/// is `ask_request_id(asker Run, operation)` and whose Thread post is keyed
/// `wq-ask-post:<operation>:<link>`. A redelivery key names the request and
/// carries the original post as its message.
#[allow(clippy::too_many_arguments)]
fn legacy_source(
	key: &str,
	message: Uuid,
	queue: &str,
	item: &str,
	req: &OpenRequest,
	run: Uuid,
	askers: &[Uuid],
	link: Option<Uuid>,
) -> Option<Uuid> {
	if key == redeliver_key(queue, item, &req.request_id, run) {
		return Some(message);
	}
	let rest = key.strip_prefix(&format!("{TEAM_NOTICE_PREFIX}wq-ext-ask:"))?;
	if rest.starts_with("v2:") {
		return None;
	}
	let (operation, index) = rest.rsplit_once(':')?;
	index.parse::<usize>().ok()?;
	let link = link?;
	askers
		.iter()
		.any(|asker| {
			aidash_domain::topology::team::ask_request_id(*asker, operation) == req.request_id
		})
		.then(|| Message::keyed_id(link, &format!("wq-ask-post:{operation}:{link}")))
}

async fn delivery_proof(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	current: Uuid,
	queue: &str,
	item: &str,
	req: &OpenRequest,
	link: Option<Uuid>,
) -> Result<DeliveryProof> {
	let mut proof = DeliveryProof::default();
	let askers: Vec<Uuid> = load_task_runs(tx, req.asker_task)
		.await?
		.into_iter()
		.map(|run| run.run.id)
		.collect();
	for run in load_task_runs(tx, task).await? {
		for (key, data, message) in RunInput::ask_deliveries(tx, run.run.id).await? {
			if let Some(data) = data {
				let delivery: AskDelivery = serde_json::from_value(data)?;
				proof.observe(&delivery, run.run.id == current, queue, item, req, task);
			} else if let Some(source) =
				legacy_source(&key, message, queue, item, req, run.run.id, &askers, link)
			{
				proof.sources.insert(source);
				proof.received |= run.run.id == current;
			} else if key.starts_with(&format!("{TEAM_NOTICE_PREFIX}wq-ext-ask:")) {
				proof.legacy = true;
			}
		}
	}
	Ok(proof)
}

async fn find_original_ask_message(
	tx: &mut dyn TransactionExecutor,
	root_thread_id: Uuid,
	link_thread: Option<Uuid>,
	request: &OpenRequest,
	source: Option<Uuid>,
) -> Result<Option<MessageContract>> {
	let Some(source) = source else {
		return Ok(None);
	};
	let mut threads = Query::select();
	threads
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("deleted_at").is_null())
		.cond_where(
			Condition::any()
				.add(Expr::col("card_thread_id").eq(Expr::value(root_thread_id)))
				.add(Expr::col("id").eq(Expr::value(root_thread_id))),
		);
	if let Some(link) = link_thread {
		threads.and_where(Expr::col("id").eq(Expr::value(link)));
	}
	let senders = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("task_id").eq(Expr::value(request.asker_task)))
		.to_owned();
	let rows = native::query(
		&Query::select()
			.expr(Expr::col(ColumnRef::Asterisk))
			.from(Alias::new("messages"))
			.and_where(Expr::col("thread_id").in_subquery(threads))
			.and_where(Expr::col("run_id").in_subquery(senders))
			.and_where(Expr::col("id").eq(Expr::value(source)))
			.limit(2)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	let [row] = rows.as_slice() else {
		return Ok(None);
	};
	let msg = Message::decode(row)?;
	Ok(Some(msg.into()))
}

async fn verify_redelivery_reads(
	access: &mut Access,
	root_thread_id: Uuid,
	new_run_id: Uuid,
	target_task_id: Uuid,
	req: &OpenRequest,
	link_thread: Option<Uuid>,
	ask_msg: &MessageContract,
) -> Result<RedeliveryReadCheck> {
	let chain = match recipient_subjects(access, new_run_id).await {
		Ok(chain) => chain,
		Err(Error::ForbiddenBecause(_)) => {
			return Ok(RedeliveryReadCheck::Refused(
				"restarted Run subject or credential does not match the Card authority".into(),
			));
		}
		Err(other) => return Err(other),
	};
	let target_task = goals::task(&mut **access.tx, target_task_id, false).await?;
	let asker_run = match ask_msg.run_id {
		Some(run_id) => Some(run_id),
		None => load_task_runs(&mut **access.tx, req.asker_task)
			.await?
			.into_iter()
			.find(|snap| snap.run.id != new_run_id)
			.map(|snap| snap.run.id),
	};

	let identity = access.identity.clone();
	let mut view = access.publisher_view(identity, chain).await?;
	let mut proof_threads = teams::delivery_proof_threads(&mut view, ask_msg.thread_id).await?;
	proof_threads.push(root_thread_id);
	if let Some(link) = link_thread {
		proof_threads.push(link);
	}
	view.context = json!({
		"thread_id": target_task.thread_id,
		"task_id": target_task.id,
		"subnode_read_threads": proof_threads,
	});
	let mark = view.call_mark();

	let check: Result<RedeliveryReadCheck> = async {
		if let Some(link) = link_thread {
			let link_resource = view.thread(link).await?;
			if !view.decide(&link_resource, "thread.read").await? {
				return Ok(RedeliveryReadCheck::Refused(format!(
					"seat `{}` cannot read link Thread `{link}`",
					req.target
				)));
			}
		}

		let source_resource = view.thread(ask_msg.thread_id).await?;
		if !view.decide(&source_resource, "thread.read").await? {
			return Ok(RedeliveryReadCheck::Refused(format!(
				"seat `{}` cannot read Ask Thread `{}`",
				req.target, ask_msg.thread_id
			)));
		}

		if !view.message_visible(ask_msg).await? {
			return Ok(RedeliveryReadCheck::Refused(format!(
				"seat `{}` cannot view Ask Message `{}`",
				req.target, ask_msg.id
			)));
		}

		if let Some(source_run) = asker_run {
			let reads_visible = match view.run_reads_visible(source_run).await {
				Err(Error::ForbiddenBecause(_)) => false,
				other => other?,
			};
			if !reads_visible {
				return Ok(RedeliveryReadCheck::Refused(format!(
					"seat `{}` cannot read recorded source dependencies of asker Run `{source_run}`",
					req.target
				)));
			}
		}

		Ok(RedeliveryReadCheck::Allowed)
	}
	.await;

	match check {
		Ok(RedeliveryReadCheck::Allowed) => Ok(RedeliveryReadCheck::Allowed),
		Ok(refused @ RedeliveryReadCheck::Refused(_)) => {
			if let unavailable @ Error::NodeUnreachable { .. } = view.named_since(
				mark,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ReadRecheckFailed),
			) {
				return Err(unavailable);
			}
			Ok(refused)
		}
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
			let err = view.named_since(
				mark,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ReadRecheckFailed),
			);
			if let Error::NodeUnreachable { .. } = err {
				return Err(err);
			}
			Ok(RedeliveryReadCheck::Refused(format!(
				"seat `{}` failed read check",
				req.target
			)))
		}
		Err(other) => Err(other),
	}
}

/// Inspects external expert seats holding open `OpenRequestKind::ExternalMember` requests
/// on non-terminal Work Queue items, surfaces recovery reasons on ended experts, wakes the
/// Conductor idempotently, and redelivers unresolved requests after an authorized restart.
pub(crate) fn recheck<'a>(
	access: &'a mut Access,
	f: &'a Federation,
	state: &'a mut Saved,
	root_thread_id: Uuid,
) -> futures_util::future::BoxFuture<'a, Result<bool>> {
	Box::pin(recheck_inner(access, f, state, root_thread_id))
}

async fn recheck_inner(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	root_thread_id: Uuid,
) -> Result<bool> {
	let liveness_by_seat = inspect_open_seats(&mut **access.tx, state).await?;
	if liveness_by_seat.is_empty() {
		return Ok(false);
	}

	let cause = state
		.cause()
		.map(|(seq, key, trace)| (seq, key.to_owned(), trace));
	let conductor = state.runtime.conductor;
	let runtime_links = state.runtime.links.clone();

	let mut mutated = false;
	let mut wakes = Vec::new();
	let mut wait_updates: Vec<(String, String, String, String)> = Vec::new();
	let mut ended_ops: Vec<(String, String, OpenRequest, SeatLiveness)> = Vec::new();
	let mut paused_ops: Vec<(String, String, OpenRequest, SeatLiveness)> = Vec::new();
	let mut live_candidates: Vec<(String, String, OpenRequest, Option<Uuid>, Uuid, Uuid)> =
		Vec::new();

	for (queue_name, queue_rt) in &state.runtime.queues {
		for (item_id, exec) in &queue_rt.executions {
			if exec.phase.is_terminal() {
				continue;
			}
			let open_external: Vec<OpenRequest> = exec
				.open_requests
				.iter()
				.filter(|req| req.kind == OpenRequestKind::ExternalMember)
				.cloned()
				.collect();
			for req in open_external {
				let Some(liveness) = liveness_by_seat.get(&req.target) else {
					continue;
				};
				match liveness {
					SeatLiveness::Ended { .. } => {
						ended_ops.push((
							queue_name.clone(),
							item_id.clone(),
							req,
							liveness.clone(),
						));
					}
					SeatLiveness::Paused { .. } => {
						// Keep open Asks intact without re-delivery; notify Conductor once per Intervention.
						paused_ops.push((
							queue_name.clone(),
							item_id.clone(),
							req,
							liveness.clone(),
						));
					}
					SeatLiveness::Live { task_id, run_id } => {
						let link = exec
							.links
							.get(&req.thread)
							.or_else(|| runtime_links.get(&req.thread))
							.copied();
						live_candidates.push((
							queue_name.clone(),
							item_id.clone(),
							req,
							link,
							*task_id,
							*run_id,
						));
					}
					SeatLiveness::Pending { .. } => {}
				}
			}
		}
	}

	let mut seen_intervention_wakes = BTreeSet::new();
	for (queue_name, item_id, req, liveness) in paused_ops {
		let participants = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.executions.get(&item_id))
			.map(|e| e.participants.clone())
			.unwrap_or_default();
		if let Some((changed, wait_update, wake)) =
			state.runtime.queues.get_mut(&queue_name).and_then(|q| {
				q.update_progress(&item_id, |prog| {
					apply_paused_expert_to_item(
						root_thread_id,
						&queue_name,
						&item_id,
						&participants,
						prog,
						&req,
						&liveness,
					)
				})
			}) {
			mutated |= changed;
			if let Some((asker, reason)) = wait_update {
				wait_updates.push((queue_name.clone(), item_id.clone(), asker, reason));
			}
			if let Some(wake) = wake
				&& seen_intervention_wakes.insert(wake.key.clone())
			{
				wakes.push(wake);
			}
		}
	}

	for (queue_name, item_id, req, liveness) in ended_ops {
		let participants = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.executions.get(&item_id))
			.map(|e| e.participants.clone())
			.unwrap_or_default();
		if let Some((changed, wait_update, wake)) =
			state.runtime.queues.get_mut(&queue_name).and_then(|q| {
				q.update_progress(&item_id, |prog| {
					apply_ended_expert_to_item(
						root_thread_id,
						&queue_name,
						&item_id,
						&participants,
						prog,
						&req,
						&liveness,
					)
				})
			}) {
			mutated |= changed;
			if let Some((asker, reason)) = wait_update {
				wait_updates.push((queue_name.clone(), item_id.clone(), asker, reason));
			}
			if let Some(wake) = wake {
				wakes.push(wake);
			}
		}
	}

	live_candidates
		.sort_by(|a, b| (&a.0, &a.1, &a.2.request_id).cmp(&(&b.0, &b.1, &b.2.request_id)));

	for (queue_name, item_id, req, link, target_task_id, new_run_id) in live_candidates {
		let key = redeliver_key(&queue_name, &item_id, &req.request_id, new_run_id);
		let proof = delivery_proof(
			&mut **access.tx,
			target_task_id,
			new_run_id,
			&queue_name,
			&item_id,
			&req,
			link,
		)
		.await?;
		let received = proof.status() == EvidenceStatus::Verified;
		let Some(exec) = state
			.runtime
			.queues
			.get(&queue_name)
			.and_then(|q| q.executions.get(&item_id))
		else {
			continue;
		};
		let participants = exec.participants.clone();
		let action = redelivery_for_run(&exec.history, &req.request_id, new_run_id, received);
		if action == Redelivery::Skip {
			// Restore the normal Ask wait reason when the same expert Run resumes
			// from a Paused Intervention back to Live without needing redelivery.
			if participants
				.get(&req.asker)
				.and_then(|p| p.wait_reason.as_deref())
				.is_some_and(|w| is_paused_wait_reason_for(w, &req.target))
				&& let Some((asker, reason)) = pending_asker_wait_reason(
					&participants,
					&req.asker,
					redelivered_wait_reason(&req.target),
				) {
				wait_updates.push((queue_name.clone(), item_id.clone(), asker, reason));
			}
			continue;
		}
		if action == Redelivery::CheckPriorLedger
			&& proof.source().is_none()
			&& proof.status() == EvidenceStatus::Absent
		{
			continue;
		}
		let receiver = RunInput::read_run(&mut **access.tx, new_run_id).await?;
		if crate::apps::execution::services::input_ledger::closing(&receiver) {
			continue;
		}

		let Some(ask_msg) =
			find_original_ask_message(&mut **access.tx, root_thread_id, link, &req, proof.source())
				.await?
		else {
			if let Some((changed, wait_update, wake)) =
				state.runtime.queues.get_mut(&queue_name).and_then(|q| {
					q.update_progress(&item_id, |prog| {
						apply_redelivery_refusal_to_item(
							root_thread_id,
							&queue_name,
							&item_id,
							&participants,
							prog,
							&req,
							new_run_id,
							"unverifiable: missing or ambiguous original Ask delivery on Card threads",
						)
					})
				}) {
				mutated |= changed;
				if let Some((asker, reason)) = wait_update {
					wait_updates.push((queue_name.clone(), item_id.clone(), asker, reason));
				}
				if let Some(wake) = wake {
					wakes.push(wake);
				}
			}
			continue;
		};

		// The asker wrote the files as well, so this check covers their reads too.
		let mut check = verify_redelivery_reads(
			access,
			root_thread_id,
			new_run_id,
			target_task_id,
			&req,
			link,
			&ask_msg,
		)
		.await?;
		if let (RedeliveryReadCheck::Allowed, Some(exchange)) = (&check, &req.files)
			&& !files::available(access.tx.native_mut(), exchange).await?
		{
			check = RedeliveryReadCheck::Refused("the files of the Ask no longer exist".into());
		}
		match check {
			RedeliveryReadCheck::Allowed => {
				let limit = MAX_NOTICE_LIMIT.max(ask_msg.content.len().saturating_add(4096));
				crate::apps::identity::services::run_inputs::publish(
					&mut **access.tx,
					ask_msg.thread_id,
					&aidash_domain::provenance::Publication {
						content: aidash_domain::provenance::Content::new(
							aidash_domain::provenance::ContentKind::Message,
							ask_msg.id,
						),
						producer: ask_msg.run_id,
						audience: aidash_domain::provenance::Audience::Run(new_run_id),
						subnode_handoff: false,
					},
				)
				.await?;
				RunInput::team_message(
					&mut **access.tx,
					f.store.deployment.as_str(),
					new_run_id,
					&ask_msg,
					&key,
					limit,
				)
				.await?;
				let mut delivery = AskDelivery::initial(
					&queue_name,
					&item_id,
					&req.request_id,
					&req.target,
					target_task_id,
					ask_msg.id,
				);
				delivery.delivery_kind = DeliveryKind::Redeliver;
				delivery.record(&mut **access.tx, new_run_id, &key).await?;
				AuthorizationRunRead::record_sources(
					&mut **access.tx,
					new_run_id,
					ask_msg.thread_id,
					&[("message".into(), ask_msg.id)],
				)
				.await?;
				if let Some(exchange) = &req.files {
					files::deliver(
						&f.store,
						access.tx.native_mut(),
						new_run_id,
						exchange,
						state.cause(),
					)
					.await?;
				}
				if let Some((changed, wait_update)) =
					state.runtime.queues.get_mut(&queue_name).and_then(|q| {
						q.update_progress(&item_id, |prog| {
							mark_redelivered_on_item(&participants, prog, &req, new_run_id)
						})
					}) {
					mutated |= changed;
					if let Some((asker, reason)) = wait_update {
						wait_updates.push((queue_name.clone(), item_id.clone(), asker, reason));
					}
				}
			}
			RedeliveryReadCheck::Refused(why) => {
				if let Some((changed, wait_update, wake)) =
					state.runtime.queues.get_mut(&queue_name).and_then(|q| {
						q.update_progress(&item_id, |prog| {
							apply_redelivery_refusal_to_item(
								root_thread_id,
								&queue_name,
								&item_id,
								&participants,
								prog,
								&req,
								new_run_id,
								&why,
							)
						})
					}) {
					mutated |= changed;
					if let Some((asker, reason)) = wait_update {
						wait_updates.push((queue_name.clone(), item_id.clone(), asker, reason));
					}
					if let Some(wake) = wake {
						wakes.push(wake);
					}
				}
			}
		}
	}

	for (queue_name, item_id, asker, reason) in wait_updates {
		super::journal_item_participant_updated(
			&f.store,
			&mut **access.tx,
			state,
			&queue_name,
			&item_id,
			&asker,
			ItemParticipantStatus::Waiting,
			Some(reason),
			"expert-wait",
		)
		.await?;
		mutated = true;
	}

	if let Some(conductor_run) = conductor {
		let cause_ref = cause
			.as_ref()
			.map(|(seq, dedup, trace)| (*seq, dedup.as_str(), *trace));
		for wake in wakes {
			notify_run_caused(
				&f.store,
				access.tx.native_mut(),
				conductor_run,
				&[wake.notice.into()],
				wake.key,
				cause_ref,
			)
			.await?;
		}
	}

	Ok(mutated)
}

async fn thread_readable_checked(
	access: &mut Access,
	thread_id: Uuid,
	silent_node: &mut Option<String>,
) -> Result<bool> {
	access.begin_row();
	let outcome = access.allowed(thread_id, "thread.read").await;
	match access.classify_row(outcome).await? {
		crate::authorization::access::RowVisibility::Visible => Ok(true),
		crate::authorization::access::RowVisibility::Unconfirmed(node) => {
			silent_node.get_or_insert(node);
			Ok(false)
		}
		crate::authorization::access::RowVisibility::Hidden => Ok(false),
	}
}

/// Surfaces per-request expert recovery state for readable Cards of a Conductor plan.
pub(crate) fn plan_recoveries<'a>(
	access: &'a mut Access,
	root_thread: Uuid,
	subnodes: &'a BTreeMap<String, Uuid>,
	teams: &'a BTreeMap<Uuid, Saved>,
) -> futures_util::future::BoxFuture<'a, Result<PlanRecoveries>> {
	Box::pin(plan_recoveries_inner(access, root_thread, subnodes, teams))
}

async fn plan_recoveries_inner(
	access: &mut Access,
	root_thread: Uuid,
	subnodes: &BTreeMap<String, Uuid>,
	teams: &BTreeMap<Uuid, Saved>,
) -> Result<PlanRecoveries> {
	let mut out = PlanRecoveries::default();
	let mut seen_cards = BTreeSet::new();

	for (entry_id, &card) in subnodes {
		seen_cards.insert(card);
		if !thread_readable_checked(access, card, &mut out.silent_node).await? {
			continue;
		}
		let Some(saved_state) = teams.get(&card) else {
			continue;
		};
		if saved_state.runtime.queues.is_empty() {
			continue;
		}
		let liveness = inspect_open_seats(&mut **access.tx, saved_state).await?;
		if liveness.is_empty() {
			continue;
		}
		let found =
			collect_recoveries_from_runtime(&saved_state.runtime, Some(entry_id), card, &liveness);
		if !found.is_empty() {
			out.all.extend(found.iter().cloned());
			out.entries.insert(entry_id.clone(), found);
		}
	}

	if !seen_cards.contains(&root_thread)
		&& thread_readable_checked(access, root_thread, &mut out.silent_node).await?
		&& let Some(saved_state) = super::super::saved(access, root_thread).await?
		&& !saved_state.runtime.queues.is_empty()
	{
		let liveness = inspect_open_seats(&mut **access.tx, &saved_state).await?;
		if !liveness.is_empty() {
			out.all.extend(collect_recoveries_from_runtime(
				&saved_state.runtime,
				None,
				root_thread,
				&liveness,
			));
		}
	}

	Ok(out)
}

#[cfg(test)]
mod tests {
	use super::super::ItemPhase;
	use super::super::{ItemParticipant, WorkQueueRuntime};
	use super::*;
	use aidash_domain::agent_result::{Notify as _, render_texts};
	use aidash_domain::run_input::RunInput as DomainRunInput;
	use aidash_domain::topology::{
		team::QueuedSlot,
		work_queue::{
			WorkQueueState,
			execution::{ItemExecution, ItemParticipantKind},
		},
	};

	fn apply_ended_expert_to_exec(
		card: Uuid,
		queue: &str,
		item_id: &str,
		exec: &mut ItemExecution,
		req: &OpenRequest,
		liveness: &SeatLiveness,
	) -> (bool, Option<PendingWake>) {
		let mut prog = super::super::ItemExecutionProgress::from_execution(exec);
		let (changed, wait_update, wake) = apply_ended_expert_to_item(
			card,
			queue,
			item_id,
			&exec.participants,
			&mut prog,
			req,
			liveness,
		);
		prog.apply_to(exec);
		if let Some((asker, reason)) = wait_update
			&& let Some(p) = exec.participants.get_mut(&asker)
		{
			p.wait_reason = Some(reason);
		}
		(changed, wake)
	}

	fn apply_redelivery_refusal_to_exec(
		card: Uuid,
		queue: &str,
		item_id: &str,
		exec: &mut ItemExecution,
		req: &OpenRequest,
		run_id: Uuid,
		why: &str,
	) -> (bool, Option<PendingWake>) {
		let mut prog = super::super::ItemExecutionProgress::from_execution(exec);
		let (changed, wait_update, wake) = apply_redelivery_refusal_to_item(
			card,
			queue,
			item_id,
			&exec.participants,
			&mut prog,
			req,
			run_id,
			why,
		);
		prog.apply_to(exec);
		if let Some((asker, reason)) = wait_update
			&& let Some(p) = exec.participants.get_mut(&asker)
		{
			p.wait_reason = Some(reason);
		}
		(changed, wake)
	}

	fn mark_redelivered_on_exec(exec: &mut ItemExecution, req: &OpenRequest, run_id: Uuid) -> bool {
		let mut prog = super::super::ItemExecutionProgress::from_execution(exec);
		let (changed, wait_update) =
			mark_redelivered_on_item(&exec.participants, &mut prog, req, run_id);
		prog.apply_to(exec);
		if let Some((asker, reason)) = wait_update
			&& let Some(p) = exec.participants.get_mut(&asker)
		{
			p.wait_reason = Some(reason);
		}
		changed
	}

	fn sample_exec(
		item_id: &str,
		asker: &str,
		asker_task: Uuid,
		target: &str,
		req_id: &str,
	) -> ItemExecution {
		let mut exec = ItemExecution::new(item_id, BTreeSet::new());
		exec.phase = ItemPhase::Running;
		exec.participants.insert(
			asker.to_owned(),
			ItemParticipant {
				name: asker.to_owned(),
				kind: ItemParticipantKind::Agent,
				task: asker_task,
				run: Some(Uuid::new_v4()),
				status: ItemParticipantStatus::Waiting,
				attempts: 1,
				wait_reason: Some(format!("Waiting for answer from `{target}`.")),
				role_prompt: None,
				external_agent: None,
			},
		);
		exec.open_requests.push(OpenRequest {
			request_id: req_id.to_owned(),
			asker: asker.to_owned(),
			asker_task,
			target: target.to_owned(),
			thread: "expert-link".to_owned(),
			kind: OpenRequestKind::ExternalMember,
			child_task_id: None,
			files: None,
		});
		exec.push_event(
			"ask",
			Some(asker.to_owned()),
			Some(target.to_owned()),
			Some("expert-link".to_owned()),
			None,
			Some(req_id.to_owned()),
			None,
		);
		exec
	}

	fn sample_queue_runtime(executions: Vec<(&str, ItemExecution)>) -> WorkQueueRuntime {
		let exec_map: BTreeMap<String, ItemExecution> = executions
			.into_iter()
			.map(|(id, exec)| (id.to_owned(), exec))
			.collect();
		WorkQueueRuntime {
			state: WorkQueueState::new("ocr", None),
			waiter: None,
			wave_waiters: BTreeMap::new(),
			executions: exec_map,
			slot: QueuedSlot {
				queue: "ocr".into(),
				members: BTreeSet::new(),
				entries: BTreeSet::new(),
				exits: BTreeSet::new(),
				upstream: BTreeSet::new(),
			},
			last_evaluated_at: None,
			capacity_waiting: false,
			settled_trees: Vec::new(),
		}
	}

	#[test]
	fn a_legacy_delivery_is_linked_by_its_keys_never_by_its_content() {
		// Arrange: the phase-1 writer keys the notice and the Thread post by the
		// asker's operation, and the request ID is derived from the same pair.
		let asker = Uuid::new_v4();
		let run = Uuid::new_v4();
		let link = Uuid::new_v4();
		let message = Uuid::new_v4();
		let exec = sample_exec("i", "a", Uuid::new_v4(), "b", "unused");
		let mut req = exec.open_requests[0].clone();
		req.request_id = aidash_domain::topology::team::ask_request_id(asker, "op:7");
		let notice = format!("{TEAM_NOTICE_PREFIX}wq-ext-ask:op:7:0");
		let post = Message::keyed_id(link, &format!("wq-ask-post:op:7:{link}"));
		let source = |key: &str, askers: &[Uuid], link| {
			legacy_source(key, message, "q", "i", &req, run, askers, link)
		};

		// Act + Assert: the initial notice names the original post.
		assert_eq!(source(&notice, &[asker], Some(link)), Some(post));
		// Another asker's operation, a missing link or a structured key never links.
		assert_eq!(source(&notice, &[Uuid::new_v4()], Some(link)), None);
		assert_eq!(source(&notice, &[asker], None), None);
		assert_eq!(
			source(
				&format!("{TEAM_NOTICE_PREFIX}wq-ext-ask:v2:{{}}"),
				&[asker],
				Some(link)
			),
			None
		);
		assert_eq!(
			source(
				&format!("{TEAM_NOTICE_PREFIX}wq-ext-ask:op:7:x"),
				&[asker],
				Some(link)
			),
			None
		);
		// A legacy redelivery to this Run carries the original post as its message.
		let redelivered = redeliver_key("q", "i", &req.request_id, run);
		assert_eq!(source(&redelivered, &[], None), Some(message));
		let other_run = redeliver_key("q", "i", &req.request_id, Uuid::new_v4());
		assert_eq!(source(&other_run, &[asker], Some(link)), None);
		// A reminder never establishes delivery.
		assert_eq!(
			source(&reminder_key(run, &req.request_id), &[asker], Some(link)),
			None
		);
	}
	#[test]
	fn delivery_uses_the_input_record_across_restarts_and_ignores_reminders() {
		let task = Uuid::new_v4();
		let msg = Uuid::new_v4();
		let exec = sample_exec("i", "a", Uuid::new_v4(), "b", "key");
		let req = &exec.open_requests[0];
		let mut proof = DeliveryProof {
			legacy: true,
			..Default::default()
		};
		assert_eq!(proof.status(), EvidenceStatus::Unverifiable);
		assert_eq!(proof.source(), None);
		let mut delivery = AskDelivery::initial("q", "i", "key", "b", task, msg);
		let stored: AskDelivery =
			serde_json::from_value(serde_json::to_value(&delivery).unwrap()).unwrap();
		proof.observe(&stored, false, "q", "i", req, task);
		assert_eq!(proof.source(), Some(msg));
		delivery.delivery_kind = DeliveryKind::Reminder;
		proof.observe(&delivery, true, "q", "i", req, task);
		assert!(!proof.received);
		delivery.delivery_kind = DeliveryKind::Redeliver;
		proof.observe(&delivery, true, "q", "i", req, task);
		assert_eq!(proof.status(), EvidenceStatus::Verified);
		delivery.source = Some(Uuid::new_v4());
		proof.observe(&delivery, true, "q", "i", req, task);
		assert_eq!(proof.source(), None);
	}
	#[test]
	fn two_asks_answer_one_and_finish_with_unaffected_sibling() {
		let card = Uuid::new_v4();
		let expert_task = Uuid::new_v4();
		let expert_run = Uuid::new_v4();

		// Item 1: answered and completed cleanly before expert finished.
		let mut item_done = ItemExecution::new("page-1", BTreeSet::new());
		item_done.phase = ItemPhase::Completed;
		item_done.push_event(
			"ask",
			Some("reader".into()),
			Some("ocr-expert".into()),
			Some("expert-link".into()),
			None,
			Some("req-1".into()),
			None,
		);
		item_done.push_event(
			"work_return",
			Some("ocr-expert".into()),
			Some("reader".into()),
			Some("expert-link".into()),
			None,
			Some("req-1".into()),
			None,
		);

		// Item 2: open request to ocr-expert that remained unanswered when expert completed.
		let asker2_task = Uuid::new_v4();
		let mut item_open = sample_exec("page-2", "reader", asker2_task, "ocr-expert", "req-2");

		// Item 3: unaffected sibling running independently on another worker.
		let sibling_task = Uuid::new_v4();
		let mut item_sibling = ItemExecution::new("page-3", BTreeSet::new());
		item_sibling.phase = ItemPhase::Running;
		item_sibling.participants.insert(
			"summarizer".into(),
			ItemParticipant {
				name: "summarizer".into(),
				kind: ItemParticipantKind::Agent,
				task: sibling_task,
				run: Some(Uuid::new_v4()),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		);

		// Reminder pass before expert completes: only req-2 should be reminded, once.
		let open_for_reminder = vec![OpenExternalAsk {
			card,
			queue: "ocr".into(),
			item_id: "page-2".into(),
			request: item_open.open_requests[0].clone(),
			cause: None,
		}];
		let first_reminders =
			select_unreminded_requests(expert_run, open_for_reminder.clone(), &[]);
		assert_eq!(first_reminders.len(), 1);
		assert_eq!(first_reminders[0].request.request_id, "req-2");

		let recorded_input = vec![DomainRunInput {
			seq: 1,
			sender: "host".into(),
			content: render_texts(&[missing_reply_reminder(&first_reminders[0]).into()]),
			idempotency_key: reminder_key(expert_run, "req-2"),
			message_id: None,
			reference_only: false,
			is_data: false,
		}];
		let second_reminders =
			select_unreminded_requests(expert_run, open_for_reminder, &recorded_input);
		assert!(second_reminders.is_empty());

		// Expert finishes cleanly with req-2 still unanswered.
		let ended = SeatLiveness::Ended {
			task_id: Some(expert_task),
			run_id: Some(expert_run),
			phase: Some("COMPLETED".into()),
			control: Some("ACTIVE".into()),
		};
		let request = item_open.open_requests[0].clone();
		let (changed, wake) =
			apply_ended_expert_to_exec(card, "ocr", "page-2", &mut item_open, &request, &ended);
		assert!(changed);
		let wake = wake.expect("Conductor wake expected for unanswered req-2");
		assert!(wake.notice.notice().render().contains("\"queue\":\"ocr\""));
		assert!(
			wake.notice
				.notice()
				.render()
				.contains("\"item_id\":\"page-2\"")
		);
		assert!(
			wake.notice
				.notice()
				.render()
				.contains("\"seat\":\"ocr-expert\"")
		);
		assert!(
			wake.notice
				.notice()
				.render()
				.contains("\"request_id\":\"req-2\"")
		);

		// Item 2 preserves exact request address and does NOT fail or synthesize a reply.
		assert_eq!(item_open.phase, ItemPhase::Running);
		assert_eq!(item_open.open_requests.len(), 1);
		assert_eq!(item_open.open_requests[0].request_id, "req-2");
		assert_eq!(item_open.open_requests[0].target, "ocr-expert");
		assert_eq!(item_open.open_requests[0].asker_task, asker2_task);
		assert!(
			!item_open
				.history
				.iter()
				.any(|e| e.operation == "work_return")
		);
		assert_eq!(
			item_open
				.history
				.iter()
				.filter(|e| e.operation == OP_EXPERT_ENDED)
				.count(),
			1
		);
		assert!(
			item_open.participants["reader"]
				.wait_reason
				.as_deref()
				.is_some_and(|w| w.contains("req-2") && w.contains("ocr-expert"))
		);

		// Second evaluation tick is strictly idempotent.
		let request = item_open.open_requests[0].clone();
		let (changed_again, wake_again) =
			apply_ended_expert_to_exec(card, "ocr", "page-2", &mut item_open, &request, &ended);
		assert!(!changed_again);
		assert!(wake_again.is_none());

		// Item 1 (already delivered) and Item 3 (unaffected sibling) stay completely untouched.
		assert_eq!(item_done.phase, ItemPhase::Completed);
		assert_eq!(item_sibling.phase, ItemPhase::Running);
		assert!(item_sibling.history.is_empty());

		let mut runtime = teams::Runtime::default();
		runtime.queues.insert(
			"ocr".into(),
			sample_queue_runtime(vec![
				("page-1", item_done),
				("page-2", item_open),
				("page-3", item_sibling),
			]),
		);
		let mut liveness = BTreeMap::new();
		liveness.insert("ocr-expert".into(), ended);
		let recoveries = collect_recoveries_from_runtime(&runtime, Some("plan-1"), card, &liveness);
		assert_eq!(recoveries.len(), 1);
		assert_eq!(recoveries[0].queue, "ocr");
		assert_eq!(recoveries[0].item_id, "page-2");
		assert_eq!(recoveries[0].seat, "ocr-expert");
		assert_eq!(recoveries[0].request_id, "req-2");
		assert_eq!(recoveries[0].ended_run, Some(expert_run));
	}

	#[test]
	fn multiple_unanswered_requests_surface_individually_without_cross_broadcast() {
		let card = Uuid::new_v4();
		let expert_task = Uuid::new_v4();
		let expert_run = Uuid::new_v4();
		let ended = SeatLiveness::Ended {
			task_id: Some(expert_task),
			run_id: Some(expert_run),
			phase: Some("COMPLETED".into()),
			control: Some("ACTIVE".into()),
		};

		let mut item2 = sample_exec("page-2", "reader", Uuid::new_v4(), "ocr-expert", "req-2");
		let mut item3 = sample_exec("page-3", "reader", Uuid::new_v4(), "ocr-expert", "req-3");
		let req_3b = OpenRequest {
			request_id: "req-3b".into(),
			asker: "reviewer".into(),
			asker_task: Uuid::new_v4(),
			target: "ocr-expert".into(),
			thread: "expert-link-2".into(),
			kind: OpenRequestKind::ExternalMember,
			child_task_id: None,
			files: None,
		};
		item3.participants.insert(
			"reviewer".into(),
			ItemParticipant {
				name: "reviewer".into(),
				kind: ItemParticipantKind::Agent,
				task: req_3b.asker_task,
				run: None,
				status: ItemParticipantStatus::Waiting,
				attempts: 1,
				wait_reason: Some("Waiting".into()),
				role_prompt: None,
				external_agent: None,
			},
		);
		item3.open_requests.push(req_3b);

		// Reminding when req-2 already had a reminder only surfaces req-3 and req-3b.
		let existing = vec![DomainRunInput {
			seq: 1,
			sender: "host".into(),
			content: "already reminded".into(),
			idempotency_key: reminder_key(expert_run, "req-2"),
			message_id: None,
			reference_only: false,
			is_data: false,
		}];
		let remaining = select_unreminded_requests(
			expert_run,
			vec![
				OpenExternalAsk {
					card,
					queue: "ocr".into(),
					item_id: "page-2".into(),
					request: item2.open_requests[0].clone(),
					cause: None,
				},
				OpenExternalAsk {
					card,
					queue: "ocr".into(),
					item_id: "page-3".into(),
					request: item3.open_requests[0].clone(),
					cause: None,
				},
				OpenExternalAsk {
					card,
					queue: "ocr".into(),
					item_id: "page-3".into(),
					request: item3.open_requests[1].clone(),
					cause: None,
				},
			],
			&existing,
		);
		let reminded_ids: BTreeSet<_> = remaining
			.iter()
			.map(|item| item.request.request_id.as_str())
			.collect();
		assert_eq!(reminded_ids, BTreeSet::from(["req-3", "req-3b"]));

		let request = item2.open_requests[0].clone();
		let (_, wake2) =
			apply_ended_expert_to_exec(card, "ocr", "page-2", &mut item2, &request, &ended);
		let request = item3.open_requests[0].clone();
		let (_, wake3a) =
			apply_ended_expert_to_exec(card, "ocr", "page-3", &mut item3, &request, &ended);
		let request = item3.open_requests[1].clone();
		let (_, wake3b) =
			apply_ended_expert_to_exec(card, "ocr", "page-3", &mut item3, &request, &ended);
		let wake_keys: BTreeSet<_> = [wake2, wake3a, wake3b]
			.into_iter()
			.flatten()
			.map(|w| w.key)
			.collect();
		assert_eq!(wake_keys.len(), 3);

		let mut runtime = teams::Runtime::default();
		runtime.queues.insert(
			"ocr".into(),
			sample_queue_runtime(vec![("page-2", item2), ("page-3", item3)]),
		);
		let mut liveness = BTreeMap::new();
		liveness.insert("ocr-expert".into(), ended);
		let recoveries = collect_recoveries_from_runtime(&runtime, None, card, &liveness);
		let ids: BTreeSet<_> = recoveries.iter().map(|r| r.request_id.as_str()).collect();
		assert_eq!(ids, BTreeSet::from(["req-2", "req-3", "req-3b"]));
	}

	#[test]
	fn live_lease_expiry_is_never_treated_as_terminal() {
		use aidash_domain::{
			ControlSource, RecoveryState, RunControl, RunState,
			run_state::{ReadyState, TerminalState, ThinkingState, ToolCallState, WaitingState},
		};
		let sample_run =
			|state: RunState, control: RunControl, control_source: ControlSource| Run {
				id: Uuid::new_v4(),
				task_id: Uuid::new_v4(),
				thread_id: Uuid::new_v4(),
				node: aidash_domain::nodes::NodeName::parse("brave-otter-k3m9q2xa").unwrap(),
				home_node: "aidash://home/brave-otter-k3m9q2xa".into(),
				agent_id: "expert".into(),
				agent_version: "1.0.0".into(),
				state_version: Default::default(),
				state,
				recovery: RecoveryState::default(),
				control,
				control_revision: 0,
				control_source,
				context: aidash_domain::context::Context::default(),
				step: 0,
				revision: 0,
				observed_input_seq: 0,
				ledger_worker_ready: true,
				causes: Default::default(),
				lease_owner: Some(Uuid::new_v4()),
				updated_at: chrono::Utc::now(),
			};
		// Active control + non-terminal phases remain live regardless of lease timestamps.
		for state in [
			RunState::Ready(ReadyState::default()),
			RunState::Thinking(ThinkingState::default()),
			RunState::ToolCall(Box::new(ToolCallState::default())),
			RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: chrono::Utc::now(),
				resume: aidash_domain::ResumeState::Ready(ReadyState::default()),
			})),
		] {
			let run = sample_run(state, RunControl::Active, ControlSource::System);
			assert!(!seat_lifecycle_ended(run.execution_lifecycle()));
		}
		for state in [
			RunState::Completed(TerminalState {}),
			RunState::Failed(TerminalState {}),
			RunState::Cancelled(TerminalState {}),
		] {
			let run = sample_run(state, RunControl::Active, ControlSource::System);
			assert!(seat_lifecycle_ended(run.execution_lifecycle()));
		}
		let cancelled = sample_run(
			RunState::Thinking(ThinkingState::default()),
			RunControl::Cancelled,
			ControlSource::Tenant,
		);
		assert!(seat_lifecycle_ended(cancelled.execution_lifecycle()));

		// PAUSED is NOT terminal, accepts input per ADR 0118, keeps open Asks intact,
		// and notifies Conductor once per Intervention.
		let paused_run = sample_run(
			RunState::Thinking(ThinkingState::default()),
			RunControl::Paused,
			ControlSource::System,
		);
		assert!(!seat_lifecycle_ended(paused_run.execution_lifecycle()));
		let intervention = InterventionKind::ContextUnreducible.summary(Uuid::new_v4(), true);
		let liveness = classify_seat_run(&paused_run, false, Some(&intervention), None, true);
		assert!(matches!(
			liveness,
			SeatLiveness::Paused {
				input_admission: InputAdmission::Accept,
				..
			}
		));
		let mut paused_exec =
			sample_exec("page-p", "reader", Uuid::new_v4(), "ocr-expert", "req-p");
		let paused_req = paused_exec.open_requests[0].clone();
		let mut prog = super::super::ItemExecutionProgress::from_execution(&paused_exec);
		let (first_changed, _, first_wake) = apply_paused_expert_to_item(
			Uuid::new_v4(),
			"ocr",
			"page-p",
			&paused_exec.participants,
			&mut prog,
			&paused_req,
			&liveness,
		);
		assert!(first_changed);
		assert!(first_wake.is_some());
		let (second_changed, _, second_wake) = apply_paused_expert_to_item(
			Uuid::new_v4(),
			"ocr",
			"page-p",
			&paused_exec.participants,
			&mut prog,
			&paused_req,
			&liveness,
		);
		assert!(!second_changed);
		assert!(second_wake.is_none());
		// A second open Ask for the same paused seat and Intervention must not emit a duplicate wake.
		let mut second_req = paused_req.clone();
		second_req.request_id = "req-p2".into();
		let (dup_changed, _, dup_wake) = apply_paused_expert_to_item(
			Uuid::new_v4(),
			"ocr",
			"page-p",
			&paused_exec.participants,
			&mut prog,
			&second_req,
			&liveness,
		);
		assert!(!dup_changed);
		assert!(dup_wake.is_none());
		assert!(is_paused_wait_reason_for(
			&paused_wait_reason(
				"ocr",
				"page-p",
				&paused_req,
				InterventionKind::ContextUnreducible,
				InputAdmission::Accept
			),
			"ocr-expert"
		));
		prog.apply_to(&mut paused_exec);
		assert_eq!(paused_exec.open_requests.len(), 1);
		assert!(
			!paused_exec
				.history
				.iter()
				.any(|e| e.operation == OP_EXPERT_ENDED)
		);

		let card = Uuid::new_v4();
		let run_id = Uuid::new_v4();
		let live = SeatLiveness::Live {
			task_id: Uuid::new_v4(),
			run_id,
		};
		let mut exec = sample_exec("page-1", "reader", Uuid::new_v4(), "ocr-expert", "req-1");
		// Same live Run already holds the original request in its ledger -> no redelivery.
		assert_eq!(
			redelivery_for_run(&exec.history, "req-1", run_id, true),
			Redelivery::Skip
		);

		let mut runtime = teams::Runtime::default();
		runtime.queues.insert(
			"ocr".into(),
			sample_queue_runtime(vec![("page-1", exec.clone())]),
		);
		let mut liveness = BTreeMap::new();
		liveness.insert("ocr-expert".into(), live);
		assert!(collect_recoveries_from_runtime(&runtime, None, card, &liveness).is_empty());
		assert!(
			!exec
				.history
				.iter()
				.any(|e| e.operation == OP_EXPERT_ENDED || e.operation == OP_EXPERT_REDELIVERED)
		);
		// Ensure request stays open and unmodified during lease recovery.
		exec.open_requests.retain(|r| r.request_id == "req-1");
		assert_eq!(exec.open_requests.len(), 1);
	}

	#[test]
	fn restart_redelivery_is_idempotent_and_second_end_flags_new_run() {
		let card = Uuid::new_v4();
		let run_1 = Uuid::new_v4();
		let run_2 = Uuid::new_v4();
		let task_1 = Uuid::new_v4();
		let task_2 = Uuid::new_v4();
		let mut exec = sample_exec("page-2", "reader", Uuid::new_v4(), "ocr-expert", "req-2");
		let req = exec.open_requests[0].clone();

		// 1. First Run ends without answering.
		let ended_1 = SeatLiveness::Ended {
			task_id: Some(task_1),
			run_id: Some(run_1),
			phase: Some("COMPLETED".into()),
			control: Some("ACTIVE".into()),
		};
		let (changed_1, wake_1) =
			apply_ended_expert_to_exec(card, "ocr", "page-2", &mut exec, &req, &ended_1);
		assert!(changed_1);
		assert!(wake_1.is_some());

		// 2. Authorized restart creates run_2 which has not yet received req-2.
		assert_eq!(
			redelivery_for_run(&exec.history, "req-2", run_2, false),
			Redelivery::Retry
		);
		assert!(mark_redelivered_on_exec(&mut exec, &req, run_2));
		// Once redelivered to run_2, subsequent passes are strictly no-op.
		assert!(!mark_redelivered_on_exec(&mut exec, &req, run_2));
		assert_eq!(
			redelivery_for_run(&exec.history, "req-2", run_2, true),
			Redelivery::Skip
		);
		assert_eq!(
			redelivery_for_run(&exec.history, "req-2", run_2, false),
			Redelivery::CheckPriorLedger
		);

		// 3. Restarted run_2 also ends before answering -> surfaces new ended run_2.
		let ended_2 = SeatLiveness::Ended {
			task_id: Some(task_2),
			run_id: Some(run_2),
			phase: Some("FAILED".into()),
			control: Some("ACTIVE".into()),
		};
		let (changed_2, wake_2) =
			apply_ended_expert_to_exec(card, "ocr", "page-2", &mut exec, &req, &ended_2);
		assert!(changed_2);
		let wake_2 = wake_2.expect("New ended Run after restart must wake Conductor again");
		assert!(wake_2.key.contains(&run_2.to_string()));
		assert_eq!(
			latest_ended_run_from_history(&exec.history, "req-2"),
			Some(run_2)
		);
		assert_eq!(exec.open_requests[0].target, "ocr-expert");
		assert_eq!(exec.phase, ItemPhase::Running);
	}

	#[test]
	fn redelivery_refusal_preserves_request_and_surfaces_in_plan_recoveries() {
		let card = Uuid::new_v4();
		let run_2 = Uuid::new_v4();
		let mut exec = sample_exec("page-2", "reader", Uuid::new_v4(), "ocr-expert", "req-2");
		let req = exec.open_requests[0].clone();

		let (changed, wake) = apply_redelivery_refusal_to_exec(
			card,
			"ocr",
			"page-2",
			&mut exec,
			&req,
			run_2,
			"seat cannot read source thread",
		);
		assert!(changed);
		assert!(wake.is_some());
		assert_eq!(
			redelivery_for_run(&exec.history, "req-2", run_2, false),
			Redelivery::Skip
		);
		assert_eq!(
			redelivery_for_run(&exec.history, "req-2", Uuid::new_v4(), false),
			Redelivery::CheckPriorLedger
		);
		// Repeating on the next tick is idempotent.
		let (changed_2, wake_2) = apply_redelivery_refusal_to_exec(
			card,
			"ocr",
			"page-2",
			&mut exec,
			&req,
			run_2,
			"seat cannot read source thread",
		);
		assert!(!changed_2);
		assert!(wake_2.is_none());

		let mut runtime = teams::Runtime::default();
		runtime
			.queues
			.insert("ocr".into(), sample_queue_runtime(vec![("page-2", exec)]));
		let mut liveness = BTreeMap::new();
		liveness.insert(
			"ocr-expert".into(),
			SeatLiveness::Live {
				task_id: Uuid::new_v4(),
				run_id: run_2,
			},
		);
		let recoveries =
			collect_recoveries_from_runtime(&runtime, Some("entry-1"), card, &liveness);
		assert_eq!(recoveries.len(), 1);
		assert_eq!(recoveries[0].refused_run, Some(run_2));
		assert!(recoveries[0].reason.contains("refused by read checks"));
	}
}
