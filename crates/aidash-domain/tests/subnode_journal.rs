#[path = "subnode_journal/model.rs"]
mod model;

use aidash_domain::topology::{
	self, QueueItemSpec, journal::*, work_queue::QueueItemStatus as Status,
};
use chrono::DateTime;
use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

fn command(state: &State, change: Change) -> Command {
	let actor = match &change {
		Change::Routed(Route::Asked { from, .. } | Route::Answered { from, .. }) => Some(from),
		Change::Enqueued { waiter, .. } => waiter.as_ref(),
		_ => None,
	};
	Command {
		sender_task: actor.and_then(|id| state.members.get(id)).map(|m| m.task),
		expected_sequence: state.sequence,
		cause: state.sequence.checked_sub(1).map(|_| state.sequence),
		dedup_key: format!("event-{}", state.sequence + 1),
		trace_id: Uuid::from_u128(42),
		at: DateTime::UNIX_EPOCH,
		change,
	}
}
fn step(state: &mut State, change: Change) -> (Event, Option<Refusal>) {
	let (event, reason) = match decide(state, command(state, change)).unwrap() {
		Decision::Accepted { event, .. } => (event, None),
		Decision::Refused { event, reason } => (event, Some(reason)),
		Decision::Duplicate => panic!("fresh command reported duplicate"),
	};
	state.apply(&event).unwrap();
	(event, reason)
}
fn accept(state: &mut State, change: Change) -> Event {
	let (e, reason) = step(state, change);
	assert_eq!(reason, None);
	e
}
fn setup(count: usize) -> (State, Vec<Event>) {
	let members = ["a", "b", "c", "d"];
	let agents = members.map(|id| json!({"id":id,"agent":"worker@1.0.0","why":"review"}));
	let links = members[1..]
		.iter()
		.map(|id| {
			json!({
				"id":format!("a-{id}"), "participants":["a",id], "writers":["a",id],
				"ask":[["a",id]], "pass":[], "why":"review"
			})
		})
		.collect::<Vec<_>>();
	let topology = json!({
		"participants":agents,
		"shape":{"star":{"hub":"a","spokes":["b","c",{"queue":"q","body":{"one":"d","why":"review"}}]},"why":"review"},
		"threads":links, "entry_points":["a"], "exit_points":["a"], "why_entry_exit":"review",
		"load_balancing":[{"queue":"q","completion_criteria":"reviewed","why":"review"}]
	});
	let doc = topology::parse(&topology.to_string(), &topology::STAGE_THREE).unwrap();
	let mut state = State::default();
	let mut events = vec![accept(
		&mut state,
		Change::TopologyApplied(Box::new(AppliedTopology {
			document: doc,
			conductor: Uuid::nil(),
			links: BTreeMap::new(),
			limits: BTreeMap::new(),
			bindings: BTreeMap::new(),
		})),
	)];
	for (idx, id) in members.iter().enumerate() {
		events.push(accept(
			&mut state,
			Change::ParticipantJoined {
				participant: id.to_string(),
				task: Uuid::from_u128(10 + idx as u128),
			},
		));
	}
	events.push(accept(&mut state, enqueue(0, count)));
	(state, events)
}
fn enqueue(first: usize, count: usize) -> Change {
	Change::Enqueued {
		queue: "q".into(),
		waiter: Some("a".into()),
		wave: None,
		items: (first..first + count)
			.map(|i| QueueItemSpec {
				item_id: i.to_string(),
				instruction: "review".into(),
				inputs: vec![],
				completion_criteria: None,
			})
			.collect(),
	}
}
fn task(item: usize, attempt: u32) -> Uuid {
	Uuid::from_u128(100 + 10 * item as u128 + u128::from(attempt))
}
fn take(s: &State) -> Change {
	let tasks = s.queues["q"]
		.state
		.items
		.values()
		.filter(|i| i.status == Status::Pending)
		.take(
			(s.queues["q"].state.scaler.effective_limit() as usize)
				.saturating_sub(s.queues["q"].state.running_count()),
		)
		.map(|i| {
			(
				i.item_id.clone(),
				task(i.item_id.parse().unwrap(), i.attempts + 1),
			)
		})
		.collect();
	Change::Taken {
		queue: "q".into(),
		tasks,
		budget_refused: false,
	}
}
fn settle(i: usize, task: Uuid, outcome: Outcome) -> Change {
	Change::Settled {
		queue: "q".into(),
		item: i.to_string(),
		task,
		outcome,
	}
}
fn done() -> Outcome {
	Outcome::Completed {
		summary: Some("reviewed".into()),
		acp: None,
	}
}
fn stop(scope: Stop) -> Change {
	Change::Stopped {
		scope,
		reason: "cancel".into(),
	}
}
fn item_scope(i: usize) -> Stop {
	Stop::Item {
		queue: "q".into(),
		item: i.to_string(),
	}
}
fn value(state: &State) -> Value {
	serde_json::to_value(state).unwrap()
}

