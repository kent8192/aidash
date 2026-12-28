//! Conductor Request references in the Subnode Journal (ADR 0240 §1, §8).
use super::*;
use aidash_domain::RunPhase;
use aidash_domain::conductor_request::{
	ConductorRequestId, ConductorRequestKind, ItemScope, RequestStage,
};
use aidash_domain::media::{MediaSourceRef, PageImageOrigin, PageImageSelection};
use aidash_domain::topology::team::Notice;
use topology::{
	EvidenceRequirement, EvidenceSource,
	work_queue::execution::{
		FirstReading, ItemExecution, ItemParticipantStatus, ItemSource, PreservedOrigins,
	},
};

const ACTIVE: AdmissionPolicy = AdmissionPolicy {
	conductor_requests: true,
	image_hold_recovery: true,
	journal_outer_edges: false,
};
const PHASE_ONE: AdmissionPolicy = AdmissionPolicy {
	conductor_requests: false,
	image_hold_recovery: false,
	journal_outer_edges: false,
};

fn rid(key: &str) -> ConductorRequestId {
	ConductorRequestId::mint(Uuid::from_u128(77), key)
}

/// Decide `change` under `policy`, as `sender` when given (otherwise the
/// member named by the route), and append the event the host would store.
fn send(
	state: &mut State,
	change: Change,
	sender: Option<Option<Uuid>>,
	policy: AdmissionPolicy,
) -> (Event, Vec<Notice>, Option<Refusal>) {
	let mut command = command(state, change);
	if let Some(sender) = sender {
		command.sender_task = sender;
	}
	match decide_with(state, command, policy).unwrap() {
		Decision::Accepted {
			state: decided,
			event,
			notices,
			..
		} => {
			state.apply(&event).unwrap();
			assert_eq!(value(&decided), value(state));
			(event, notices, None)
		}
		Decision::Refused { event, reason } => {
			state.apply(&event).unwrap();
			(event, vec![], Some(reason))
		}
		Decision::Duplicate => panic!("fresh command reported duplicate"),
	}
}

fn admitted(state: &mut State, events: &mut Vec<Event>, change: Change) -> Event {
	let (event, _, refusal) = send(state, change, None, ACTIVE);
	assert_eq!(refusal, None);
	events.push(event.clone());
	event
}

fn refused(state: &mut State, events: &mut Vec<Event>, change: Change) -> Refusal {
	refused_as(state, events, change, None)
}

fn refused_as(
	state: &mut State,
	events: &mut Vec<Event>,
	change: Change,
	sender: Option<Option<Uuid>>,
) -> Refusal {
	let before = state.conductor_requests.clone();
	let (event, _, refusal) = send(state, change, sender, ACTIVE);
	events.push(event);
	assert_eq!(state.conductor_requests, before, "a refusal opens nothing");
	refusal.expect("the change must be refused")
}

fn ask(from: &str, key: &str, text: &str) -> Change {
	Change::Routed(Route::ConductorAsked {
		from: from.into(),
		request_id: rid(key),
		text: text.into(),
		item: None,
	})
}

fn ask_in(from: &str, key: &str, scope: ItemScope) -> Change {
	Change::Routed(Route::ConductorAsked {
		from: from.into(),
		request_id: rid(key),
		text: "Which fixture?".into(),
		item: Some(scope),
	})
}

fn topology_request(from: &str, key: Option<&str>, item: Option<ItemScope>) -> Change {
	Change::Routed(Route::TopologyRequested {
		from: from.into(),
		message: Uuid::from_u128(0x3e55),
		reason: "Add a reviewer".into(),
		request_id: key.map(rid),
		item,
	})
}

fn plan(from: &str, key: Option<&str>) -> Change {
	Change::Routed(Route::PlanProposed {
		from: from.into(),
		proposal: Uuid::from_u128(0x9409),
		reason: "Split the work".into(),
		request_id: key.map(rid),
	})
}

fn staged(key: &str, stage: RequestStage) -> Change {
	Change::ConductorRequestStaged {
		request_id: rid(key),
		stage,
	}
}

fn item(attempt: u32) -> ItemScope {
	ItemScope {
		queue: "q".into(),
		item: "0".into(),
		attempt,
	}
}

fn stage(state: &State, key: &str) -> RequestStage {
	state.conductor_requests[&rid(key)].stage.clone()
}

fn replays(events: &[Event], state: &State) {
	assert_eq!(value(&fold(events).unwrap()), value(state));
}

