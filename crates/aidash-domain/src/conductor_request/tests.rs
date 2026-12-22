use super::*;
use crate::topology::work_queue::execution::ItemSource;
use uuid::Uuid;

const CARD: Uuid = Uuid::from_u128(0xca7d);
const SUBNODE: Uuid = Uuid::from_u128(0x5b);
const OTHER_SUBNODE: Uuid = Uuid::from_u128(0x5c);
const CONDUCTOR: Uuid = Uuid::from_u128(0xc1);
const NEXT_CONDUCTOR: Uuid = Uuid::from_u128(0xc2);
const TASK_A: Uuid = Uuid::from_u128(0xa0);
const RUN_A: Uuid = Uuid::from_u128(0xa1);
const RUN_A2: Uuid = Uuid::from_u128(0xa2);
const TASK_A2: Uuid = Uuid::from_u128(0xa3);
const TASK_B: Uuid = Uuid::from_u128(0xb0);
const RUN_B: Uuid = Uuid::from_u128(0xb1);
const TASK_D: Uuid = Uuid::from_u128(0xd0);
const RUN_D: Uuid = Uuid::from_u128(0xd1);
const MESSAGE: Uuid = Uuid::from_u128(0x3e55);
const PROPOSAL: Uuid = Uuid::from_u128(0x9409);

fn id(key: &str) -> ConductorRequestId {
	ConductorRequestId::mint(CARD, key)
}

fn ledger() -> ConductorRequestLedger {
	ConductorRequestLedger::new(CARD, ConductorSeat::Accepting { run: CONDUCTOR })
}

fn member(participant: &str, task: Uuid, run: Uuid) -> RequestOrigin {
	RequestOrigin::TeamMember {
		subnode: SUBNODE,
		participant: participant.into(),
		task,
		run,
	}
}

fn scope(attempt: u32) -> ItemScope {
	ItemScope {
		queue: "inbox".into(),
		item: "item-1".into(),
		attempt,
	}
}

fn item_member(attempt: u32) -> RequestOrigin {
	RequestOrigin::WorkQueueParticipant {
		subnode: SUBNODE,
		queue: "inbox".into(),
		item_id: "item-1".into(),
		attempt,
		source: ItemSource {
			task: TASK_D,
			run: RUN_D,
			attempt: 1,
		},
		participant: "d".into(),
		task: TASK_D,
		run: RUN_D,
	}
}

fn person() -> RequestOrigin {
	RequestOrigin::Person { message: MESSAGE }
}

fn seat_of(origin: &RequestOrigin) -> RecipientSeat {
	origin.seat().expect("a Participant origin")
}

fn open_with(
	key: &str,
	kind: ConductorRequestKind,
	origin: RequestOrigin,
	proposal: Option<Uuid>,
) -> LedgerCommand {
	let journal = origin.subnode().map(|subnode| JournalLink {
		subnode,
		sequence: 7,
	});
	LedgerCommand::Open(OpenRequest {
		admission_key: key.into(),
		kind,
		origin,
		proposal,
		text: "Please add a reviewer".into(),
		journal,
	})
}

fn question(key: &str, origin: RequestOrigin) -> LedgerCommand {
	open_with(key, ConductorRequestKind::ConductorQuestion, origin, None)
}

fn topology(key: &str, origin: RequestOrigin) -> LedgerCommand {
	open_with(key, ConductorRequestKind::TopologyRequest, origin, None)
}

fn answer(key: &str) -> LedgerCommand {
	LedgerCommand::Reply {
		request: id(key),
		reply: Reply::Answer("Use the shared fixture".into()),
	}
}

fn decline(key: &str) -> LedgerCommand {
	LedgerCommand::Reply {
		request: id(key),
		reply: Reply::Decline("Out of scope".into()),
	}
}

/// A command must be refused with `refusal` and leave the ledger untouched.
fn refused(ledger: &mut ConductorRequestLedger, command: LedgerCommand, refusal: LedgerRefusal) {
	let before = ledger.clone();
	assert_eq!(ledger.apply(command), Err(refusal));
	assert_eq!(*ledger, before, "a refusal must not change the ledger");
}

fn invalid(ledger: &mut ConductorRequestLedger, command: LedgerCommand) {
	let before = ledger.clone();
	assert!(matches!(
		ledger.apply(command),
		Err(LedgerRefusal::Invalid(_))
	));
	assert_eq!(*ledger, before, "a refusal must not change the ledger");
}

fn delivered(key: &str, task: Uuid, run: Uuid) -> ConductorRequestEffect {
	ConductorRequestEffect::DeliverResolution {
		request: id(key),
		task,
		run,
		input: id(key).resolution_input(run),
	}
}

#[test]
fn request_ids_are_minted_per_card_and_admission() {
	assert_eq!(id("journal:7"), id("journal:7"));
	assert_ne!(id("journal:7"), id("journal:8"));
	assert_ne!(
		ConductorRequestId::mint(CARD, "journal:7"),
		ConductorRequestId::mint(Uuid::from_u128(0xdead), "journal:7")
	);
	let request = id("journal:7");
	assert_ne!(
		request.resolution_input(RUN_A),
		request.conductor_wake_input(RUN_A)
	);
	assert_ne!(
		request.resolution_input(RUN_A),
		request.resolution_input(RUN_A2)
	);
	assert_eq!(
		request.resolution_input(RUN_A),
		request.resolution_input(RUN_A)
	);
	// A Keyed Ask is a `req-…` string; a Conductor Request never looks like one.
	let shown = request.to_string();
	assert!(shown.starts_with("creq-"), "{shown}");
	assert_eq!(
		serde_json::to_value(request).unwrap(),
		serde_json::Value::String(request.as_uuid().to_string())
	);
	// A model may repeat either form back to a tool.
	assert_eq!(shown.parse::<ConductorRequestId>().unwrap(), request);
	assert_eq!(
		request
			.as_uuid()
			.to_string()
			.parse::<ConductorRequestId>()
			.unwrap(),
		request
	);
	assert!("req-1234".parse::<ConductorRequestId>().is_err());
}

#[test]
fn opening_wakes_an_accepting_conductor() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let effects = ledger.apply(question("q1", origin.clone())).unwrap();
	let request = id("q1");
	let input = request.conductor_wake_input(CONDUCTOR);
	assert_eq!(
		effects,
		vec![ConductorRequestEffect::WakeConductor {
			request,
			run: CONDUCTOR,
			input
		}]
	);
	let entry = ledger.request(request).unwrap();
	assert_eq!(entry.stage(), RequestStage::Open);
	assert_eq!(entry.origin(), &origin);
	assert_eq!(
		entry.recipient(),
		&RequestRecipient::Participant {
			seat: seat_of(&origin),
			task: TASK_A,
			holder: SeatHolder {
				run: RUN_A,
				generation: 0,
				vacant: false,
			},
		}
	);
	assert_eq!(
		entry.conductor_wake(),
		&ConductorWake::Delivered {
			run: CONDUCTOR,
			input
		}
	);
}

