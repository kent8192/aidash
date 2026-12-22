//! Saved JSON crosses a reader upgrade without running the new writer.
use super::*;
use topology::work_queue::execution::{ItemParticipantStatus, ItemPhase};

fn stored(events: &[Event], change: Value) -> Event {
	let previous = events.last().unwrap();
	serde_json::from_value(json!({
		"sequence": previous.sequence + 1,
		"cause": previous.sequence,
		"dedup_key": format!("stored-{}", previous.sequence + 1),
		"trace_id": previous.trace_id,
		"at": previous.at,
		"change": change,
	}))
	.unwrap()
}

fn push(events: &mut Vec<Event>, change: Value) {
	events.push(stored(events, change));
}

fn readmit() -> Value {
	json!({"readmitted":{"queue":"q","item":"0","attempt":1,"task":task(0,1)}})
}

fn progress(execution: Value) -> Value {
	json!({"items_advanced":{
		"revision":1,"work":null,"draining":null,
		"queues":{"q":{
			"executions":{"0":execution},"wave_waiters":{},"waiter":"a",
			"last_evaluated_at":null,"settled_trees":[]
		}}
	}})
}

#[test]
fn correction_and_fresh_start_replay_across_a_window_change() {
	let (_, mut events) = setup(2);
	push(
		&mut events,
		json!({"item_dispatched":{
			"queue":"q","item":"0","task":task(0,1),"budget_refused":false
		}}),
	);
	push(
		&mut events,
		json!({"item_phase_changed":{
			"queue":"q","item":"0","attempt":1,"phase":"waiting_for_correction"
		}}),
	);
	push(
		&mut events,
		progress(json!({
			"item_id":"0","entries":["d"],
			"pending_notices":[{"recipient":"d","messages":["Revise the page"]}]
		})),
	);
	let waiting = fold(&events).unwrap();
	assert_eq!(waiting.queues["q"].state.running_count(), 0);
	let fresh = json!({"item_dispatched":{
		"queue":"q","item":"1","task":task(1,1),"budget_refused":false
	}});
	assert!(fold(events.iter().chain([&stored(&events, fresh.clone())])).is_err());

	push(&mut events, readmit());
	let resumed = fold(&events).unwrap();
	let q = &resumed.queues["q"];
	assert_eq!(q.state.running_count(), 1);
	assert!(!q.state.items["0"].awaiting_correction);
	assert_eq!(q.executions["0"].phase, ItemPhase::Running);
	assert_eq!(
		q.executions["0"].pending_notices[0].messages,
		["Revise the page"]
	);
	assert_eq!(q.state.items["1"].attempts, 0);
	let mut capped = events.clone();
	push(
		&mut capped,
		json!({"limit_changed":{"queue":"q","limit":1}}),
	);
	push(&mut capped, fresh.clone());
	assert!(matches!(fold(&capped), Err(Refusal::Invalid(_))));

	push(&mut events, fresh);
	let replay = fold(events.iter().chain(&events)).unwrap();
	let q = &replay.queues["q"].state;
	assert_eq!(q.running_count(), 2);
	for (i, row) in q.items.values().enumerate() {
		assert_eq!(row.child_task_id, Some(task(i, 1)));
		assert_eq!(row.attempts, 1);
	}
}

