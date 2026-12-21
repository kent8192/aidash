use super::*;
use rstest::rstest;

const A: Uuid = Uuid::from_u128(0xa);
const B: Uuid = Uuid::from_u128(0xb);
const C: Uuid = Uuid::from_u128(0xc);
const ITEM: Uuid = Uuid::from_u128(0x17);
const SIBLING: Uuid = Uuid::from_u128(0x18);
const SUBNODE: Uuid = Uuid::from_u128(0x5b);

fn message(n: u128) -> Content {
	Content::new(ContentKind::Message, Uuid::from_u128(0x1000 + n))
}

fn publication(content: Content, producer: Option<Uuid>, audience: Audience) -> Publication {
	Publication {
		content,
		producer,
		audience,
		subnode_handoff: false,
	}
}

fn members(runs: &[Uuid]) -> BTreeSet<Uuid> {
	runs.iter().copied().collect()
}

fn journal(run: Uuid, ledger: &Ledger, reads: &[(Content, Policy, &[Uuid])]) -> Journal {
	Journal {
		run,
		gates: Policy::Allowed,
		reads: reads
			.iter()
			.map(|(content, policy, producers)| Read {
				content: *content,
				policy: policy.clone(),
				producers: producers.to_vec(),
			})
			.collect(),
		ledger: ledger.clone(),
	}
}

fn ledger(edges: &[InputEdge], outputs: &[Content]) -> Ledger {
	let mut ledger = Ledger {
		outputs: outputs.iter().copied().collect(),
		..Ledger::default()
	};
	for edge in edges {
		ledger.receive(edge);
	}
	ledger
}

fn revoked() -> Policy {
	Policy::Revoked {
		check: "message.read".into(),
		subject: "run".into(),
	}
}

#[rstest]
fn a_producer_is_never_its_own_input() {
	let edges = deliver(
		&publication(message(1), Some(A), Audience::Thread(ITEM)),
		&members(&[A, B]),
	);
	assert_eq!(edges.iter().map(|edge| edge.run).collect::<Vec<_>>(), [B]);
}

#[rstest]
fn a_run_audience_reaches_only_the_named_run() {
	let edges = deliver(
		&publication(message(1), None, Audience::Run(C)),
		&members(&[A, B]),
	);
	assert_eq!(edges.iter().map(|edge| edge.run).collect::<Vec<_>>(), [C]);
}

#[rstest]
fn a_late_participant_receives_its_audiences_history_only() {
	let history = [
		publication(message(1), Some(A), Audience::Item(ITEM)),
		publication(message(2), Some(A), Audience::Item(SIBLING)),
		publication(message(3), None, Audience::Run(A)),
		publication(message(4), None, Audience::Run(C)),
	];
	let audiences = [Audience::Item(ITEM), Audience::Run(C)].into();
	let received = admit(C, &audiences, &history)
		.into_iter()
		.map(|edge| edge.content)
		.collect::<Vec<_>>();
	assert_eq!(received, [message(1), message(4)]);
}

#[rstest]
fn only_a_task_handed_to_a_subnode_is_cut() {
	let task = Content::new(ContentKind::Task, Uuid::from_u128(0x7));
	let mut handoff = publication(task, Some(A), Audience::Subnode(SUBNODE));
	handoff.subnode_handoff = true;
	assert_eq!(deliver(&handoff, &members(&[A, B]))[0].walk, Walk::Cut);
	handoff.audience = Audience::Item(ITEM);
	assert_eq!(deliver(&handoff, &members(&[B]))[0].walk, Walk::Cut);
	let late = admit(C, &[Audience::Item(ITEM)].into(), &[handoff]);
	assert_eq!(late[0].walk, Walk::Cut);
	let mut note = publication(message(1), Some(A), Audience::Subnode(SUBNODE));
	note.subnode_handoff = true;
	assert_eq!(deliver(&note, &members(&[A, B]))[0].walk, Walk::Producer);
}

#[rstest]
fn an_ordinary_delivery_overrides_a_cut() {
	let content = Content::new(ContentKind::Task, Uuid::from_u128(0x7));
	let cut = InputEdge {
		run: B,
		content,
		walk: Walk::Cut,
	};
	let ordinary = InputEdge {
		walk: Walk::Producer,
		..cut
	};
	assert_eq!(
		ledger(&[cut, ordinary], &[]).inputs[&content],
		Walk::Producer
	);
	assert_eq!(
		ledger(&[ordinary, cut], &[]).inputs[&content],
		Walk::Producer
	);
}