#[test]
fn opening_without_an_accepting_conductor_records_a_pending_wake() {
	for seat in [
		ConductorSeat::Absent,
		ConductorSeat::Busy { run: CONDUCTOR },
		ConductorSeat::HandingOver {
			previous: Some(CONDUCTOR),
		},
	] {
		let mut ledger = ConductorRequestLedger::new(CARD, seat);
		let effects = ledger
			.apply(question("q1", member("a", TASK_A, RUN_A)))
			.unwrap();
		assert_eq!(
			effects,
			vec![ConductorRequestEffect::RecordPendingConductorWake { request: id("q1") }]
		);
		assert_eq!(
			ledger.request(id("q1")).unwrap().conductor_wake(),
			&ConductorWake::Pending
		);
	}
}

#[test]
fn replaying_an_admission_changes_nothing_and_a_different_retry_conflicts() {
	let mut ledger = ledger();
	ledger
		.apply(question("q1", member("a", TASK_A, RUN_A)))
		.unwrap();
	let before = ledger.clone();
	assert_eq!(
		ledger.apply(question("q1", member("a", TASK_A, RUN_A))),
		Ok(vec![])
	);
	assert_eq!(ledger, before);
	refused(
		&mut ledger,
		topology("q1", member("a", TASK_A, RUN_A)),
		LedgerRefusal::Conflict(id("q1")),
	);
	// Replaying an admission after its request was resolved never reopens it.
	ledger.apply(answer("q1")).unwrap();
	let resolved = ledger.clone();
	assert_eq!(
		ledger.apply(question("q1", member("a", TASK_A, RUN_A))),
		Ok(vec![])
	);
	assert_eq!(ledger, resolved);
}

#[test]
fn admissions_are_validated() {
	let mut ledger = ledger();
	refused(
		&mut ledger,
		question(" ", member("a", TASK_A, RUN_A)),
		LedgerRefusal::EmptyAdmissionKey,
	);
	let mut blank = question("q1", member("a", TASK_A, RUN_A));
	if let LedgerCommand::Open(open) = &mut blank {
		open.text = "  ".into();
	}
	invalid(&mut ledger, blank);
	// Only Participants ask Conductor Questions.
	invalid(&mut ledger, question("q1", person()));
	// A person's request has no Journal event; a Participant's needs its own.
	let mut linked_person = topology("p1", person());
	if let LedgerCommand::Open(open) = &mut linked_person {
		open.journal = Some(JournalLink {
			subnode: SUBNODE,
			sequence: 1,
		});
	}
	invalid(&mut ledger, linked_person);
	let mut unlinked = question("q1", member("a", TASK_A, RUN_A));
	if let LedgerCommand::Open(open) = &mut unlinked {
		open.journal = None;
	}
	invalid(&mut ledger, unlinked);
	let mut foreign = question("q1", member("a", TASK_A, RUN_A));
	if let LedgerCommand::Open(open) = &mut foreign {
		open.journal = Some(JournalLink {
			subnode: OTHER_SUBNODE,
			sequence: 1,
		});
	}
	invalid(&mut ledger, foreign);
	invalid(
		&mut ledger,
		open_with(
			"q1",
			ConductorRequestKind::ConductorQuestion,
			member("a", TASK_A, RUN_A),
			Some(PROPOSAL),
		),
	);
	invalid(&mut ledger, question("q1", member(" ", TASK_A, RUN_A)));
	let mut mismatched = item_member(1);
	if let RequestOrigin::WorkQueueParticipant { source, .. } = &mut mismatched {
		source.run = RUN_A;
	}
	invalid(&mut ledger, question("q1", mismatched));
	// One request per Proposal.
	ledger
		.apply(open_with(
			"p1",
			ConductorRequestKind::TopologyRequest,
			person(),
			Some(PROPOSAL),
		))
		.unwrap();
	invalid(
		&mut ledger,
		open_with(
			"p2",
			ConductorRequestKind::TopologyRequest,
			member("a", TASK_A, RUN_A),
			Some(PROPOSAL),
		),
	);
}

#[test]
fn replies_follow_the_request_kind_and_deliver_an_active_wake() {
	let mut ledger = ledger();
	ledger
		.apply(question("q1", member("a", TASK_A, RUN_A)))
		.unwrap();
	ledger
		.apply(topology("t1", member("b", TASK_B, RUN_B)))
		.unwrap();
	invalid(&mut ledger, decline("q1"));
	invalid(&mut ledger, answer("t1"));
	invalid(
		&mut ledger,
		LedgerCommand::Reply {
			request: id("q1"),
			reply: Reply::Answer(" ".into()),
		},
	);
	refused(
		&mut ledger,
		answer("missing"),
		LedgerRefusal::UnknownRequest(id("missing")),
	);

	assert_eq!(
		ledger.apply(answer("q1")).unwrap(),
		vec![delivered("q1", TASK_A, RUN_A)]
	);
	assert_eq!(
		ledger.apply(decline("t1")).unwrap(),
		vec![delivered("t1", TASK_B, RUN_B)]
	);
	let q1 = ledger.request(id("q1")).unwrap();
	assert_eq!(
		q1.outcome(),
		Some(&RequestResolutionOutcome::Answered {
			message: "Use the shared fixture".into()
		})
	);
	assert_eq!(q1.stage(), RequestStage::Delivered { run: RUN_A });

	// An exact replay of a resolution is a no-op; a different one is refused.
	let before = ledger.clone();
	assert_eq!(ledger.apply(answer("q1")), Ok(vec![]));
	assert_eq!(ledger, before);
	refused(
		&mut ledger,
		LedgerCommand::Reply {
			request: id("q1"),
			reply: Reply::Answer("Something else".into()),
		},
		LedgerRefusal::AlreadyResolved(id("q1")),
	);
	refused(
		&mut ledger,
		LedgerCommand::Cancel {
			request: id("q1"),
			reason: "Task cancelled".into(),
		},
		LedgerRefusal::AlreadyResolved(id("q1")),
	);
}