proptest! {
	#[test]
	fn ended_work_never_returns_and_redo_requires_a_new_task(i in 0usize..3, cancelled in any::<bool>()) {
		let (mut s,_) = setup(3);
		let batch=take(&s); accept(&mut s,batch);
		accept(&mut s,if cancelled {stop(item_scope(i))} else {settle(i,task(i,1),done())});
		let (_,reason)=step(&mut s,settle(i,task(i,1),Outcome::Retry("late".into())));
		prop_assert_eq!(reason,Some(Refusal::Ended));
		accept(&mut s,enqueue(3,1));
		let mut redo=take(&s);
		if let Change::Taken{tasks,..}=&mut redo {tasks.insert("3".into(),task(i,1));}
		prop_assert_eq!(step(&mut s,redo).1,Some(Refusal::DuplicateTask));
		let fresh=take(&s); accept(&mut s,fresh);
		prop_assert_eq!(s.queues["q"].state.items["3"].child_task_id,Some(task(3,1)));
	}

	#[test]
	fn one_holder_and_stale_holder_write_refused(i in 0usize..3, fail in any::<bool>()) {
		let (mut s,_) = setup(3);
		let batch=take(&s); accept(&mut s,batch);
		accept(&mut s,settle(i,task(i,1),Outcome::Retry("retry".into())));
		let batch=take(&s); accept(&mut s,batch);
		let (_,reason)=step(&mut s,settle(i,task(i,1),if fail {Outcome::Failed("old".into())} else {done()}));
		prop_assert_eq!(reason,Some(Refusal::StaleHolder));
		let item=&s.queues["q"].state.items[&i.to_string()];
		prop_assert_eq!((item.status,item.child_task_id),(Status::Running,Some(task(i,2))));
		accept(&mut s,settle(i,task(i,2),done()));
	}

	#[test]
	fn parent_stop_stops_every_descendant(completed in 0usize..3,i in 0usize..3) {
		let (mut s,_) = setup(3);
		let batch=take(&s); accept(&mut s,batch);
		for k in 0..completed {accept(&mut s,settle(k,task(k,1),done()));}
		accept(&mut s,stop(Stop::Parent));
		prop_assert!(s.members.values().all(|m|m.stopped));
		prop_assert!(s.queues["q"].state.stopped);
		for k in 0..3 {prop_assert_eq!(s.queues["q"].state.items[&k.to_string()].status,if k<completed {Status::Completed} else {Status::Cancelled});}
		prop_assert_eq!(step(&mut s,settle(i,task(i,1),done())).1,Some(Refusal::Stopped));
		prop_assert_eq!(step(&mut s,enqueue(3,1)).1,Some(Refusal::Stopped));
	}

	#[test]
	fn finished_exactly_when_all_items_ended(order in prop::collection::vec((0usize..3,any::<bool>()),1..20)) {
		let (mut s,_)=setup(3);
		let batch=take(&s); accept(&mut s,batch);
		let mut ended=[false;3];
		for (i,cancel) in order.into_iter().chain((0..3).map(|i|(i,false))) {
			step(&mut s,if cancel {stop(item_scope(i))} else {settle(i,task(i,1),done())});
			ended[i]=true;
			prop_assert_eq!(s.finished(),ended.iter().all(|x|*x));
		}
	}

	#[test]
	fn duplicate_delivery_is_idempotent(order in prop::collection::vec(0usize..3,1..15),duplicate in 0usize..100) {
		let (mut s,mut events)=setup(3);
		let batch=take(&s); events.push(accept(&mut s,batch));
		for i in order {events.push(step(&mut s,settle(i,task(i,1),done())).0);}
		let expected=value(&s);
		let index=duplicate%events.len();
		events.push(events[index].clone());
		prop_assert_eq!(value(&fold(&events).unwrap()),expected);
	}
}

