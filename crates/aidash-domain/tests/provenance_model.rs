//! Model test of Run Inputs and the Read Recheck (#1733, ADR 0221).
//!
//! The reference side only counts Runs and writes so that transitions stay in bounds. The
//! system under test runs the production functions (`provenance::deliver`, `admit`, `shows`
//! and `recheck`) over a small world: one Thread, one Work Queue Item, one Subnode, up to
//! three Runs (one of them may come from another Node and join no shared Audience), and the
//! records they write, read, revoke and lose.
//!
//! Next to the production functions the harness keeps its own expectation of who should have
//! received what, written from the Audience rules alone. After every step it checks:
//! - delivery: every Run's Run Inputs are exactly what the Audience rules give, and nothing
//!   written to the Item reaches a Run that never took part in it;
//! - P1: a Run that read only what its snapshot showed passes its recheck unless a read on its
//!   walk was revoked, unconfirmed or removed;
//! - P2: a recheck never accepts a read of content that was neither delivered to the reading
//!   Run nor written by it, wherever on the walk that read is.
use aidash_domain::provenance::{
	self, Audience, Content, ContentKind, InputEdge, Journal, Ledger, Policy, Publication, Read,
	Verdict, Walk,
};
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const THREAD: Uuid = Uuid::from_u128(0x7);
const ITEM: Uuid = Uuid::from_u128(0x17);
const SUBNODE: Uuid = Uuid::from_u128(0x5b);
const MAX_RUNS: usize = 3;

/// A shared Audience a Run can join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shared {
	Thread,
	Item,
	Subnode,
}

impl Shared {
	fn audience(self) -> Audience {
		match self {
			Self::Thread => Audience::Thread(THREAD),
			Self::Item => Audience::Item(ITEM),
			Self::Subnode => Audience::Subnode(SUBNODE),
		}
	}
}

fn shared() -> impl Strategy<Value = Shared> {
	prop_oneof![
		Just(Shared::Thread),
		Just(Shared::Item),
		Just(Shared::Subnode)
	]
}

#[derive(Clone, Copy, Debug)]
enum Target {
	Shared(Shared),
	Run(usize),
}

#[derive(Clone, Debug)]
enum Transition {
	/// A Run starts with its own Task. A remote Run joins no shared Audience.
	Spawn {
		joins: Vec<Shared>,
		remote: bool,
	},
	Join {
		run: usize,
		to: Shared,
	},
	Leave {
		run: usize,
		from: Shared,
	},
	/// `producer: None` is a person or the system. A hand-off writes a Task to the Subnode.
	Write {
		producer: Option<usize>,
		target: Target,
		handoff: bool,
	},
	/// A Work Queue Delivery: an Item record's result leaves the Item, either to one
	/// recipient Run or onto a Card link Thread whose Participants are the recipients.
	WorkQueueDelivery {
		record: usize,
		recipient: usize,
		card_link: bool,
	},
	/// A Run recalls a Built-in Memory fact whose source another Run wrote.
	Recall {
		run: usize,
		source_writer: usize,
	},
	/// A Run reads everything its snapshot shows.
	ReadSnapshot {
		run: usize,
	},
	/// A writer bug: a Run records a read of any record at all.
	ReadAnything {
		run: usize,
		record: usize,
	},
	SetPolicy {
		record: usize,
		policy: PolicyChoice,
	},
}

#[derive(Clone, Copy, Debug)]
enum PolicyChoice {
	Allowed,
	Revoked,
	Unconfirmed,
	Removed,
}

impl PolicyChoice {
	fn policy(self) -> Policy {
		match self {
			Self::Allowed => Policy::Allowed,
			Self::Revoked => Policy::Revoked {
				check: "message.read".into(),
				subject: "reader".into(),
			},
			Self::Unconfirmed => Policy::Unconfirmed {
				node: "peer".into(),
			},
			Self::Removed => Policy::Removed,
		}
	}
}

#[derive(Clone, Debug, Default)]
struct Counts {
	runs: usize,
	records: usize,
}

struct Plans;

impl ReferenceStateMachine for Plans {
	type State = Counts;
	type Transition = Transition;

	fn init_state() -> BoxedStrategy<Counts> {
		Just(Counts::default()).boxed()
	}