#[test]
fn proposal_linked_requests_close_only_through_their_proposal() {
	let mut ledger = ledger();
	let plan = open_with(
		"plan",
		ConductorRequestKind::TopologyRequest,
		member("a", TASK_A, RUN_A),
		Some(PROPOSAL),
	);
	ledger.apply(plan).unwrap();
	ledger
		.apply(topology("t1", member("a", TASK_A, RUN_A)))
		.unwrap();
	refused(
		&mut ledger,
		decline("plan"),
		LedgerRefusal::ProposalLinked(id("plan")),
	);
	refused(
		&mut ledger,
		LedgerCommand::ResolveByChange {
			operation: "apply-1".into(),
			resolves: vec![id("t1"), id("plan")],
			change: "topology v2".into(),
		},
		LedgerRefusal::ProposalLinked(id("plan")),
	);
	refused(
		&mut ledger,
		LedgerCommand::Cancel {
			request: id("plan"),
			reason: "no".into(),
		},
		LedgerRefusal::ProposalLinked(id("plan")),
	);
	refused(
		&mut ledger,
		LedgerCommand::Proposal {
			proposal: Uuid::from_u128(0xbad),
			transition: ProposalTransition::Adopt {
				change: "plan v2".into(),
			},
		},
		LedgerRefusal::UnknownProposal(Uuid::from_u128(0xbad)),
	);
	invalid(
		&mut ledger,
		LedgerCommand::Proposal {
			proposal: PROPOSAL,
			transition: ProposalTransition::Reject { reason: " ".into() },
		},
	);
	let effects = ledger
		.apply(LedgerCommand::Proposal {
			proposal: PROPOSAL,
			transition: ProposalTransition::Reject {
				reason: "Too broad".into(),
			},
		})
		.unwrap();
	assert_eq!(effects, vec![delivered("plan", TASK_A, RUN_A)]);
	assert_eq!(
		ledger.request(id("plan")).unwrap().outcome(),
		Some(&RequestResolutionOutcome::Declined {
			reason: "Too broad".into()
		})
	);
	// The untouched request of the same Participant stays open.
	assert!(ledger.request(id("t1")).unwrap().is_open());

	// Adopt and withdraw map to their outcomes.
	for (transition, outcome) in [
		(
			ProposalTransition::Adopt {
				change: "plan v2".into(),
			},
			RequestResolutionOutcome::ResolvedByChange {
				change: "plan v2".into(),
			},
		),
		(
			ProposalTransition::Withdraw {
				reason: "superseded".into(),
			},
			RequestResolutionOutcome::Cancelled {
				reason: "superseded".into(),
			},
		),
	] {
		let mut ledger = self::ledger();
		ledger
			.apply(open_with(
				"plan",
				ConductorRequestKind::TopologyRequest,
				person(),
				Some(PROPOSAL),
			))
			.unwrap();
		let effects = ledger
			.apply(LedgerCommand::Proposal {
				proposal: PROPOSAL,
				transition,
			})
			.unwrap();
		assert_eq!(
			effects,
			vec![ConductorRequestEffect::CloseTerminally {
				request: id("plan"),
				closure: TerminalClosure::PersonOrigin { message: MESSAGE },
				notify: None,
			}]
		);
		assert_eq!(
			ledger.request(id("plan")).unwrap().outcome(),
			Some(&outcome)
		);
	}
}

#[test]
fn resolves_batches_are_validated_whole_and_applied_atomically() {
	let mut ledger = ledger();
	ledger
		.apply(topology("t1", member("a", TASK_A, RUN_A)))
		.unwrap();
	ledger
		.apply(question("q2", member("b", TASK_B, RUN_B)))
		.unwrap();
	ledger
		.apply(topology("t3", member("a", TASK_A, RUN_A)))
		.unwrap();
	ledger.apply(decline("t3")).unwrap();
	ledger
		.apply(open_with(
			"plan",
			ConductorRequestKind::TopologyRequest,
			person(),
			Some(PROPOSAL),
		))
		.unwrap();
	let batch_of = |operation: &str, ids: &[&str], change: &str| LedgerCommand::ResolveByChange {
		operation: operation.into(),
		resolves: ids.iter().map(|key| id(key)).collect(),
		change: change.into(),
	};
	let batch = |ids: &[&str], change: &str| batch_of("apply-1", ids, change);
	refused(&mut ledger, batch(&[], "v2"), LedgerRefusal::EmptyResolves);
	refused(
		&mut ledger,
		batch(&["t1", "t1"], "v2"),
		LedgerRefusal::Duplicate(id("t1")),
	);
	refused(
		&mut ledger,
		batch(&["t1", "nope"], "v2"),
		LedgerRefusal::UnknownRequest(id("nope")),
	);
	refused(
		&mut ledger,
		batch(&["t1", "plan"], "v2"),
		LedgerRefusal::ProposalLinked(id("plan")),
	);
	refused(
		&mut ledger,
		batch(&["t1", "t3"], "v2"),
		LedgerRefusal::AlreadyResolved(id("t3")),
	);
	invalid(&mut ledger, batch(&["t1", "q2"], " "));

	// A change may resolve a Conductor Question and requests of other Tasks.
	let effects = ledger.apply(batch(&["t1", "q2"], "v2")).unwrap();
	assert_eq!(
		effects,
		vec![
			delivered("t1", TASK_A, RUN_A),
			delivered("q2", TASK_B, RUN_B)
		]
	);
	for key in ["t1", "q2"] {
		assert_eq!(
			ledger.request(id(key)).unwrap().outcome(),
			Some(&RequestResolutionOutcome::ResolvedByChange {
				change: "v2".into()
			})
		);
	}
	// The retry after a lost commit response changes nothing.
	let before = ledger.clone();
	assert_eq!(ledger.apply(batch(&["q2", "t1"], "v2")), Ok(vec![]));
	assert_eq!(ledger, before);
	// The same operation with a part of its batch is not a retry of it.
	refused(
		&mut ledger,
		batch(&["t1"], "v2"),
		LedgerRefusal::OperationConflict("apply-1".into()),
	);
	// Another operation decides nothing again, whatever text it repeats.
	for ids in [&["t1"][..], &["t1", "q2"]] {
		refused(
			&mut ledger,
			batch_of("apply-2", ids, "v2"),
			LedgerRefusal::AlreadyResolved(id("t1")),
		);
	}
}

#[test]
fn two_changes_with_the_same_text_keep_their_own_batches() {
	let mut ledger = ledger();
	let apply = |operation: &str, keys: &[&str]| LedgerCommand::ResolveByChange {
		operation: operation.into(),
		resolves: keys.iter().map(|key| id(key)).collect(),
		change: "topology_apply: Topology revision 3".into(),
	};
	ledger
		.apply(question("a", member("a", TASK_A, RUN_A)))
		.unwrap();
	ledger
		.apply(question("b", member("b", TASK_B, RUN_B)))
		.unwrap();
	ledger.apply(apply("first", &["a"])).unwrap();
	ledger.apply(apply("second", &["b"])).unwrap();
	// Each one's exact retry is recognised beside the other.
	let before = ledger.clone();
	assert_eq!(ledger.apply(apply("first", &["a"])), Ok(vec![]));
	assert_eq!(ledger.apply(apply("second", &["b"])), Ok(vec![]));
	assert_eq!(ledger, before);
	// A joint batch that never ran is not mistaken for a retry.
	refused(
		&mut ledger,
		apply("third", &["a", "b"]),
		LedgerRefusal::AlreadyResolved(id("a")),
	);
}

