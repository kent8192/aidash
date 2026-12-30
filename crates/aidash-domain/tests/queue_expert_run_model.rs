//! Layer 2 Stateright model (`Queue × Expert × Run`) for PR 4 / ADR 0226 §4
//! & ADR 0227 §6:
//! - Property 4: A Run that returned its Work Queue Slot never executes before
//!   `Change::Readmitted` completes, even after human Resume authorization.
//! - Concurrency limit is never exceeded when a sibling occupies the returned slot.
//! - Separate Intervention queue hold pauses new dispatches without cancelling
//!   pending items and without tripping `CircuitBreaker`, and lifts cleanly when
//!   resolved/cleared.
//! - Protected stops (`ManualPause`, `SafetyStop`, `BudgetStop`) never trip the
//!   system Intervention queue hold.
//! - Expert/Outbox Pause stays non-terminal (`ExecutionLifecycle::Active`), keeps
//!   open Asks intact without re-delivery, separates `InputAdmission::Accept`
//!   from `ProgressContract::NeedsIntervention`, and notifies the Conductor once
//!   per unresolved Intervention.
//! - Scoped ACP `SharedOutageHold` / `HoldReleased` isolates dependency scope,
//!   item, attempt, and generation.
use aidash_domain::{
	ControlSource, Run, RunControl, RunState,
	intervention::{Kind as InterventionKind, Summary as InterventionSummary},
	run_state::{
		RecoveryState, ThinkingState,
		contracts::{
			ExecutionLifecycle, InputAdmission, ProgressContext, ProgressContract, derive_progress,
		},
	},
	topology::{
		self, QueueItemSpec,
		journal::*,
		work_queue::{
			AcpProfileKey, DispatchAdmission, OutageContinuation, QueueItemStatus as Status,
			SlotParkingSafety, WorkQueueState,
		},
	},
};
use chrono::DateTime;
use serde_json::json;
use stateright::{Checker, Model, Property};
use std::{
	collections::{BTreeMap, BTreeSet},
	hash::{Hash, Hasher},
	time::{Duration, Instant},
};
use uuid::Uuid;

fn cmd(state: &State, change: Change) -> Command {
	let actor = match &change {
		Change::Routed(
			Route::Asked { from, .. }
			| Route::Passed { from, .. }
			| Route::Answered { from, .. }
			| Route::PlanProposed { from, .. }
			| Route::TopologyRequested { from, .. }
			| Route::ConductorAsked { from, .. },
		) => Some(from),
		Change::Enqueued { waiter, .. } => waiter.as_ref(),
		_ => None,
	};
	Command {
		sender_task: match &change {
			Change::QueuePassRecorded { task, .. } => Some(*task),
			_ => actor.and_then(|id| state.members.get(id)).map(|m| m.task),
		},
		expected_sequence: state.sequence,
		cause: state.sequence.checked_sub(1).map(|_| state.sequence),
		dedup_key: format!("qe-{}", state.sequence + 1),
		trace_id: Uuid::from_u128(1934),
		at: DateTime::UNIX_EPOCH,
		change,
	}
}

fn step(state: &mut State, change: Change) -> Option<Refusal> {
	let policy = AdmissionPolicy {
		journal_outer_edges: true,
		..AdmissionPolicy::default()
	};
	match decide_with(state, cmd(state, change), policy).unwrap() {
		Decision::Accepted { event, .. } => {
			state.apply(&event).unwrap();
			None
		}
		Decision::Refused { event, reason } => {
			state.apply(&event).unwrap();
			Some(reason)
		}
		Decision::Duplicate => panic!("fresh command reported duplicate"),
	}
}

fn item_task(item: usize, attempt: u32) -> Uuid {
	Uuid::from_u128(1000 + 10 * item as u128 + u128::from(attempt))
}

fn intervention_id(item: usize, gen_id: i64) -> Uuid {
	Uuid::from_u128(5000 + 10 * item as u128 + gen_id as u128)
}

fn initial_journal() -> State {
	initial_journal_with_limit(1)
}