	fn transitions(counts: &Counts) -> BoxedStrategy<Transition> {
		let spawn = (proptest::collection::vec(shared(), 0..3), any::<bool>())
			.prop_map(|(joins, remote)| Transition::Spawn { joins, remote })
			.boxed();
		if counts.runs == 0 {
			return spawn;
		}
		let runs = counts.runs;
		let records = counts.records.max(1);
		let target = prop_oneof![
			3 => shared().prop_map(Target::Shared),
			1 => (0..runs).prop_map(Target::Run),
		];
		let policy = prop_oneof![
			3 => Just(PolicyChoice::Allowed),
			1 => Just(PolicyChoice::Revoked),
			1 => Just(PolicyChoice::Unconfirmed),
			1 => Just(PolicyChoice::Removed),
		];
		let mut choices: Vec<(u32, BoxedStrategy<Transition>)> = vec![
			(
				2,
				(0..runs, shared())
					.prop_map(|(run, to)| Transition::Join { run, to })
					.boxed(),
			),
			(
				1,
				(0..runs, shared())
					.prop_map(|(run, from)| Transition::Leave { run, from })
					.boxed(),
			),
			(
				8,
				(proptest::option::of(0..runs), target, any::<bool>())
					.prop_map(|(producer, target, handoff)| Transition::Write {
						producer,
						target,
						handoff,
					})
					.boxed(),
			),
			(
				2,
				(0..records, 0..runs, any::<bool>())
					.prop_map(
						|(record, recipient, card_link)| Transition::WorkQueueDelivery {
							record,
							recipient,
							card_link,
						},
					)
					.boxed(),
			),
			(
				1,
				(0..runs, 0..runs)
					.prop_map(|(run, source_writer)| Transition::Recall { run, source_writer })
					.boxed(),
			),
			(
				8,
				(0..runs)
					.prop_map(|run| Transition::ReadSnapshot { run })
					.boxed(),
			),
			(
				1,
				(0..runs, 0..records)
					.prop_map(|(run, record)| Transition::ReadAnything { run, record })
					.boxed(),
			),
			(
				2,
				(0..records, policy)
					.prop_map(|(record, policy)| Transition::SetPolicy { record, policy })
					.boxed(),
			),
		];
		if runs < MAX_RUNS {
			choices.push((2, spawn));
		}
		proptest::strategy::Union::new_weighted(choices).boxed()
	}

	fn apply(mut counts: Counts, transition: &Transition) -> Counts {
		match transition {
			Transition::Spawn { .. } => {
				counts.runs += 1;
				counts.records += 1;
			}
			Transition::Write { .. }
			| Transition::WorkQueueDelivery { .. }
			| Transition::Recall { .. } => counts.records += 1,
			_ => {}
		}
		counts
	}
}

#[derive(Clone, Debug)]
struct Run {
	id: Uuid,
	audiences: BTreeSet<Audience>,
	/// Every shared Audience the Run ever belonged to.
	ever: BTreeSet<Audience>,
	ledger: Ledger,
	reads: Vec<Content>,
	/// The harness's own expectation of this Run's Run Inputs.
	expected: BTreeSet<Content>,
}

#[derive(Clone, Debug)]
struct Record {
	publication: Publication,
}

struct World {
	runs: Vec<Run>,
	records: Vec<Record>,
	policy: BTreeMap<Content, Policy>,
	next_id: u128,
}

impl World {
	fn new() -> Self {
		Self {
			runs: vec![],
			records: vec![],
			policy: BTreeMap::new(),
			next_id: 0x1000,
		}
	}

	fn fresh(&mut self, kind: ContentKind) -> Content {
		self.next_id += 1;
		Content::new(kind, Uuid::from_u128(self.next_id))
	}

	fn run(&self, index: usize) -> usize {
		index % self.runs.len()
	}

	fn members(&self, audience: Audience) -> BTreeSet<Uuid> {
		self.runs
			.iter()
			.filter(|run| run.audiences.contains(&audience))
			.map(|run| run.id)
			.collect()
	}

	fn index_of(&self, id: Uuid) -> usize {
		self.runs.iter().position(|run| run.id == id).unwrap()
	}

	/// Write through the production function, and record the expectation by the rules alone.
	fn publish(&mut self, publication: Publication) {
		let members = self.members(publication.audience);
		let edges = provenance::deliver(&publication, &members);
		self.receive(&edges);
		let expected: Vec<Uuid> = match publication.audience {
			Audience::Run(run) => vec![run],
			_ => members.into_iter().collect(),
		};
		for run in expected {
			if Some(run) != publication.producer {
				let index = self.index_of(run);
				self.runs[index].expected.insert(publication.content);
			}
		}
		if let Some(producer) = publication.producer {
			let index = self.index_of(producer);
			self.runs[index].ledger.outputs.insert(publication.content);
		}
		self.records.push(Record { publication });
	}

	fn receive(&mut self, edges: &[InputEdge]) {
		for edge in edges {
			let index = self.index_of(edge.run);
			self.runs[index].ledger.receive(edge);
		}
	}