#[test]
fn a_reply_for_a_run_that_ended_stays_pending_until_a_successor_run() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let seat = seat_of(&origin);
	ledger.apply(question("q1", origin.clone())).unwrap();
	assert_eq!(
		ledger
			.apply(LedgerCommand::RecipientRunEnded {
				seat: seat.clone(),
				task: TASK_A,
				run: RUN_A,
				generation: 0,
			})
			.unwrap(),
		vec![]
	);
	assert_eq!(
		ledger.apply(answer("q1")).unwrap(),
		vec![ConductorRequestEffect::RecordPendingDelivery { request: id("q1") }]
	);
	let entry = ledger.request(id("q1")).unwrap();
	assert_eq!(entry.stage(), RequestStage::PendingDelivery);
	assert_eq!(entry.owed_reply(), Some(OwedReply::NextRun));
	// The last holder parks on the delivery: it may take inputs again.
	let last = ReaderRun {
		seat: &seat,
		task: TASK_A,
		run: RUN_A,
	};
	assert_eq!(
		entry.resume_eligibility(&last, |_| true),
		ResumeEligibility::AwaitDelivery
	);
	assert_eq!(
		entry.participant_wait_commit(&last),
		WaitCommit::ParkOnPendingDelivery
	);
	assert_eq!(
		entry.participant_wait_resolver(&last),
		Some(crate::run_state::WaitResolver::PendingConductorDelivery {
			request_id: id("q1")
		})
	);
	// Another Run holds the seat only once its succession is recorded.
	let next = ReaderRun {
		run: RUN_A2,
		..last
	};
	assert_eq!(
		entry.participant_wait_commit(&next),
		WaitCommit::NotRecipient
	);
	// The sweep finds no live Run and keeps the delivery owed.
	assert_eq!(
		ledger
			.apply(LedgerCommand::DeliverPending { request: id("q1") })
			.unwrap(),
		vec![]
	);
	assert_eq!(
		ledger.request(id("q1")).unwrap().stage(),
		RequestStage::PendingDelivery
	);
	// Only a successor of the authorized Task takes the seat.
	assert_eq!(
		ledger
			.apply(LedgerCommand::RecipientSucceeded {
				seat: seat.clone(),
				previous_task: TASK_B,
				previous_generation: 1,
				task: TASK_A2,
				run: RUN_A2,
			})
			.unwrap(),
		vec![]
	);
	assert_eq!(
		ledger
			.apply(LedgerCommand::RecipientSucceeded {
				seat: seat.clone(),
				previous_task: TASK_A,
				previous_generation: 1,
				task: TASK_A,
				run: RUN_A2,
			})
			.unwrap(),
		vec![delivered("q1", TASK_A, RUN_A2)]
	);
	let entry = ledger.request(id("q1")).unwrap();
	assert_eq!(entry.stage(), RequestStage::Delivered { run: RUN_A2 });
	assert_eq!(entry.origin(), &origin, "provenance never changes");
	// Replaying the succession does not deliver a second input.
	assert_eq!(
		ledger
			.apply(LedgerCommand::RecipientSucceeded {
				seat,
				previous_task: TASK_A,
				previous_generation: 1,
				task: TASK_A,
				run: RUN_A2,
			})
			.unwrap(),
		vec![]
	);
}

#[test]
fn a_delayed_succession_never_hands_the_seat_back_to_a_replaced_run() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let seat = seat_of(&origin);
	ledger.apply(question("q1", origin)).unwrap();
	let succeed = |previous_generation, run| LedgerCommand::RecipientSucceeded {
		seat: seat.clone(),
		previous_task: TASK_A,
		previous_generation,
		task: TASK_A,
		run,
	};
	ledger.apply(succeed(0, RUN_A2)).unwrap();
	let old = ReaderRun {
		seat: &seat,
		task: TASK_A,
		run: RUN_A,
	};
	let new = ReaderRun { run: RUN_A2, ..old };
	// Undecided: only the current Run may wait; a replayed receipt of the
	// replaced Run would wait for a reply nobody sends it.
	let entry = ledger.request(id("q1")).unwrap();
	assert_eq!(entry.participant_wait_commit(&new), WaitCommit::Wait);
	assert_eq!(
		entry.participant_wait_commit(&old),
		WaitCommit::NotRecipient
	);
	assert_eq!(entry.participant_wait_resolver(&old), None);
	assert_eq!(
		ledger.apply(answer("q1")).unwrap(),
		vec![delivered("q1", TASK_A, RUN_A2)]
	);
	// An earlier succession to the old Run arrives late.
	refused(
		&mut ledger,
		succeed(0, RUN_A),
		LedgerRefusal::StaleSuccession {
			participant: "a".into(),
		},
	);
	// The recorded one stays a no-op however often it is replayed.
	assert_eq!(ledger.apply(succeed(0, RUN_A2)), Ok(vec![]));
	let entry = ledger.request(id("q1")).unwrap();
	assert_eq!(entry.owed_reply(), Some(OwedReply::LiveRun));
	assert_eq!(
		entry.participant_wait_commit(&old),
		WaitCommit::NotRecipient
	);
	assert_eq!(
		entry.resume_eligibility(&old, |_| true),
		ResumeEligibility::NotRecipient
	);
	assert_eq!(
		entry.participant_wait_commit(&new),
		WaitCommit::AlreadyDelivered
	);
}

#[test]
fn a_seat_that_was_vacant_twice_accepts_no_command_of_its_first_vacancy() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let seat = seat_of(&origin);
	ledger.apply(question("q1", origin)).unwrap();
	ledger.apply(answer("q1")).unwrap();
	let ended = |run, generation| LedgerCommand::RecipientRunEnded {
		seat: seat.clone(),
		task: TASK_A,
		run,
		generation,
	};
	let owed = vec![ConductorRequestEffect::RecordPendingDelivery { request: id("q1") }];
	assert_eq!(ledger.apply(ended(RUN_A, 0)), Ok(owed.clone()));
	let bound = LedgerCommand::RecipientSucceeded {
		seat: seat.clone(),
		previous_task: TASK_A,
		previous_generation: 1,
		task: TASK_A,
		run: RUN_A2,
	};
	assert_eq!(
		ledger.apply(bound.clone()),
		Ok(vec![delivered("q1", TASK_A, RUN_A2)])
	);
	// The second Run also ends before it reads the reply.
	assert_eq!(ledger.apply(ended(RUN_A2, 2)), Ok(owed));

	// Both vacancies look alike, but the late command names the first one: it
	// would make the ended Run the recipient again.
	refused(
		&mut ledger,
		bound,
		LedgerRefusal::StaleSuccession {
			participant: "a".into(),
		},
	);
	refused(
		&mut ledger,
		LedgerCommand::ReplyObserved {
			request: id("q1"),
			run: RUN_A2,
			input: id("q1").resolution_input(RUN_A2),
		},
		LedgerRefusal::NotDelivered(id("q1")),
	);
	// A late end changes nothing either.
	let before = ledger.clone();
	assert_eq!(ledger.apply(ended(RUN_A2, 0)), Ok(vec![]));
	assert_eq!(ledger, before);

	// The first Run stays replaced although its successor is gone.
	let entry = ledger.request(id("q1")).unwrap();
	let replaced = ReaderRun {
		seat: &seat,
		task: TASK_A,
		run: RUN_A,
	};
	assert_eq!(
		entry.participant_wait_commit(&replaced),
		WaitCommit::NotRecipient
	);
	assert_eq!(entry.participant_wait_resolver(&replaced), None);
	assert_eq!(
		entry.resume_eligibility(&replaced, |_| true),
		ResumeEligibility::NotRecipient
	);

	// The third Run succeeds the current vacancy and gets the reply once.
	let third = Uuid::from_u128(0xa4);
	assert_eq!(
		ledger.apply(LedgerCommand::RecipientSucceeded {
			seat,
			previous_task: TASK_A,
			previous_generation: 3,
			task: TASK_A,
			run: third,
		}),
		Ok(vec![delivered("q1", TASK_A, third)])
	);
}