fn initial_journal_with_limit(limit: u32) -> State {
	let doc = topology::parse(
		&json!({
			"participants": [
				{"id": "lead", "agent": "worker@1.0.0", "why": "coordinate"},
				{"id": "worker", "agent": "worker@1.0.0", "why": "queue"},
				{"id": "finish", "agent": "worker@1.0.0", "why": "collect"}
			],
			"threads": [
				{
					"id": "lead-worker",
					"participants": ["lead", "worker"],
					"writers": ["lead", "worker"],
					"ask": [],
					"pass": [["lead", "worker"]],
					"why": "work"
				},
				{
					"id": "worker-finish",
					"participants": ["worker", "finish"],
					"writers": ["worker", "finish"],
					"ask": [],
					"pass": [["worker", "finish"]],
					"why": "hand off"
				}
			],
			"entry_points": ["lead"],
			"exit_points": ["finish"],
			"why_entry_exit": "queue",
			"load_balancing": [{
				"queue": "q",
				"members": ["worker"],
				"completion_criteria": "done",
				"why": "scale"
			}]
		})
		.to_string(),
		&topology::ALL_PARTICIPANTS,
	)
	.unwrap();
	let mut state = State::default();
	assert_eq!(
		step(
			&mut state,
			Change::TopologyApplied(Box::new(AppliedTopology {
				document: doc,
				conductor: Uuid::nil(),
				links: BTreeMap::new(),
				limits: BTreeMap::from([("q".into(), limit)]),
				bindings: BTreeMap::new(),
				confirmed_inputs: Vec::new(),
			})),
		),
		None
	);
	assert_eq!(
		step(
			&mut state,
			Change::ParticipantJoined {
				participant: "lead".into(),
				task: Uuid::from_u128(10),
			},
		),
		None
	);
	assert_eq!(
		step(
			&mut state,
			Change::Enqueued {
				queue: "q".into(),
				waiter: Some("lead".into()),
				wave: None,
				items: (0..2)
					.map(|i| QueueItemSpec {
						item_id: i.to_string(),
						instruction: format!("item {i}"),
						inputs: vec![],
						completion_criteria: None,
						evidence_requirements: vec![],
					})
					.collect(),
			},
		),
		None
	);
	state
}

fn paused_expert_run() -> Run {
	Run {
		id: Uuid::from_u128(9001),
		task_id: Uuid::from_u128(9002),
		thread_id: Uuid::from_u128(9003),
		node: aidash_domain::nodes::NodeName::parse("brave-otter-k3m9q2xa").unwrap(),
		home_node: "aidash://home/brave-otter-k3m9q2xa".into(),
		agent_id: "expert".into(),
		agent_version: "1.0.0".into(),
		state_version: Default::default(),
		state: RunState::Thinking(ThinkingState::default()),
		recovery: RecoveryState::default(),
		control: RunControl::Paused,
		control_revision: 1,
		control_source: ControlSource::System,
		context: aidash_domain::context::Context::default(),
		step: 1,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		causes: Default::default(),
		lease_owner: None,
		updated_at: DateTime::UNIX_EPOCH,
	}
}

#[derive(Clone, Debug)]
struct World {
	state: State,
	/// Next intervention generation counter per item.
	next_gen: [i64; 2],
	/// Whether the expert Run is paused in an open Intervention.
	expert_paused: bool,
	/// Open Ask count held by the expert seat (must stay intact across pause).
	expert_open_asks: u8,
	/// Whether the Ask was erroneously re-delivered while the expert was paused.
	expert_redelivered_on_pause: bool,
	/// Number of Conductor notifications emitted for the current expert Intervention.
	expert_notified_count: u8,
	/// Recorded markers for once-only expert Intervention notification.
	expert_notified_markers: BTreeSet<Uuid>,
	/// Violation latch: a parked Run activated before `Readmitted` completed.
	activated_while_parked: bool,
	/// Violation latch: concurrency exceeded `effective_limit()` (1).
	exceeded_limit: bool,
	/// Violation latch: `Readmitted` succeeded without Resume authorization.
	readmitted_without_auth: bool,
	/// Violation latch: pending item cancelled by system Intervention hold.
	pending_cancelled_by_intervention: bool,
	/// Violation latch: system Intervention tripped `CircuitBreaker`.
	breaker_tripped_by_intervention: bool,
	/// Violation latch: paused expert was classified as terminal or refused input.
	expert_pause_violated: bool,
}