	fn join(&mut self, index: usize, to: Shared) {
		let audience = to.audience();
		let run = &mut self.runs[index];
		if !run.audiences.insert(audience) {
			return;
		}
		run.ever.insert(audience);
		let id = run.id;
		let history: Vec<Publication> = self
			.records
			.iter()
			.map(|record| record.publication.clone())
			.collect();
		let edges = provenance::admit(id, &[audience].into(), &history);
		self.receive(&edges);
		for record in &self.records {
			if record.publication.audience == audience && record.publication.producer != Some(id) {
				self.runs[index].expected.insert(record.publication.content);
			}
		}
	}

	fn record(&self, index: usize) -> Option<&Record> {
		(!self.records.is_empty()).then(|| &self.records[index % self.records.len()])
	}

	fn producer(&self, content: &Content) -> Option<Uuid> {
		self.records
			.iter()
			.find(|record| record.publication.content == *content)
			.and_then(|record| record.publication.producer)
	}

	fn step(&mut self, transition: &Transition) {
		match transition {
			Transition::Spawn { joins, remote } => {
				let id = Uuid::from_u128(0xa0 + self.runs.len() as u128);
				let giver = self.runs.first().map(|run| run.id);
				self.runs.push(Run {
					id,
					audiences: BTreeSet::new(),
					ever: BTreeSet::new(),
					ledger: Ledger::default(),
					reads: vec![],
					expected: BTreeSet::new(),
				});
				let task = self.fresh(ContentKind::Task);
				self.publish(Publication {
					content: task,
					producer: giver,
					audience: Audience::Run(id),
					subnode_handoff: false,
				});
				let index = self.runs.len() - 1;
				self.runs[index].reads.push(task);
				if !remote {
					for to in joins {
						self.join(index, *to);
					}
				}
			}
			Transition::Join { run, to } => {
				let index = self.run(*run);
				self.join(index, *to);
			}
			Transition::Leave { run, from } => {
				let index = self.run(*run);
				self.runs[index].audiences.remove(&from.audience());
			}
			Transition::Write {
				producer,
				target,
				handoff,
			} => {
				let producer = producer.map(|run| self.runs[self.run(run)].id);
				let audience = match target {
					Target::Shared(shared) => shared.audience(),
					Target::Run(run) => Audience::Run(self.runs[self.run(*run)].id),
				};
				let handoff = *handoff
					&& producer.is_some()
					&& matches!(audience, Audience::Subnode(_) | Audience::Item(_));
				let kind = if handoff {
					ContentKind::Task
				} else {
					ContentKind::Message
				};
				let content = self.fresh(kind);
				self.publish(Publication {
					content,
					producer,
					audience,
					subnode_handoff: handoff,
				});
			}
			Transition::WorkQueueDelivery {
				record,
				recipient,
				card_link,
			} => {
				let Some(record) = self.record(*record).cloned() else {
					return;
				};
				if !matches!(record.publication.audience, Audience::Item(_)) {
					return;
				}
				let recipient = self.runs[self.run(*recipient)].id;
				let content = self.fresh(ContentKind::Message);
				let audience = if *card_link {
					Audience::Thread(THREAD)
				} else {
					Audience::Run(recipient)
				};
				self.publish(Publication {
					content,
					producer: record.publication.producer,
					audience,
					subnode_handoff: false,
				});
			}
			Transition::Recall { run, source_writer } => {
				let reader = self.runs[self.run(*run)].id;
				let writer = self.runs[self.run(*source_writer)].id;
				let fact = self.fresh(ContentKind::Memory);
				self.publish(Publication {
					content: fact,
					producer: (writer != reader).then_some(writer),
					audience: Audience::Run(reader),
					subnode_handoff: false,
				});
				let index = self.index_of(reader);
				self.runs[index].reads.push(fact);
			}
			Transition::ReadSnapshot { run } => {
				let index = self.run(*run);
				let shown: Vec<Content> = self
					.records
					.iter()
					.map(|record| record.publication.content)
					.filter(|content| provenance::shows(&self.runs[index].ledger, content))
					.filter(|content| !self.runs[index].ledger.outputs.contains(content))
					.collect();
				for content in shown {
					if !self.runs[index].reads.contains(&content) {
						self.runs[index].reads.push(content);
					}
				}
			}
			Transition::ReadAnything { run, record } => {
				let index = self.run(*run);
				if let Some(record) = self.record(*record) {
					let content = record.publication.content;
					if !self.runs[index].reads.contains(&content) {
						self.runs[index].reads.push(content);
					}
				}
			}
			Transition::SetPolicy { record, policy } => {
				if let Some(record) = self.record(*record) {
					let content = record.publication.content;
					self.policy.insert(content, policy.policy());
				}
			}
		}
	}