#[test]
fn every_request_of_one_seat_shares_its_generation() {
	let mut ledger = ledger();
	let first = member("a", TASK_A, RUN_A);
	let seat = seat_of(&first);
	ledger.apply(question("q1", first)).unwrap();
	ledger
		.apply(LedgerCommand::RecipientSucceeded {
			seat: seat.clone(),
			previous_task: TASK_A,
			previous_generation: 0,
			task: TASK_A,
			run: RUN_A2,
		})
		.unwrap();
	ledger
		.apply(question("q2", member("a", TASK_A, RUN_A2)))
		.unwrap();
	let generation = |ledger: &ConductorRequestLedger, key: &str| {
		ledger
			.request(id(key))
			.unwrap()
			.recipient()
			.holder()
			.unwrap()
			.generation
	};
	assert_eq!(generation(&ledger, "q1"), 1);
	assert_eq!(generation(&ledger, "q2"), 1);
	// One command therefore vacates the seat for both.
	ledger
		.apply(LedgerCommand::RecipientRunEnded {
			seat,
			task: TASK_A,
			run: RUN_A2,
			generation: 1,
		})
		.unwrap();
	assert_eq!(generation(&ledger, "q1"), 2);
	assert_eq!(generation(&ledger, "q2"), 2);
}

#[test]
fn a_successor_never_waits_for_a_reply_its_predecessor_read() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let seat = seat_of(&origin);
	ledger.apply(question("q1", origin)).unwrap();
	ledger.apply(answer("q1")).unwrap();
	ledger
		.apply(LedgerCommand::ReplyObserved {
			request: id("q1"),
			run: RUN_A,
			input: id("q1").resolution_input(RUN_A),
		})
		.unwrap();
	assert_eq!(
		ledger.apply(LedgerCommand::RecipientSucceeded {
			seat: seat.clone(),
			previous_task: TASK_A,
			previous_generation: 0,
			task: TASK_A,
			run: RUN_A2,
		}),
		Ok(vec![]),
		"a read reply is not sent again"
	);
	assert_eq!(
		ledger
			.request(id("q1"))
			.unwrap()
			.participant_wait_commit(&ReaderRun {
				seat: &seat,
				task: TASK_A,
				run: RUN_A2,
			}),
		WaitCommit::AlreadyDelivered
	);
}

#[test]
fn a_ledger_change_names_every_input_it_claims() {
	let mut ledger = ledger();
	let empty = ledger.clone();
	ledger
		.apply(question("q1", member("a", TASK_A, RUN_A)))
		.unwrap();
	let opened = ledger.clone();
	assert_eq!(
		opened.claimed_inputs_since(Some(&empty)),
		[ClaimedInput::ConductorWake {
			run: CONDUCTOR,
			input: id("q1").conductor_wake_input(CONDUCTOR),
		}]
		.into()
	);
	ledger.apply(answer("q1")).unwrap();
	let input = id("q1").resolution_input(RUN_A);
	assert_eq!(
		ledger.claimed_inputs_since(Some(&opened)),
		[ClaimedInput::Reply { run: RUN_A, input }].into()
	);
	let answered = ledger.clone();
	ledger
		.apply(LedgerCommand::ReplyObserved {
			request: id("q1"),
			run: RUN_A,
			input,
		})
		.unwrap();
	assert!(ledger.claimed_inputs_since(Some(&answered)).is_empty());
}

#[test]
fn an_unread_reply_is_owed_again_when_its_run_ends() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let seat = seat_of(&origin);
	ledger.apply(question("q1", origin)).unwrap();
	ledger.apply(answer("q1")).unwrap();
	assert_eq!(
		ledger
			.apply(LedgerCommand::RecipientRunEnded {
				seat: seat.clone(),
				task: TASK_A,
				run: RUN_A,
				generation: 0,
			})
			.unwrap(),
		vec![ConductorRequestEffect::RecordPendingDelivery { request: id("q1") }]
	);
	assert_eq!(
		ledger.request(id("q1")).unwrap().stage(),
		RequestStage::PendingDelivery
	);
	// A replacement Task of the same seat receives it.
	assert_eq!(
		ledger
			.apply(LedgerCommand::RecipientSucceeded {
				seat: seat.clone(),
				previous_task: TASK_A,
				previous_generation: 1,
				task: TASK_A2,
				run: RUN_A2,
			})
			.unwrap(),
		vec![delivered("q1", TASK_A2, RUN_A2)]
	);
	let input = id("q1").resolution_input(RUN_A2);
	refused(
		&mut ledger,
		LedgerCommand::ReplyObserved {
			request: id("q1"),
			run: RUN_A,
			input: id("q1").resolution_input(RUN_A),
		},
		LedgerRefusal::NotDelivered(id("q1")),
	);
	assert_eq!(
		ledger.apply(LedgerCommand::ReplyObserved {
			request: id("q1"),
			run: RUN_A2,
			input,
		}),
		Ok(vec![])
	);
	// A read reply is not owed again when the Run later ends.
	let before = ledger.clone();
	assert_eq!(
		ledger
			.apply(LedgerCommand::RecipientRunEnded {
				seat,
				task: TASK_A2,
				run: RUN_A2,
				generation: 2,
			})
			.unwrap(),
		vec![]
	);
	assert_eq!(
		ledger.request(id("q1")).unwrap().lifecycle(),
		before.request(id("q1")).unwrap().lifecycle()
	);
}

#[test]
fn resuming_needs_delivery_to_the_authorized_run_and_its_observation() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let seat = seat_of(&origin);
	ledger.apply(question("q1", origin)).unwrap();
	let reader = ReaderRun {
		seat: &seat,
		task: TASK_A,
		run: RUN_A,
	};
	let entry = ledger.request(id("q1")).unwrap();
	assert_eq!(
		entry.resume_eligibility(&reader, |_| true),
		ResumeEligibility::AwaitDecision
	);
	ledger.apply(answer("q1")).unwrap();
	let input = id("q1").resolution_input(RUN_A);
	let entry = ledger.request(id("q1")).unwrap();
	// Woken by another Ask, a person, an unrelated notice or the ceiling: the
	// reply input itself is not among the inputs read yet.
	let unrelated = Uuid::from_u128(0x0dd);
	assert_eq!(
		entry.resume_eligibility(&reader, |read| read == unrelated),
		ResumeEligibility::AwaitObservation
	);
	assert!(!entry.can_origin_resume(&reader, |read| read == unrelated));
	assert_eq!(
		entry.resume_eligibility(&reader, |read| read == input),
		ResumeEligibility::Resume
	);
	// Another Run of the same Task, or another Participant, never resumes on it.
	let stale = ReaderRun {
		seat: &seat,
		task: TASK_A,
		run: RUN_A2,
	};
	assert_eq!(
		entry.resume_eligibility(&stale, |_| true),
		ResumeEligibility::NotRecipient
	);
	let other_seat = RecipientSeat {
		participant: "b".into(),
		..seat.clone()
	};
	let foreign = ReaderRun {
		seat: &other_seat,
		task: TASK_A,
		run: RUN_A,
	};
	assert_eq!(
		entry.resume_eligibility(&foreign, |_| true),
		ResumeEligibility::NotRecipient
	);
	ledger
		.apply(LedgerCommand::ReplyObserved {
			request: id("q1"),
			run: RUN_A,
			input,
		})
		.unwrap();
	assert!(
		ledger
			.request(id("q1"))
			.unwrap()
			.can_origin_resume(&reader, |_| false)
	);
}