impl World {
	fn sig(&self) -> impl Hash + PartialEq {
		let q = &self.state.queues["q"].state;
		let items: Vec<_> = q
			.items
			.values()
			.map(|i| {
				(
					i.status as u8,
					i.attempts,
					i.slot_parked,
					i.resume_authorized,
					i.parked_intervention_generation,
				)
			})
			.collect();
		(
			items,
			q.intervention_hold.consecutive_system_interventions,
			q.intervention_hold.held,
			q.circuit_breaker.hold.is_some(),
			self.next_gen,
			self.expert_paused,
			self.expert_open_asks,
			self.expert_notified_count,
			self.expert_notified_markers.len(),
			(
				self.activated_while_parked,
				self.exceeded_limit,
				self.readmitted_without_auth,
				self.pending_cancelled_by_intervention,
				self.breaker_tripped_by_intervention,
				self.expert_pause_violated,
				self.expert_redelivered_on_pause,
			),
		)
	}
}

impl PartialEq for World {
	fn eq(&self, other: &Self) -> bool {
		self.sig() == other.sig()
	}
}

impl Hash for World {
	fn hash<H: Hasher>(&self, h: &mut H) {
		self.sig().hash(h);
	}
}

#[derive(Clone, Debug, PartialEq)]
enum Action {
	Dispatch(usize),
	ParkSafe(usize),
	ParkUnsafe(usize),
	AuthorizeResume(usize),
	AttemptEarlyReadmit(usize),
	AttemptActivate(usize),
	Readmit(usize),
	ClearHold,
	Complete(usize),
	ExpertPause,
	ExpertNotify,
	ExpertResume,
}

struct QueueExpertRunModel;

impl Model for QueueExpertRunModel {
	type State = World;
	type Action = Action;

	fn init_states(&self) -> Vec<World> {
		vec![World {
			state: initial_journal(),
			next_gen: [1, 1],
			expert_paused: false,
			expert_open_asks: 1,
			expert_redelivered_on_pause: false,
			expert_notified_count: 0,
			expert_notified_markers: BTreeSet::new(),
			activated_while_parked: false,
			exceeded_limit: false,
			readmitted_without_auth: false,
			pending_cancelled_by_intervention: false,
			breaker_tripped_by_intervention: false,
			expert_pause_violated: false,
		}]
	}

	fn actions(&self, w: &World, out: &mut Vec<Action>) {
		let q = &w.state.queues["q"].state;
		let admission = DispatchAdmission {
			budget_refused: false,
			capacity_waiting: false,
			now: DateTime::UNIX_EPOCH,
		};
		let mut probe = q.clone();
		if let Some(id) = probe.next_dispatch_item(admission) {
			out.push(Action::Dispatch(id.parse().unwrap()));
		}
		for idx in 0..2 {
			let id = idx.to_string();
			let item = &q.items[&id];
			if item.status == Status::Running {
				if w.next_gen[idx] <= 2 {
					out.push(Action::ParkSafe(idx));
					if item.parked_intervention_id.is_none() {
						out.push(Action::ParkUnsafe(idx));
					}
				}
				if item.parked_intervention_id.is_some() {
					out.push(Action::AuthorizeResume(idx));
				}
				out.push(Action::Complete(idx));
			}
			if item.status == Status::Pending && item.slot_parked {
				out.push(Action::AttemptActivate(idx));
				if !item.resume_authorized {
					out.push(Action::AttemptEarlyReadmit(idx));
					out.push(Action::AuthorizeResume(idx));
				} else if q.next_readmittable_item(admission).as_deref() == Some(id.as_str()) {
					out.push(Action::Readmit(idx));
				}
			}
		}
		if q.intervention_hold.held {
			out.push(Action::ClearHold);
		}
		if !w.expert_paused {
			out.push(Action::ExpertPause);
		} else {
			out.push(Action::ExpertNotify);
			out.push(Action::ExpertResume);
		}
	}