#[test]
fn a_retry_reuses_only_the_live_attempt() {
	let (mut state, mut events) = setup(2);
	events.extend(take(&mut state));
	events.push(accept(
		&mut state,
		settle(0, task(0, 1), Outcome::Retry("pod lost".into())),
	));
	events.push(accept(&mut state, settle(1, task(1, 1), done())));
	events.push(accept(&mut state, enqueue(2, 1)));

	for invalid in [
		json!({"readmitted":{"queue":"q","item":"0","attempt":2,"task":task(0,1)}}),
		json!({"readmitted":{"queue":"q","item":"0","attempt":1,"task":task(1,1)}}),
	] {
		assert!(matches!(
			state.apply(&stored(&events, invalid)),
			Err(Refusal::StaleHolder)
		));
		assert_eq!(state.queues["q"].state.running_count(), 0);
	}

	// A delayed confirmation for the completed item must not affect
	// the still-reusable Task of its sibling.
	push(
		&mut events,
		json!({"item_task_ended":{
			"queue":"q","item":"1","attempt":1,"task":task(1,1)
		}}),
	);
	let mut ended = events.clone();
	push(
		&mut ended,
		json!({"item_task_ended":{
			"queue":"q","item":"0","attempt":1,"task":task(0,1)
		}}),
	);
	push(&mut ended, readmit());
	assert!(matches!(fold(&ended), Err(Refusal::Ended)));
	ended.pop();
	push(
		&mut ended,
		json!({"item_dispatched":{
			"queue":"q","item":"0","task":task(0,2),"budget_refused":false
		}}),
	);
	let next = fold(&ended).unwrap();
	assert_eq!(next.queues["q"].state.items["0"].attempts, 2);

	push(&mut events, readmit());
	push(
		&mut events,
		json!({"item_dispatched":{
			"queue":"q","item":"2","task":task(2,1),"budget_refused":false
		}}),
	);
	let replay = fold(&events).unwrap();
	let q = &replay.queues["q"].state;
	assert_eq!(q.running_count(), 2);
	assert_eq!(q.items["0"].attempts, 1);
	assert_eq!(q.items["0"].child_task_id, Some(task(0, 1)));
	assert_eq!(q.items["2"].child_task_id, Some(task(2, 1)));
	assert_ne!(q.items["0"].wave, q.items["2"].wave);
}

#[test]
fn recovery_rechecks_the_saved_hold_and_first_eligible_item() {
	let (mut state, mut events) = setup(2);
	events.extend(take(&mut state));
	assert_eq!(state.queues["q"].state.running_count(), 2);
	events.push(accept(
		&mut state,
		settle(0, task(0, 1), Outcome::Retry("pod lost".into())),
	));
	events.push(accept(
		&mut state,
		settle(
			1,
			task(1, 1),
			Outcome::SignIn {
				profile: topology::work_queue::AcpProfileKey {
					requester: "alice".into(),
					harness: "claude_code".into(),
				},
				request_id: "request-1".into(),
			},
		),
	));
	let second = json!({"readmitted":{"queue":"q","item":"1","attempt":1,"task":task(1,1)}});
	for change in [readmit(), second.clone()] {
		assert!(fold(events.iter().chain([&stored(&events, change)])).is_err());
	}
	push(
		&mut events,
		json!({"hold_released":{"queue":"q","sign_in":true}}),
	);
	assert!(matches!(
		fold(events.iter().chain([&stored(&events, second.clone())])),
		Err(Refusal::Invalid(_))
	));
	push(&mut events, readmit());
	push(&mut events, second);
	let replay = fold(&events).unwrap();
	let queue = &replay.queues["q"].state;
	assert_eq!(queue.running_count(), 2);
	assert_eq!(queue.sign_in_hold, None);
	for (i, row) in queue.items.values().enumerate() {
		assert_eq!((row.child_task_id, row.attempts), (Some(task(i, 1)), 1));
	}
}