#[test]
fn a_participant_never_waits_on_a_reply_that_already_reached_it() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let seat = seat_of(&origin);
	ledger.apply(question("q1", origin)).unwrap();
	let reader = ReaderRun {
		seat: &seat,
		task: TASK_A,
		run: RUN_A,
	};
	assert_eq!(
		ledger
			.request(id("q1"))
			.unwrap()
			.participant_wait_commit(&reader),
		WaitCommit::Wait
	);
	let resolver = ledger
		.request(id("q1"))
		.unwrap()
		.participant_wait_resolver(&reader)
		.expect("an open request owns the Participant's wait");
	assert_eq!(
		resolver,
		crate::run_state::WaitResolver::AwaitingConductorDecision {
			request_id: id("q1")
		}
	);
	assert!(resolver.requires_decision());
	assert_eq!(
		resolver.summary(),
		crate::run_state::WaitResolverSummary::AwaitingConductorDecision
	);
	// Reverse race: the reply was delivered before the Run committed its wait.
	ledger.apply(answer("q1")).unwrap();
	assert_eq!(
		ledger
			.request(id("q1"))
			.unwrap()
			.participant_wait_commit(&reader),
		WaitCommit::AlreadyDelivered
	);
	assert_eq!(
		ledger
			.request(id("q1"))
			.unwrap()
			.participant_wait_resolver(&reader),
		None
	);
	let other_seat = RecipientSeat {
		participant: "b".into(),
		..seat.clone()
	};
	assert_eq!(
		ledger
			.request(id("q1"))
			.unwrap()
			.participant_wait_commit(&ReaderRun {
				seat: &other_seat,
				task: TASK_B,
				run: RUN_B,
			}),
		WaitCommit::NotRecipient
	);
	ledger
		.apply(question("q2", member("a", TASK_A, RUN_A)))
		.unwrap();
	ledger
		.apply(LedgerCommand::Cancel {
			request: id("q2"),
			reason: "Task cancelled".into(),
		})
		.unwrap();
	assert_eq!(
		ledger
			.request(id("q2"))
			.unwrap()
			.participant_wait_commit(&reader),
		WaitCommit::Closed(TerminalClosure::Cancelled)
	);
	assert_eq!(
		ledger
			.request(id("q2"))
			.unwrap()
			.participant_wait_resolver(&reader),
		None
	);
}

#[test]
fn a_reply_is_visible_only_to_the_authorized_run() {
	let mut ledger = ledger();
	let origin = item_member(1);
	let seat = seat_of(&origin);
	ledger.apply(question("q1", origin)).unwrap();
	let reader = ReaderRun {
		seat: &seat,
		task: TASK_D,
		run: RUN_D,
	};
	assert!(!ledger.request(id("q1")).unwrap().reply_visible_to(&reader));
	ledger.apply(answer("q1")).unwrap();
	let entry = ledger.request(id("q1")).unwrap();
	assert!(entry.reply_visible_to(&reader));
	let replaced = ReaderRun {
		seat: &seat,
		task: TASK_D,
		run: RUN_A2,
	};
	assert!(!entry.reply_visible_to(&replaced));
	let other_attempt = RecipientSeat {
		item: Some(scope(2)),
		..seat.clone()
	};
	let other_item = RecipientSeat {
		item: Some(ItemScope {
			item: "item-2".into(),
			..scope(1)
		}),
		..seat.clone()
	};
	let team_seat = RecipientSeat {
		item: None,
		..seat.clone()
	};
	let other_subnode = RecipientSeat {
		subnode: OTHER_SUBNODE,
		..seat.clone()
	};
	for foreign in [&other_attempt, &other_item, &team_seat, &other_subnode] {
		assert!(!entry.reply_visible_to(&ReaderRun {
			seat: foreign,
			task: TASK_D,
			run: RUN_D,
		}));
	}
}

#[test]
fn every_open_request_keeps_a_wake_across_conductor_handover() {
	let mut ledger = ledger();
	ledger
		.apply(question("q1", member("a", TASK_A, RUN_A)))
		.unwrap();
	ledger
		.apply(question("q2", member("b", TASK_B, RUN_B)))
		.unwrap();
	ledger.apply(answer("q2")).unwrap();
	let seat = |seat| LedgerCommand::ConductorSeatChanged(seat);
	// Busy: the wake already in the inbox still reaches the same Run.
	assert_eq!(
		ledger
			.apply(seat(ConductorSeat::Busy { run: CONDUCTOR }))
			.unwrap(),
		vec![]
	);
	assert_eq!(
		ledger
			.apply(seat(ConductorSeat::Accepting { run: CONDUCTOR }))
			.unwrap(),
		vec![]
	);
	// Handover: the inbox is gone, so the wake becomes durable.
	assert_eq!(
		ledger
			.apply(seat(ConductorSeat::HandingOver {
				previous: Some(CONDUCTOR)
			}))
			.unwrap(),
		vec![ConductorRequestEffect::RecordPendingConductorWake { request: id("q1") }]
	);
	assert_eq!(
		ledger.request(id("q1")).unwrap().conductor_wake(),
		&ConductorWake::Pending
	);
	// The next Conductor is woken for every undecided request only.
	let input = id("q1").conductor_wake_input(NEXT_CONDUCTOR);
	assert_eq!(
		ledger
			.apply(seat(ConductorSeat::Accepting {
				run: NEXT_CONDUCTOR
			}))
			.unwrap(),
		vec![ConductorRequestEffect::WakeConductor {
			request: id("q1"),
			run: NEXT_CONDUCTOR,
			input
		}]
	);
	assert_eq!(
		ledger
			.apply(seat(ConductorSeat::Accepting {
				run: NEXT_CONDUCTOR
			}))
			.unwrap(),
		vec![]
	);
	assert_eq!(
		ledger.apply(seat(ConductorSeat::Absent)).unwrap(),
		vec![ConductorRequestEffect::RecordPendingConductorWake { request: id("q1") }]
	);
}

