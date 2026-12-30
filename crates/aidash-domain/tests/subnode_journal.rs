#[path = "subnode_journal/compatibility.rs"]
mod compatibility;
#[path = "subnode_journal/conductor_requests.rs"]
mod conductor_requests;
#[path = "subnode_journal/model.rs"]
mod model;
#[path = "subnode_journal/pins.rs"]
mod pins;

use aidash_domain::agent_result::{HostNotice, NoticeText, Said, TeamNotice, Writer};
use aidash_domain::topology::{
	self, QueueItemSpec, journal::*, work_queue::QueueItemStatus as Status,
};
use chrono::DateTime;
use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

/// What a recipient reads, one string for each message.
fn command(state: &State, change: Change) -> Command {
	let actor = match &change {
		Change::Routed(
			Route::Asked { from, .. }
			| Route::Passed { from, .. }
			| Route::Answered { from, .. }
			| Route::PlanProposed { from, .. }
			| Route::TopologyRequested { from, .. }
			| Route::ConductorAsked { from, .. },
		) => Some(from),
		Change::Enqueued { waiter, .. } | Change::Reenqueued { waiter, .. } => waiter.as_ref(),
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
fn step_with_effects(state: &mut State, change: Change) -> (Event, Vec<Effect>, Option<Refusal>) {
	let (event, effects, reason) = match decide(state, command(state, change)).unwrap() {
		Decision::Accepted {
			state: decided,
			event,
			effects,
			..
		} => {
			state.apply(&event).unwrap();
			assert_eq!(
				serde_json::to_value(&*decided).unwrap(),
				serde_json::to_value(&*state).unwrap()
			);
			return (event, effects, None);
		}
		Decision::Refused { event, reason } => (event, Vec::new(), Some(reason)),
		Decision::Duplicate => panic!("fresh command reported duplicate"),
	};
	state.apply(&event).unwrap();
	(event, effects, reason)
}
fn step(state: &mut State, change: Change) -> (Event, Option<Refusal>) {
	let (event, _, reason) = step_with_effects(state, change);
	(event, reason)
}
fn accept(state: &mut State, change: Change) -> Event {
	let (e, reason) = step(state, change);
	assert_eq!(reason, None);
	e
}
fn accept_with_effects(state: &mut State, change: Change) -> (Event, Vec<Effect>) {
	let (e, effects, reason) = step_with_effects(state, change);
	assert_eq!(reason, None);
	(e, effects)
}
fn setup(count: usize) -> (State, Vec<Event>) {
	setup_members(count, &["a", "b", "c", "d"])
}

fn queue_topology(members: &[&str], worker: &str) -> Value {
	let agents = members
		.iter()
		.map(|id| json!({"id":id,"agent":"worker@1.0.0","why":"review"}))
		.collect::<Vec<_>>();
	let mut links = members[1..]
		.iter()
		.filter(|id| **id != worker)
		.map(|id| {
			json!({
				"id":format!("a-{id}"), "participants":["a",id], "writers":["a",id],
				"ask":[["a",id]], "pass":[], "why":"review"
			})
		})
		.collect::<Vec<_>>();
	for (from, to) in [("a", worker), (worker, "c")] {
		links.push(json!({
			"id":format!("{from}-{to}"), "participants":[from, to], "writers":[from,to],
			"ask":[], "pass":[[from,to]], "why":"review"
		}));
	}
	json!({
		"participants":agents,
		"threads":links, "entry_points":["a"], "exit_points":["a","c"], "why_entry_exit":"review",
		"load_balancing":[{"queue":"q","members":[worker],"completion_criteria":"reviewed","why":"review"}]
	})
}

fn setup_members(count: usize, members: &[&str]) -> (State, Vec<Event>) {
	let (mut state, mut events) = start_team(queue_topology(members, "d"), members);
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
			confirmed_inputs: vec![],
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
/// The first item the window admits now, on a Task no attempt has used.
fn next_dispatch(s: &State) -> Option<Change> {
	let queue = &s.queues["q"];
	let item = queue
		.state
		.clone()
		.next_dispatch_item(topology::work_queue::DispatchAdmission {
			budget_refused: false,
			capacity_waiting: queue.capacity_waiting,
			now: DateTime::UNIX_EPOCH,
		})?;
	let index = item.parse().unwrap();
	Some(dispatch_with(
		index,
		task(index, queue.state.items[&item].attempts + 1),
		false,
	))
}
/// Fill the window, one event per item (ADR 0215).
fn take(s: &mut State) -> Vec<Event> {
	std::iter::from_fn(|| next_dispatch(s).map(|change| accept(s, change))).collect()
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
fn single_dispatch_replays_and_rechecks_the_window() {
	let (mut state, mut events) = setup(2);
	events.extend(take(&mut state));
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
fn a_breaker_hold_is_resumed_through_the_journal_and_replays() {
	let (mut state, mut events) = setup(6);
	let thread = Uuid::from_u128(77);
	while state.queues["q"].state.breaker_hold().is_none() {
		let mut change = next_dispatch(&state).unwrap();
		let Change::ItemDispatched {
			item,
			task,
			thread: t,
			..
		} = &mut change
		else {
			unreachable!()
		};
		*t = Some(thread);
		let (item, task) = (item.parse().unwrap(), *task);
		events.push(accept(&mut state, change));
		let failed = Outcome::Failed("no output".into());
		events.push(accept(&mut state, settle(item, task, failed)));
	}
	for id in state.queues["q"].state.held_items() {
		assert!(state.queues["q"].executions[&id].pinned().is_some(), "{id}");
	}
	let queue = &state.queues["q"].state;
	assert_eq!(
		queue.items["0"].output_dir,
		aidash_domain::scratch::fold::FoldScope::item_output_folder(thread, "q", "0")
	);
	assert_eq!(queue.runnable_count(), 0);
	let held = queue.breaker_hold().unwrap().failed_items;
	// A Feeder cannot add items that nothing would start (#1767).
	let before = value(&state)["queues"].clone();
	let (refused, reason) = step(&mut state, enqueue(6, 1));
	let Some(Refusal::Invalid(reason)) = reason else {
		panic!("{reason:?}")
	};
	assert!(reason.contains("Breaker Hold"), "{reason}");
	assert_eq!(value(&state)["queues"], before);
	events.push(refused);
	let resume = |by| Change::BreakerResumed {
		queue: "q".into(),
		by,
	};
	let anonymous = LiftBy::Person {
		subject: String::new(),
	};
	let (refused, reason) = step(&mut state, resume(anonymous));
	assert_eq!(reason, Some(Refusal::PersonRequired));
	events.push(refused);
	events.push(accept(&mut state, resume(LiftBy::Agent)));
	let queue = &state.queues["q"].state;
	for id in &held {
		assert_eq!(queue.items[id].status, Status::Pending, "{id}");
		assert!(queue.items[id].retry_of.is_some(), "{id}");
		// The retry is a new attempt, so it follows the latest revision again.
		assert!(state.queues["q"].executions[id].pinned().is_none(), "{id}");
	}
	assert_eq!(queue.circuit_breaker.conductor_resumes_left(), 1);
	events.push(accept(&mut state, enqueue(6, 1)));
	let (refused, reason) = step(&mut state, resume(LiftBy::Agent));
	assert!(matches!(reason, Some(Refusal::Invalid(_))));
	events.push(refused);
	// A person's close is journaled too, so a re-read keeps the queue closed.
	events.push(accept(
		&mut state,
		Change::QueueClosed {
			queue: "q".into(),
			reason: "Closed by a person.".into(),
		},
	));
	let queue = &state.queues["q"].state;
	assert!(queue.stopped);
	assert!(queue.items.values().all(|item| item.status.is_terminal()));
	assert!(queue.breaker_hold().is_none());
	let rows: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	assert_eq!(value(&fold(&rows).unwrap()), value(&state));
}

/// The Journal and the scheduler agree which item a taint holds, also after a
/// cold replay (ADR 0253 Section 3).
#[test]
fn a_taint_hold_lets_the_next_item_start_and_replays() {
	let (mut state, mut events) = setup(2);
	let holds = |items: &[&str]| Change::TaintHoldsRecorded {
		queue: "q".into(),
		items: items.iter().map(ToString::to_string).collect(),
	};
	events.push(accept(&mut state, holds(&["0"])));
	let (refused, reason) = step(&mut state, dispatch(0));
	assert!(matches!(reason, Some(Refusal::Invalid(_))));
	events.push(refused);
	events.push(accept(&mut state, dispatch(1)));
	let rows: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	let mut cold = fold(&rows).unwrap();
	assert_eq!(value(&cold), value(&state));
	let (_, reason) = step(&mut cold, dispatch(0));
	assert!(matches!(reason, Some(Refusal::Invalid(_))));
	accept(&mut state, holds(&[]));
	accept(&mut state, dispatch(0));
	assert_eq!(
		step(&mut state, holds(&["9"])).1,
		Some(Refusal::UnknownItem)
	);
}

#[test]
fn single_dispatch_cannot_skip_the_first_item() {
	let (mut state, mut events) = setup(3);
	let before = value(&state);
	let mut event = accept(&mut state, dispatch(0));
	let mut replay = fold(&events).unwrap();
	event.change = dispatch(1);
	assert!(matches!(replay.apply(&event), Err(Refusal::Invalid(_))));
	assert_eq!(value(&replay), before);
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
fn a_declared_source_keeps_the_entry_running_until_populated_or_stopped() {
	let mut doc = queue_topology(&["a", "c", "d"], "d");
	doc["load_balancing"][0]["source"] = json!({"items":[{"item_id":"0","instruction":"review"}]});
	let errors = topology::parse(&doc.to_string(), &topology::ALL_PARTICIPANTS).unwrap_err();
	assert!(
		errors
			.iter()
			.any(|error| error.code == "queue_source_no_entry")
	);
	doc["entry_points"] = json!(["a", "d"]);
	let (mut state, _) = start_team(doc, &[]);
	assert!(!state.finished());
	let mut stopped = state.clone();
	accept(&mut stopped, stop(Stop::Parent));
	assert!(stopped.finished() && stopped.is_stop_settled());

	let Change::Enqueued { items, .. } = enqueue(0, 1) else {
		unreachable!()
	};
	accept(
		&mut state,
		Change::Enqueued {
			queue: "q".into(),
			waiter: None,
			wave: None,
			items,
		},
	);
	assert!(!state.finished());
	accept(&mut state, dispatch(0));
	accept(&mut state, settle(0, task(0, 1), done()));
	assert!(state.finished());
}

#[test]
fn a_capacity_return_replays_without_spending_an_attempt_or_reusing_the_task() {
	let (mut state, mut events) = setup(1);
	events.extend(take(&mut state));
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
	let exec = &replayed.queues["q"].executions["0"];
	assert_eq!(
		exec.phase,
		topology::work_queue::execution::ItemPhase::Pending
	);
	assert_eq!(exec.last_error.as_deref(), Some("capacity"));
	assert_eq!(
		step(&mut replayed, dispatch(0)).1,
		Some(Refusal::DuplicateTask)
	);
	accept(&mut replayed, dispatch_with(0, task(0, 2), false));
	accept(&mut replayed, settle(0, task(0, 2), done()));
	assert_eq!(replayed.queues["q"].state.items["0"].attempts, 1);
}

#[test]
fn ended_work_never_returns_and_redo_requires_a_new_task() {
	for i in 0usize..3 {
		for cancelled in [false, true] {
			let (mut s, _) = setup(3);
			take(&mut s);
			accept(
				&mut s,
				if cancelled {
					stop(item_scope(i))
				} else {
					settle(i, task(i, 1), done())
				},
			);
			let (_, reason) = step(&mut s, settle(i, task(i, 1), Outcome::Retry("late".into())));
			assert_eq!(reason, Some(Refusal::Ended));
			accept(&mut s, enqueue(3, 1));
			assert_eq!(
				step(&mut s, dispatch_with(3, task(i, 1), false)).1,
				Some(Refusal::DuplicateTask)
			);
			take(&mut s);
			assert_eq!(
				s.queues["q"].state.items["3"].child_task_id,
				Some(task(3, 1))
			);
		}
	}
}

#[test]
fn one_holder_and_stale_holder_write_refused() {
	for i in 0usize..3 {
		for fail in [false, true] {
			let (mut s, _) = setup(3);
			take(&mut s);
			accept(
				&mut s,
				settle(i, task(i, 1), Outcome::Retry("retry".into())),
			);
			take(&mut s);
			let (_, reason) = step(
				&mut s,
				settle(
					i,
					task(i, 1),
					if fail {
						Outcome::Failed("old".into())
					} else {
						done()
					},
				),
			);
			assert_eq!(reason, Some(Refusal::StaleHolder));
			let item = &s.queues["q"].state.items[&i.to_string()];
			assert_eq!(
				(item.status, item.child_task_id),
				(Status::Running, Some(task(i, 2)))
			);
			accept(&mut s, settle(i, task(i, 2), done()));
		}
	}
}

#[test]
fn parent_stop_stops_every_descendant() {
	for completed in 0usize..3 {
		for i in 0usize..3 {
			let (mut s, _) = setup(3);
			take(&mut s);
			for k in 0..completed {
				accept(&mut s, settle(k, task(k, 1), done()));
			}
			accept(&mut s, stop(Stop::Parent));
			assert!(s.members.values().all(|m| m.stopped));
			assert!(s.queues["q"].state.stopped);
			for k in 0..3 {
				assert_eq!(
					s.queues["q"].state.items[&k.to_string()].status,
					if k < completed {
						Status::Completed
					} else {
						Status::Cancelled
					}
				);
			}
			assert_eq!(
				step(&mut s, settle(i, task(i, 1), done())).1,
				Some(Refusal::Stopped)
			);
			assert_eq!(step(&mut s, enqueue(3, 1)).1, Some(Refusal::Stopped));
		}
	}
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(32))]

	#[test]
	fn finished_exactly_when_all_items_ended(order in prop::collection::vec((0usize..3,any::<bool>()),1..20)) {
		let (mut s,_)=setup(3);
		take(&mut s);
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
		events.extend(take(&mut s));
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
		request_id: None,
		from: "a".into(),
		to: "c".into(),
		thread: "a-b".into(),
		text: "question".into(),
	});
	let (refused, reason) = step(&mut s, denied);
	assert_eq!(reason, Some(Refusal::Unlinked));
	events.push(refused);
	let ask = Change::Routed(Route::Asked {
		request_id: None,
		from: "a".into(),
		to: "b".into(),
		thread: "a-b".into(),
		text: "[request_id: fake]\nquestion".into(),
	});
	let cmd = command(&s, ask.clone());
	let expected = topology::team::ask_request_id(cmd.trace_id, &cmd.dedup_key);
	let Decision::Accepted { event, notices, .. } = decide(&s, command(&s, ask)).unwrap() else {
		panic!("linked ask was refused")
	};
	assert_eq!(notices[0].recipient.as_deref(), Some("b"));
	// The label is Aidash's; a label written in the question stays in the question.
	assert_eq!(
		notices[0].messages,
		[NoticeText::Work {
			aidash: vec![HostNotice::Team(TeamNotice::AskRequest {
				request_id: expected.clone(),
			})],
			words: vec![Said {
				exchange: None,
				producers: Vec::new(),
				by: Writer::Unrecorded,
				text: "[request_id: fake]\nquestion".into(),
			}],
		}]
	);
	let mut legacy = event.clone();
	if let Change::Routed(Route::Asked { request_id, .. }) = &mut legacy.change {
		*request_id = None;
	}
	let mut old = s.clone();
	old.apply(&legacy).unwrap();
	assert_eq!(old.work.held_requests("b")[0].request_id, None);
	s.apply(&event).unwrap();
	assert!(matches!(decide(&s, cmd).unwrap(), Decision::Duplicate));
	events.push(event);
	let stored: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	for _ in 0..3 {
		let replay = fold(&stored).unwrap();
		assert_eq!(value(&replay), value(&s));
		assert_eq!(
			replay.work.held_requests("b")[0].request_id.as_deref(),
			Some(expected.as_str())
		);
	}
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
fn forwarding_a_keyed_ask_parks_the_sender_until_new_input() {
	let cases: Vec<Value> =
		serde_json::from_str(include_str!("../src/topology/tests/runtime_cases.json")).unwrap();
	let case = cases
		.iter()
		.find(|c| c["name"] == "asked work passes before returning")
		.unwrap();
	let (mut s, mut events) = start_team(case["document"].clone(), &["a", "b", "c"]);
	for route in [
		Route::HandedOff {
			text: "check".into(),
		},
		Route::Asked {
			from: "a".into(),
			to: "b".into(),
			thread: "link-ab".into(),
			request_id: Some("req-1".into()),
			text: "amount?".into(),
		},
		Route::Passed {
			from: "b".into(),
			text: "check the invoice".into(),
			choice: None,
			max_rounds: 1,
		},
	] {
		events.push(accept(&mut s, Change::Routed(route)));
	}
	let mut replay = fold(&events).unwrap();
	assert!(!replay.finished());
	assert!(!replay.members["a"].returned);
	assert!(replay.members["b"].returned);
	assert!(!replay.members["c"].returned);
	assert_eq!(
		replay.work.held_requests("c")[0].request_id.as_deref(),
		Some("req-1")
	);
	accept(
		&mut replay,
		Change::Woken {
			participant: "b".into(),
			pending: None,
			receives_node_inputs: false,
		},
	);
	assert!(!replay.members["b"].returned);

	// With no further input to b, c answers the original Ask and a settles the team.
	for (from, request_id) in [("c", Some("req-1".into())), ("a", None)] {
		events.push(accept(
			&mut s,
			Change::Routed(Route::Answered {
				from: from.into(),
				request_id,
				node_task: None,
				text: "120 yen".into(),
			}),
		));
	}
	let replay = fold(&events).unwrap();
	assert!(replay.finished());
	assert!(replay.members.values().all(|m| m.returned));
}

#[test]
fn passing_a_handoff_does_not_release_an_outside_queue_request() {
	use topology::work_queue::execution::{ItemExecution, ItemPhase, OpenRequest, OpenRequestKind};
	let (mut state, _) = setup(1);
	accept(&mut state, dispatch(0));
	let mut item = ItemExecution::new("0", state.queues["q"].state.items["0"].entries.clone());
	item.phase = ItemPhase::Running;
	item.open_requests.push(OpenRequest {
		request_id: "req-1".into(),
		asker: "d".into(),
		asker_task: task(0, 1),
		target: "a".into(),
		thread: "a-d".into(),
		kind: OpenRequestKind::ExternalMember,
		child_task_id: None,
		files: None,
	});
	state
		.queues
		.get_mut("q")
		.unwrap()
		.executions
		.insert("0".into(), item);
	accept(
		&mut state,
		Change::Routed(Route::HandedOff {
			text: "review".into(),
		}),
	);
	accept(
		&mut state,
		Change::Routed(Route::Passed {
			from: "a".into(),
			text: "draft".into(),
			choice: None,
			max_rounds: 1,
		}),
	);
	assert!(!state.work.unfinished("a"));
	assert!(!state.members["a"].returned);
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
	let Decision::Accepted { event, notices, .. } = decide(&s, end).unwrap() else {
		panic!("exit point could not return")
	};
	assert_eq!(notices[0].recipient, None);
	let returned_at = event.at;
	events.push(event);
	let stored: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	let replayed = fold(&stored).unwrap();
	assert!(replayed.members["a"].returned);
	assert!(replayed.members["b"].returned);
	assert_eq!(replayed.last_change_at, Some(returned_at));
	assert!(replayed.finished());
}

/// The Ask waits at a join until another Run passes its own work. The Journal still
/// names the Run that wrote each text.
#[test]
fn an_ask_that_another_run_releases_keeps_its_author() {
	let members = ["a", "b", "c", "d"];
	let mut agents = members
		.map(|id| json!({"id":id,"agent":"worker@1.0.0","why":"work"}))
		.to_vec();
	agents.push(json!({"id":"ext","external_agent":"claude-ext@1.0.0","why":"answer"}));
	let link = |from: &str, to: &str, kind: &str| {
		let mut link = json!({
			"id":format!("{from}-{to}"), "participants":[from, to], "writers":[from, to],
			"ask":[], "pass":[], "why":"work"
		});
		link[kind] = json!([[from, to]]);
		link
	};
	let topology = json!({
		"participants":agents,
		"threads":[
			link("a", "b", "pass"), link("a", "c", "pass"), link("a", "d", "pass"),
			link("b", "ext", "pass"), link("c", "ext", "pass"), link("d", "ext", "ask"),
		],
		"entry_points":["a"], "exit_points":["d", "ext"], "why_entry_exit":"work",
	});
	let (mut s, mut events) = start_team(topology, &["a", "b", "c", "d", "ext"]);
	let run = |index: u128| Uuid::from_u128(700 + index);
	for (index, id) in (0..).zip(members) {
		events.push(accept(
			&mut s,
			Change::RunBound {
				participant: id.into(),
				run: run(index),
			},
		));
	}
	events.push(accept(
		&mut s,
		Change::Routed(Route::HandedOff {
			text: "start".into(),
		}),
	));
	let pass = |from: &str| {
		Change::Routed(Route::Passed {
			from: from.into(),
			text: format!("from {from}"),
			choice: None,
			max_rounds: 1,
		})
	};
	events.push(accept(&mut s, pass("a")));
	events.push(accept(
		&mut s,
		Change::Routed(Route::Asked {
			request_id: Some("req-1".into()),
			from: "d".into(),
			thread: "d-ext".into(),
			to: "ext".into(),
			text: "q".into(),
		}),
	));
	events.push(accept(&mut s, pass("b")));
	assert_eq!(s.work.given("ext").count(), 0);
	events.push(accept(&mut s, pass("c")));
	let replayed = fold(&events).unwrap();
	let given = replayed
		.work
		.given("ext")
		.map(|given| (given.request, given.author))
		.collect::<Vec<_>>();
	assert_eq!(
		given,
		[
			(Some("req-1"), Some(run(3))),
			(None, Some(run(1))),
			(None, Some(run(2))),
		]
	);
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
	events.extend(take(s));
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
		content: vec![NoticeText::unrecorded("manifest")],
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
	let Decision::Accepted { event, notices, .. } = decide(&s, command(&s, delivery)).unwrap()
	else {
		panic!("completed item was refused")
	};
	assert_eq!(notices[0].recipient.as_deref(), Some("c"));
	assert_eq!(notices[0].messages, [NoticeText::unrecorded("manifest")]);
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
				content: vec![NoticeText::unrecorded(format!("manifest {i}"))],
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
				content: vec![NoticeText::unrecorded("review")],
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
			request_id: None,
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
	take(&mut state);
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
		request_id: None,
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
			let Decision::Accepted { event, notices, .. } =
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
	let Decision::Accepted { event, notices, .. } =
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

proptest! {
	#![proptest_config(ProptestConfig::with_cases(32))]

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
	events.extend(take(&mut state));
	for id in ["1", "0"] {
		let prior = &state.queues["q"];
		let mut exec = ItemExecution::new(id, prior.state.items[id].entries.clone());
		exec.push_event(
			"ask",
			Some("d".into()),
			Some("c".into()),
			None,
			None,
			Some(format!("request-{id}")),
			None,
		);
		let progress = QueueProgress {
			executions: BTreeMap::from([(
				id.to_string(),
				ItemExecutionProgress::from_execution(&exec),
			)]),
			wave_waiters: prior.wave_waiters.clone(),
			waiter: prior.waiter.clone(),
			last_evaluated_at: prior.last_evaluated_at,
			settled_trees: prior.settled_trees.clone(),
		};
		let change = Change::ItemsAdvanced(Box::new(ItemProgress {
			revision: state.revision,
			queues: BTreeMap::from([("q".into(), progress)]),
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

#[test]
fn stop_and_orphaned_emit_effects_and_settle_unstarted_items_without_starting() {
	for completed in 0usize..=1 {
		for orphaned in [false, true] {
			for bind_runs in [false, true] {
				let (mut s, _) = setup(3);
				let member_run_a = Uuid::from_u128(5001);
				let member_run_b = Uuid::from_u128(5002);
				accept(
					&mut s,
					Change::RunBound {
						participant: "a".into(),
						run: member_run_a,
					},
				);
				accept(
					&mut s,
					Change::RunBound {
						participant: "b".into(),
						run: member_run_b,
					},
				);
				// Start only items 0 and 1 (item 2 stays Pending/unstarted with no child Task).
				accept(&mut s, dispatch_with(0, task(0, 1), false));
				accept(&mut s, dispatch_with(1, task(1, 1), false));
				let mut item_runs = Vec::new();
				if bind_runs {
					let p_task = Uuid::from_u128(6001);
					let p_run = Uuid::from_u128(6002);
					accept(
						&mut s,
						Change::ItemParticipantBound {
							queue: "q".into(),
							item: "1".into(),
							attempt: 1,
							participant: "d".into(),
							task: p_task,
							run: Some(p_run),
							external_agent: None,
						},
					);
					item_runs.push((p_run, p_task));
				}
				if completed == 1 {
					accept(&mut s, settle(0, task(0, 1), done()));
				}
				let orphan_task = s.members["b"].task;
				let scope = if orphaned {
					Stop::Orphaned(orphan_task)
				} else {
					Stop::Subnode
				};
				let before = s.clone();
				let (_, effects) = accept_with_effects(&mut s, stop(scope));

				// Only item 2 ended without an attempt that answers for it.
				let unstarted: Vec<_> = before
					.ended_unstarted(&s)
					.into_iter()
					.map(|end| (end.queue, end.item))
					.collect();
				assert_eq!(unstarted, vec![("q".to_owned(), "2".to_owned())]);
				assert!(s.ended_unstarted(&s).is_empty());

				// Unstarted item 2 has no Item Task and produces no CancelItemTask.
				assert_eq!(s.queues["q"].state.items["2"].status, Status::Cancelled);
				let has_item_1 = effects.contains(&Effect::CancelItemTask { task: task(1, 1) });
				let has_item_0 = effects.contains(&Effect::CancelItemTask { task: task(0, 1) });
				let has_orphan_task =
					effects.contains(&Effect::CancelParticipantTask { task: orphan_task });
				let has_orphan_run = effects.contains(&Effect::CancelRun { run: member_run_b });
				let has_run_a = effects.contains(&Effect::CancelRun { run: member_run_a });
				assert!(has_item_1);
				assert!(!has_item_0 || completed == 0);
				if orphaned {
					assert!(!has_orphan_task);
					assert!(!has_orphan_run);
					assert_eq!(s.orphaned_by, Some(orphan_task));
				} else {
					assert!(has_orphan_task);
					assert!(has_orphan_run);
				}
				assert!(has_run_a);
				assert!(!s.is_stop_settled());
				assert!(!s.finished());

				let member_task_a = s.members["a"].task;
				accept(
					&mut s,
					Change::RunEnded {
						run: member_run_a,
						task: member_task_a,
						phase: aidash_domain::RunPhase::Cancelled,
					},
				);
				if !orphaned {
					accept(
						&mut s,
						Change::RunEnded {
							run: member_run_b,
							task: orphan_task,
							phase: aidash_domain::RunPhase::Cancelled,
						},
					);
				} else {
					// Orphan's Run may also report RunEnded before stop is settled.
					accept(
						&mut s,
						Change::RunEnded {
							run: member_run_b,
							task: orphan_task,
							phase: aidash_domain::RunPhase::Failed,
						},
					);
				}
				for (r, t) in item_runs {
					accept(
						&mut s,
						Change::RunEnded {
							run: r,
							task: t,
							phase: aidash_domain::RunPhase::Cancelled,
						},
					);
				}
				assert!(s.is_stop_settled());
				assert!(s.finished());
			}
		}
	}
}

#[test]
fn settle_ends_live_item_runs_and_handles_duplicate_run_ended() {
	for logical_fail in [false, true] {
		for p_count in 1u8..=2 {
			let (mut s, _) = setup(1);
			accept(&mut s, dispatch(0));
			let mut runs = Vec::new();
			for slot in 0..p_count {
				let p_task = Uuid::from_u128(7000 + u128::from(slot));
				let p_run = Uuid::from_u128(8000 + u128::from(slot));
				accept(
					&mut s,
					Change::ItemParticipantBound {
						queue: "q".into(),
						item: "0".into(),
						attempt: 1,
						participant: "d".into(),
						task: p_task,
						run: Some(p_run),
						external_agent: None,
					},
				);
				runs.push((p_run, p_task));
			}
			let outcome = if logical_fail {
				Outcome::Failed("boom".into())
			} else {
				done()
			};
			let (_, effects) = accept_with_effects(&mut s, settle(0, task(0, 1), outcome));
			for (r, _) in &runs {
				let has_cancel = effects.contains(&Effect::CancelRun { run: *r });
				assert!(has_cancel);
				assert!(s.has_unconfirmed_run_end(*r));
			}
			if logical_fail {
				let has_fail = effects.contains(&Effect::FailItemTask { task: task(0, 1) });
				assert!(has_fail);
			}
			assert!(!s.finished());
			for (r, t) in &runs {
				accept(
					&mut s,
					Change::RunEnded {
						run: *r,
						task: *t,
						phase: aidash_domain::RunPhase::Cancelled,
					},
				);
				// Duplicate RunEnded with fresh dedup_key is harmless.
				let before_attempts = serde_json::to_value(&s.queues["q"].attempts).unwrap();
				let before_ends = s.ends_unconfirmed.clone();
				let before_finished = s.finished();
				accept(
					&mut s,
					Change::RunEnded {
						run: *r,
						task: *t,
						phase: aidash_domain::RunPhase::Cancelled,
					},
				);
				assert_eq!(
					serde_json::to_value(&s.queues["q"].attempts).unwrap(),
					before_attempts
				);
				assert_eq!(&s.ends_unconfirmed, &before_ends);
				assert_eq!(s.finished(), before_finished);
			}
			assert!(s.finished());
		}
	}
}

#[test]
fn readmission_charges_slot_once_and_rejects_ended_item_task() {
	for item_idx in 0usize..2 {
		let (mut s, _) = setup(2);
		accept(&mut s, dispatch(0));
		accept(&mut s, dispatch(1));
		let target = item_idx.to_string();
		let t = task(item_idx, 1);
		accept(
			&mut s,
			Change::ItemPhaseChanged {
				queue: "q".into(),
				item: target.clone(),
				attempt: 1,
				phase: topology::work_queue::execution::ItemPhase::WaitingForCorrection,
			},
		);
		assert_eq!(s.queues["q"].state.running_count(), 1);
		assert_eq!(s.queues["q"].state.items[&target].attempts, 1);
		accept(
			&mut s,
			Change::Readmitted {
				queue: "q".into(),
				item: target.clone(),
				attempt: 1,
				task: t,
			},
		);
		assert_eq!(s.queues["q"].state.running_count(), 2);
		assert_eq!(s.queues["q"].state.items[&target].attempts, 1);
		// Second Readmitted refuses without double-charging.
		assert_eq!(
			step(
				&mut s,
				Change::Readmitted {
					queue: "q".into(),
					item: target.clone(),
					attempt: 1,
					task: t,
				}
			)
			.1,
			Some(Refusal::StaleHolder)
		);
		// Once ItemTaskEnded is recorded, Readmitted is refused with Ended and a fresh Task is required.
		accept(
			&mut s,
			Change::ItemPhaseChanged {
				queue: "q".into(),
				item: target.clone(),
				attempt: 1,
				phase: topology::work_queue::execution::ItemPhase::WaitingForCorrection,
			},
		);
		accept(
			&mut s,
			Change::ItemTaskEnded {
				queue: "q".into(),
				item: target.clone(),
				attempt: 1,
				task: t,
			},
		);
		assert_eq!(
			step(
				&mut s,
				Change::Readmitted {
					queue: "q".into(),
					item: target.clone(),
					attempt: 1,
					task: t,
				}
			)
			.1,
			Some(Refusal::Ended)
		);
	}
}

#[test]
fn judge_failure_backs_off_1_2_4_min_then_judgment_hold() {
	for reason in ["judge timeout", "upstream error"] {
		let (mut s, _) = setup(1);
		accept(&mut s, dispatch(0));
		for expected_min in [1i64, 2, 4] {
			let mut cmd = command(
				&s,
				Change::JudgeFailed {
					queue: "q".into(),
					item: "0".into(),
					attempt: 1,
					error: reason.to_owned(),
				},
			);
			cmd.at = DateTime::from_timestamp(1_000, 0).unwrap();
			let Decision::Accepted {
				state: next,
				notices,
				..
			} = decide(&s, cmd).unwrap()
			else {
				panic!("expected accepted");
			};
			s = *next;
			assert!(notices.is_empty());
			assert!(!s.queues["q"].state.items["0"].judgment_hold);
			assert_eq!(s.queues["q"].state.items["0"].status, Status::Running);
			assert_eq!(
				s.current_attempt("q", "0").unwrap().judge_retry_at,
				Some(DateTime::from_timestamp(1_000 + expected_min * 60, 0).unwrap())
			);
		}
		let Decision::Accepted {
			state: next,
			notices,
			..
		} = decide(
			&s,
			command(
				&s,
				Change::JudgeFailed {
					queue: "q".into(),
					item: "0".into(),
					attempt: 1,
					error: reason.to_owned(),
				},
			),
		)
		.unwrap()
		else {
			panic!("expected judgment hold");
		};
		s = *next;
		assert_eq!(notices.len(), 1);
		assert!(s.queues["q"].state.items["0"].judgment_hold);
		assert_eq!(s.queues["q"].state.items["0"].status, Status::Pending);
		assert_eq!(
			s.queues["q"].state.items["0"].error.as_deref(),
			Some(reason)
		);
		assert_eq!(s.current_attempt("q", "0").unwrap().judge_retry_at, None);
	}
}

#[test]
fn mixed_batch_readmits_existing_and_dispatches_fresh_with_concurrency_two() {
	let (mut s, _) = setup(2);
	// Size window = 2; dispatch item 0 and move it to WaitingForCorrection.
	accept(&mut s, dispatch(0));
	accept(
		&mut s,
		Change::ItemPhaseChanged {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			phase: topology::work_queue::execution::ItemPhase::WaitingForCorrection,
		},
	);
	// Readmit item 0 (existing task) AND dispatch fresh item 1 under concurrency 2.
	accept(
		&mut s,
		Change::Readmitted {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			task: task(0, 1),
		},
	);
	accept(&mut s, dispatch(1));
	assert_eq!(s.queues["q"].state.running_count(), 2);
	assert_eq!(s.queues["q"].state.items["0"].attempts, 1);
	assert_eq!(s.queues["q"].state.items["1"].attempts, 1);
}

fn bind_seat(name: &str, task: Uuid, run: Uuid) -> Change {
	Change::ItemParticipantBound {
		queue: "q".into(),
		item: "0".into(),
		attempt: 1,
		participant: name.into(),
		task,
		run: Some(run),
		external_agent: None,
	}
}

#[test]
fn failed_run_acknowledgement_preserves_retry_until_replacement() {
	use topology::work_queue::execution::ItemParticipantStatus;
	let (mut s, mut events) = setup(1);
	let task = Uuid::from_u128(9201);
	let run = Uuid::from_u128(9202);
	events.push(accept(&mut s, dispatch(0)));
	events.push(accept(&mut s, bind_seat("d", task, run)));
	events.push(accept(
		&mut s,
		Change::ItemParticipantUpdated {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			participant: "d".into(),
			status: ItemParticipantStatus::RetryPending,
			wait_reason: Some("pod lost".into()),
		},
	));
	events.push(accept(
		&mut s,
		Change::RunEnded {
			task,
			run,
			phase: aidash_domain::RunPhase::Failed,
		},
	));
	let mut replay = fold(&events).unwrap();
	let attempt = replay.current_attempt("q", "0").unwrap();
	assert_eq!(
		attempt.runs[&run].ended_phase,
		Some(aidash_domain::RunPhase::Failed)
	);
	assert!(!attempt.has_live_runs());
	assert!(!attempt.participants["d"].ended);
	assert_eq!(
		attempt.participants["d"].status,
		ItemParticipantStatus::RetryPending
	);
	let seat = &replay.queues["q"].executions["0"].participants["d"];
	assert_eq!(seat.status, ItemParticipantStatus::RetryPending);
	assert_eq!(seat.wait_reason.as_deref(), Some("pod lost"));
	let next = Uuid::from_u128(9203);
	accept(&mut replay, bind_seat("d", next, Uuid::from_u128(9204)));
	let seat = &replay.queues["q"].executions["0"].participants["d"];
	assert_eq!(
		(seat.task, seat.attempts, seat.status),
		(next, 2, ItemParticipantStatus::Working)
	);
	assert!(seat.wait_reason.is_none());
}

#[test]
fn participant_binding_uses_the_running_items_pinned_queue() {
	let (mut s, mut events) = setup(1);
	events.push(accept(&mut s, dispatch(0)));
	let mut next = s.topology.clone().unwrap();
	next.document = topology::parse(
		&queue_topology(&["a", "b", "c", "d"], "b").to_string(),
		&topology::ALL_PARTICIPANTS,
	)
	.unwrap();
	events.push(accept(&mut s, Change::TopologyApplied(next)));
	let task = Uuid::from_u128(9301);
	let run = Uuid::from_u128(9302);
	events.push(accept(&mut s, bind_seat("d", task, run)));
	let mut replay = fold(&events).unwrap();
	assert_eq!(
		replay.queues["q"].executions["0"].participants["d"].task,
		task
	);
	assert_eq!(
		step(
			&mut replay,
			bind_seat("b", Uuid::from_u128(9303), Uuid::from_u128(9304))
		)
		.1,
		Some(Refusal::Unlinked)
	);
}

#[test]
fn ended_task_restarts_a_ready_correction_with_fresh_seats() {
	use topology::{
		team::PieceContent,
		work_queue::execution::{HeldPiece, ItemPhase, PendingItemNotice},
	};
	let (mut s, mut events) = setup(1);
	events.push(accept(&mut s, dispatch(0)));
	events.push(accept(
		&mut s,
		bind_seat("d", Uuid::from_u128(9401), Uuid::from_u128(9402)),
	));
	events.push(accept(
		&mut s,
		Change::ItemPhaseChanged {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			phase: ItemPhase::WaitingForCorrection,
		},
	));
	events.push(accept(
		&mut s,
		Change::ItemTaskEnded {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			task: task(0, 1),
		},
	));
	let fresh = dispatch_with(0, task(0, 2), false);
	let (refused, why) = step(&mut s, fresh.clone());
	assert!(matches!(why, Some(Refusal::Invalid(_))));
	events.push(refused);
	let mut exec = ItemExecutionProgress::from_execution(&s.queues["q"].executions["0"]);
	exec.pending_notices.push(PendingItemNotice {
		recipient: Some("d".into()),
		messages: vec![NoticeText::unrecorded("corrected")],
		pieces: vec![3],
	});
	exec.held_pieces.push(HeldPiece {
		seat: "d".into(),
		piece: 3,
		content: PieceContent::Result(Uuid::from_u128(3)),
	});
	let progress = ItemProgress {
		revision: s.revision,
		queues: BTreeMap::from([(
			"q".into(),
			QueueProgress {
				executions: BTreeMap::from([("0".into(), exec)]),
				..Default::default()
			},
		)]),
		work: None,
		draining: None,
	};
	// The stored form has to give back what a held notice names.
	let stored = serde_json::to_string(&progress).unwrap();
	let progress = serde_json::from_str::<ItemProgress>(&stored).unwrap();
	events.push(accept(&mut s, Change::ItemsAdvanced(Box::new(progress))));
	events.push(accept(&mut s, fresh));
	let replay = fold(&events).unwrap();
	let q = &replay.queues["q"];
	assert!(q.attempts["0"][&1].item_task_ended);
	assert_eq!(q.attempts["0"][&2].item_task, task(0, 2));
	assert!(q.executions["0"].participants.is_empty());
	assert!(!q.state.items["0"].awaiting_correction);
	assert_eq!(
		q.executions["0"].pending_notices[0].messages,
		[NoticeText::unrecorded("corrected")]
	);
	assert_eq!(q.executions["0"].pinned().unwrap().item_task_id, task(0, 2));
	assert_eq!(q.executions["0"].held_pieces[0].piece, 3);
}

#[test]
fn waiting_for_reply_survives_run_end_for_team_member_and_item_participant() {
	// Team member waiting for reply (#1557)
	let (mut s, _) = setup(0);
	let run_a1 = Uuid::from_u128(9001);
	let run_a2 = Uuid::from_u128(9002);
	let run_b1 = Uuid::from_u128(9003);
	let task_a = s.members["a"].task;
	let task_b = s.members["b"].task;
	accept(
		&mut s,
		Change::RunBound {
			participant: "a".into(),
			run: run_a1,
		},
	);
	accept(
		&mut s,
		Change::RunBound {
			participant: "b".into(),
			run: run_b1,
		},
	);
	accept(
		&mut s,
		Change::Routed(Route::HandedOff { text: "go".into() }),
	);
	accept(
		&mut s,
		Change::Routed(Route::Asked {
			request_id: None,
			from: "a".into(),
			thread: "a-b".into(),
			to: "b".into(),
			text: "check".into(),
		}),
	);
	let (_, effects) = accept_with_effects(
		&mut s,
		Change::RunEnded {
			run: run_a1,
			task: task_a,
			phase: aidash_domain::RunPhase::Completed,
		},
	);
	assert!(effects.is_empty());
	assert!(s.stopped.is_none());
	assert!(s.members["a"].waiting_for_reply);
	assert!(!s.members["b"].stopped);
	assert!(!s.finished());

	accept(
		&mut s,
		Change::Routed(Route::Answered {
			request_id: None,
			from: "b".into(),
			node_task: None,
			text: "ok".into(),
		}),
	);
	accept(
		&mut s,
		Change::RunEnded {
			run: run_b1,
			task: task_b,
			phase: aidash_domain::RunPhase::Completed,
		},
	);
	accept(
		&mut s,
		Change::RunBound {
			participant: "a".into(),
			run: run_a2,
		},
	);
	assert!(!s.members["a"].waiting_for_reply);
	accept(
		&mut s,
		Change::Routed(Route::Answered {
			request_id: None,
			from: "a".into(),
			node_task: None,
			text: "done".into(),
		}),
	);
	accept(
		&mut s,
		Change::RunEnded {
			run: run_a2,
			task: task_a,
			phase: aidash_domain::RunPhase::Completed,
		},
	);
	assert!(s.finished());

	// Work Queue item participant waiting for reply (#1557)
	let (mut qs, _) = setup(1);
	accept(&mut qs, dispatch(0));
	let pt = Uuid::from_u128(9101);
	let pr1 = Uuid::from_u128(9102);
	let pr2 = Uuid::from_u128(9103);
	accept(
		&mut qs,
		Change::ItemParticipantBound {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			participant: "d".into(),
			task: pt,
			run: Some(pr1),
			external_agent: None,
		},
	);
	let mut exec = topology::work_queue::execution::ItemExecution::new(
		"0",
		qs.queues["q"].state.items["0"].entries.clone(),
	);
	exec.open_requests
		.push(topology::work_queue::execution::OpenRequest {
			request_id: "req-1".into(),
			asker: "d".into(),
			asker_task: pt,
			target: "c".into(),
			thread: "d-c".into(),
			kind: topology::work_queue::execution::OpenRequestKind::ExternalMember,
			child_task_id: None,
			files: None,
		});
	let qs_rev = qs.revision;
	accept(
		&mut qs,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision: qs_rev,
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
	let (_, effects) = accept_with_effects(
		&mut qs,
		Change::RunEnded {
			run: pr1,
			task: pt,
			phase: aidash_domain::RunPhase::Completed,
		},
	);
	assert!(effects.is_empty());
	assert!(qs.current_attempt("q", "0").unwrap().participants["d"].waiting_for_reply);
	assert!(qs.has_waiting_for_reply());
	assert!(!qs.finished());
	accept(
		&mut qs,
		Change::ItemRunBound {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			task: pt,
			run: pr2,
		},
	);
	assert!(!qs.has_waiting_for_reply());
	accept(&mut qs, settle(0, task(0, 1), done()));
	accept(
		&mut qs,
		Change::RunEnded {
			run: pr2,
			task: pt,
			phase: aidash_domain::RunPhase::Cancelled,
		},
	);
	assert!(qs.finished());
}

#[test]
fn node_stop_warning_and_items_advanced_preserve_lifecycle_state() {
	let target =
		aidash_domain::nodes::NodeAddress::parse("aidash://peer/brave-otter-k3m9q2xa").unwrap();
	let topology = json!({
		"participants":[{"id":"remote","node":target,"why":"review"}],
		"threads":[], "entry_points":["remote"], "exit_points":["remote"], "why_entry_exit":"review",
	});
	let (mut s, _) = start_team(topology, &[]);
	accept(
		&mut s,
		Change::Routed(Route::HandedOff { text: "go".into() }),
	);
	let nt = Uuid::from_u128(9201);
	accept(
		&mut s,
		Change::Routed(Route::NodeBound {
			participant: "remote".into(),
			task: nt,
			queue_key: None,
		}),
	);
	let (_, effects) = accept_with_effects(&mut s, Change::NodeStopRequested { task: nt });
	assert_eq!(effects, vec![Effect::RequestNodeStop { task: nt }]);
	assert!(s.has_unconfirmed_node_stop(nt));
	assert!(!s.unconfirmed_ends()[0].warned);
	accept(
		&mut s,
		Change::EndWarningRecorded {
			kind: EndKind::Node,
			id: nt,
		},
	);
	assert!(s.unconfirmed_ends()[0].warned);
	assert!(!s.finished());
	accept(&mut s, Change::NodeStopConfirmed { task: nt });
	assert!(s.unconfirmed_ends().is_empty());
}

/// A stop writes wait reasons and history for the items it cancelled through
/// `ItemsAdvanced`; the Journal must accept that progress after the stop while
/// keeping every item's lifecycle as the stop left it (#1732 E2E).
#[test]
fn progress_after_a_parent_stop_is_recorded_without_changing_lifecycle() {
	use topology::work_queue::execution::ItemExecution;
	let (mut state, _) = setup_members(0, &["a", "b", "c", "d"]);
	accept(&mut state, enqueue(0, 2));
	take(&mut state);
	accept(&mut state, stop(Stop::Parent));
	let before: Vec<_> = state.queues["q"]
		.state
		.items
		.values()
		.map(|i| (i.item_id.clone(), i.status))
		.collect();
	assert!(before.iter().all(|(_, status)| status.is_terminal()));
	let prior = &state.queues["q"];
	let mut exec = ItemExecution::new("0", prior.state.items["0"].entries.clone());
	exec.push_event("stopped", None, None, None, None, None, None);
	let progress = QueueProgress {
		executions: BTreeMap::from([("0".into(), ItemExecutionProgress::from_execution(&exec))]),
		wave_waiters: prior.wave_waiters.clone(),
		waiter: prior.waiter.clone(),
		last_evaluated_at: prior.last_evaluated_at,
		settled_trees: prior.settled_trees.clone(),
	};
	let revision = state.revision;
	accept(
		&mut state,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::from([("q".into(), progress)]),
			work: None,
			draining: None,
		})),
	);
	let after: Vec<_> = state.queues["q"]
		.state
		.items
		.values()
		.map(|i| (i.item_id.clone(), i.status))
		.collect();
	assert_eq!(before, after);
	assert_eq!(
		state.queues["q"].executions["0"]
			.history
			.last()
			.unwrap()
			.operation,
		"stopped"
	);
}

/// One row changes per event. An unchanged sibling must survive every delta,
/// and a refusal after a valid update must not leak a partially updated queue.
#[test]
fn replay_sparse_item_progress_preserves_siblings_and_rolls_back_bad_deltas() {
	for count in [1, 215] {
		let (initial, mut events) = setup(count);
		let queue = &initial.queues["q"];
		for (id, row) in &queue.state.items {
			let sequence = events.last().unwrap().sequence + 1;
			let mut exec = topology::work_queue::execution::ItemExecution::new(
				id.clone(),
				row.entries.clone(),
			);
			exec.push_event("ask", None, None, None, None, Some(id.clone()), None);
			let progress = QueueProgress {
				executions: BTreeMap::from([(
					id.clone(),
					ItemExecutionProgress::from_execution(&exec),
				)]),
				wave_waiters: queue.wave_waiters.clone(),
				waiter: queue.waiter.clone(),
				..Default::default()
			};
			events.push(Event {
				sequence,
				cause: Some(sequence - 1),
				dedup_key: format!("item-{sequence}"),
				trace_id: initial.trace_id.unwrap(),
				at: DateTime::UNIX_EPOCH,
				sender_task: None,
				change: Change::ItemsAdvanced(Box::new(ItemProgress {
					revision: initial.revision,
					queues: BTreeMap::from([("q".into(), progress)]),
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
		let executions = &rebuilt.queues["q"].executions;
		assert_eq!(executions.len(), count);
		assert!(
			executions
				.iter()
				.all(|(id, exec)| exec.history[0].request_id.as_ref() == Some(id))
		);

		let mut invalid = events.last().unwrap().clone();
		invalid.sequence += 1;
		invalid.dedup_key = "invalid".into();
		let Change::ItemsAdvanced(progress) = &mut invalid.change else {
			unreachable!()
		};
		let changes = &mut progress.queues.get_mut("q").unwrap().executions;
		let mut updated = changes.first_entry().unwrap().get().clone();
		updated.next_seq += 1;
		changes.insert(updated.item_id.clone(), updated.clone());
		changes.insert("wrong-key".into(), updated);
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

/// Two askers, `a` and `c`, each declare an Ask to `b`.
fn two_asker_team() -> (State, Vec<Event>) {
	let agents = ["a", "b", "c"].map(|id| json!({"id":id,"agent":"worker@1.0.0","why":"review"}));
	let thread = |from: &str| {
		json!({
			"id":format!("{from}-b"), "participants":[from,"b"], "writers":[from,"b"],
			"ask":[[from,"b"]], "pass":[], "why":"review"
		})
	};
	let (mut s, mut events) = start_team(
		json!({
			"participants":agents, "threads":[thread("a"), thread("c")],
			"entry_points":["a","c"], "exit_points":["a","c"], "why_entry_exit":"review"
		}),
		&["a", "b", "c"],
	);
	events.push(accept(
		&mut s,
		Change::Routed(Route::HandedOff {
			text: "review".into(),
		}),
	));
	(s, events)
}

/// Admit an Ask, then store it as a binary before keyed Asks wrote it.
fn plain_ask(s: &mut State, from: &str) -> Event {
	let Decision::Accepted { mut event, .. } = decide(
		s,
		command(
			s,
			Change::Routed(Route::Asked {
				request_id: None,
				from: from.into(),
				thread: format!("{from}-b"),
				to: "b".into(),
				text: "question".into(),
			}),
		),
	)
	.unwrap() else {
		panic!("declared ask was refused")
	};
	if let Change::Routed(Route::Asked { request_id, .. }) = &mut event.change {
		*request_id = None;
	}
	s.apply(&event).unwrap();
	event
}

fn answered(request_id: Option<&str>) -> Change {
	Change::Routed(Route::Answered {
		request_id: request_id.map(Into::into),
		from: "b".into(),
		node_task: None,
		text: "answer".into(),
	})
}

fn refusal(s: &State, change: Change) -> Refusal {
	match decide(s, command(s, change)).unwrap() {
		Decision::Refused { reason, .. } => reason,
		other => panic!(
			"expected a refusal, got {}",
			matches!(other, Decision::Accepted { .. })
		),
	}
}

#[test]
fn an_implicit_return_answers_every_plain_ask_at_admission_and_on_replay() {
	let (mut s, mut events) = two_asker_team();
	events.push(plain_ask(&mut s, "a"));
	events.push(plain_ask(&mut s, "c"));
	assert!(
		s.work
			.held_requests("b")
			.iter()
			.all(|held| held.request_id.is_none()),
		"plain Asks carry no ID"
	);
	// No ID can select one of them: a guess is told to omit it and consumes nothing.
	assert_eq!(
		refusal(&s, answered(Some("req-guessed"))),
		Refusal::Invalid(topology::team::ReplyRefusal::Unkeyed.message().into())
	);
	assert_eq!(s.work.held_requests("b").len(), 2);
	// Phase 1 admits only plain Asks, so a new implicit return keeps the
	// historical rule and answers both instead of leaving them unanswerable.
	let mut admitted = s.clone();
	accept(&mut admitted, answered(None));
	assert!(admitted.work.held_requests("b").is_empty());
	assert!(admitted.work.waiting_for("a").is_empty());
	assert!(admitted.work.waiting_for("c").is_empty());
	// The previous binary accepted one implicit return for both Asks.
	let cmd = command(&s, answered(None));
	events.push(Event {
		sender_task: cmd.sender_task,
		sequence: s.sequence + 1,
		cause: cmd.cause,
		dedup_key: cmd.dedup_key,
		trace_id: cmd.trace_id,
		at: cmd.at,
		change: cmd.change,
		send_hold: None,
		additional_send_holds: vec![],
	});
	let stored: Vec<Event> = serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
	let replayed = fold(&stored).unwrap();
	assert!(replayed.work.held_requests("b").is_empty());
	assert!(replayed.work.waiting_for("a").is_empty());
	assert!(replayed.work.waiting_for("c").is_empty());
}

#[test]
fn a_guessed_id_for_a_plain_ask_says_to_omit_it_and_the_omission_answers_once() {
	let (mut s, mut events) = two_asker_team();
	events.push(plain_ask(&mut s, "a"));
	let unkeyed = Refusal::Invalid(topology::team::ReplyRefusal::Unkeyed.message().into());
	assert_eq!(refusal(&s, answered(Some("req-guessed"))), unkeyed);
	assert!(
		!s.work.held_requests("b").is_empty(),
		"a refusal consumes nothing"
	);
	events.push(accept(&mut s, answered(None)));
	assert!(s.work.waiting_for("a").is_empty());
	assert_eq!(refusal(&s, answered(None)), Refusal::StaleHolder);
	assert_eq!(
		value(&fold(&events).unwrap()),
		value(&s),
		"the accepted return replays"
	);

	// A wrong ID for a keyed Ask still names the header to copy, and a
	// mixed set of targets is never consumed by a guess or an omission.
	let (mut s, _) = two_asker_team();
	plain_ask(&mut s, "a");
	accept(
		&mut s,
		Change::Routed(Route::Asked {
			request_id: None,
			from: "c".into(),
			thread: "c-b".into(),
			to: "b".into(),
			text: "keyed".into(),
		}),
	);
	let unknown = Refusal::Invalid(topology::team::ReplyRefusal::Unknown.message().into());
	assert_eq!(refusal(&s, answered(Some("req-wrong"))), unknown);
	assert_eq!(
		refusal(&s, answered(None)),
		Refusal::Invalid(topology::team::ReplyRefusal::Ambiguous.message().into())
	);
	assert_eq!(s.work.held_requests("b").len(), 2);
}

#[test]
fn joining_node_completion_answers_multiple_distinct_asks_bound_to_one_task() {
	let doc = json!({
		"participants": [
			{"id": "a", "agent": "worker@1.0.0", "why": "review"},
			{"id": "c", "agent": "worker@1.0.0", "why": "review"},
			{"id": "peer", "node": "aidash://peer/brave-otter-k3m9q2xa", "why": "review"}
		],
		"threads": [
			{"id": "a-peer", "participants": ["a", "peer"], "writers": ["a", "peer"], "ask": [["a", "peer"]], "pass": [], "why": "review"},
			{"id": "c-peer", "participants": ["c", "peer"], "writers": ["c", "peer"], "ask": [["c", "peer"]], "pass": [], "why": "review"}
		],
		"entry_points": ["a", "c"],
		"exit_points": ["a", "c"],
		"why_entry_exit": "review"
	});
	let (mut s, mut events) = start_team(doc, &["a", "c"]);
	events.push(accept(
		&mut s,
		Change::Routed(Route::HandedOff {
			text: "review".into(),
		}),
	));
	events.push(accept(
		&mut s,
		Change::Routed(Route::Asked {
			request_id: None,
			from: "a".into(),
			thread: "a-peer".into(),
			to: "peer".into(),
			text: "from a".into(),
		}),
	));
	events.push(accept(
		&mut s,
		Change::Routed(Route::Asked {
			request_id: None,
			from: "c".into(),
			thread: "c-peer".into(),
			to: "peer".into(),
			text: "from c".into(),
		}),
	));
	let node_task = Uuid::from_u128(999);
	events.push(accept(
		&mut s,
		Change::Routed(Route::NodeBound {
			participant: "peer".into(),
			task: node_task,
			queue_key: None,
		}),
	));
	// Node completion carries `request_id: None` and `node_task: Some(node_task)`;
	// it must complete both distinct Asks bound to that Task without ambiguity refusal.
	let Decision::Accepted {
		event: answered_event,
		notices,
		..
	} = decide(
		&s,
		command(
			&s,
			Change::Routed(Route::Answered {
				request_id: None,
				from: "peer".into(),
				node_task: Some(node_task),
				text: "combined answer".into(),
			}),
		),
	)
	.unwrap()
	else {
		panic!("task-bound Node completion for multiple joined Asks must be accepted")
	};
	s.apply(&answered_event).unwrap();
	events.push(answered_event);
	assert!(s.work.waiting_for("a").is_empty());
	assert!(s.work.waiting_for("c").is_empty());
	assert!(notices.iter().any(|n| n.recipient.as_deref() == Some("a")));
	assert!(notices.iter().any(|n| n.recipient.as_deref() == Some("c")));
	assert_eq!(value(&fold(&events).unwrap()), value(&s));
}