#[test]
fn post_stop_history_waits_for_both_settled_and_cancelled_runs() {
	let (_, mut events) = setup(2);
	let worker = Uuid::from_u128(501);
	let first = Uuid::from_u128(601);
	let second = Uuid::from_u128(602);
	for i in 0..2 {
		push(
			&mut events,
			json!({"item_dispatched":{
				"queue":"q","item":i.to_string(),"task":task(i,1),"budget_refused":false
			}}),
		);
	}
	// The first binding can precede both the phase and the metadata
	// snapshot when a new Task hands work to its entry Participant.
	push(
		&mut events,
		json!({"item_participant_bound":{
			"queue":"q","item":"0","attempt":1,"participant":"d","task":worker,"run":first
		}}),
	);
	push(
		&mut events,
		progress(json!({
			"item_id":"0","entries":["d"],
			"history":[{"seq":1,"operation":"start"}],"next_seq":2
		})),
	);
	let bound = fold(&events).unwrap();
	let execution = &bound.queues["q"].executions["0"];
	assert_eq!(execution.phase, ItemPhase::Running);
	assert_eq!(execution.participants["d"].run, Some(first));
	push(
		&mut events,
		json!({"item_participant_updated":{
			"queue":"q","item":"0","attempt":1,"participant":"d","status":"returned"
		}}),
	);
	push(
		&mut events,
		json!({"item_run_bound":{
			"queue":"q","item":"1","attempt":1,"task":task(1,1),"run":second
		}}),
	);
	push(
		&mut events,
		json!({"judge_failed":{
			"queue":"q","item":"0","attempt":1,"error":"unavailable"
		}}),
	);
	let judging = fold(&events).unwrap();
	let attempt = judging.current_attempt("q", "0").unwrap();
	assert_eq!(attempt.judge_failures, 1);
	assert_eq!(
		attempt.judge_retry_at,
		Some(events.last().unwrap().at + chrono::Duration::minutes(1))
	);
	push(
		&mut events,
		json!({"settled":{
			"queue":"q","item":"0","task":task(0,1),"outcome":{"completed":{"summary":"ok"}}
		}}),
	);
	push(
		&mut events,
		json!({"stopped":{"scope":"parent","reason":"cancel rest"}}),
	);
	push(
		&mut events,
		progress(json!({
			"item_id":"0","entries":["d"],
			"history":[{"seq":1,"operation":"published"}],"next_seq":2
		})),
	);
	push(
		&mut events,
		json!({"end_warning_recorded":{"kind":"run","id":second}}),
	);
	let stopped = fold(&events).unwrap();
	let q = &stopped.queues["q"];
	assert_eq!(q.state.running_count(), 0);
	assert_eq!(q.state.items["0"].status, Status::Completed);
	assert_eq!(q.state.items["1"].status, Status::Cancelled);
	assert_eq!(q.executions["0"].phase, ItemPhase::Completed);
	assert_eq!(
		q.executions["0"].participants["d"].status,
		ItemParticipantStatus::Completed
	);
	assert_eq!(q.executions["0"].history[0].operation, "published");
	assert!(!stopped.finished());
	assert!(!stopped.is_stop_settled());
	assert_eq!(stopped.unconfirmed_ends().len(), 2);
	assert!(
		stopped
			.unconfirmed_ends()
			.iter()
			.any(|end| end.id == second && end.warned)
	);
	for invalid in [
		json!({"run_ended":{"run":first,"task":task(1,1),"phase":"COMPLETED"}}),
		json!({"run_ended":{"run":first,"task":worker,"phase":"THINKING"}}),
	] {
		assert!(fold(events.iter().chain([&stored(&events, invalid)])).is_err());
	}

	push(
		&mut events,
		json!({"run_ended":{"run":second,"task":task(1,1),"phase":"CANCELLED"}}),
	);
	assert!(!fold(&events).unwrap().finished());
	push(
		&mut events,
		json!({"run_ended":{"run":first,"task":worker,"phase":"COMPLETED"}}),
	);
	let settled = fold(&events).unwrap();
	assert!(settled.finished());
	assert!(settled.is_stop_settled());
	assert!(settled.unconfirmed_ends().is_empty());
}

#[test]
fn legacy_participant_stop_does_not_wait_for_an_unwritten_confirmation() {
	let (mut state, mut events) = setup(0);
	let member_task = state.members["b"].task;
	let run = Uuid::from_u128(703);
	events.push(accept(
		&mut state,
		Change::RunBound {
			participant: "b".into(),
			run,
		},
	));
	let stop = json!({"stopped":{"scope":{"participant":"b"},"reason":"done"}});
	let mut legacy = events.clone();
	push(&mut legacy, stop.clone());
	let before = fold(&legacy).unwrap();
	assert!(before.finished());
	assert!(!before.requires_lifecycle_writer());

	// After a lifecycle record a partial stop must wait for its own Run.
	events.push(accept(&mut state, enqueue(0, 1)));
	events.push(accept(&mut state, dispatch(0)));
	events.push(accept(&mut state, settle(0, task(0, 1), done())));
	push(&mut events, stop);
	let waiting = fold(&events).unwrap();
	assert!(waiting.has_unconfirmed_run_end(run));
	assert!(!waiting.finished());
	push(
		&mut events,
		json!({"run_ended":{"run":run,"task":member_task,"phase":"CANCELLED"}}),
	);
	assert!(fold(&events).unwrap().finished());
}