#[test]
fn phase_two_routes_only_admitted_requests_and_keeps_finished_open() {
	let (mut state, mut events) = setup(0);
	assert!(state.finished());
	let task_a = state.members["a"].task;
	for change in [topology_request("a", None, None), plan("a", None)] {
		assert!(matches!(
			refused(&mut state, &mut events, change),
			Refusal::Invalid(_)
		));
	}
	let request = admitted(
		&mut state,
		&mut events,
		topology_request("a", Some("t1"), None),
	);
	let reference = &state.conductor_requests[&rid("t1")];
	assert_eq!(reference.kind, ConductorRequestKind::TopologyRequest);
	assert_eq!(reference.participant, "a");
	assert_eq!(reference.task, Some(task_a));
	assert_eq!(reference.item, None);
	assert_eq!(reference.sequence, request.sequence);
	assert_eq!(reference.stage, RequestStage::Open);
	assert!(state.has_outstanding_conductor_requests());
	assert!(!state.finished());

	admitted(&mut state, &mut events, plan("a", Some("p1")));
	assert_eq!(
		state.conductor_requests[&rid("p1")].proposal,
		Some(Uuid::from_u128(0x9409))
	);
	let (event, notices, refusal) =
		send(&mut state, ask("b", "q1", "Which fixture?"), None, ACTIVE);
	assert_eq!(refusal, None);
	events.push(event);
	assert_eq!(
		state.conductor_requests[&rid("q1")].kind,
		ConductorRequestKind::ConductorQuestion
	);
	assert!(
		notices
			.iter()
			.flat_map(|notice| &notice.messages)
			.any(|message| message.render().contains(&rid("q1").to_string())),
		"{notices:?}"
	);
	// One route per request, and a question needs its text.
	assert!(matches!(
		refused(&mut state, &mut events, ask("a", "q1", "Again")),
		Refusal::Invalid(_)
	));
	assert!(matches!(
		refused(&mut state, &mut events, ask("a", "q2", "  ")),
		Refusal::Invalid(_)
	));
	replays(&events, &state);
	assert_eq!(
		fold(&events).unwrap().conductor_requests,
		state.conductor_requests
	);
}