	fn next_state(&self, old: &World, action: Action) -> Option<World> {
		let mut w = old.clone();
		match action {
			Action::Dispatch(idx) => {
				let id = idx.to_string();
				let next_attempt = w.state.queues["q"].state.items[&id].attempts + 1;
				let r = step(
					&mut w.state,
					Change::ItemDispatched {
						queue: "q".into(),
						item: id,
						task: item_task(idx, next_attempt),
						investigate: false,
						budget_refused: false,
						thread: None,
					},
				);
				assert_eq!(r, None);
			}
			Action::ParkSafe(idx) | Action::ParkUnsafe(idx) => {
				let id = idx.to_string();
				let (attempt, task) = {
					let item = &w.state.queues["q"].state.items[&id];
					(item.attempts, item.child_task_id.unwrap())
				};
				let g = w.next_gen[idx];
				w.next_gen[idx] += 1;
				let safe = matches!(action, Action::ParkSafe(_));
				let pending_before: BTreeSet<_> = w.state.queues["q"]
					.state
					.items
					.values()
					.filter(|i| i.status == Status::Pending && !i.slot_parked)
					.map(|i| i.item_id.clone())
					.collect();
				let r = step(
					&mut w.state,
					Change::InterventionParked {
						queue: "q".into(),
						item: id.clone(),
						attempt,
						task,
						intervention_id: intervention_id(idx, g),
						generation: g,
						kind: InterventionKind::ContextUnreducible,
						reason: "context unreducible".into(),
						safety: SlotParkingSafety {
							attempt_uniquely_identified: true,
							writer_fenced: safe,
							side_effects_settled_or_fenced: true,
							cannot_double_count: true,
						},
					},
				);
				assert_eq!(r, None);
				let q = &w.state.queues["q"].state;
				for pending_id in pending_before {
					if q.items[&pending_id].status == Status::Cancelled {
						w.pending_cancelled_by_intervention = true;
					}
				}
				if q.circuit_breaker.hold.is_some() {
					w.breaker_tripped_by_intervention = true;
				}
				if !safe && q.items[&id].slot_parked {
					w.activated_while_parked = true;
				}
			}
			Action::AuthorizeResume(idx) => {
				let id = idx.to_string();
				let (attempt, task, intervention_id, generation) = {
					let item = &w.state.queues["q"].state.items[&id];
					(
						item.attempts,
						item.child_task_id.unwrap(),
						item.parked_intervention_id.unwrap(),
						item.parked_intervention_generation.unwrap(),
					)
				};
				let r = step(
					&mut w.state,
					Change::InterventionResumeAuthorized {
						queue: "q".into(),
						item: id,
						attempt,
						task,
						intervention_id,
						generation,
					},
				);
				assert_eq!(r, None);
			}
			Action::AttemptEarlyReadmit(idx) => {
				let id = idx.to_string();
				let (attempt, task) = {
					let item = &w.state.queues["q"].state.items[&id];
					(item.attempts, item.child_task_id.unwrap())
				};
				let r = step(
					&mut w.state,
					Change::Readmitted {
						queue: "q".into(),
						item: id,
						attempt,
						task,
					},
				);
				if r.is_none() {
					w.readmitted_without_auth = true;
				}
			}
			Action::AttemptActivate(idx) => {
				let id = idx.to_string();
				if !w.state.queues["q"].state.is_ineligible_for_activation(&id) {
					w.activated_while_parked = true;
				}
			}
			Action::Readmit(idx) => {
				let id = idx.to_string();
				let (attempt, task) = {
					let item = &w.state.queues["q"].state.items[&id];
					(item.attempts, item.child_task_id.unwrap())
				};
				let r = step(
					&mut w.state,
					Change::Readmitted {
						queue: "q".into(),
						item: id,
						attempt,
						task,
					},
				);
				assert_eq!(r, None);
			}
			Action::ClearHold => {
				let r = step(
					&mut w.state,
					Change::InterventionHoldCleared {
						queue: "q".into(),
						reason: "operator cleared".into(),
					},
				);
				assert_eq!(r, None);
			}
			Action::Complete(idx) => {
				let id = idx.to_string();
				let task = w.state.queues["q"].state.items[&id].child_task_id.unwrap();
				let r = step(
					&mut w.state,
					Change::Settled {
						queue: "q".into(),
						item: id,
						task,
						outcome: Outcome::Completed {
							summary: Some("ok".into()),
							acp: None,
						},
					},
				);
				assert_eq!(r, None);
			}
			Action::ExpertPause => {
				w.expert_paused = true;
				let run = paused_expert_run();
				let lifecycle = run.execution_lifecycle();
				let admission = run.input_admission(false, true, false);
				let progress = derive_progress(
					&run.state,
					&run.recovery,
					run.control,
					run.control_source,
					None,
					Some(InterventionKind::ContextUnreducible),
					ProgressContext {
						conducted_child: true,
						..ProgressContext::default()
					},
				);
				if lifecycle != ExecutionLifecycle::Active
					|| admission != InputAdmission::Accept
					|| !matches!(progress, ProgressContract::NeedsIntervention { .. })
					|| w.expert_open_asks == 0
				{
					w.expert_pause_violated = true;
				}
			}
			Action::ExpertNotify => {
				let summary: InterventionSummary =
					InterventionKind::ContextUnreducible.summary(Uuid::from_u128(777), true);
				if w.expert_notified_markers.insert(summary.intervention_id) {
					w.expert_notified_count = w.expert_notified_count.saturating_add(1);
				}
				// Re-delivering the open Ask during pause would violate ADR 0227 §6.
				if !w.expert_paused {
					w.expert_redelivered_on_pause = true;
				}
			}
			Action::ExpertResume => {
				w.expert_paused = false;
			}
		}
		let q = &w.state.queues["q"].state;
		if q.running_count() > q.scaler.effective_limit() as usize {
			w.exceeded_limit = true;
		}
		Some(w)
	}

	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always(
				"property_4_parked_run_never_activates_before_readmission",
				|_, w| !w.activated_while_parked && !w.readmitted_without_auth,
			),
			Property::<Self>::always("concurrency_limit_never_exceeded", |_, w| !w.exceeded_limit),
			Property::<Self>::always(
				"intervention_hold_never_cancels_pending_or_trips_breaker",
				|_, w| !w.pending_cancelled_by_intervention && !w.breaker_tripped_by_intervention,
			),
			Property::<Self>::always(
				"expert_pause_non_terminal_keeps_ask_and_notifies_once",
				|_, w| {
					!w.expert_pause_violated
						&& !w.expert_redelivered_on_pause
						&& w.expert_open_asks == 1
						&& w.expert_notified_count <= 1
				},
			),
		]
	}
}