	fn journal(&self, id: Uuid) -> Journal {
		let run = &self.runs[self.index_of(id)];
		Journal {
			run: id,
			gates: Policy::Allowed,
			reads: run
				.reads
				.iter()
				.map(|content| Read {
					content: *content,
					policy: self.policy.get(content).cloned().unwrap_or(Policy::Allowed),
					producers: self.producer(content).into_iter().collect(),
				})
				.collect(),
			ledger: run.ledger.clone(),
		}
	}

	/// What the walk must find, from the harness's own expectations rather than the ledger.
	fn expected_findings(&self, start: Uuid) -> Findings {
		let mut findings = Findings::default();
		let mut pending = vec![start];
		let mut visited = BTreeSet::new();
		while let Some(id) = pending.pop() {
			if !visited.insert(id) {
				continue;
			}
			let run = &self.runs[self.index_of(id)];
			for content in &run.reads {
				if run.ledger.outputs.contains(content) {
					continue;
				}
				if !run.expected.contains(content) {
					findings.undelivered = true;
					continue;
				}
				match self.policy.get(content).unwrap_or(&Policy::Allowed) {
					Policy::Revoked { .. } => findings.revoked = true,
					Policy::Unconfirmed { .. } => findings.unconfirmed = true,
					Policy::Removed => findings.removed = true,
					Policy::Allowed => {}
				}
				let cut = self.records.iter().any(|record| {
					record.publication.content == *content && record.publication.subnode_handoff
				});
				if !cut {
					pending.extend(self.producer(content).filter(|producer| *producer != id));
				}
			}
		}
		findings
	}

	fn check(&self) {
		for run in &self.runs {
			let received: BTreeSet<Content> = run.ledger.inputs.keys().copied().collect();
			assert_eq!(received, run.expected, "delivery: Run Inputs of {}", run.id);
			for content in &received {
				let record = self
					.records
					.iter()
					.find(|record| record.publication.content == *content)
					.unwrap();
				let expected_walk = if record.publication.subnode_handoff {
					Walk::Cut
				} else {
					Walk::Producer
				};
				assert_eq!(
					run.ledger.inputs[content], expected_walk,
					"walk for {content:?}"
				);
				match record.publication.audience {
					Audience::Item(item) => assert!(
						run.ever.contains(&Audience::Item(item)),
						"delivery: an Item record reached a Run outside the Item"
					),
					Audience::Run(named) => assert_eq!(named, run.id, "delivery: Run audience"),
					_ => {}
				}
			}
			let verdict = provenance::recheck(run.id, |id| self.journal(id));
			let findings = self.expected_findings(run.id);
			match (findings.undelivered, findings.revoked) {
				(true, false) => assert!(
					matches!(verdict, Verdict::NotDelivered { .. }),
					"P2: {verdict:?}"
				),
				(false, true) => assert!(
					matches!(verdict, Verdict::PolicyRevoked { .. }),
					"revocation: {verdict:?}"
				),
				(true, true) => assert!(
					matches!(
						verdict,
						Verdict::NotDelivered { .. } | Verdict::PolicyRevoked { .. }
					),
					"P2: {verdict:?}"
				),
				(false, false) if findings.unconfirmed => {
					assert!(
						matches!(verdict, Verdict::Unconfirmed { .. }),
						"{verdict:?}"
					);
				}
				(false, false) if findings.removed => {
					assert!(matches!(verdict, Verdict::Removed { .. }), "{verdict:?}");
				}
				(false, false) => assert_eq!(verdict, Verdict::Allow, "P1"),
			}
		}
	}
}

#[derive(Default)]
struct Findings {
	undelivered: bool,
	revoked: bool,
	unconfirmed: bool,
	removed: bool,
}

impl StateMachineTest for World {
	type SystemUnderTest = Self;
	type Reference = Plans;

	fn init_test(_: &Counts) -> Self {
		Self::new()
	}

	fn apply(mut world: Self, _: &Counts, transition: Transition) -> Self {
		world.step(&transition);
		world
	}

	fn check_invariants(world: &Self, _: &Counts) {
		world.check();
	}
}

fn cases() -> u32 {
	std::env::var("PROPTEST_CASES")
		.ok()
		.and_then(|value| value.parse().ok())
		.unwrap_or(2_000)
}

prop_state_machine! {
	#![proptest_config(Config {
		cases: cases(),
		max_shrink_iters: 4_096,
		..Config::default()
	})]

	#[test]
	fn run_inputs_and_read_recheck(sequential 1..60 => World);
}