#[test]
fn the_conductor_may_wait_only_without_undecided_requests() {
	let mut ledger = ledger();
	assert_eq!(ledger.conductor_may_wait(), Ok(()));
	ledger
		.apply(question("q1", member("a", TASK_A, RUN_A)))
		.unwrap();
	assert_eq!(ledger.conductor_may_wait(), Err(vec![id("q1")]));
	ledger
		.apply(LedgerCommand::RecipientRunEnded {
			seat: seat_of(&member("a", TASK_A, RUN_A)),
			task: TASK_A,
			run: RUN_A,
			generation: 0,
		})
		.unwrap();
	ledger.apply(answer("q1")).unwrap();
	// A delivery still owed is the host's responsibility, not the Conductor's.
	assert_eq!(
		ledger.request(id("q1")).unwrap().stage(),
		RequestStage::PendingDelivery
	);
	assert_eq!(ledger.conductor_may_wait(), Ok(()));
}

#[test]
fn migrating_an_item_moves_all_of_its_requests_to_the_successor() {
	let mut ledger = ledger();
	let origin = item_member(1);
	let seat = seat_of(&origin);
	ledger.apply(question("open", origin.clone())).unwrap();
	ledger
		.apply(open_with(
			"linked",
			ConductorRequestKind::TopologyRequest,
			origin.clone(),
			Some(PROPOSAL),
		))
		.unwrap();
	ledger.apply(question("read", origin.clone())).unwrap();
	ledger.apply(answer("read")).unwrap();
	ledger
		.apply(LedgerCommand::ReplyObserved {
			request: id("read"),
			run: RUN_D,
			input: id("read").resolution_input(RUN_D),
		})
		.unwrap();
	ledger.apply(question("unread", origin.clone())).unwrap();
	ledger.apply(answer("unread")).unwrap();
	ledger
		.apply(question("team", member("a", TASK_A, RUN_A)))
		.unwrap();
	let migrate = |successor_attempt| LedgerCommand::MigrateItem {
		subnode: SUBNODE,
		item: scope(1),
		successor_attempt,
		migration: "migration-1".into(),
	};
	invalid(&mut ledger, migrate(1));
	let effects = ledger.apply(migrate(2)).unwrap();
	let transferred = TerminalClosure::Transferred {
		successor: scope(2),
	};
	let closed = |key: &str| ConductorRequestEffect::CloseTerminally {
		request: id(key),
		closure: transferred.clone(),
		notify: None,
	};
	let mut expected = vec![
		closed("open"),
		ConductorRequestEffect::WithdrawProposal {
			request: id("linked"),
			proposal: PROPOSAL,
		},
		closed("linked"),
		closed("unread"),
	];
	let mut effects = effects;
	effects.sort_by_key(|effect| format!("{effect:?}"));
	expected.sort_by_key(|effect| format!("{effect:?}"));
	assert_eq!(effects, expected);
	for key in ["open", "linked"] {
		assert_eq!(
			ledger.request(id(key)).unwrap().outcome(),
			Some(&RequestResolutionOutcome::MigratedToSuccessor {
				successor: scope(2),
				migration: "migration-1".into()
			})
		);
	}
	for key in ["open", "linked", "unread"] {
		assert_eq!(
			ledger.request(id(key)).unwrap().delivery(),
			Some(&DeliveryState::TerminalClosure(transferred.clone()))
		);
	}
	assert_eq!(
		ledger.request(id("read")).unwrap().stage(),
		RequestStage::Observed { run: RUN_D }
	);
	assert_eq!(ledger.successor_of(SUBNODE, &scope(1)), Some(2));
	// The same Migration again changes nothing; another successor conflicts.
	let recorded = ledger.clone();
	assert_eq!(ledger.apply(migrate(2)), Ok(vec![]));
	assert_eq!(ledger, recorded);
	invalid(&mut ledger, migrate(3));
	assert!(ledger.request(id("team")).unwrap().is_open());
	// The Journal then replaces the attempt and closes its references;
	// reporting that end changes no transferred request.
	let migrated = ledger.clone();
	assert_eq!(
		ledger.apply(LedgerCommand::OriginEnded {
			seat: seat.clone(),
			task: TASK_D,
			reason: "The attempt was replaced".into(),
		}),
		Ok(vec![])
	);
	assert_eq!(ledger, migrated);
	// The old Run is not woken and cannot resume normally.
	let reader = ReaderRun {
		seat: &seat,
		task: TASK_D,
		run: RUN_D,
	};
	assert_eq!(
		ledger
			.request(id("open"))
			.unwrap()
			.resume_eligibility(&reader, |_| true),
		ResumeEligibility::Terminal(transferred)
	);
	// The migrated attempt stays replaced; the successor attempt may ask.
	invalid(&mut ledger, question("again", origin));
	ledger.apply(question("successor", item_member(2))).unwrap();
}

#[test]
fn a_migrated_attempt_opens_nothing_even_when_it_held_no_open_request() {
	for answered in [false, true] {
		let mut ledger = ledger();
		if answered {
			ledger.apply(question("unread", item_member(1))).unwrap();
			ledger.apply(answer("unread")).unwrap();
			assert_eq!(ledger.unsettled_in_item(SUBNODE, &scope(1)).count(), 1);
		}
		ledger
			.apply(LedgerCommand::MigrateItem {
				subnode: SUBNODE,
				item: scope(1),
				successor_attempt: 2,
				migration: "migration-1".into(),
			})
			.unwrap();
		assert_eq!(ledger.unsettled_in_item(SUBNODE, &scope(1)).count(), 0);
		invalid(&mut ledger, question("late", item_member(1)));
		let json = serde_json::to_string(&ledger).unwrap();
		let mut restored: ConductorRequestLedger = serde_json::from_str(&json).unwrap();
		invalid(&mut restored, question("late", item_member(1)));
		restored.apply(question("next", item_member(2))).unwrap();
	}
}

#[test]
fn cancelling_closes_terminally_and_wakes_the_waiting_run() {
	let mut ledger = ledger();
	ledger
		.apply(question("q1", member("a", TASK_A, RUN_A)))
		.unwrap();
	invalid(
		&mut ledger,
		LedgerCommand::Cancel {
			request: id("q1"),
			reason: " ".into(),
		},
	);
	assert_eq!(
		ledger
			.apply(LedgerCommand::Cancel {
				request: id("q1"),
				reason: "Task cancelled".into(),
			})
			.unwrap(),
		vec![ConductorRequestEffect::CloseTerminally {
			request: id("q1"),
			closure: TerminalClosure::Cancelled,
			notify: Some(NotifyRun {
				task: TASK_A,
				run: RUN_A,
				input: id("q1").resolution_input(RUN_A),
			}),
		}]
	);
	assert_eq!(
		ledger.request(id("q1")).unwrap().stage(),
		RequestStage::Closed
	);
}

