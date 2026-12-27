//! What a started Subnode and a started attempt keep (ADR 0260).
use super::*;
use aidash_domain::registry::EntityRef;
use stateright::{Checker, Model, Property};
use std::hash::{Hash, Hasher};
use topology::work_queue::execution::PinnedRevision;

fn input(message: u128, thread: u128) -> ConfirmedPlanInput {
	ConfirmedPlanInput {
		message_id: Uuid::from_u128(message),
		thread_id: Uuid::from_u128(thread),
	}
}

fn worker(version: &str) -> ParticipantBinding {
	ParticipantBinding {
		agent: EntityRef::parse_short(&format!("worker@{version}")).unwrap(),
		model: None,
		allowance: Default::default(),
		role_prompt: None,
		external_agent: None,
	}
}

/// A queue fed by a `source` that also receives two confirmed inputs.
fn sourced() -> AppliedTopology {
	let mut raw = queue_topology(&["a", "c", "d"], "d");
	raw["entry_points"] = json!(["a", "d"]);
	raw["load_balancing"][0]["source"] = json!({"items":[
		{"item_id":"0","instruction":"first"},{"item_id":"1","instruction":"second"}
	]});
	AppliedTopology {
		document: topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).unwrap(),
		conductor: Uuid::nil(),
		links: BTreeMap::new(),
		limits: BTreeMap::new(),
		bindings: [("a".into(), worker("1.0.0")), ("d".into(), worker("1.0.0"))].into(),
		confirmed_inputs: vec![input(1, 11), input(2, 12)],
	}
}

fn apply(applied: &AppliedTopology) -> Change {
	Change::TopologyApplied(Box::new(applied.clone()))
}

fn enqueue_source(count: usize) -> Change {
	let mut change = enqueue(0, count);
	if let Change::Enqueued { waiter, .. } = &mut change {
		*waiter = None;
	}
	change
}

fn pin<'a>(state: &'a State, item: &str) -> Option<&'a PinnedRevision> {
	state.queues["q"].executions.get(item)?.pinned()
}

fn readmit(attempt: u32, task: Uuid) -> Change {
	Change::Readmitted {
		queue: "q".into(),
		item: "0".into(),
		attempt,
		task,
	}
}

#[test]
fn a_started_subnode_keeps_its_confirmed_inputs() {
	let first = sourced();
	let mut state = State::default();
	let mut repeated = first.clone();
	repeated.confirmed_inputs.push(input(1, 11));
	assert!(matches!(
		step(&mut State::default(), apply(&repeated)).1,
		Some(Refusal::Invalid(_))
	));
	assert_eq!(
		ConfirmedPlanInput::distinct(repeated.confirmed_inputs),
		first.confirmed_inputs
	);

	accept(&mut state, apply(&first));
	assert_eq!(state.confirmed_inputs(), first.confirmed_inputs);
	for changed in [
		vec![],
		vec![input(1, 11)],
		vec![input(2, 12), input(1, 11)],
		vec![input(1, 11), input(2, 99)],
		vec![input(1, 11), input(2, 12), input(3, 13)],
	] {
		let mut next = first.clone();
		next.confirmed_inputs = changed;
		let (_, reason) = step(&mut state, apply(&next));
		assert!(matches!(reason, Some(Refusal::Invalid(_))), "{reason:?}");
		assert_eq!(state.revision, 1);
	}
	accept(&mut state, apply(&first));
	assert_eq!(state.revision, 2);
	assert_eq!(state.confirmed_inputs(), first.confirmed_inputs);

	// A Subnode that started without inputs cannot receive some later either.
	let mut empty = first.clone();
	empty.confirmed_inputs.clear();
	let mut state = State::default();
	accept(&mut state, apply(&empty));
	assert!(matches!(
		step(&mut state, apply(&first)).1,
		Some(Refusal::Invalid(_))
	));
}