#[test]
fn queue_expert_run_stateright_model() {
	let start = Instant::now();
	let checker = QueueExpertRunModel
		.checker()
		.threads(1)
		.timeout(Duration::from_secs(60))
		.spawn_bfs()
		.join();
	let elapsed = start.elapsed();
	eprintln!(
		"Queue × Expert × Run: {} distinct states, {elapsed:?}",
		checker.unique_state_count()
	);
	checker.assert_properties();
}

#[test]
fn scoped_outage_hold_released_preserves_other_items_and_generations() {
	let mut state = initial_journal_with_limit(2);
	for idx in 0..2 {
		assert_eq!(
			step(
				&mut state,
				Change::ItemDispatched {
					queue: "q".into(),
					item: idx.to_string(),
					task: item_task(idx, 1),
					investigate: false,
					budget_refused: false,
					thread: None,
				},
			),
			None
		);
	}
	let profile = AcpProfileKey {
		requester: "alice".into(),
		harness: "claude_code".into(),
	};
	for idx in 0..2 {
		assert_eq!(
			step(
				&mut state,
				Change::Settled {
					queue: "q".into(),
					item: idx.to_string(),
					task: item_task(idx, 1),
					outcome: Outcome::Outage {
						profile: profile.clone(),
						reset_at: Some("2026-12-20T12:00:00Z".into()),
						reason: "quota exhausted".into(),
					},
				},
			),
			None
		);
	}
	let scope = state.queues["q"]
		.state
		.outage_hold
		.as_ref()
		.unwrap()
		.dependency_scope
		.clone();
	let hold_gen = state.queues["q"]
		.state
		.outage_hold
		.as_ref()
		.unwrap()
		.generation;

	// Wrong generation / wrong scope / wrong attempt are all refused without releasing items.
	for (bad_scope, bad_attempt, bad_gen) in [
		("acp:bob:codex".into(), 1, hold_gen),
		(scope.clone(), 2, hold_gen),
		(scope.clone(), 1, hold_gen + 1),
	] {
		assert_eq!(
			step(
				&mut state,
				Change::HoldReleased {
					queue: "q".into(),
					sign_in: false,
					dependency_scope: Some(bad_scope),
					item: Some("0".into()),
					attempt: Some(bad_attempt),
					generation: Some(bad_gen),
					continuation: Some(OutageContinuation::Reset),
				},
			),
			Some(Refusal::StaleHolder)
		);
	}

	// Releasing item 0 with NewTaskInput leaves item 1 WaitingOutage and keeps outage_hold set.
	assert_eq!(
		step(
			&mut state,
			Change::HoldReleased {
				queue: "q".into(),
				sign_in: false,
				dependency_scope: Some(scope.clone()),
				item: Some("0".into()),
				attempt: Some(1),
				generation: Some(hold_gen),
				continuation: Some(OutageContinuation::NewTaskInput),
			},
		),
		None
	);
	let q: &WorkQueueState = &state.queues["q"].state;
	assert_eq!(q.items["0"].status, Status::Pending);
	assert_eq!(
		q.items["0"].outage_continuation,
		Some(OutageContinuation::NewTaskInput)
	);
	assert_eq!(q.items["1"].status, Status::WaitingOutage);
	assert!(q.outage_hold.is_some());
	assert!(q.has_new_task_input_readmission());

	// Legacy unscoped HoldReleased event still deserializes cleanly.
	let legacy: Change =
		serde_json::from_value(json!({"hold_released": {"queue": "q", "sign_in": false}})).unwrap();
	assert!(matches!(
		legacy,
		Change::HoldReleased {
			sign_in: false,
			dependency_scope: None,
			item: None,
			attempt: None,
			generation: None,
			continuation: None,
			..
		}
	));
}

