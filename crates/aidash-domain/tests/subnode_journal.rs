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
		Change::Routed(
			Route::Asked { from, .. }
			| Route::Passed { from, .. }
			| Route::Answered { from, .. }
			| Route::PlanProposed { from, .. },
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
	setup_members(count, &["a", "b", "c", "d"])
}

fn setup_members(count: usize, members: &[&str]) -> (State, Vec<Event>) {
	let agents = members
		.iter()
		.map(|id| json!({"id":id,"agent":"worker@1.0.0","why":"review"}))
		.collect::<Vec<_>>();
	let mut links = members[1..]
		.iter()
		.filter(|id| **id != "d")
		.map(|id| {
			json!({
				"id":format!("a-{id}"), "participants":["a",id], "writers":["a",id],
				"ask":[["a",id]], "pass":[], "why":"review"
			})
		})
		.collect::<Vec<_>>();
	for (from, to) in [("a", "d"), ("d", "c")] {
		links.push(json!({
			"id":format!("{from}-{to}"), "participants":[from, to], "writers":[from,to],
			"ask":[], "pass":[[from,to]], "why":"review"
		}));
	}
	let topology = json!({
		"participants":agents,
		"threads":links, "entry_points":["a"], "exit_points":["a","c"], "why_entry_exit":"review",
		"load_balancing":[{"queue":"q","members":["d"],"completion_criteria":"reviewed","why":"review"}]
	});
	let (mut state, mut events) = start_team(topology, members);
	if count != 0 {
		events.push(accept(&mut state, enqueue(0, count)));
	}
	(state, events)
}