#[test]
fn unknown_or_ambiguous_journal_input_is_not_silently_downgraded() {
	let (state, events) = setup(1);
	let mut envelope = json!(events.last().unwrap());
	envelope["future_dispatch"] = json!({"item":"0"});
	assert!(serde_json::from_value::<Event>(envelope).is_err());
	for change in [
		// A full queue delta could reset a live item, and progress that names
		// a revision could move an attempt off its pin (ADR 0249).
		json!({"items_advanced":{"revision":1,"queues":state.queues}}),
		progress(json!({"item_id":"0","revision":1})),
		progress(json!({"item_id":"0","document":state.topology.unwrap().document})),
		json!({"taken":{"queue":"q","tasks":{"0":task(0,1)},"budget_refused":false}}),
		json!({"unknown_dispatch":{"queue":"q"}}),
		json!({"item_dispatched":{
			"queue":"q","item":"0","task":task(0,1),"budget_refused":false,"attempt":2
		}}),
		progress(json!({"item_id":"0","phase":"running"})),
		progress(json!({"item_id":"0","participants":{}})),
	] {
		assert!(
			serde_json::from_value::<Change>(change.clone()).is_err(),
			"{change}"
		);
	}
}

#[test]
fn empty_progress_has_the_same_lifecycle_boundary_before_and_after_storage() {
	let (mut state, mut events) = setup(1);
	let revision = state.revision;
	events.push(accept(
		&mut state,
		Change::ItemsAdvanced(Box::new(ItemProgress {
			revision,
			queues: BTreeMap::new(),
			work: None,
			draining: None,
		})),
	));
	let saved: Vec<Event> = serde_json::from_value(json!(events)).unwrap();
	let reloaded = fold(&saved).unwrap();
	assert!(!reloaded.requires_lifecycle_writer());
	assert_eq!(value(&state), value(&reloaded));
}

#[test]
fn judgment_reservation_survives_replay_and_fences_a_late_verdict() {
	let (mut state, mut events) = setup(1);
	events.push(accept(&mut state, dispatch(0)));
	events.push(accept(
		&mut state,
		Change::ItemPhaseChanged {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			phase: ItemPhase::ReadyToJudge,
		},
	));
	let lease = |generation, action| Change::JudgeLease {
		queue: "q".into(),
		item: "0".into(),
		attempt: 1,
		task: task(0, 1),
		generation,
		action,
	};
	events.push(accept(&mut state, lease(1, JudgeAction::Reserve)));
	let mut state = fold(&events).unwrap();
	let exec = &state.queues["q"].executions["0"];
	assert_eq!(exec.judge_generation, 1);
	let expires = exec.judge_until.unwrap();
	let mut second = command(&state, lease(2, JudgeAction::Reserve));
	assert!(matches!(
		decide(&state, command(&state, lease(2, JudgeAction::Reserve))).unwrap(),
		Decision::Refused { .. }
	));
	second.at = expires;
	let Decision::Accepted { event, .. } = decide(&state, second).unwrap() else {
		panic!("an expired reservation must be recoverable")
	};
	state.apply(&event).unwrap();
	events.push(event);
	assert!(matches!(
		decide(&state, command(&state, lease(1, JudgeAction::NotYet))).unwrap(),
		Decision::Refused { .. }
	));
	let mut result = command(&state, lease(2, JudgeAction::NotYet));
	result.at = expires;
	let Decision::Accepted { event, .. } = decide(&state, result).unwrap() else {
		panic!("current holder must be able to resume")
	};
	events.push(event);
	let replayed = fold(events.iter().chain(&events)).unwrap();
	let exec = &replayed.queues["q"].executions["0"];
	assert_eq!(exec.judge_not_yet_attempts, 1);
	assert!(exec.judge_until.is_none());
	assert_eq!(replayed.queues["q"].state.items["0"].attempts, 1);
	assert_eq!(
		replayed.current_attempt("q", "0").unwrap().judge_failures,
		0
	);
}