#[rstest]
fn a_snapshot_shows_received_and_own_content_only() {
	let edge = InputEdge {
		run: B,
		content: message(1),
		walk: Walk::Producer,
	};
	let ledger = ledger(&[edge], &[message(2)]);
	assert!(shows(&ledger, &message(1)));
	assert!(shows(&ledger, &message(2)));
	assert!(!shows(&ledger, &message(3)));
}

#[rstest]
fn reading_content_never_delivered_is_a_writer_bug() {
	let verdict = recheck(B, |run| {
		journal(
			run,
			&Ledger::default(),
			&[(message(1), Policy::Allowed, &[A])],
		)
	});
	assert_eq!(
		verdict,
		Verdict::NotDelivered {
			run: B,
			content: message(1)
		}
	);
}

#[rstest]
#[case(Policy::Allowed)]
#[case(Policy::Removed)]
#[case(Policy::Unconfirmed { node: "peer".into() })]
fn a_revoked_read_of_the_producer_refuses_the_reader(#[case] policy: Policy) {
	let to_b = InputEdge {
		run: B,
		content: message(1),
		walk: Walk::Producer,
	};
	let to_a = InputEdge {
		run: A,
		content: message(9),
		walk: Walk::Producer,
	};
	let verdict = recheck(B, |run| match run {
		B => journal(
			B,
			&ledger(&[to_b], &[]),
			&[(message(1), policy.clone(), &[A])],
		),
		_ => journal(
			A,
			&ledger(&[to_a], &[message(1)]),
			&[(message(9), revoked(), &[])],
		),
	});
	assert!(matches!(verdict, Verdict::PolicyRevoked { run: A, .. }));
}

#[rstest]
fn a_cut_task_does_not_walk_its_creator() {
	let task = Content::new(ContentKind::Task, Uuid::from_u128(0x7));
	let cut = InputEdge {
		run: B,
		content: task,
		walk: Walk::Cut,
	};
	let verdict = recheck(B, |run| match run {
		B => journal(B, &ledger(&[cut], &[]), &[(task, Policy::Allowed, &[A])]),
		_ => panic!("the creator's journal must not be opened"),
	});
	assert_eq!(verdict, Verdict::Allow);
}

#[rstest]
fn a_refusal_wins_over_silence_and_silence_over_removal() {
	let edges = [1, 2, 3].map(|n| InputEdge {
		run: B,
		content: message(n),
		walk: Walk::Producer,
	});
	let silent = Policy::Unconfirmed {
		node: "peer".into(),
	};
	let held = recheck(B, |run| {
		journal(
			run,
			&ledger(&edges, &[]),
			&[
				(message(1), Policy::Removed, &[]),
				(message(2), silent.clone(), &[]),
			],
		)
	});
	assert!(matches!(held, Verdict::Unconfirmed { .. }));
	let refused = recheck(B, |run| {
		journal(
			run,
			&ledger(&edges, &[]),
			&[
				(message(2), silent.clone(), &[]),
				(message(3), revoked(), &[]),
			],
		)
	});
	assert!(matches!(refused, Verdict::PolicyRevoked { .. }));
	let removed = recheck(B, |run| {
		journal(
			run,
			&ledger(&edges, &[]),
			&[(message(1), Policy::Removed, &[])],
		)
	});
	assert!(matches!(removed, Verdict::Removed { .. }));
}

#[rstest]
fn a_cycle_between_runs_terminates() {
	let to_b = InputEdge {
		run: B,
		content: message(1),
		walk: Walk::Producer,
	};
	let to_a = InputEdge {
		run: A,
		content: message(2),
		walk: Walk::Producer,
	};
	let verdict = recheck(B, |run| match run {
		B => journal(
			B,
			&ledger(&[to_b], &[message(2)]),
			&[(message(1), Policy::Allowed, &[A])],
		),
		_ => journal(
			A,
			&ledger(&[to_a], &[message(1)]),
			&[(message(2), Policy::Allowed, &[B])],
		),
	});
	assert_eq!(verdict, Verdict::Allow);
}

#[rstest]
fn every_kind_round_trips_its_column_name() {
	for kind in ContentKind::ALL {
		assert_eq!(ContentKind::parse(kind.as_str()), Some(kind));
	}
}