fn start_team(topology: Value, members: &[&str]) -> (State, Vec<Event>) {
	let doc = topology::parse(&topology.to_string(), &topology::ALL_PARTICIPANTS).unwrap();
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
				evidence_requirements: vec![],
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

fn dispatch(item: usize) -> Change {
	dispatch_with(item, task(item, 1), false)
}

fn dispatch_with(item: usize, child: Uuid, budget_refused: bool) -> Change {
	serde_json::from_value(json!({"item_dispatched":{
		"queue":"q", "item":item.to_string(), "task":child, "budget_refused":budget_refused
	}}))
	.unwrap()
}

#[test]
fn single_dispatch_replays_across_the_batch_boundary_and_rechecks_the_window() {
	let (mut state, mut events) = setup(2);
	let legacy = take(&state);
	events.push(accept(&mut state, legacy));
	events.push(accept(&mut state, settle(0, task(0, 1), done())));
	events.push(accept(&mut state, settle(1, task(1, 1), done())));
	events.push(accept(&mut state, enqueue(2, 3)));
	events.push(accept(&mut state, dispatch(2)));
	let queue = &state.queues["q"].state;
	assert_eq!(queue.running_count(), 1);
	assert_eq!(queue.items["2"].child_task_id, Some(task(2, 1)));
	assert_eq!(queue.items["2"].attempts, 1);
	for id in ["3", "4"] {
		assert_eq!(queue.items[id].status, Status::Pending);
		assert_eq!(queue.items[id].child_task_id, None);
		assert_eq!(queue.items[id].attempts, 0);
	}
	events.push(accept(
		&mut state,
		Change::LimitChanged {
			queue: "q".into(),
			limit: Some(1),
		},
	));
	let (refused, reason) = step(&mut state, dispatch(3));
	assert!(matches!(reason, Some(Refusal::Invalid(_))));
	events.push(refused);
	assert_eq!(state.queues["q"].state.items["3"].attempts, 0);
	events.push(accept(&mut state, settle(2, task(2, 1), done())));
	events.push(accept(&mut state, dispatch(3)));
	let serialized = serde_json::to_vec(&events).unwrap();
	let rows: Vec<Event> = serde_json::from_slice(&serialized).unwrap();
	assert_eq!(value(&fold(&rows).unwrap()), value(&state));
}

#[test]
fn single_dispatch_cannot_skip_the_first_item_or_weaken_a_legacy_batch() {
	let (mut state, mut events) = setup(3);
	let mut invalid_batch = take(&state);
	let Change::Taken { tasks, .. } = &mut invalid_batch else {
		unreachable!()
	};
	assert!(tasks.len() > 1);
	tasks.pop_last();
	let before = value(&state);
	let mut event = accept(&mut state, dispatch(0));
	let mut replay = fold(&events).unwrap();
	for invalid in [invalid_batch, dispatch(1)] {
		event.change = invalid;
		assert!(matches!(replay.apply(&event), Err(Refusal::Invalid(_))));
		assert_eq!(value(&replay), before);
	}
	events.push(event);
	assert!(matches!(fold(&events), Err(Refusal::Invalid(_))));
}

#[test]
fn single_dispatch_rechecks_order_task_identity_budget_and_capacity_across_waves() {
	let (mut state, mut events) = setup(0);
	// The first wave sizes the initial window. Leave room for a second start.
	events.push(accept(&mut state, enqueue(8, 2)));
	events.push(accept(&mut state, enqueue(1, 1)));
	assert_eq!(state.queues["q"].state.scaler.effective_limit(), 2);
	let (refusal, reason) = step(&mut state, dispatch(8));
	assert!(matches!(reason, Some(Refusal::Invalid(_))));
	events.push(refusal);
	events.push(accept(&mut state, dispatch(1)));

	let (refusal, reason) = step(&mut state, dispatch_with(8, task(1, 1), false));
	assert_eq!(reason, Some(Refusal::DuplicateTask));
	events.push(refusal);
	let (refusal, reason) = step(&mut state, dispatch_with(8, task(8, 1), true));
	assert!(matches!(reason, Some(Refusal::Invalid(_))));
	events.push(refusal);

	for waiting in [true, false] {
		events.push(accept(
			&mut state,
			Change::Evaluated {
				queue: "q".into(),
				signals: topology::work_queue::ScalingSignals {
					responses: 0,
					congestion: None,
					window_full: false,
				},
				capacity_waiting: waiting,
			},
		));
		let (event, reason) = step(&mut state, dispatch(8));
		if waiting {
			assert!(matches!(reason, Some(Refusal::Invalid(_))));
			assert_eq!(state.queues["q"].state.items["8"].attempts, 0);
		} else {
			assert_eq!(reason, None);
			assert_eq!(state.queues["q"].state.running_count(), 2);
			assert_eq!(state.queues["q"].state.items["8"].attempts, 1);
		}
		events.push(event);
	}
	assert_eq!(value(&fold(&events).unwrap()), value(&state));
}

#[test]
fn playbook_replay_keeps_only_the_instructions_still_due() {
	let (mut state, mut events) = setup(0);
	events.push(accept(
		&mut state,
		Change::PlaybookInstructions {
			instructions: [
				("a".into(), "Review".into()),
				("d".into(), "Check each item".into()),
			]
			.into(),
		},
	));
	events.push(accept(
		&mut state,
		Change::PlaybookInstructionDelivered {
			participant: "a".into(),
		},
	));
	let serialized = serde_json::to_vec(&events).unwrap();
	let rows: Vec<Event> = serde_json::from_slice(&serialized).unwrap();
	let mut replay = fold(&rows).unwrap();
	assert_eq!(
		replay.playbook_instructions,
		[("d".into(), "Check each item".into())].into()
	);
	assert_eq!(
		step(
			&mut replay,
			Change::PlaybookInstructionDelivered {
				participant: "a".into()
			}
		)
		.1,
		Some(Refusal::StaleHolder)
	);
	accept(
		&mut replay,
		Change::PlaybookInstructions {
			instructions: BTreeMap::new(),
		},
	);
	assert!(replay.playbook_instructions.is_empty());
}

#[test]
fn a_capacity_return_replays_without_spending_an_attempt_or_reusing_the_task() {
	let (mut state, mut events) = setup(1);
	let batch = take(&state);
	events.push(accept(&mut state, batch));
	let outcome = serde_json::from_value(json!("capacity_returned")).unwrap();
	let returned = accept(&mut state, settle(0, task(0, 1), outcome));
	events.extend([returned.clone(), returned]);
	let mut replayed = fold(&events).unwrap();
	assert_eq!(value(&state), value(&replayed));
	let item = &replayed.queues["q"].state.items["0"];
	assert_eq!(item.status, Status::Pending);
	assert_eq!(item.attempts, 0);
	assert_eq!(item.capacity_returns, 1);
	assert_eq!(item.child_task_id, None);
	let old = take(&replayed);
	assert_eq!(step(&mut replayed, old).1, Some(Refusal::DuplicateTask));
	accept(
		&mut replayed,
		Change::Taken {
			queue: "q".into(),
			tasks: BTreeMap::from([("0".into(), task(0, 2))]),
			budget_refused: false,
		},
	);
	accept(&mut replayed, settle(0, task(0, 2), done()));
	assert_eq!(replayed.queues["q"].state.items["0"].attempts, 1);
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
fn breaking_a_loop_at_an_exit_point_replays_the_return() {
	let topology = json!({
		"participants":[
			{"id":"a","agent":"worker@1.0.0","why":"draft"},
			{"id":"b","agent":"worker@1.0.0","why":"review"},
		],
		"threads":[{
			"id":"draft", "participants":["a","b"], "writers":["a","b"],
			"ask":[], "pass":[["a","b"],["b","a"]],
			"back":[{"pair":["b","a"],"rounds":1,"control":"break_continue"}],
			"why":"revise on request",
		}],
		"entry_points":["a"], "exit_points":["b"], "why_entry_exit":"review",
	});
	let (mut s, mut events) = start_team(topology, &["a", "b"]);
	events.push(accept(
		&mut s,
		Change::Routed(Route::HandedOff {
			text: "review".into(),
		}),
	));
	let pass = |from: &str, choice| {
		Change::Routed(Route::Passed {
			from: from.into(),
			text: "draft".into(),
			choice,
			max_rounds: 1,
		})
	};
	events.push(accept(&mut s, pass("a", None)));
	let mut end = command(&s, pass("b", Some(topology::team::LoopChoice::Break)));
	end.at = DateTime::from_timestamp(60, 0).unwrap();
	let Decision::Accepted { event, notices } = decide(&s, end).unwrap() else {
		panic!("exit point could not return")
	};
	assert_eq!(notices[0].recipient, None);
	let returned_at = event.at;
	events.push(event);
	let stored: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	let replayed = fold(&stored).unwrap();
	assert!(replayed.members["b"].returned);
	assert_eq!(replayed.last_change_at, Some(returned_at));
	assert!(replayed.finished());
}

fn queue_attempt(s: &mut State, events: &mut Vec<Event>, i: usize) -> Change {
	events.push(accept(
		s,
		Change::Routed(Route::HandedOff {
			text: "review".into(),
		}),
	));
	let source = s.members["a"].task;
	events.push(accept(
		s,
		Change::Routed(Route::Passed {
			from: "a".into(),
			text: format!("draft {i}"),
			choice: None,
			max_rounds: 1,
		}),
	));
	events.push(accept(
		s,
		Change::QueuePassEnqueued {
			queue: "q".into(),
			holder: "d".into(),
			item: QueueItemSpec {
				item_id: i.to_string(),
				instruction: format!("draft {i}"),
				inputs: vec![],
				completion_criteria: None,
				evidence_requirements: vec![],
			},
			source,
		},
	));
	let batch = take(s);
	events.push(accept(s, batch));
	Change::QueuePassRecorded {
		queue: "q".into(),
		item: i.to_string(),
		task: task(i, 1),
		pass: topology::work_queue::QueuePass {
			choice: None,
			content: "done".into(),
		},
		max_rounds: 1,
	}
}

#[test]
fn queued_pass_routes_only_after_its_own_attempt_settles() {
	let (mut s, mut events) = setup(0);
	let pass = queue_attempt(&mut s, &mut events, 0);
	let mut forged = command(&s, pass.clone());
	forged.sender_task = Some(s.members["a"].task);
	assert!(matches!(
		decide(&s, forged),
		Ok(Decision::Refused {
			reason: Refusal::StaleHolder,
			..
		})
	));
	events.push(accept(&mut s, pass));
	let delivery = Change::QueueDelivered {
		queue: "q".into(),
		item: "0".into(),
		content: "manifest".into(),
		max_rounds: 1,
	};
	assert!(matches!(
		decide(&s, command(&s, delivery.clone())),
		Ok(Decision::Refused {
			reason: Refusal::StaleHolder,
			..
		})
	));
	events.push(accept(&mut s, settle(0, task(0, 1), done())));
	let Decision::Accepted { event, notices } = decide(&s, command(&s, delivery)).unwrap() else {
		panic!("completed item was refused")
	};
	assert_eq!(notices[0].recipient.as_deref(), Some("c"));
	assert_eq!(notices[0].messages, ["manifest"]);
	s.apply(&event).unwrap();
	events.push(event);
	assert!(!s.work.holds_item("d", "0"));
	events.push(accept(
		&mut s,
		Change::Routed(Route::Answered {
			request_id: None,
			from: "c".into(),
			text: "done".into(),
			node_task: None,
		}),
	));
	assert!(s.finished());
	let stored: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	assert_eq!(value(&fold(&stored).unwrap()), value(&s));
}

#[test]
fn queued_pass_hold_counts_delivered_text_across_distinct_manifests() {
	let (mut s, mut events) = setup(0);
	for i in 0..3 {
		let pass = queue_attempt(&mut s, &mut events, i);
		events.push(accept(&mut s, pass));
		assert!(s.send_holds.is_empty());
		events.push(accept(&mut s, settle(i, task(i, 1), done())));
		events.push(accept(
			&mut s,
			Change::QueueDelivered {
				queue: "q".into(),
				item: i.to_string(),
				content: format!("manifest {i}"),
				max_rounds: 1,
			},
		));
		events.push(accept(
			&mut s,
			Change::Routed(Route::Answered {
				request_id: None,
				from: "c".into(),
				text: format!("reviewed {i}"),
				node_task: None,
			}),
		));
	}
	let replayed = fold(&events).unwrap();
	assert_eq!(
		replayed.send_holds["d"].reason,
		HoldReason::IdenticalSends {
			recipient: "c".into(),
			kind: "pass".into(),
			count: 3,
		}
	);
	let pass = queue_attempt(&mut s, &mut events, 3);
	assert_eq!(step(&mut s, pass).1, Some(Refusal::SendHeld));
}

#[test]
fn queued_node_reply_before_dispatch_ack_is_final_on_replay() {
	let target =
		aidash_domain::nodes::NodeAddress::parse("aidash://peer/brave-otter-k3m9q2xa").unwrap();
	let topology = json!({
		"participants":[{"id":"remote","node":target,"why":"review"}],
		"threads":[], "entry_points":["remote"], "exit_points":["remote"], "why_entry_exit":"review",
	});
	let (mut s, mut events) = start_team(topology, &[]);
	events.push(accept(
		&mut s,
		Change::Routed(Route::HandedOff {
			text: "review".into(),
		}),
	));
	events.push(accept(
		&mut s,
		Change::NodeDelivery {
			key: "delivery".into(),
			delivery: Some(Box::new(PendingNode::Notice {
				seat: "remote".into(),
				target: target.clone(),
				content: "review".into(),
			})),
		},
	));
	assert!(s.work.holds_item("remote", "delivery"));
	let mut closed = s.clone();
	accept(
		&mut closed,
		Change::QueuesClosed {
			reason: "closed".into(),
		},
	);
	assert!(closed.pending_nodes.is_empty());
	let task = task(0, 1);
	let bind = |key: &str| {
		Change::Routed(Route::NodeBound {
			participant: "remote".into(),
			task,
			queue_key: Some(key.into()),
		})
	};
	assert!(matches!(
		decide(&s, command(&s, bind("wrong"))),
		Ok(Decision::Refused { .. })
	));
	events.push(accept(&mut s, bind("delivery")));
	let dispatch = |version: &str| Change::NodeDelivery {
		key: "delivery".into(),
		delivery: Some(Box::new(PendingNode::Dispatch {
			task,
			target: target.clone(),
			model: None,
			agent: aidash_domain::registry::EntityRef {
				id: "worker".into(),
				version: version.into(),
			},
		})),
	};
	assert!(matches!(
		decide(&s, command(&s, dispatch("latest"))),
		Ok(Decision::Refused {
			reason: Refusal::UnresolvedVersion,
			..
		})
	));
	events.push(accept(&mut s, dispatch("1.0.0")));
	assert!(matches!(
		s.pending_nodes["delivery"],
		PendingNode::Dispatch { .. }
	));
	events.push(accept(
		&mut s,
		Change::Routed(Route::Answered {
			request_id: None,
			from: "remote".into(),
			text: "done".into(),
			node_task: Some(task),
		}),
	));
	assert!(s.pending_nodes.is_empty());
	assert!(s.finished());
	let stored: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	assert_eq!(value(&fold(&stored).unwrap()), value(&s));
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
		request_id: None,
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

fn proposal(text: &str) -> Change {
	Change::Routed(Route::PlanProposed {
		from: "a".into(),
		proposal: Uuid::new_v4(),
		reason: text.into(),
	})
}

#[test]
fn send_hold_counts_matching_content_and_releases_only_for_a_person() {
	let (mut state, mut events) = setup(0);
	for text in ["repeat", "different", "  repeat ", "repeat\n"] {
		events.push(accept(&mut state, proposal(text)));
	}
	let third = events.last().unwrap();
	assert!(matches!(
		third.send_hold.as_ref().unwrap().reason,
		HoldReason::IdenticalSends { count: 3, .. }
	));
	let hold = third.sequence;
	let (event, refusal) = step(&mut state, proposal("unrelated"));
	assert_eq!(refusal, Some(Refusal::SendHeld));
	events.push(event);
	let (event, refusal) = step(
		&mut state,
		Change::SendHoldLifted {
			hold,
			by: LiftBy::Agent,
		},
	);
	assert_eq!(refusal, Some(Refusal::PersonRequired));
	events.push(event);
	events.push(accept(
		&mut state,
		Change::SendHoldLifted {
			hold,
			by: LiftBy::Person {
				subject: "alice".into(),
			},
		},
	));
	assert!(state.send_holds.is_empty());
	for _ in 0..2 {
		events.push(accept(&mut state, proposal("repeat")));
		assert!(state.send_holds.is_empty());
	}
	events.push(accept(&mut state, proposal("repeat")));
	assert_eq!(fold(&events).unwrap().send_holds, state.send_holds);
}

#[test]
fn send_hold_finds_earlier_spenders_when_the_median_changes() {
	for order in [
		["a", "b", "c"],
		["a", "c", "b"],
		["b", "a", "c"],
		["b", "c", "a"],
		["c", "a", "b"],
		["c", "b", "a"],
	] {
		let (mut state, mut events) = setup(0);
		let cost = |participant: &str| Change::CostRecorded {
			participant: participant.into(),
			nanocredits: if participant == "a" { 100 } else { 1 },
		};
		for (index, id) in order.into_iter().enumerate() {
			let Decision::Accepted { event, notices } =
				decide(&state, command(&state, cost(id))).unwrap()
			else {
				panic!()
			};
			assert_eq!(notices.len(), usize::from(index == 2));
			state.apply(&event).unwrap();
			events.push(event);
		}
		assert_eq!(state.send_holds.len(), 1);
		let hold = state.send_holds["a"].id;
		assert_eq!(fold(&events).unwrap().send_holds, state.send_holds);
		assert_eq!(step(&mut state, proposal("new")).1, Some(Refusal::SendHeld));
		accept(
			&mut state,
			Change::SendHoldLifted {
				hold,
				by: LiftBy::Person {
					subject: "person".into(),
				},
			},
		);
		accept(&mut state, cost("d"));
		assert!(state.send_holds.is_empty());
		accept(&mut state, cost("a"));
		assert!(state.send_holds.contains_key("a"));
	}
}

#[test]
fn send_hold_records_each_new_outlier_when_one_charge_lowers_the_median() {
	let (mut state, mut events) = setup_members(0, &["a", "b", "c", "d", "e"]);
	let cost = |participant: &str, nanocredits| Change::CostRecorded {
		participant: participant.into(),
		nanocredits,
	};
	for (id, amount) in [("a", 100), ("b", 100), ("c", 1), ("d", 1)] {
		events.push(accept(&mut state, cost(id, amount)));
	}
	assert!(state.send_holds.is_empty());
	let Decision::Accepted { event, notices } =
		decide(&state, command(&state, cost("e", 1))).unwrap()
	else {
		panic!()
	};
	assert_eq!(notices.len(), 2);
	assert_eq!(event.additional_send_holds.len(), 1);
	state.apply(&event).unwrap();
	events.push(event);
	let first = state.send_holds["a"].id;
	let second = state.send_holds["b"].id;
	assert_ne!(first, second);
	events.push(accept(
		&mut state,
		Change::SendHoldLifted {
			hold: first,
			by: LiftBy::Person {
				subject: "person".into(),
			},
		},
	));
	assert!(!state.send_holds.contains_key("a"));
	assert_eq!(state.send_holds["b"].id, second);
	assert_eq!(fold(&events).unwrap().send_holds, state.send_holds);
}

#[test]
fn send_hold_uses_three_spending_participants_and_a_strict_threshold() {
	let (mut state, _) = setup(0);
	let cost = |participant: &str, nanocredits| Change::CostRecorded {
		participant: participant.into(),
		nanocredits,
	};
	accept(&mut state, cost("a", 49));
	accept(&mut state, cost("b", 10));
	accept(&mut state, cost("a", 1));
	assert!(state.send_holds.is_empty());
	accept(&mut state, cost("c", 10));
	accept(&mut state, cost("a", 0));
	assert!(
		state.send_holds.is_empty(),
		"exactly five times the median is accepted"
	);
	let event = accept(&mut state, cost("a", 1));
	let hold = event.send_hold.unwrap();
	assert_eq!(
		hold.reason,
		HoldReason::BudgetBurn {
			spend: 51,
			median_low: 10,
			median_high: 10,
			spending_participants: 3,
		}
	);
	accept(
		&mut state,
		Change::SendHoldLifted {
			hold: hold.id,
			by: LiftBy::Person {
				subject: "alice".into(),
			},
		},
	);
	assert!(state.send_holds.is_empty());
	assert!(accept(&mut state, cost("a", 1)).send_hold.is_some());
}

#[test]
fn send_hold_replacement_starts_without_the_previous_participants_hold() {
	let (mut state, _) = setup(0);
	for _ in 0..3 {
		accept(&mut state, proposal("repeat"));
	}
	assert!(state.send_holds.contains_key("a"));
	accept(
		&mut state,
		Change::ParticipantLeft {
			participant: "a".into(),
		},
	);
	accept(
		&mut state,
		Change::ParticipantJoined {
			participant: "a".into(),
			task: Uuid::new_v4(),
		},
	);
	assert!(state.send_holds.is_empty());
	assert!(accept(&mut state, proposal("repeat")).send_hold.is_none());
}

proptest! {
	#[test]
	fn send_hold_refuses_every_send_from_a_held_participant(texts in prop::collection::vec(any::<String>(), 1..20)) {
		let (mut state, _) = setup(0);
		for _ in 0..3 {
			accept(&mut state, proposal("repeat"));
		}
		for text in texts {
			let (_, refusal) = step(&mut state, proposal(&text));
			prop_assert_eq!(refusal, Some(Refusal::SendHeld));
		}
	}
}

#[test]
fn replay_keeps_distinct_waves_and_item_work_across_interleaved_updates() {
	use topology::work_queue::execution::ItemExecution;
	let (mut state, mut events) = setup_members(0, &["a", "b", "c", "d"]);
	for idx in 0..2 {
		let mut submit = enqueue(idx, 1);
		if let Change::Enqueued { wave, .. } = &mut submit {
			*wave = Some("OCR".into());
		}
		events.push(accept(&mut state, submit));
	}
	let batch = take(&state);
	events.push(accept(&mut state, batch));
	for id in ["1", "0"] {
		let mut delta = state.queues["q"].clone();
		let mut exec = ItemExecution::new(id, 1, delta.state.items[id].entries.clone());
		exec.push_event(
			"ask",
			Some("d".into()),
			Some("c".into()),
			None,
			None,
			Some(format!("request-{id}")),
			None,
		);
		delta.state.items.clear();
		delta.executions = BTreeMap::from([(id.to_string(), exec)]);
		let change = Change::ItemsAdvanced(Box::new(ItemProgress {
			revision: state.revision,
			queues: BTreeMap::from([("q".into(), delta)]),
			work: None,
			draining: None,
		}));
		events.push(accept(&mut state, change));
	}
	let bytes = serde_json::to_vec(&events).unwrap();
	let replayed: Vec<Event> = serde_json::from_slice(&bytes).unwrap();
	let rebuilt = fold(replayed.iter().chain(replayed.iter())).unwrap();
	let q = &rebuilt.queues["q"];
	assert_ne!(q.state.items["0"].wave, q.state.items["1"].wave);
	assert_eq!(q.wave_waiters.len(), 2);
	for id in ["0", "1"] {
		let row = &q.state.items[id];
		assert_eq!(row.wave, state.queues["q"].state.items[id].wave);
		assert_eq!(row.wave_name.as_deref(), Some("OCR"));
		assert_eq!(q.wave_waiters[&row.wave].as_deref(), Some("a"));
		assert_eq!(
			q.executions[id].history[0].request_id,
			Some(format!("request-{id}"))
		);
	}
	let mut stale = events.last().unwrap().change.clone();
	if let Change::ItemsAdvanced(progress) = &mut stale {
		progress.revision += 1;
	}
	assert_eq!(step(&mut state, stale).1, Some(Refusal::StaleHolder));
}

/// One row changes per event. An unchanged sibling must survive every delta,
/// and a refusal after a valid update must not leak a partially updated queue.
#[test]
fn replay_sparse_item_progress_preserves_siblings_and_rolls_back_bad_deltas() {
	for count in [1, 215] {
		let (initial, mut events) = setup(count);
		let mut delta = initial.queues["q"].clone();
		let records = std::mem::take(&mut delta.state.items);
		for (id, row) in records {
			let sequence = events.last().unwrap().sequence + 1;
			let mut queue = delta.clone();
			let mut updated = row;
			updated.status = Status::Completed;
			queue.state.items.insert(id, updated);
			events.push(Event {
				sequence,
				cause: Some(sequence - 1),
				dedup_key: format!("item-{sequence}"),
				trace_id: initial.trace_id.unwrap(),
				at: DateTime::UNIX_EPOCH,
				sender_task: None,
				change: Change::ItemsAdvanced(Box::new(ItemProgress {
					revision: initial.revision,
					queues: BTreeMap::from([("q".into(), queue)]),
					work: None,
					draining: None,
				})),
				send_hold: None,
				additional_send_holds: vec![],
			});
		}
		let start = std::time::Instant::now();
		let mut rebuilt = fold(&events).unwrap();
		eprintln!("replay items={count} elapsed={:?}", start.elapsed());
		let rows = &rebuilt.queues["q"].state.items;
		assert_eq!(rows.len(), count);
		assert!(rows.values().all(|row| row.status == Status::Completed));

		let mut invalid = events.last().unwrap().clone();
		invalid.sequence += 1;
		invalid.dedup_key = "invalid".into();
		let Change::ItemsAdvanced(progress) = &mut invalid.change else {
			unreachable!()
		};
		let changes = &mut progress.queues.get_mut("q").unwrap().state.items;
		changes.first_entry().unwrap().get_mut().attempts += 1;
		changes.insert("wrong-key".into(), rows["0"].clone());
		let before = serde_json::to_value(&rebuilt).unwrap();
		assert!(matches!(rebuilt.apply(&invalid), Err(Refusal::StaleHolder)));
		assert_eq!(serde_json::to_value(&rebuilt).unwrap(), before);
	}
}

#[test]
fn a_pass_between_queues_is_an_exit_and_an_entry_in_document_order() {
	let (state, _) = setup(0);
	let mut doc = state.topology.unwrap().document;
	let mut next = doc.load_balancing[0].clone();
	next.queue = "checker".into();
	next.members = vec!["c".into()];
	doc.load_balancing.push(next);

	let slots = topology::team::queued_slots(&doc);
	assert_eq!(slots.len(), 2);
	assert_eq!(slots[0].queue, "q");
	assert_eq!(slots[0].entries, ["d".to_owned()].into());
	assert_eq!(slots[0].exits, ["d".to_owned()].into());
	assert_eq!(slots[1].queue, "checker");
	assert_eq!(slots[1].upstream, ["d".to_owned()].into());
	assert_eq!(slots[1].entries, ["c".to_owned()].into());
	assert!(slots[1].exits.is_empty());
}