#[test]
fn an_attempt_keeps_its_revision_until_a_fresh_item_task_starts() {
	let mut applied = sourced();
	let playbook = |text: &str| Change::PlaybookInstructions {
		instructions: [("a".into(), "Lead".into()), ("d".into(), text.into())].into(),
	};
	let mut state = State::default();
	let mut events = vec![
		accept(&mut state, apply(&applied)),
		accept(&mut state, playbook("Read twice")),
		accept(&mut state, enqueue_source(2)),
	];
	assert!(pin(&state, "0").is_none());
	events.push(accept(&mut state, dispatch(0)));

	let first = pin(&state, "0").unwrap().clone();
	assert_eq!((first.item_task_id, first.revision), (task(0, 1), 1));
	assert!(first.document.load_balancing[0].source.is_none());
	assert_eq!(first.playbook_instructions["d"], "Read twice");
	assert_eq!(first.bindings["d"].agent.version, "1.0.0");
	// Only queue members run inside the item.
	assert_eq!(first.playbook_instructions.len(), 1);
	assert_eq!(first.bindings.len(), 1);

	applied.bindings.insert("d".into(), worker("2.0.0"));
	events.push(accept(&mut state, apply(&applied)));
	events.push(accept(&mut state, playbook("Read once")));
	let kept = value_of(&first);
	assert_eq!(value_of(pin(&state, "0").unwrap()), kept);

	// The same Item Task continues after a lost Pod or a held judgment.
	events.push(accept(
		&mut state,
		settle(0, task(0, 1), Outcome::Retry("pod lost".into())),
	));
	assert_eq!(state.queues["q"].state.items["0"].status, Status::Pending);
	assert_eq!(value_of(pin(&state, "0").unwrap()), kept);
	events.push(accept(&mut state, readmit(1, task(0, 1))));
	for held in [true, false] {
		events.push(accept(
			&mut state,
			Change::JudgmentHold {
				cause: None,
				queue: "q".into(),
				item: "0".into(),
				task: task(0, 1),
				held,
				cause: None,
			},
		));
		assert_eq!(value_of(pin(&state, "0").unwrap()), kept);
	}

	events.push(accept(
		&mut state,
		settle(0, task(0, 1), Outcome::CapacityReturned),
	));
	assert!(pin(&state, "0").is_none());
	events.push(accept(&mut state, dispatch_with(0, task(0, 2), false)));
	// The number is reused, but the Item Task names a new attempt.
	assert_eq!(state.queues["q"].state.items["0"].attempts, 1);
	let second = pin(&state, "0").unwrap();
	assert_eq!((second.item_task_id, second.revision), (task(0, 2), 2));
	assert_eq!(second.playbook_instructions["d"], "Read once");
	assert_eq!(second.bindings["d"].agent.version, "2.0.0");

	let rows: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	assert_eq!(value(&fold(&rows).unwrap()), value(&state));
}

fn value_of(pin: &PinnedRevision) -> Value {
	serde_json::to_value(pin).unwrap()
}

/// Every order of dispatch, reapply, retry, hold, capacity return and end.
#[derive(Clone, Debug)]
struct Pinning {
	state: State,
	broken: Option<&'static str>,
}

impl Pinning {
	fn signature(&self) -> impl Hash + PartialEq {
		let queue = &self.state.queues["q"];
		let items: Vec<_> = queue
			.state
			.items
			.iter()
			.map(|(id, row)| {
				(
					row.status as u8,
					row.attempts,
					row.capacity_returns,
					row.judgment_hold,
					pin(&self.state, id).map(|pin| pin.revision),
				)
			})
			.collect();
		(items, self.state.revision, self.broken)
	}
}
impl PartialEq for Pinning {
	fn eq(&self, other: &Self) -> bool {
		self.signature() == other.signature()
	}
}
impl Hash for Pinning {
	fn hash<H: Hasher>(&self, h: &mut H) {
		self.signature().hash(h)
	}
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
	Dispatch,
	/// A non-plan apply, which writes the prior inputs again.
	Preserve,
	/// A plan apply whose inputs differ from the started Subnode's.
	SetOther,
	Retry(usize),
	Readmit(usize),
	Hold(usize, bool),
	CapacityReturn(usize),
	End(usize, bool),
}

struct PinModel;
impl Model for PinModel {
	type State = Pinning;
	type Action = Act;

	fn init_states(&self) -> Vec<Pinning> {
		let mut state = State::default();
		accept(&mut state, apply(&sourced()));
		accept(&mut state, enqueue_source(2));
		vec![Pinning {
			state,
			broken: None,
		}]
	}

