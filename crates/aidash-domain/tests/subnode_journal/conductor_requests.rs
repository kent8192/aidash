//! Conductor Request references in the Subnode Journal (ADR 0240 §1, §8).
use super::*;
use aidash_domain::RunPhase;
use aidash_domain::conductor_request::{
	ConductorRequestId, ConductorRequestKind, ItemScope, RequestStage,
};
use aidash_domain::topology::team::Notice;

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
fn phase_one_admits_the_old_shapes_only() {
	let (mut state, mut events) = setup(0);
	for change in [
		topology_request("a", Some("t1"), None),
		plan("a", Some("p1")),
	] {
		let (event, _, refusal) = send(&mut state, change, None, PHASE_ONE);
		assert_eq!(refusal, None);
		// The ID is dropped, so mixed-version readers see the old event.
		let json = serde_json::to_value(&event.change).unwrap();
		assert!(!json.to_string().contains("request_id"), "{json}");
		events.push(event);
	}
	assert!(state.conductor_requests.is_empty());
	assert!(!state.has_outstanding_conductor_requests());
	for change in [
		ask("a", "q1", "Which fixture?"),
		topology_request("a", Some("t2"), Some(item(1))),
		staged("t1", RequestStage::Closed),
	] {
		let (event, _, refusal) = send(&mut state, change, Some(None), PHASE_ONE);
		assert!(matches!(refusal, Some(Refusal::Invalid(_))), "{refusal:?}");
		events.push(event);
	}
	assert!(state.conductor_requests.is_empty());
	replays(&events, &state);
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
fn an_item_seat_waits_for_its_reply_after_its_run_ends() {
	let (mut state, mut events) = setup(1);
	events.push(accept(&mut state, dispatch(0)));
	let seat_task = Uuid::from_u128(0xd0);
	let seat_run = Uuid::from_u128(0xd1);
	events.push(accept(&mut state, bind_seat("d", seat_task, seat_run)));
	let (event, _, refusal) = send(
		&mut state,
		ask_in("d", "q1", item(1)),
		Some(Some(seat_task)),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	events.push(accept(
		&mut state,
		Change::RunEnded {
			run: seat_run,
			task: seat_task,
			phase: RunPhase::Completed,
		},
	));
	let seat = &state.current_attempt("q", "0").unwrap().participants["d"];
	assert!(seat.waiting_for_reply);
	assert!(!seat.ended);
	assert_eq!(stage(&state, "q1"), RequestStage::Open);
	let next = Uuid::from_u128(0xd2);
	events.push(accept(
		&mut state,
		Change::ItemRunBound {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			task: seat_task,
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
	assert!(!state.current_attempt("q", "0").unwrap().participants["d"].waiting_for_reply);
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			settle(0, task(0, 1), done()),
			Some(None)
		),
		Refusal::ConductorRequestsOpen,
		"the seat has not read its reply"
	);
	let (event, _, refusal) = send(
		&mut state,
		staged("q1", RequestStage::Observed { run: next }),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	// Completion is allowed once nothing is owed.
	let (event, _, refusal) = send(
		&mut state,
		settle(0, task(0, 1), done()),
		Some(None),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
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
	use topology::work_queue::execution::{
		ItemExecution, ItemParticipantStatus, OpenRequest, OpenRequestKind,
	};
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
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	let (event, _, refusal) = send(
		&mut state,
		ask_in("d", "q1", item(1)),
		Some(Some(seat_task)),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	events.push(event);
	// The running item keeps the revision it started on.
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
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
	use topology::work_queue::execution::ItemParticipantStatus;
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

#[test]
fn a_send_hold_inside_one_item_leaves_the_same_seat_of_another_item_free() {
	let (mut state, mut events) = setup(2);
	events.extend(take(&mut state));
	let seat = |number: u128| Uuid::from_u128(0xd0 + number * 0x10);
	let scope = |number: u128| ItemScope {
		queue: "q".into(),
		item: number.to_string(),
		attempt: 1,
	};
	for number in [0, 1] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantBound {
				queue: "q".into(),
				item: number.to_string(),
				attempt: 1,
				participant: "d".into(),
				task: seat(number),
				run: Some(Uuid::from_u128(seat(number).as_u128() + 1)),
				external_agent: None,
			},
		));
	}
	// The third identical question holds the seat of item 0 only.
	for key in ["q1", "q2", "q3"] {
		let (event, _, refusal) = send(
			&mut state,
			ask_in("d", key, scope(0)),
			Some(Some(seat(0))),
			ACTIVE,
		);
		assert_eq!(refusal, None);
		events.push(event);
	}
	assert_eq!(
		refused_as(
			&mut state,
			&mut events,
			ask_in("d", "q4", scope(0)),
			Some(Some(seat(0)))
		),
		Refusal::SendHeld
	);
	let (event, _, refusal) = send(
		&mut state,
		ask_in("d", "q5", scope(1)),
		Some(Some(seat(1))),
		ACTIVE,
	);
	assert_eq!(refusal, None);
	assert_eq!(event.send_hold, None);
	events.push(event);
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

#[test]
fn image_mismatch_releases_the_slot_and_only_a_successor_can_readmit_it() {
	use aidash_domain::media::MediaSourceRef;
	use topology::{EvidenceRequirement, EvidenceSource};
	let (mut state, mut events) = setup(0);
	let mut add = enqueue(0, 1);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	items[0]
		.evidence_requirements
		.push(EvidenceRequirement::PageImage {
			source: EvidenceSource::Bound(
				MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap(),
			),
			page: 1,
			participant: "d".into(),
		});
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let mut exec = state.queues["q"].executions["0"].clone();
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 1).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	let hold = |held| Change::JudgmentHold {
		cause: None,
		queue: "q".into(),
		item: "0".into(),
		task: task(0, 1),
		held,
		cause: None,
	};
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
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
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
	use aidash_domain::media::MediaSourceRef;
	use topology::{
		EvidenceRequirement, EvidenceSource, work_queue::execution::ItemParticipantStatus,
	};
	let mut topology = queue_topology(&["a", "b", "c", "d"], "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	let (mut state, mut events) = start_team(topology, &["a", "b", "c", "d"]);
	events.push(accept(
		&mut state,
		Change::LimitChanged {
			queue: "q".into(),
			limit: Some(1),
		},
	));
	let mut add = enqueue(0, 2);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	items[0]
		.evidence_requirements
		.push(EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Bound(
				MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap(),
			),
			page: 1,
			participants: vec!["b".into(), "d".into()],
		});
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
	let mut exec = state.queues["q"].executions["0"].clone();
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 1).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 1),
			held: true,
			cause: None,
		},
	);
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
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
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
	use aidash_domain::media::{MediaSourceRef, PageImageOrigin, PageImageSelection};
	use topology::{
		EvidenceRequirement, EvidenceSource,
		work_queue::execution::{
			FirstReading, ItemParticipantStatus, ItemSource, PreservedOrigins,
		},
	};
	let mut topology = queue_topology(&["a", "b", "c", "d"], "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	let (mut state, mut events) = start_team(topology, &["a", "b", "c", "d"]);
	let drive_ref = MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap();
	let mut add = enqueue(0, 1);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	for page in [1, 2] {
		items[0]
			.evidence_requirements
			.push(EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Bound(drive_ref.clone()),
				page,
				participants: vec!["b".into(), "d".into()],
			});
	}
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let orig_b_task = Uuid::from_u128(0xb10);
	let orig_b_run = Uuid::from_u128(0xb11);
	let orig_d_task = Uuid::from_u128(0xd10);
	let orig_d_run = Uuid::from_u128(0xd11);
	events.push(accept(&mut state, bind_seat("b", orig_b_task, orig_b_run)));
	events.push(accept(&mut state, bind_seat("d", orig_d_task, orig_d_run)));
	let orig_b = ItemSource {
		task: orig_b_task,
		run: orig_b_run,
		attempt: 1,
	};
	let page_image = |page: u32, version: &str| PageImageSelection {
		origin: PageImageOrigin::Drive {
			node: "able-oak-abcd1234".into(),
			path: "book.pdf".into(),
			entry_id: Uuid::nil(),
		},
		source_digest: version.into(),
		page_image: format!("png-{page}-{version}"),
		visual: None,
		page,
	};
	// Attempt 1: seat "b" commits v1 pages 1 and 2, while seat "d" hits a MediaRoute hold.
	let mut exec = state.queues["q"].executions["0"].clone();
	for page in [1, 2] {
		exec.readings.push(FirstReading {
			participant: "b".into(),
			origin: orig_b.clone(),
			image: page_image(page, "v1"),
			text: format!("b v1 page {page}"),
		});
	}
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 1).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 1,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 1),
			held: true,
			cause: None,
		},
	);
	// First image recovery: attempt 1 -> attempt 2 preserves (task(0, 1), orig_b).
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
	admitted(&mut state, &mut events, migrate(1, task(0, 2)));
	assert!(
		state.queues["q"].executions["0"].preserved_readers["b"].contains_source(&orig_b),
		"first recovery must preserve attempt-1 reader origin"
	);

	// Attempt 2: page 1 is withdrawn and re-read on succ_b while orig_b's page 2 stays;
	// then seat "d" hits a second MediaRoute hold.
	let succ_b_task = Uuid::from_u128(0xb20);
	let succ_b_run = Uuid::from_u128(0xb21);
	let succ_d_task = Uuid::from_u128(0xd20);
	let succ_d_run = Uuid::from_u128(0xd21);
	for (participant, seat_task, seat_run) in [
		("b", succ_b_task, succ_b_run),
		("d", succ_d_task, succ_d_run),
	] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantBound {
				queue: "q".into(),
				item: "0".into(),
				attempt: 2,
				participant: participant.into(),
				task: seat_task,
				run: Some(seat_run),
				external_agent: None,
			},
		));
	}
	let succ_b = state.queues["q"].executions["0"].participants["b"]
		.source()
		.unwrap();
	let mut exec = state.queues["q"].executions["0"].clone();
	exec.readings
		.retain(|r| !(r.participant == "b" && r.image.page == 1));
	exec.readings.push(FirstReading {
		participant: "b".into(),
		origin: succ_b.clone(),
		image: page_image(1, "v2"),
		text: "b v2 page 1".into(),
	});
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 2).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 2,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 2),
			held: true,
			cause: None,
		},
	);
	// Second image recovery: attempt 2 -> attempt 3 must retain BOTH orig_b and succ_b.
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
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
fn image_recovery_adding_new_page_requirement_preserves_prior_receipts() {
	use aidash_domain::media::{MediaSourceRef, PageImageOrigin, PageImageSelection};
	use topology::{
		EvidenceRequirement, EvidenceSource,
		work_queue::execution::{FirstReading, ItemParticipantStatus, ItemSource},
	};
	let mut topology = queue_topology(&["a", "b", "c", "d"], "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	let (mut state, mut events) = start_team(topology, &["a", "b", "c", "d"]);
	let drive_ref = MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap();
	let mut add = enqueue(0, 1);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	items[0]
		.evidence_requirements
		.push(EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Bound(drive_ref.clone()),
			page: 1,
			participants: vec!["b".into(), "d".into()],
		});
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let orig_b_task = Uuid::from_u128(0xb30);
	let orig_b_run = Uuid::from_u128(0xb31);
	let orig_d_task = Uuid::from_u128(0xd30);
	let orig_d_run = Uuid::from_u128(0xd31);
	events.push(accept(&mut state, bind_seat("b", orig_b_task, orig_b_run)));
	events.push(accept(&mut state, bind_seat("d", orig_d_task, orig_d_run)));
	let orig_b = ItemSource {
		task: orig_b_task,
		run: orig_b_run,
		attempt: 1,
	};
	let mut exec = state.queues["q"].executions["0"].clone();
	exec.readings.push(FirstReading {
		participant: "b".into(),
		origin: orig_b.clone(),
		image: PageImageSelection {
			origin: PageImageOrigin::Drive {
				node: "able-oak-abcd1234".into(),
				path: "book.pdf".into(),
				entry_id: Uuid::nil(),
			},
			source_digest: "v1".into(),
			page_image: "png-1-v1".into(),
			visual: None,
			page: 1,
		},
		text: "b v1 page 1".into(),
	});
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 1).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 1,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 1),
			held: true,
			cause: None,
		},
	);
	// Successor revision adds a second IndependentReading page for ["b", "d"].
	// "b" already satisfied attempt 1's requirements, so its page-1 receipt and
	// provenance must be preserved instead of wiped by prepare_image_recovery.
	let mut applied = state.topology.as_deref().unwrap().clone();
	applied.document.load_balancing[0]
		.evidence_requirements
		.push(EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Bound(drive_ref),
			page: 2,
			participants: vec!["b".into(), "d".into()],
		});
	events.push(replay_before_retirement(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
	admitted(&mut state, &mut events, migrate(1, task(0, 2)));
	let exec = &state.queues["q"].executions["0"];
	assert_eq!(exec.evidence_requirements().len(), 2);
	assert!(exec.preserved_readers["b"].contains_source(&orig_b));
	assert!(exec.reading_source("b", &orig_b));
	assert_eq!(exec.readings.len(), 1);
	assert_eq!(exec.readings[0].image.page, 1);
	replays(&events, &state);
}

#[test]
fn image_recovery_preserves_provenance_for_newly_added_successor_page_image_requirement() {
	use aidash_domain::media::MediaSourceRef;
	use topology::{
		EvidenceRequirement, EvidenceSource,
		work_queue::execution::{ItemParticipantStatus, ItemSource},
	};
	let mut topology = queue_topology(&["a", "b", "c", "d"], "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	let (mut state, mut events) = start_team(topology, &["a", "b", "c", "d"]);
	let drive_ref = MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap();
	// Attempt 1 requires a PageImage only from "d"; "b" has no prior image requirement.
	let mut add = enqueue(0, 1);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	items[0]
		.evidence_requirements
		.push(EvidenceRequirement::PageImage {
			source: EvidenceSource::Bound(drive_ref.clone()),
			page: 1,
			participant: "d".into(),
		});
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let orig_b_task = Uuid::from_u128(0xb50);
	let orig_b_run = Uuid::from_u128(0xb51);
	let orig_d_task = Uuid::from_u128(0xd50);
	let orig_d_run = Uuid::from_u128(0xd51);
	events.push(accept(&mut state, bind_seat("b", orig_b_task, orig_b_run)));
	events.push(accept(&mut state, bind_seat("d", orig_d_task, orig_d_run)));
	let orig_b = ItemSource {
		task: orig_b_task,
		run: orig_b_run,
		attempt: 1,
	};
	let mut exec = state.queues["q"].executions["0"].clone();
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 1).to_string()),
		Some("d cannot read page images".into()),
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 1,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 1),
			held: true,
			cause: None,
		},
	);
	// Repaired revision adds a PageImage requirement for finished seat "b".
	// Even though "b" had no prior image requirement, prepare_image_recovery must
	// preserve "b"'s original binding before release_seats_for_migration clears it.
	let mut applied = state.topology.as_deref().unwrap().clone();
	applied.document.load_balancing[0]
		.evidence_requirements
		.push(EvidenceRequirement::PageImage {
			source: EvidenceSource::Bound(drive_ref),
			page: 1,
			participant: "b".into(),
		});
	events.push(replay_before_retirement(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
	admitted(&mut state, &mut events, migrate(1, task(0, 2)));
	let exec = &state.queues["q"].executions["0"];
	assert_eq!(exec.evidence_requirements().len(), 2);
	assert!(
		exec.preserved_readers
			.get("b")
			.is_some_and(|origins| origins.contains_source(&orig_b)),
		"newly required PageImage seat 'b' must preserve its attempt-1 provenance: {:?}",
		exec.preserved_readers
	);
	replays(&events, &state);
}

#[test]
fn image_hold_recovery_rollout_fence_and_golden_event_replay() {
	use aidash_domain::media::{MediaSourceRef, PageImageOrigin, PageImageSelection};
	use topology::{
		EvidenceRequirement, EvidenceSource,
		work_queue::execution::{FirstReading, ItemParticipantStatus, ItemSource},
	};
	let mut topology = queue_topology(&["a", "b", "c", "d"], "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	let (mut state, mut events) = start_team(topology, &["a", "b", "c", "d"]);
	let drive_ref = MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap();
	let mut add = enqueue(0, 1);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	items[0]
		.evidence_requirements
		.push(EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Bound(drive_ref),
			page: 1,
			participants: vec!["b".into(), "d".into()],
		});
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let orig_b_task = Uuid::from_u128(0xb40);
	let orig_b_run = Uuid::from_u128(0xb41);
	let orig_d_task = Uuid::from_u128(0xd40);
	let orig_d_run = Uuid::from_u128(0xd41);
	events.push(accept(&mut state, bind_seat("b", orig_b_task, orig_b_run)));
	events.push(accept(&mut state, bind_seat("d", orig_d_task, orig_d_run)));
	let orig_b = ItemSource {
		task: orig_b_task,
		run: orig_b_run,
		attempt: 1,
	};
	let mut exec = state.queues["q"].executions["0"].clone();
	exec.readings.push(FirstReading {
		participant: "b".into(),
		origin: orig_b.clone(),
		image: PageImageSelection {
			origin: PageImageOrigin::Drive {
				node: "able-oak-abcd1234".into(),
				path: "book.pdf".into(),
				entry_id: Uuid::nil(),
			},
			source_digest: "v1".into(),
			page_image: "png-1-v1".into(),
			visual: None,
			page: 1,
		},
		text: "b v1 page 1".into(),
	});
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 1).to_string()),
		None,
	);
	let revision = state.revision;
	let phase_one_writer = AdmissionPolicy {
		conductor_requests: true,
		image_hold_recovery: false,
		journal_outer_edges: false,
	};

	// Phase-1 wire compatibility proof before ANY image-hold event is written:
	// 1. Persisted default RecoveryState omits `queue_hold_fenced` completely so
	//    base `678dddc5`'s `#[serde(deny_unknown_fields)]` RecoveryState can
	//    deserialize it, whereas setting `queue_hold_fenced = true` emits the key.
	let phase_one_recovery = serde_json::to_value(aidash_domain::RecoveryState::default()).unwrap();
	assert!(
		phase_one_recovery.get("queue_hold_fenced").is_none(),
		"phase-1 RecoveryState must omit queue_hold_fenced: {phase_one_recovery}"
	);
	let phase_two_recovery = serde_json::to_value(aidash_domain::RecoveryState {
		queue_hold_fenced: true,
		..Default::default()
	})
	.unwrap();
	assert_eq!(phase_two_recovery["queue_hold_fenced"], json!(true));
	// 2. Phase-1 Journal stream bytes contain zero `page_image_mismatch`,
	//    `held_image_reader`, or `preserved_readers`, and replay cleanly on `fold`.
	let pre_hold_bytes = serde_json::to_vec(&events).unwrap();
	let pre_hold_text = std::str::from_utf8(&pre_hold_bytes).unwrap();
	assert!(!pre_hold_text.contains("page_image_mismatch"));
	let decoded_pre_hold: Vec<Event> = serde_json::from_slice(&pre_hold_bytes).unwrap();
	let replayed_pre_hold = fold(&decoded_pre_hold).unwrap();
	assert!(
		replayed_pre_hold.queues["q"].executions["0"]
			.held_image_reader
			.is_none()
	);
	assert!(
		replayed_pre_hold.queues["q"].executions["0"]
			.preserved_readers
			.is_empty()
	);
	let pre_hold_exec_json =
		serde_json::to_value(&replayed_pre_hold.queues["q"].executions["0"]).unwrap();
	assert!(pre_hold_exec_json.get("held_image_reader").is_none());
	assert!(pre_hold_exec_json.get("preserved_readers").is_none());

	// Phase-1 writer (image_hold_recovery = false) must refuse emitting
	// `ItemsAdvanced(page_image_mismatch)` before any JudgmentHold or Migration.
	let mismatch_progress = Change::ItemsAdvanced(Box::new(ItemProgress {
		revision,
		queues: BTreeMap::from([(
			"q".into(),
			QueueProgress {
				executions: BTreeMap::from([(
					"0".into(),
					ItemExecutionProgress::from_execution(&exec),
				)]),
				..Default::default()
			},
		)]),
		work: None,
		draining: None,
	}));
	let (refused_progress, _, progress_refusal) = send(
		&mut state,
		mismatch_progress.clone(),
		Some(None),
		phase_one_writer,
	);
	assert!(
		matches!(progress_refusal, Some(Refusal::Invalid(_))),
		"phase-1 policy must refuse page_image_mismatch progress: {progress_refusal:?}"
	);
	events.push(refused_progress);

	// Phase-2 admits `ItemsAdvanced(page_image_mismatch)`.
	admitted(&mut state, &mut events, mismatch_progress);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 1,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}

	// Phase-1 writer must also refuse `JudgmentHold(true)` for a `page_image_mismatch` item.
	let hold_change = Change::JudgmentHold {
		cause: None,
		queue: "q".into(),
		item: "0".into(),
		task: task(0, 1),
		held: true,
		cause: None,
	};
	let (refused_hold, _, hold_refusal) = send(
		&mut state,
		hold_change.clone(),
		Some(None),
		phase_one_writer,
	);
	assert!(
		matches!(hold_refusal, Some(Refusal::Invalid(_))),
		"phase-1 policy must refuse image-mismatch JudgmentHold: {hold_refusal:?}"
	);
	events.push(refused_hold);

	// Phase-2 admits `JudgmentHold(true)` and successor TopologyApplied.
	admitted(&mut state, &mut events, hold_change);
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));

	// Golden event bytes after image hold and before recovery migration:
	let pre_recovery_bytes = serde_json::to_vec(&events).unwrap();
	let decoded_held: Vec<Event> = serde_json::from_slice(&pre_recovery_bytes).unwrap();
	let replayed_held = fold(&decoded_held).unwrap();
	assert!(replayed_held.queues["q"].state.items["0"].judgment_hold);
	assert_eq!(
		replayed_held.queues["q"].executions["0"]
			.held_image_reader
			.as_deref(),
		Some("d")
	);
	assert!(
		replayed_held.queues["q"].executions["0"]
			.preserved_readers
			.is_empty()
	);

	// Phase-1 writer must also refuse held-item `ItemMigrated`.
	let (refused_event, _, refusal) = send(
		&mut state,
		migrate(1, task(0, 2)),
		Some(None),
		phase_one_writer,
	);
	assert!(
		matches!(refusal, Some(Refusal::Invalid(_))),
		"phase-1 policy must refuse held-item migration: {refusal:?}"
	);
	events.push(refused_event);
	assert!(state.queues["q"].state.items["0"].judgment_hold);
	assert!(
		state.queues["q"].executions["0"]
			.preserved_readers
			.is_empty()
	);

	// Phase-2 admission policy (image_hold_recovery = true) admits the held-item
	// migration; capture golden event bytes and verify wire schema and replay.
	admitted(&mut state, &mut events, migrate(1, task(0, 2)));
	let migrated_wire = serde_json::to_value(events.last().unwrap()).unwrap();
	let migrated_obj = migrated_wire["change"]["item_migrated"]
		.as_object()
		.expect("ItemMigrated wire payload must keep pre-existing externally-tagged shape");
	assert_eq!(migrated_obj["queue"], "q");
	assert_eq!(migrated_obj["item"], "0");
	assert_eq!(migrated_obj["attempt"], 1);
	assert_eq!(
		migrated_obj.len(),
		5,
		"ItemMigrated wire payload must contain only pre-existing fields: {migrated_obj:?}"
	);
	let post_recovery_bytes = serde_json::to_vec(&events).unwrap();
	let decoded_new: Vec<Event> = serde_json::from_slice(&post_recovery_bytes).unwrap();
	let replayed_new = fold(&decoded_new).unwrap();
	assert_eq!(replayed_new.queues["q"].state.running_count(), 1);
	assert!(!replayed_new.queues["q"].state.items["0"].judgment_hold);
	assert!(
		replayed_new.queues["q"].executions["0"].preserved_readers["b"].contains_source(&orig_b)
	);

	// Rollback policy: after flipping the writer gate back to false, upgraded
	// readers continue replaying committed phase-2 streams while refusing any
	// new `page_image_mismatch` progress, image JudgmentHold, or held migration.
	let mut rolled_back = replayed_new;
	let mut exec = rolled_back.queues["q"].executions["0"].clone();
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 2).to_string()),
		None,
	);
	let rev = rolled_back.revision;
	let second_mismatch = Change::ItemsAdvanced(Box::new(ItemProgress {
		revision: rev,
		queues: BTreeMap::from([(
			"q".into(),
			QueueProgress {
				executions: BTreeMap::from([(
					"0".into(),
					ItemExecutionProgress::from_execution(&exec),
				)]),
				..Default::default()
			},
		)]),
		work: None,
		draining: None,
	}));
	let (_, _, rolled_back_mismatch) = send(
		&mut rolled_back,
		second_mismatch.clone(),
		Some(None),
		phase_one_writer,
	);
	assert!(matches!(rolled_back_mismatch, Some(Refusal::Invalid(_))));
	// Even if a second hold was admitted before rollback, phase-1 still refuses migrating it.
	let (_, _, r1) = send(&mut rolled_back, second_mismatch, Some(None), ACTIVE);
	assert_eq!(r1, None);
	let (_, _, r2) = send(
		&mut rolled_back,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 2),
			held: true,
			cause: None,
		},
		Some(None),
		ACTIVE,
	);
	assert_eq!(r2, None);
	let applied = rolled_back.topology.as_deref().unwrap().clone();
	accept(&mut rolled_back, Change::TopologyApplied(Box::new(applied)));
	let (_, _, rolled_back_refusal) = send(
		&mut rolled_back,
		migrate(2, task(0, 3)),
		Some(None),
		phase_one_writer,
	);
	assert!(matches!(rolled_back_refusal, Some(Refusal::Invalid(_))));
}