#[test]
fn stages_mirror_the_card_ledger_and_never_reopen() {
	let (mut state, mut events) = setup(0);
	admitted(&mut state, &mut events, ask("a", "q1", "Which fixture?"));
	admitted(&mut state, &mut events, ask("b", "q2", "Which branch?"));
	let task_a = state.members["a"].task;
	// Only the host stages a request, and only a routed one.
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			staged("q1", RequestStage::Closed),
			Some(Some(task_a))
		),
		Refusal::StaleHolder
	);
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			staged("nope", RequestStage::Closed),
			Some(None)
		),
		Refusal::UnknownConductorRequest
	);
	let run = Uuid::from_u128(0xa1);
	for (next, outstanding) in [
		(RequestStage::PendingDelivery, true),
		(RequestStage::Delivered { run }, true),
		// An unread reply whose Run ended is owed again.
		(RequestStage::PendingDelivery, true),
		(RequestStage::Delivered { run }, true),
		// Only the read settles it.
		(RequestStage::Observed { run }, false),
	] {
		let (event, _, refusal) = send(&mut state, staged("q1", next.clone()), Some(None), ACTIVE);
		assert_eq!(refusal, None);
		events.push(event);
		assert_eq!(stage(&state, "q1"), next);
		assert_eq!(
			state.conductor_requests[&rid("q1")].stage.is_outstanding(),
			outstanding
		);
	}
	assert!(!state.finished(), "q2 is still open");
	for next in [RequestStage::Open, RequestStage::PendingDelivery] {
		assert_eq!(
			refused_as(&mut state, &mut events, staged("q1", next), Some(None)),
			Refusal::Ended
		);
	}
	let (event, _, refusal) = send(
		&mut state,
		staged("q2", RequestStage::Closed),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	assert!(state.finished());
	for next in [RequestStage::Open, RequestStage::PendingDelivery] {
		assert_eq!(
			refused_as(&mut state, &mut events, staged("q2", next), Some(None)),
			Refusal::Ended
		);
	}
	// Replaying a closure is harmless.
	let (event, _, refusal) = send(
		&mut state,
		staged("q2", RequestStage::Closed),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	replays(&events, &state);
}

#[test]
fn a_reference_closes_when_its_origin_ends() {
	let (mut state, mut events) = setup(0);
	admitted(&mut state, &mut events, ask("a", "q1", "Which fixture?"));
	admitted(
		&mut state,
		&mut events,
		topology_request("b", Some("t1"), None),
	);
	admitted(&mut state, &mut events, ask("c", "q2", "Which branch?"));
	let before = state.clone();
	let (event, _, refusal) = send(
		&mut state,
		stop(Stop::Participant("a".into())),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	assert_eq!(stage(&state, "q1"), RequestStage::Closed);
	assert_eq!(stage(&state, "t1"), RequestStage::Open);
	// The host mirrors exactly the closed request into the Card ledger.
	assert_eq!(
		state.conductor_request_changes(&before),
		vec![(rid("q1"), Some(RequestStage::Open), RequestStage::Closed)]
	);
	let task_b = state.members["b"].task;
	let (event, _, refusal) = send(
		&mut state,
		Change::MemberTaskEnded {
			participant: "b".into(),
			task: task_b,
		},
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	assert_eq!(stage(&state, "t1"), RequestStage::Closed);
	assert_eq!(stage(&state, "q2"), RequestStage::Open);
	let (event, _, refusal) = send(&mut state, stop(Stop::Subnode), Some(None), ACTIVE);
	assert_eq!(refusal, None);
	events.push(event);
	assert_eq!(stage(&state, "q2"), RequestStage::Closed);
	assert!(!state.has_outstanding_conductor_requests());
	// A closed reference stays closed after the stop.
	let (event, _, refusal) = send(
		&mut state,
		staged("q2", RequestStage::Closed),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	replays(&events, &state);
}

#[test]
fn a_member_with_an_open_request_cannot_leave_and_a_restart_keeps_it() {
	let (mut state, mut events) = setup(0);
	let run = Uuid::from_u128(0xa1);
	events.push(accept(
		&mut state,
		Change::RunBound {
			participant: "a".into(),
			run,
		},
	));
	admitted(&mut state, &mut events, ask("a", "q1", "Which fixture?"));
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			Change::ParticipantLeft {
				participant: "a".into(),
			},
			Some(None)
		),
		Refusal::ConductorRequestsOpen
	);
	let previous = state.members["a"].task;
	let restarted = Uuid::from_u128(0xa9);
	let (event, _, refusal) = send(
		&mut state,
		Change::MemberRestarted {
			participant: "a".into(),
			previous,
			task: restarted,
			run: Uuid::from_u128(0xa2),
		},
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	let reference = &state.conductor_requests[&rid("q1")];
	assert_eq!(reference.task, Some(restarted));
	assert_eq!(reference.stage, RequestStage::Open);
	let reader = Uuid::from_u128(0xa2);
	let (event, _, refusal) = send(
		&mut state,
		staged("q1", RequestStage::Delivered { run: reader }),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	// A reply nobody read yet still holds the seat.
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			Change::ParticipantLeft {
				participant: "a".into(),
			},
			Some(None)
		),
		Refusal::ConductorRequestsOpen
	);
	let (event, _, refusal) = send(
		&mut state,
		staged("q1", RequestStage::Observed { run: reader }),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	let (event, _, refusal) = send(
		&mut state,
		Change::ParticipantLeft {
			participant: "a".into(),
		},
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	replays(&events, &state);
}

#[test]
fn a_run_that_ends_with_an_outstanding_request_waits_for_the_reply() {
	let (mut state, mut events) = setup(0);
	let run = Uuid::from_u128(0xa1);
	let task_a = state.members["a"].task;
	events.push(accept(
		&mut state,
		Change::RunBound {
			participant: "a".into(),
			run,
		},
	));
	admitted(&mut state, &mut events, ask("a", "q1", "Which fixture?"));
	events.push(accept(
		&mut state,
		Change::RunEnded {
			run,
			task: task_a,
			phase: RunPhase::Completed,
		},
	));
	assert!(state.members["a"].waiting_for_reply);
	assert!(!state.finished());
	let (event, _, refusal) = send(
		&mut state,
		staged("q1", RequestStage::PendingDelivery),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	assert!(
		state.members["a"].waiting_for_reply,
		"a decided reply still owed keeps the seat waiting"
	);
	let next = Uuid::from_u128(0xa2);
	events.push(accept(
		&mut state,
		Change::RunBound {
			participant: "a".into(),
			run: next,
		},
	));
	let (event, _, refusal) = send(
		&mut state,
		staged("q1", RequestStage::Delivered { run: next }),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	assert!(!state.members["a"].waiting_for_reply);
	assert!(state.has_outstanding_conductor_requests());
	// The Run ends before it reads the reply: the seat waits for it again.
	events.push(accept(
		&mut state,
		Change::RunEnded {
			run: next,
			task: task_a,
			phase: RunPhase::Completed,
		},
	));
	assert!(state.members["a"].waiting_for_reply);
	let (event, _, refusal) = send(
		&mut state,
		staged("q1", RequestStage::Observed { run: next }),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	assert!(!state.members["a"].waiting_for_reply);
	assert!(!state.has_outstanding_conductor_requests());
	replays(&events, &state);
}

#[test]
fn an_item_participant_asks_only_inside_its_own_attempt() {
	let (mut state, mut events) = setup(2);
	events.extend(take(&mut state));
	let entry = state.queues["q"].state.items["0"].entry.clone();
	let seat_task = Uuid::from_u128(0xd0);
	let seat_run = Uuid::from_u128(0xd1);
	events.push(accept(&mut state, bind_seat("d", seat_task, seat_run)));
	let as_seat = Some(Some(seat_task));

	// The bound seat and the entry Task both write under the item attempt.
	let (event, _, refusal) = send(&mut state, ask_in("d", "q1", item(1)), as_seat, ACTIVE);
	assert_eq!(refusal, None);
	events.push(event);
	let reference = &state.conductor_requests[&rid("q1")];
	assert_eq!(reference.item, Some(item(1)));
	assert_eq!(reference.task, Some(seat_task));
	let (event, _, refusal) = send(
		&mut state,
		topology_request(&entry, Some("t1"), Some(item(1))),
		Some(Some(task(0, 1))),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);

	// A stale Task, another attempt, another item, a Subnode-level route or a
	// Proposal from inside an item is not this seat.
	for (change, sender) in [
		(ask_in("d", "x1", item(1)), Some(Uuid::from_u128(0xbad))),
		(ask_in("d", "x2", item(2)), Some(seat_task)),
		(
			ask_in(
				"d",
				"x3",
				ItemScope {
					item: "1".into(),
					..item(1)
				},
			),
			Some(seat_task),
		),
		(ask("d", "x4", "Which fixture?"), Some(seat_task)),
		(ask(&entry, "x5", "Which fixture?"), Some(task(0, 1))),
		(plan(&entry, Some("x6")), Some(task(0, 1))),
		(ask_in("d", "x7", item(1)), None),
	] {
		let refusal = refused_as(&mut state, &mut events, change, Some(sender));
		assert_eq!(refusal, Refusal::StaleHolder);
	}

	// The open requests block only their own item's completion.
	let (event, _, refusal) = send(
		&mut state,
		settle(1, task(1, 1), done()),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			settle(0, task(0, 1), done()),
			Some(None)
		),
		Refusal::ConductorRequestsOpen
	);
	assert!(!state.finished());
	// A retry ends the attempt, so its requests close as origin-ended.
	let (event, _, refusal) = send(
		&mut state,
		settle(0, task(0, 1), Outcome::Retry("flaky".into())),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	assert_eq!(stage(&state, "q1"), RequestStage::Closed);
	assert_eq!(stage(&state, "t1"), RequestStage::Closed);
	assert!(!state.has_outstanding_conductor_requests());
	replays(&events, &state);
}

#[test]
fn a_held_participant_keeps_its_requests_open_and_opens_no_more() {
	let (mut state, mut events) = setup(0);
	// The request IDs differ; the hold compares only the sent content.
	for key in ["q1", "q2", "q3"] {
		admitted(&mut state, &mut events, ask("a", key, "Which fixture?"));
	}
	let third = events.last().unwrap();
	assert!(matches!(
		third.send_hold.as_ref().unwrap().reason,
		HoldReason::IdenticalSends { count: 3, .. }
	));
	let hold = third.sequence;
	for key in ["q1", "q2", "q3"] {
		assert_eq!(stage(&state, key), RequestStage::Open);
	}
	assert_eq!(
		refused(&mut state, &mut events, ask("a", "q4", "Something else")),
		Refusal::SendHeld
	);
	assert_eq!(
		refused(
			&mut state,
			&mut events,
			topology_request("a", Some("t4"), None)
		),
		Refusal::SendHeld
	);
	assert!(!state.conductor_requests.contains_key(&rid("q4")));
	// The Send Hold is not a request status: closing one request is unaffected.
	let (event, _, refusal) = send(
		&mut state,
		staged("q1", RequestStage::Closed),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	let requests = state.conductor_requests.clone();
	events.push(accept(
		&mut state,
		Change::SendHoldLifted {
			hold,
			by: LiftBy::Person {
				subject: "alice".into(),
			},
		},
	));
	// Lifting restores the send right only; nothing reopens or appears.
	assert_eq!(state.conductor_requests, requests);
	assert_eq!(stage(&state, "q1"), RequestStage::Closed);
	admitted(&mut state, &mut events, ask("a", "q4", "Something else"));
	assert_eq!(stage(&state, "q4"), RequestStage::Open);
	replays(&events, &state);
}

fn item_progress(revision: u64, exec: &ItemExecution) -> Change {
	Change::ItemsAdvanced(Box::new(ItemProgress {
		revision,
		queues: BTreeMap::from([(
			"q".into(),
			QueueProgress {
				executions: BTreeMap::from([(
					"0".into(),
					ItemExecutionProgress::from_execution(exec),
				)]),
				..Default::default()
			},
		)]),
		work: None,
		draining: None,
	}))
}

fn reapply_topology(state: &mut State, events: &mut Vec<Event>) {
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(state, Change::TopologyApplied(Box::new(applied))));
}

fn migrate(attempt: u32, task: Uuid) -> Change {
	Change::ItemMigrated {
		queue: "q".into(),
		item: "0".into(),
		attempt,
		task,
		migration: "Re-run the item under revision 2".into(),
	}
}

#[test]
fn a_migration_hands_the_item_to_its_successor_attempt_and_keeps_its_work() {
	use topology::work_queue::execution::{OpenRequest, OpenRequestKind};
	let (mut state, mut events) = setup(1);
	events.push(accept(&mut state, dispatch(0)));
	let seat_task = Uuid::from_u128(0xd0);
	let seat_run = Uuid::from_u128(0xd1);
	events.push(accept(&mut state, bind_seat("d", seat_task, seat_run)));
	// The item produced an output and holds an open Ask.
	let mut exec = ItemExecution::new("0", state.queues["q"].state.items["0"].entries.clone());
	exec.participant_outputs
		.insert("d".into(), "Draft of page 1".into());
	exec.open_requests.push(OpenRequest {
		request_id: "ask-1".into(),
		asker: "d".into(),
		asker_task: seat_task,
		target: "c".into(),
		thread: "d-c".into(),
		kind: OpenRequestKind::ExternalMember,
		child_task_id: None,
		files: None,
	});
	let revision = state.revision;
	admitted(&mut state, &mut events, item_progress(revision, &exec));
	let (event, _, refusal) = send(
		&mut state,
		ask_in("d", "q1", item(1)),
		Some(Some(seat_task)),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	// The running item keeps the revision it started on.
	reapply_topology(&mut state, &mut events);
	let pin = state.queues["q"].executions["0"].pinned().unwrap();
	assert_eq!((pin.item_task_id, pin.revision), (task(0, 1), revision));
	let successor = Uuid::from_u128(0x5ec);

	// Only the host migrates, and only under the Conductor Request contract.
	assert!(
		send(
			&mut state.clone(),
			migrate(1, successor),
			Some(None),
			PHASE_ONE
		)
		.2
		.is_some()
	);
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			migrate(1, successor),
			Some(Some(seat_task))
		),
		Refusal::StaleHolder
	);
	assert_eq!(
		refused_as(&mut state, &mut events, migrate(2, successor), Some(None)),
		Refusal::StaleHolder
	);

	// The Card ledger closes the request as migrated before the Journal moves
	// the item, so the reference reads closed, never origin-ended.
	let (event, _, refusal) = send(
		&mut state,
		staged("q1", RequestStage::Closed),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	let mut command = command(&state, migrate(1, successor));
	command.sender_task = None;
	let Decision::Accepted { event, effects, .. } = decide_with(&state, command, ACTIVE).unwrap()
	else {
		panic!("the migration must be accepted");
	};
	state.apply(&event).unwrap();
	events.push(event);

	// The old attempt ends through effects; nothing reaches its Run as a reply.
	assert!(effects.contains(&Effect::CancelItemTask { task: task(0, 1) }));
	assert!(effects.contains(&Effect::CancelParticipantTask { task: seat_task }));
	assert!(effects.contains(&Effect::CancelRun { run: seat_run }));
	let old = &state.queues["q"].attempts["0"][&1];
	assert!(old.item_task_ended);
	assert!(old.participants["d"].ended);
	assert_eq!(
		old.participants["d"].status,
		ItemParticipantStatus::Cancelled
	);

	// The successor attempt runs on its own Item Task in the same slot.
	let row = &state.queues["q"].state.items["0"];
	assert_eq!(row.attempts, 2);
	assert_eq!(row.child_task_id, Some(successor));
	assert_eq!(row.status, Status::Running);
	let current = state.current_attempt("q", "0").unwrap();
	assert_eq!((current.attempt, current.item_task), (2, successor));

	// What the item produced stays with it; only the seats are rebound.
	let exec = &state.queues["q"].executions["0"];
	let pin = exec.pinned().unwrap();
	assert_eq!((pin.item_task_id, pin.revision), (successor, revision + 1));
	assert!(exec.participants.is_empty());
	assert_eq!(exec.carried_attempts["d"], 1);
	assert_eq!(exec.participant_outputs["d"], "Draft of page 1");
	assert_eq!(exec.open_requests.len(), 1);
	assert_eq!(exec.open_requests[0].request_id, "ask-1");

	// A second migration of the old attempt or a reused Task is refused.
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			migrate(1, Uuid::from_u128(0x5ed)),
			Some(None)
		),
		Refusal::StaleHolder
	);
	assert_eq!(
		refused_as(&mut state, &mut events, migrate(2, successor), Some(None)),
		Refusal::DuplicateTask
	);

	// The seat goes on counting its attempts, so a Migration adds no retry.
	events.push(accept(
		&mut state,
		Change::ItemParticipantBound {
			queue: "q".into(),
			item: "0".into(),
			attempt: 2,
			participant: "d".into(),
			task: Uuid::from_u128(0x5ee),
			run: None,
			external_agent: None,
		},
	));
	let exec = &state.queues["q"].executions["0"];
	assert_eq!(exec.participants["d"].attempts, 2);
	assert!(exec.carried_attempts.is_empty());
	replays(&events, &state);
}

#[test]
fn a_rebound_item_seat_keeps_its_requests_under_the_new_task() {
	let (mut state, mut events) = setup(1);
	events.push(accept(&mut state, dispatch(0)));
	let mut current = Uuid::from_u128(0xd0);
	events.push(accept(
		&mut state,
		bind_seat("d", current, Uuid::from_u128(0xd1)),
	));
	let (event, _, refusal) = send(
		&mut state,
		ask_in("d", "q1", item(1)),
		Some(Some(current)),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);

	// A direct replacement, then one after a transient failure.
	for (retry, next) in [(false, 0xe0_u128), (true, 0xf0)] {
		if retry {
			events.push(accept(
				&mut state,
				Change::ItemParticipantUpdated {
					queue: "q".into(),
					item: "0".into(),
					attempt: 1,
					participant: "d".into(),
					status: ItemParticipantStatus::RetryPending,
					wait_reason: None,
				},
			));
		}
		let next = Uuid::from_u128(next);
		events.push(accept(
			&mut state,
			bind_seat("d", next, Uuid::from_u128(next.as_u128() + 1)),
		));
		let reference = &state.conductor_requests[&rid("q1")];
		assert_eq!(reference.task, Some(next));
		assert_eq!(reference.stage, RequestStage::Open);
		// The replaced Task no longer speaks for the seat.
		assert_eq!(
			refused_as(
				&mut state,
				&mut events,
				ask_in("d", "stale", item(1)),
				Some(Some(current))
			),
			Refusal::StaleHolder
		);
		current = next;
	}
	replays(&events, &state);
}

/// Reproduce old item requirements from the stored stream. The current
/// writer must reject those exact same documents on new admission.
fn replay_before_retirement(state: &mut State, change: Change) -> Event {
	let cmd = command(state, change);
	assert!(matches!(
		decide(state, command(state, cmd.change.clone())).unwrap(),
		Decision::Refused {
			reason: Refusal::Invalid(_),
			..
		}
	));
	let event = Event {
		sender_task: cmd.sender_task,
		sequence: state.sequence + 1,
		cause: cmd.cause,
		dedup_key: cmd.dedup_key,
		trace_id: cmd.trace_id,
		at: cmd.at,
		change: cmd.change,
		send_hold: None,
		additional_send_holds: vec![],
	};
	state.apply(&event).unwrap();
	event
}

/// A queue with two readers. Both must park before an image hold can free the slot.
fn reading_team() -> (State, Vec<Event>) {
	let members = &["a", "b", "c", "d"];
	let mut topology = queue_topology(members, "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	start_team(topology, members)
}

fn independent_reading(page: u32) -> EvidenceRequirement {
	EvidenceRequirement::IndependentReading {
		source: EvidenceSource::Bound(
			MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap(),
		),
		page,
		participants: vec!["b".into(), "d".into()],
	}
}

fn page_requirement(path: &str, participant: &str) -> EvidenceRequirement {
	EvidenceRequirement::PageImage {
		source: EvidenceSource::Bound(MediaSourceRef::drive("able-oak-abcd1234", path).unwrap()),
		page: 1,
		participant: participant.into(),
	}
}

fn enqueue_with_evidence(count: usize, requirements: Vec<EvidenceRequirement>) -> Change {
	let mut add = enqueue(0, count);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	items[0].evidence_requirements.extend(requirements);
	add
}

fn start_reading(
	requirements: Vec<EvidenceRequirement>,
	(b_task, b_run): (u128, u128),
	(d_task, d_run): (u128, u128),
) -> (State, Vec<Event>, ItemSource) {
	let (mut state, mut events) = reading_team();
	events.push(replay_before_retirement(
		&mut state,
		enqueue_with_evidence(1, requirements),
	));
	events.push(accept(&mut state, dispatch(0)));
	let origin = ItemSource {
		task: Uuid::from_u128(b_task),
		run: Uuid::from_u128(b_run),
		attempt: 1,
	};
	events.push(accept(&mut state, bind_seat("b", origin.task, origin.run)));
	events.push(accept(
		&mut state,
		bind_seat("d", Uuid::from_u128(d_task), Uuid::from_u128(d_run)),
	));
	(state, events, origin)
}

fn bind_second_attempt(
	state: &mut State,
	events: &mut Vec<Event>,
	b: (u128, u128),
	d: (u128, u128),
) -> ItemSource {
	for (participant, (task, run)) in [("b", b), ("d", d)] {
		events.push(accept(
			state,
			Change::ItemParticipantBound {
				queue: "q".into(),
				item: "0".into(),
				attempt: 2,
				participant: participant.into(),
				task: Uuid::from_u128(task),
				run: Some(Uuid::from_u128(run)),
				external_agent: None,
			},
		));
	}
	state.queues["q"].executions["0"].participants["b"]
		.source()
		.unwrap()
}

fn book_reading(
	origin: &ItemSource,
	page: u32,
	version: &str,
	text: impl Into<String>,
) -> FirstReading {
	FirstReading {
		participant: "b".into(),
		origin: origin.clone(),
		image: PageImageSelection {
			origin: PageImageOrigin::Drive {
				node: "able-oak-abcd1234".into(),
				path: "book.pdf".into(),
				entry_id: Uuid::nil(),
			},
			source_digest: version.into(),
			page_image: format!("png-{page}-{version}"),
			visual: None,
			page,
		},
		text: text.into(),
	}
}

fn image_mismatch_progress(
	revision: u64,
	mut exec: ItemExecution,
	attempt: u32,
	reason: Option<String>,
) -> Change {
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, attempt).to_string()),
		reason,
	);
	item_progress(revision, &exec)
}

fn park_readers(state: &mut State, events: &mut Vec<Event>, attempt: u32) {
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
}

fn judgment_hold(attempt: u32, held: bool) -> Change {
	Change::JudgmentHold {
		queue: "q".into(),
		item: "0".into(),
		task: task(0, attempt),
		held,
		cause: None,
	}
}

/// Record the mismatch and both waits before the hold. A still-working
/// sibling changes slot accounting, so that case drives each step itself.
fn hold_for_image_mismatch(
	state: &mut State,
	events: &mut Vec<Event>,
	attempt: u32,
	exec: ItemExecution,
	reason: Option<String>,
) {
	let progress = image_mismatch_progress(state.revision, exec, attempt, reason);
	admitted(state, events, progress);
	park_readers(state, events, attempt);
	admitted(state, events, judgment_hold(attempt, true));
}

#[test]
fn image_mismatch_releases_the_slot_and_only_a_successor_can_readmit_it() {
	let (mut state, mut events) = setup(0);
	let add = enqueue_with_evidence(1, vec![page_requirement("book.pdf", "d")]);
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let exec = state.queues["q"].executions["0"].clone();
	let progress = image_mismatch_progress(state.revision, exec, 1, None);
	admitted(&mut state, &mut events, progress);
	let hold = |held| judgment_hold(1, held);
	admitted(&mut state, &mut events, hold(true));
	let q = &state.queues["q"];
	assert_eq!(q.executions["0"].held_image_reader.as_deref(), Some("d"));
	let mut cutover = state.clone();
	accept(&mut cutover, Change::EvidenceGatesRetired);
	let after = &cutover.queues["q"];
	assert!(!after.state.items["0"].judgment_hold);
	assert!(after.executions["0"].held_image_reader.is_none());
	assert!(after.executions["0"].evidence_requirements().is_empty());
	assert_eq!(after.executions["0"].judge_not_yet_attempts, 0);
	assert_eq!(q.state.running_count(), 0);
	assert_eq!(q.state.circuit_breaker.consecutive_logical_failures, 0);
	assert_eq!(
		refused(&mut state, &mut events, hold(false)),
		Refusal::StaleHolder
	);
	let successor = task(0, 2);
	assert_eq!(
		refused(&mut state, &mut events, migrate(1, successor)),
		Refusal::StaleHolder
	);
	reapply_topology(&mut state, &mut events);
	admitted(&mut state, &mut events, migrate(1, successor));
	let q = &state.queues["q"];
	assert_eq!(q.state.running_count(), 1);
	assert_eq!(q.state.items["0"].child_task_id, Some(successor));
	assert!(!q.state.items["0"].judgment_hold);
	assert_eq!(q.executions["0"].judgment_hold_cause, None);
	assert_eq!(q.state.circuit_breaker.consecutive_logical_failures, 0);
	replays(&events, &state);
}

#[test]
fn image_mismatch_keeps_slot_while_sibling_works_and_forbids_double_admission() {
	let (mut state, mut events) = reading_team();
	events.push(accept(
		&mut state,
		Change::LimitChanged {
			queue: "q".into(),
			limit: Some(1),
		},
	));
	let add = enqueue_with_evidence(2, vec![independent_reading(1)]);
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let sibling_task = Uuid::from_u128(0xa10);
	let sibling_run = Uuid::from_u128(0xa11);
	let reader_task = Uuid::from_u128(0xd10);
	let reader_run = Uuid::from_u128(0xd11);
	events.push(accept(
		&mut state,
		bind_seat("b", sibling_task, sibling_run),
	));
	events.push(accept(&mut state, bind_seat("d", reader_task, reader_run)));
	events.push(accept(
		&mut state,
		Change::ItemParticipantUpdated {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			participant: "d".into(),
			status: ItemParticipantStatus::Waiting,
			wait_reason: Some("page image mismatch".into()),
		},
	));
	let exec = state.queues["q"].executions["0"].clone();
	let progress = image_mismatch_progress(state.revision, exec, 1, None);
	admitted(&mut state, &mut events, progress);
	admitted(&mut state, &mut events, judgment_hold(1, true));
	// Sibling "b" is still Working, so item "0" keeps its slot and item "1" cannot start.
	let q = &state.queues["q"];
	assert!(q.state.items["0"].keeps_slot);
	assert_eq!(q.state.running_count(), 1);
	assert!(matches!(
		refused(&mut state, &mut events, dispatch(1)),
		Refusal::Invalid(_)
	));

	// Once sibling "b" parks, the slot is safely released and item "1" can take it.
	events.push(accept(
		&mut state,
		Change::ItemParticipantUpdated {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			participant: "b".into(),
			status: ItemParticipantStatus::Waiting,
			wait_reason: None,
		},
	));
	let q = &state.queues["q"];
	assert!(!q.state.items["0"].keeps_slot);
	assert_eq!(q.state.running_count(), 0);
	events.push(accept(&mut state, dispatch(1)));
	assert_eq!(state.queues["q"].state.running_count(), 1);

	// While item "1" occupies the single slot, migrating held item "0" cannot double-admit.
	reapply_topology(&mut state, &mut events);
	let successor = task(0, 2);
	assert_eq!(
		refused(&mut state, &mut events, migrate(1, successor)),
		Refusal::StaleHolder
	);

	// After item "1" settles, item "0" readmits cleanly as the sole running item.
	events.push(accept(&mut state, settle(1, task(1, 1), done())));
	assert_eq!(state.queues["q"].state.running_count(), 0);
	admitted(&mut state, &mut events, migrate(1, successor));
	let q = &state.queues["q"];
	assert_eq!(q.state.running_count(), 1);
	assert_eq!(q.state.items["0"].child_task_id, Some(successor));
	assert!(!q.state.items["0"].judgment_hold);
	assert_eq!(q.state.circuit_breaker.consecutive_logical_failures, 0);
	replays(&events, &state);
}

#[test]
fn repeated_image_recovery_preserves_multiple_historical_origins_per_seat() {
	let first_b = (0xb10, 0xb11);
	let (mut state, mut events, orig_b) = start_reading(
		vec![independent_reading(1), independent_reading(2)],
		first_b,
		(0xd10, 0xd11),
	);
	// Attempt 1: seat "b" commits v1 pages 1 and 2, while seat "d" hits a MediaRoute hold.
	let mut exec = state.queues["q"].executions["0"].clone();
	for page in [1, 2] {
		exec.readings.push(book_reading(
			&orig_b,
			page,
			"v1",
			format!("b v1 page {page}"),
		));
	}
	hold_for_image_mismatch(&mut state, &mut events, 1, exec, None);
	// First image recovery: attempt 1 -> attempt 2 preserves (task(0, 1), orig_b).
	reapply_topology(&mut state, &mut events);
	admitted(&mut state, &mut events, migrate(1, task(0, 2)));
	assert!(
		state.queues["q"].executions["0"].preserved_readers["b"].contains_source(&orig_b),
		"first recovery must preserve attempt-1 reader origin"
	);

	// Attempt 2: page 1 is withdrawn and re-read on succ_b while orig_b's page 2 stays;
	// then seat "d" hits a second MediaRoute hold.
	let second_b = (0xb20, 0xb21);
	let succ_b = bind_second_attempt(&mut state, &mut events, second_b, (0xd20, 0xd21));
	let mut exec = state.queues["q"].executions["0"].clone();
	exec.readings
		.retain(|r| !(r.participant == "b" && r.image.page == 1));
	exec.readings
		.push(book_reading(&succ_b, 1, "v2", "b v2 page 1"));
	hold_for_image_mismatch(&mut state, &mut events, 2, exec, None);
	// Second image recovery: attempt 2 -> attempt 3 must retain BOTH orig_b and succ_b.
	reapply_topology(&mut state, &mut events);
	admitted(&mut state, &mut events, migrate(2, task(0, 3)));
	let exec = &state.queues["q"].executions["0"];
	let origins = &exec.preserved_readers["b"];
	assert_eq!(
		origins.len(),
		2,
		"both historical origins must stay: {origins:?}"
	);
	assert!(origins.contains_source(&orig_b));
	assert!(origins.contains_source(&succ_b));
	let orig_b_run = Uuid::from_u128(first_b.1);
	let succ_b_run = Uuid::from_u128(second_b.1);
	assert!(origins.contains_run(orig_b_run));
	assert!(origins.contains_run(succ_b_run));
	assert!(exec.reading_source("b", &orig_b));
	assert!(exec.reading_source("b", &succ_b));
	assert_eq!(exec.readings.len(), 2);

	// Legacy single-entry persisted tuples must still deserialize cleanly.
	let legacy_json = serde_json::to_string(&(task(0, 1), orig_b.clone())).unwrap();
	let decoded: PreservedOrigins = serde_json::from_str(&legacy_json).unwrap();
	assert_eq!(decoded, PreservedOrigins(vec![(task(0, 1), orig_b)]));
	replays(&events, &state);
}

#[test]
fn ordinary_historical_judgment_hold_releases_slot_and_replays_cleanly() {
	let (mut state, mut events) = reading_team();
	events.push(accept(
		&mut state,
		Change::LimitChanged {
			queue: "q".into(),
			limit: Some(1),
		},
	));
	events.push(accept(&mut state, enqueue(0, 2)));
	events.push(accept(&mut state, dispatch(0)));
	events.push(accept(
		&mut state,
		bind_seat("b", Uuid::from_u128(0xb90), Uuid::from_u128(0xb91)),
	));
	events.push(accept(
		&mut state,
		bind_seat("d", Uuid::from_u128(0xd90), Uuid::from_u128(0xd91)),
	));
	// Ordinary JudgmentHold (no page_image_mismatch -> held_image_reader is None)
	// must keep legacy base slot-release semantics even with Working seats so
	// historical journals created on base 678dddc5 replay cleanly under phase 1.
	events.push(accept(&mut state, judgment_hold(1, true)));
	let q = &state.queues["q"];
	assert!(q.executions["0"].held_image_reader.is_none());
	assert!(q.state.items["0"].judgment_hold);
	assert!(!q.state.items["0"].keeps_slot);
	assert_eq!(q.state.running_count(), 0);
	// Item 1 dispatches immediately into the released single slot, matching base 678dddc5.
	events.push(accept(&mut state, dispatch(1)));
	assert_eq!(state.queues["q"].state.running_count(), 1);
	let legacy_bytes = serde_json::to_vec(&events).unwrap();
	let decoded: Vec<Event> = serde_json::from_slice(&legacy_bytes).unwrap();
	let replayed = fold(&decoded).unwrap();
	assert_eq!(replayed.queues["q"].state.running_count(), 1);
	assert!(replayed.queues["q"].state.items["0"].judgment_hold);
	assert!(!replayed.queues["q"].state.items["0"].keeps_slot);
	replays(&events, &state);
}
