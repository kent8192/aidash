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