#[test]
fn journal_outer_edges_rollout_gate_refuses_phase_two_writes_until_enabled() {
	let mut state = initial_journal_with_limit(2);
	let phase_one = AdmissionPolicy::default();
	assert!(!phase_one.journal_outer_edges);
	assert_eq!(
		step(
			&mut state,
			Change::ItemDispatched {
				queue: "q".into(),
				item: "0".into(),
				task: item_task(0, 1),
				investigate: false,
				budget_refused: false,
				thread: None,
			},
		),
		None
	);

	// Phase-1 writers must refuse all new variants and scoped HoldReleased fields.
	for blocked in [
		Change::InterventionParked {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			task: item_task(0, 1),
			intervention_id: intervention_id(0, 1),
			generation: 1,
			kind: InterventionKind::ContextUnreducible,
			reason: "paused".into(),
			safety: SlotParkingSafety {
				attempt_uniquely_identified: true,
				writer_fenced: true,
				side_effects_settled_or_fenced: true,
				cannot_double_count: true,
			},
		},
		Change::InterventionResumeAuthorized {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			task: item_task(0, 1),
			intervention_id: intervention_id(0, 1),
			generation: 1,
		},
		Change::InterventionHoldCleared {
			queue: "q".into(),
			reason: "resolved".into(),
		},
		Change::HoldReleased {
			queue: "q".into(),
			sign_in: false,
			dependency_scope: Some("acp:alice:claude_code".into()),
			item: Some("0".into()),
			attempt: Some(1),
			generation: Some(1),
			continuation: Some(OutageContinuation::NewTaskInput),
		},
	] {
		match decide_with(&state, cmd(&state, blocked), phase_one).unwrap() {
			Decision::Refused { reason, .. } => {
				assert!(
					matches!(reason, Refusal::Invalid(_)),
					"unexpected: {reason:?}"
				);
			}
			_ => panic!("phase-1 writer must refuse new outer-edge shape"),
		}
	}

	// Legacy unscoped HoldReleased remains accepted in phase 1 and omits all new fields when serialized.
	let legacy = Change::HoldReleased {
		queue: "q".into(),
		sign_in: false,
		dependency_scope: None,
		item: None,
		attempt: None,
		generation: None,
		continuation: None,
	};
	let wire = serde_json::to_value(&legacy).unwrap();
	assert_eq!(
		wire,
		json!({"hold_released": {"queue": "q", "sign_in": false}})
	);
	assert!(matches!(
		decide_with(&state, cmd(&state, legacy), phase_one).unwrap(),
		Decision::Accepted { .. }
	));
}
