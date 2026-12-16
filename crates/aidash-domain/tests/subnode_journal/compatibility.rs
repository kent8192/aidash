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
			"item_id":"0","revision":1,"entries":["d"],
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
fn a_legacy_retry_reuses_only_the_live_attempt() {
	let (mut state, mut events) = setup(2);
	let batch = take(&state);
	events.push(accept(&mut state, batch));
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
	push(
		&mut events,
		json!({"item_phase_changed":{
			"queue":"q","item":"0","attempt":1,"phase":"running"
		}}),
	);
	push(
		&mut events,
		json!({"item_participant_bound":{
			"queue":"q","item":"0","attempt":1,"participant":"d","task":worker,"run":first
		}}),
	);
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
			"item_id":"0","revision":1,"entries":["d"],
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

	push(
		&mut events,
		json!({"run_ended":{"run":second,"task":task(1,1),"phase":"CANCELLED"}}),
	);
	assert!(!fold(&events).unwrap().finished());
	push(
		&mut events,
		json!({"run_ended":{"run":first,"task":worker,"phase":"COMPLETED"}}),
	);
	assert!(fold(&events).unwrap().finished());
}

#[test]
fn unknown_or_ambiguous_journal_input_is_not_silently_downgraded() {
	for change in [
		json!({"unknown_dispatch":{"queue":"q"}}),
		json!({"item_dispatched":{
			"queue":"q","item":"0","task":task(0,1),"budget_refused":false,"attempt":2
		}}),
		progress(json!({"item_id":"0","revision":1,"phase":"running"})),
		progress(json!({"item_id":"0","revision":1,"participants":{}})),
	] {
		assert!(
			serde_json::from_value::<Change>(change.clone()).is_err(),
			"{change}"
		);
	}
}