#[test]
fn partial_reading_withdrawal_prunes_revoked_origin_and_preserves_other_valid_pages() {
	use aidash_domain::media::{MediaSourceRef, PageImageOrigin, PageImageSelection};
	use topology::{
		EvidenceRequirement, EvidenceSource,
		work_queue::execution::{FirstReading, ItemParticipantStatus, ItemSource},
	};
	let mut topology = queue_topology(&["a", "b", "c", "d"], "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	let (mut state, mut events) = start_team(topology, &["a", "b", "c", "d"]);
	let drive_ref = MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap();
	let mut add = enqueue(0, 1);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	for page in [1, 2] {
		items[0]
			.evidence_requirements
			.push(EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Bound(drive_ref.clone()),
				page,
				participants: vec!["b".into(), "d".into()],
			});
	}
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let orig_b_task = Uuid::from_u128(0xb50);
	let orig_b_run = Uuid::from_u128(0xb51);
	let orig_d_task = Uuid::from_u128(0xd50);
	let orig_d_run = Uuid::from_u128(0xd51);
	events.push(accept(&mut state, bind_seat("b", orig_b_task, orig_b_run)));
	events.push(accept(&mut state, bind_seat("d", orig_d_task, orig_d_run)));
	let orig_b = ItemSource {
		task: orig_b_task,
		run: orig_b_run,
		attempt: 1,
	};
	let page_image = |page: u32, version: &str| PageImageSelection {
		origin: PageImageOrigin::Drive {
			node: "able-oak-abcd1234".into(),
			path: "book.pdf".into(),
			entry_id: Uuid::nil(),
		},
		source_digest: version.into(),
		page_image: format!("png-{page}-{version}"),
		visual: None,
		page,
	};
	// Attempt 1: b commits p1 + p2 on orig_b; d holds -> migrate to attempt 2.
	let mut exec = state.queues["q"].executions["0"].clone();
	for page in [1, 2] {
		exec.readings.push(FirstReading {
			participant: "b".into(),
			origin: orig_b.clone(),
			image: page_image(page, "v1"),
			text: format!("b v1 page {page}"),
		});
	}
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 1).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 1,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 1),
			held: true,
			cause: None,
		},
	);
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
	admitted(&mut state, &mut events, migrate(1, task(0, 2)));

	// Attempt 2: valid_b re-reads p2(v2), while orig_b's p1(v1) is later withdrawn
	// (simulating revocation of orig_b) before attempt-3 recovery migration.
	let valid_b_task = Uuid::from_u128(0xb60);
	let valid_b_run = Uuid::from_u128(0xb61);
	let succ_d_task = Uuid::from_u128(0xd60);
	let succ_d_run = Uuid::from_u128(0xd61);
	for (participant, seat_task, seat_run) in [
		("b", valid_b_task, valid_b_run),
		("d", succ_d_task, succ_d_run),
	] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantBound {
				queue: "q".into(),
				item: "0".into(),
				attempt: 2,
				participant: participant.into(),
				task: seat_task,
				run: Some(seat_run),
				external_agent: None,
			},
		));
	}
	let valid_b = state.queues["q"].executions["0"].participants["b"]
		.source()
		.unwrap();
	let mut exec = state.queues["q"].executions["0"].clone();
	// Withdraw revoked orig_b's p1 while keeping valid_b's p2.
	exec.readings.retain(|r| r.participant != "b");
	exec.readings.push(FirstReading {
		participant: "b".into(),
		origin: valid_b.clone(),
		image: page_image(2, "v2"),
		text: "b v2 page 2".into(),
	});
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 2).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 2,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 2),
			held: true,
			cause: None,
		},
	);
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
	admitted(&mut state, &mut events, migrate(2, task(0, 3)));

	// Revoked orig_b must be pruned from preserved_readers, while valid_b (p2) stays intact.
	let exec = &state.queues["q"].executions["0"];
	let origins = &exec.preserved_readers["b"];
	assert_eq!(
		origins.len(),
		1,
		"revoked origin must be pruned: {origins:?}"
	);
	assert!(!origins.contains_source(&orig_b));
	assert!(origins.contains_source(&valid_b));
	assert!(!exec.reading_source("b", &orig_b));
	assert!(exec.reading_source("b", &valid_b));
	assert_eq!(exec.readings.len(), 1);
	assert_eq!(exec.readings[0].image.page, 2);
	replays(&events, &state);
}