#[test]
fn admission_and_serialized_replay_use_the_applied_topology() {
	let (mut s, mut events) = setup(1);
	events.push(accept(
		&mut s,
		Change::Routed(Route::HandedOff {
			text: "review".into(),
		}),
	));
	let denied = Change::Routed(Route::Asked {
		from: "a".into(),
		to: "c".into(),
		thread: "a-b".into(),
		text: "question".into(),
	});
	let (refused, reason) = step(&mut s, denied);
	assert_eq!(reason, Some(Refusal::Unlinked));
	events.push(refused);
	let ask = Change::Routed(Route::Asked {
		from: "a".into(),
		to: "b".into(),
		thread: "a-b".into(),
		text: "question".into(),
	});
	let Decision::Accepted { event, notices } = decide(&s, command(&s, ask)).unwrap() else {
		panic!("linked ask was refused")
	};
	assert_eq!(notices[0].recipient.as_deref(), Some("b"));
	assert_eq!(notices[0].messages, ["question"]);
	s.apply(&event).unwrap();
	events.push(event);
	let stored: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	assert_eq!(value(&fold(&stored).unwrap()), value(&s));
	assert!(!s.finished());
	let mut unresolved = s.topology.clone().unwrap();
	if let topology::Participant::Agent { agent, .. } = &mut unresolved.document.participants[0] {
		*agent = "worker@latest".into();
	}
	assert_eq!(
		step(&mut s, Change::TopologyApplied(unresolved)).1,
		Some(Refusal::UnresolvedVersion)
	);
}

#[test]
fn replacement_refuses_the_old_member_task_even_at_the_current_sequence() {
	let (mut s, _) = setup(1);
	let old = s.members["b"].task;
	accept(
		&mut s,
		Change::ParticipantLeft {
			participant: "b".into(),
		},
	);
	accept(
		&mut s,
		Change::ParticipantJoined {
			participant: "b".into(),
			task: Uuid::from_u128(77),
		},
	);
	accept(
		&mut s,
		Change::Routed(Route::HandedOff {
			text: "review".into(),
		}),
	);
	accept(
		&mut s,
		Change::Routed(Route::Asked {
			from: "a".into(),
			to: "b".into(),
			thread: "a-b".into(),
			text: "review".into(),
		}),
	);
	let answer = Change::Routed(Route::Answered {
		from: "b".into(),
		node_task: None,
		text: "done".into(),
	});
	let mut stale = command(&s, answer.clone());
	stale.sender_task = Some(old);
	assert!(matches!(
		decide(&s, stale),
		Ok(Decision::Refused {
			reason: Refusal::StaleHolder,
			..
		})
	));
	accept(&mut s, answer);
}

#[test]
fn participant_stop_cancels_its_queued_children_and_preserves_finished_results() {
	let (mut state, _) = setup(3);
	let batch = take(&state);
	accept(&mut state, batch);
	accept(&mut state, settle(0, task(0, 1), done()));
	accept(&mut state, stop(Stop::Participant("a".into())));
	let queue = &state.queues["q"].state;
	assert_eq!(queue.items["0"].status, Status::Completed);
	assert_eq!(queue.items["1"].status, Status::Cancelled);
	assert_eq!(queue.items["2"].status, Status::Cancelled);
	assert!(!state.members["b"].stopped);
	assert!(state.finished());
}