	fn actions(&self, world: &Pinning, out: &mut Vec<Act>) {
		let queue = &world.state.queues["q"].state;
		if next_dispatch(&world.state).is_some() {
			out.push(Act::Dispatch);
		}
		if world.state.revision < 3 {
			out.push(Act::Preserve);
		}
		out.push(Act::SetOther);
		for (k, row) in queue.items.values().enumerate() {
			match row.status {
				Status::Running => {
					out.extend([Act::Hold(k, true), Act::End(k, true), Act::End(k, false)]);
					if row.attempts < 2 {
						out.push(Act::Retry(k));
					}
					if row.capacity_returns < 1 {
						out.push(Act::CapacityReturn(k));
					}
				}
				Status::Pending if row.judgment_hold && !queue.window_full() => {
					out.push(Act::Hold(k, false));
				}
				Status::Pending if k == 0 && row.child_task_id.is_some() => {
					out.push(Act::Readmit(k));
				}
				_ => {}
			}
		}
	}

	fn next_state(&self, old: &Pinning, act: Act) -> Option<Pinning> {
		let mut world = old.clone();
		let row = |k: usize| &old.state.queues["q"].state.items[&k.to_string()];
		let applied = old.state.topology.as_deref().unwrap();
		let change = match act {
			Act::Dispatch => {
				let Some(Change::ItemDispatched { item, .. }) = next_dispatch(&old.state) else {
					unreachable!()
				};
				// A capacity return reuses the attempt number, never the Task.
				let fresh = Uuid::from_u128(1_000 + old.state.used_tasks.len() as u128);
				dispatch_with(item.parse().unwrap(), fresh, false)
			}
			Act::Preserve => apply(applied),
			Act::SetOther => {
				let mut other = applied.clone();
				other.confirmed_inputs.pop();
				apply(&other)
			}
			Act::Retry(k) => settle(
				k,
				row(k).child_task_id.unwrap(),
				Outcome::Retry("retry".into()),
			),
			Act::Readmit(k) => readmit(row(k).attempts, row(k).child_task_id.unwrap()),
			Act::Hold(k, held) => Change::JudgmentHold {
				cause: None,
				queue: "q".into(),
				item: k.to_string(),
				task: row(k).child_task_id.unwrap(),
				held,
				cause: None,
			},
			Act::CapacityReturn(k) => {
				settle(k, row(k).child_task_id.unwrap(), Outcome::CapacityReturned)
			}
			Act::End(k, completed) => settle(
				k,
				row(k).child_task_id.unwrap(),
				if completed {
					done()
				} else {
					Outcome::Failed("failed".into())
				},
			),
		};
		let (_, refused) = step(&mut world.state, change);
		if refused.is_some() != (act == Act::SetOther) {
			world.broken = Some("only a change of the confirmed inputs is refused");
		}
		if world.state.confirmed_inputs() != old.state.confirmed_inputs() {
			world.broken = Some("the confirmed inputs changed after the start");
		}
		for (id, row) in &world.state.queues["q"].state.items {
			let (prior, next) = (pin(&old.state, id), pin(&world.state, id));
			if next.map(|pin| pin.item_task_id) != row.child_task_id {
				world.broken = Some("a pin exists without its attempt, or the reverse");
			}
			let Some(next) = next else { continue };
			match prior {
				Some(prior) if prior.item_task_id == next.item_task_id => {
					if value_of(prior) != value_of(next) {
						world.broken = Some("an attempt moved to another revision");
					}
				}
				_ if act != Act::Dispatch => {
					world.broken = Some("only a dispatch pins a revision");
				}
				_ if next.revision != world.state.revision => {
					world.broken = Some("a new attempt pinned an old revision");
				}
				_ => {}
			}
		}
		Some(world)
	}

	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always("pins_follow_their_item_task", |_, world| {
				world.broken.is_none()
			}),
			Property::<Self>::sometimes("a_new_attempt_repins_after_a_reapply", |_, world| {
				world.state.queues["q"].state.items.values().any(|row| {
					row.capacity_returns == 1
						&& pin(&world.state, &row.item_id).is_some_and(|pin| pin.revision == 3)
				})
			}),
			Property::<Self>::sometimes("an_attempt_outlives_two_reapplies", |_, world| {
				world.state.revision == 3
					&& pin(&world.state, "0").is_some_and(|pin| pin.revision == 1)
			}),
		]
	}
}

#[test]
fn bounded_pin_model() {
	let checker = PinModel.checker().spawn_bfs().join();
	eprintln!("Pins: {} distinct states", checker.unique_state_count());
	checker.assert_properties();
}