#[test]
fn mixed_standalone_page_image_and_independent_reading_survives_second_recovery() {
	use aidash_domain::media::{MediaSourceRef, PageImageOrigin, PageImageSelection};
	use topology::{
		EvidenceRequirement, EvidenceSource,
		work_queue::execution::{FirstReading, ItemParticipantStatus, ItemSource},
	};
	let mut topology = queue_topology(&["a", "b", "c", "d"], "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	let (mut state, mut events) = start_team(topology, &["a", "b", "c", "d"]);
	let standalone_ref = MediaSourceRef::drive("able-oak-abcd1234", "standalone.pdf").unwrap();
	let book_ref = MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap();
	let mut add = enqueue(0, 1);
	let Change::Enqueued { items, .. } = &mut add else {
		unreachable!()
	};
	items[0]
		.evidence_requirements
		.push(EvidenceRequirement::PageImage {
			source: EvidenceSource::Bound(standalone_ref),
			page: 1,
			participant: "b".into(),
		});
	for page in [1, 2] {
		items[0]
			.evidence_requirements
			.push(EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Bound(book_ref.clone()),
				page,
				participants: vec!["b".into(), "d".into()],
			});
	}
	events.push(replay_before_retirement(&mut state, add));
	events.push(accept(&mut state, dispatch(0)));
	let b0_task = Uuid::from_u128(0xb70);
	let b0_run = Uuid::from_u128(0xb71);
	let d0_task = Uuid::from_u128(0xd70);
	let d0_run = Uuid::from_u128(0xd71);
	events.push(accept(&mut state, bind_seat("b", b0_task, b0_run)));
	events.push(accept(&mut state, bind_seat("d", d0_task, d0_run)));
	let b0 = ItemSource {
		task: b0_task,
		run: b0_run,
		attempt: 1,
	};
	let page_image = |page: u32, version: &str| PageImageSelection {
		origin: PageImageOrigin::Drive {
			node: "able-oak-abcd1234".into(),
			path: "book.pdf".into(),
			entry_id: Uuid::nil(),
		},
		source_digest: version.into(),
		page_image: format!("png-{page}-{version}"),
		visual: None,
		page,
	};
	// Attempt 1: b0 accepts standalone.pdf p1 and commits book.pdf p1 + p2; d holds.
	let mut exec = state.queues["q"].executions["0"].clone();
	for page in [1, 2] {
		exec.readings.push(FirstReading {
			participant: "b".into(),
			origin: b0.clone(),
			image: page_image(page, "v1"),
			text: format!("b0 v1 page {page}"),
		});
	}
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 1).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 1,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 1),
			held: true,
			cause: None,
		},
	);
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
	admitted(&mut state, &mut events, migrate(1, task(0, 2)));

	// Attempt 2: b1 commits new independent p2 while independent p1 is missing
	// (withdrawn), and b0's separate standalone.pdf p1 view stays authorized.
	let b1_task = Uuid::from_u128(0xb80);
	let b1_run = Uuid::from_u128(0xb81);
	let d1_task = Uuid::from_u128(0xd80);
	let d1_run = Uuid::from_u128(0xd81);
	for (participant, seat_task, seat_run) in [("b", b1_task, b1_run), ("d", d1_task, d1_run)] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantBound {
				queue: "q".into(),
				item: "0".into(),
				attempt: 2,
				participant: participant.into(),
				task: seat_task,
				run: Some(seat_run),
				external_agent: None,
			},
		));
	}
	let b1 = state.queues["q"].executions["0"].participants["b"]
		.source()
		.unwrap();
	let mut exec = state.queues["q"].executions["0"].clone();
	exec.readings.retain(|r| r.participant != "b");
	exec.readings.push(FirstReading {
		participant: "b".into(),
		origin: b1.clone(),
		image: page_image(2, "v2"),
		text: "b1 v2 page 2".into(),
	});
	exec.push_event(
		"page_image_mismatch",
		Some("d".into()),
		None,
		None,
		None,
		Some(task(0, 2).to_string()),
		None,
	);
	let revision = state.revision;
	admitted(
		&mut state,
		&mut events,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([(
				"q".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"0".into(),
						ItemExecutionProgress::from_execution(&exec),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		})),
	);
	for (participant, wait_reason) in [("b", None), ("d", Some("page image mismatch".into()))] {
		events.push(accept(
			&mut state,
			Change::ItemParticipantUpdated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 2,
				participant: participant.into(),
				status: ItemParticipantStatus::Waiting,
				wait_reason,
			},
		));
	}
	admitted(
		&mut state,
		&mut events,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 2),
			held: true,
			cause: None,
		},
	);
	let applied = state.topology.as_deref().unwrap().clone();
	events.push(accept(
		&mut state,
		Change::TopologyApplied(Box::new(applied)),
	));
	admitted(&mut state, &mut events, migrate(2, task(0, 3)));

	// Both historical standalone origin b0 AND independent origin b1 must survive!
	let exec = &state.queues["q"].executions["0"];
	let origins = &exec.preserved_readers["b"];
	assert_eq!(
		origins.len(),
		2,
		"valid standalone image source b0 and independent source b1 must both survive: {origins:?}"
	);
	assert!(origins.contains_source(&b0));
	assert!(origins.contains_source(&b1));
	assert_eq!(exec.readings.len(), 1);
	assert_eq!(exec.readings[0].image.page, 2);
	replays(&events, &state);
}

#[test]
fn ordinary_historical_judgment_hold_releases_slot_and_replays_cleanly() {
	let mut topology = queue_topology(&["a", "b", "c", "d"], "d");
	topology["load_balancing"][0]["members"] = json!(["b", "d"]);
	topology["threads"] = json!([
		{"id":"a-c","participants":["a","c"],"writers":["a","c"],"ask":[["a","c"]],"pass":[],"why":"review"},
		{"id":"a-d","participants":["a","d"],"writers":["a","d"],"ask":[],"pass":[["a","d"]],"why":"entry"},
		{"id":"d-b","participants":["d","b"],"writers":["d","b"],"ask":[],"pass":[["d","b"]],"why":"review"},
		{"id":"b-c","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"exit"}
	]);
	let (mut state, mut events) = start_team(topology, &["a", "b", "c", "d"]);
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
	events.push(accept(
		&mut state,
		Change::JudgmentHold {
			cause: None,
			queue: "q".into(),
			item: "0".into(),
			task: task(0, 1),
			held: true,
			cause: None,
		},
	));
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