#[test]
fn a_person_request_is_published_to_the_parent_thread() {
	let mut ledger = ledger();
	ledger.apply(topology("edit", person())).unwrap();
	assert_eq!(
		ledger.apply(decline("edit")).unwrap(),
		vec![ConductorRequestEffect::CloseTerminally {
			request: id("edit"),
			closure: TerminalClosure::PersonOrigin { message: MESSAGE },
			notify: None,
		}]
	);
	let entry = ledger.request(id("edit")).unwrap();
	assert_eq!(entry.stage(), RequestStage::Closed);
	assert_eq!(
		entry.recipient(),
		&RequestRecipient::ParentThread { message: MESSAGE }
	);
}

#[test]
fn an_ended_origin_closes_its_open_and_undelivered_requests() {
	let mut ledger = ledger();
	let origin = member("a", TASK_A, RUN_A);
	let seat = seat_of(&origin);
	ledger
		.apply(open_with(
			"plan",
			ConductorRequestKind::TopologyRequest,
			origin.clone(),
			Some(PROPOSAL),
		))
		.unwrap();
	ledger.apply(question("unread", origin.clone())).unwrap();
	ledger.apply(answer("unread")).unwrap();
	ledger.apply(question("read", origin.clone())).unwrap();
	ledger.apply(answer("read")).unwrap();
	ledger
		.apply(LedgerCommand::ReplyObserved {
			request: id("read"),
			run: RUN_A,
			input: id("read").resolution_input(RUN_A),
		})
		.unwrap();
	ledger
		.apply(question("other", member("b", TASK_B, RUN_B)))
		.unwrap();
	invalid(
		&mut ledger,
		LedgerCommand::OriginEnded {
			seat: seat.clone(),
			task: TASK_A,
			reason: " ".into(),
		},
	);
	// Another Task of the seat is not this origin.
	assert_eq!(
		ledger
			.apply(LedgerCommand::OriginEnded {
				seat: seat.clone(),
				task: TASK_A2,
				reason: "stopped".into(),
			})
			.unwrap(),
		vec![]
	);
	let mut effects = ledger
		.apply(LedgerCommand::OriginEnded {
			seat,
			task: TASK_A,
			reason: "stopped".into(),
		})
		.unwrap();
	let mut expected = vec![
		ConductorRequestEffect::WithdrawProposal {
			request: id("plan"),
			proposal: PROPOSAL,
		},
		ConductorRequestEffect::CloseTerminally {
			request: id("plan"),
			closure: TerminalClosure::OriginEnded,
			notify: None,
		},
		ConductorRequestEffect::CloseTerminally {
			request: id("unread"),
			closure: TerminalClosure::OriginEnded,
			notify: None,
		},
	];
	effects.sort_by_key(|effect| format!("{effect:?}"));
	expected.sort_by_key(|effect| format!("{effect:?}"));
	assert_eq!(effects, expected);
	assert_eq!(
		ledger.request(id("plan")).unwrap().outcome(),
		Some(&RequestResolutionOutcome::OriginEnded {
			reason: "stopped".into()
		})
	);
	assert_eq!(
		ledger.request(id("unread")).unwrap().outcome(),
		Some(&RequestResolutionOutcome::Answered {
			message: "Use the shared fixture".into()
		}),
		"the decision is kept; only delivery ends"
	);
	assert_eq!(
		ledger.request(id("read")).unwrap().stage(),
		RequestStage::Observed { run: RUN_A }
	);
	assert!(ledger.request(id("other")).unwrap().is_open());
	assert_eq!(ledger.conductor_may_wait(), Err(vec![id("other")]));
}

#[test]
fn delivery_commands_are_checked() {
	let mut ledger = ledger();
	ledger
		.apply(question("q1", member("a", TASK_A, RUN_A)))
		.unwrap();
	invalid(
		&mut ledger,
		LedgerCommand::DeliverPending { request: id("q1") },
	);
	refused(
		&mut ledger,
		LedgerCommand::ReplyObserved {
			request: id("q1"),
			run: RUN_A,
			input: id("q1").resolution_input(RUN_A),
		},
		LedgerRefusal::NotDelivered(id("q1")),
	);
	refused(
		&mut ledger,
		LedgerCommand::DeliverPending {
			request: id("missing"),
		},
		LedgerRefusal::UnknownRequest(id("missing")),
	);
	ledger.apply(answer("q1")).unwrap();
	// Delivered already: retrying the sweep adds no second input.
	assert_eq!(
		ledger
			.apply(LedgerCommand::DeliverPending { request: id("q1") })
			.unwrap(),
		vec![]
	);
}

#[test]
fn journal_stages_never_reopen() {
	use RequestStage::*;
	let run = Delivered { run: RUN_A };
	assert!(Open.may_become(&Open));
	assert!(Open.may_become(&PendingDelivery));
	assert!(PendingDelivery.may_become(&run));
	assert!(run.may_become(&PendingDelivery));
	assert!(run.may_become(&Closed));
	let read = Observed { run: RUN_A };
	assert!(run.may_become(&read));
	assert!(read.may_become(&Closed));
	assert!(!read.may_become(&PendingDelivery));
	assert!(!read.may_become(&Delivered { run: RUN_A2 }));
	assert!(Closed.may_become(&Closed));
	assert!(!Closed.may_become(&Open));
	assert!(!Closed.may_become(&PendingDelivery));
	assert!(!PendingDelivery.may_become(&Open));
	assert!(!run.may_become(&Open));
	assert!(Open.is_outstanding());
	assert!(PendingDelivery.is_outstanding());
	assert!(run.is_outstanding(), "an unread reply is still owed");
	assert!(!read.is_outstanding());
	assert!(!Closed.is_outstanding());
}

#[test]
fn the_ledger_round_trips_through_json() {
	let mut ledger = ledger();
	ledger.apply(question("q1", item_member(1))).unwrap();
	ledger
		.apply(open_with(
			"plan",
			ConductorRequestKind::TopologyRequest,
			person(),
			Some(PROPOSAL),
		))
		.unwrap();
	ledger.apply(answer("q1")).unwrap();
	let json = serde_json::to_string(&ledger).unwrap();
	let back: ConductorRequestLedger = serde_json::from_str(&json).unwrap();
	assert_eq!(back, ledger);
}

#[test]
fn the_deciding_run_stays_on_the_request_it_decided() {
	let ledger = ledger();
	let (ledger, _) = ledger
		.decide_as(question("q1", member("a", TASK_A, RUN_A)), Some(RUN_A))
		.unwrap();
	let q1 = ConductorRequestId::mint(CARD, "q1");
	let decided_by = |ledger: &ConductorRequestLedger| {
		ledger
			.requests()
			.find(|r| r.id() == q1)
			.unwrap()
			.decided_by()
	};
	assert_eq!(decided_by(&ledger), None, "opening decides nothing");
	let (ledger, _) = ledger.decide_as(answer("q1"), Some(CONDUCTOR)).unwrap();
	assert_eq!(decided_by(&ledger), Some(CONDUCTOR));
	// A later command from another Run does not take the decision over.
	let (ledger, _) = ledger
		.decide_as(
			question("q2", member("b", TASK_B, RUN_B)),
			Some(NEXT_CONDUCTOR),
		)
		.unwrap();
	assert_eq!(decided_by(&ledger), Some(CONDUCTOR));
}
