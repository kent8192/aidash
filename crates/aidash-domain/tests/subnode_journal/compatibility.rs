//! Saved JSON crosses a reader upgrade without running the new writer.
use super::*;
use std::collections::BTreeSet;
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
			"pending_notices":[{"recipient":"d","messages":[{"words":{"by":"unrecorded","text":"Revise the page"}}]}]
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
		[NoticeText::unrecorded("Revise the page")]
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
		// a revision could move an attempt off its pin (ADR 0260).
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

#[test]
fn judge_dispatch_state_blocks_natural_expiry_and_local_not_yet_skips_lease() {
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

	// Local no-lease NotYet increments round without reserving a lease.
	let local = accept(&mut state, lease(0, JudgeAction::LocalNotYet));
	assert!(matches!(local.change, Change::JudgeLease { .. }));
	events.push(local);
	let exec = &state.queues["q"].executions["0"];
	assert_eq!(exec.judge_generation, 0);
	assert!(exec.judge_until.is_none());
	assert_eq!(exec.judge_not_yet_attempts, 1);

	// DispatchAuthorized, OutcomeUnknown, and HandoffCommitted each block Reserve past expiry.
	events.push(accept(&mut state, lease(1, JudgeAction::Reserve)));
	let expires = state.queues["q"].executions["0"].judge_until.unwrap();
	assert!(matches!(
		decide(&state, command(&state, lease(1, JudgeAction::LocalNotYet))).unwrap(),
		Decision::Refused { .. }
	));
	events.push(accept(&mut state, lease(1, JudgeAction::AuthorizeDispatch)));
	for blocked_state in [
		JudgeDispatchState::DispatchAuthorized,
		JudgeDispatchState::DispatchedOutcomeUnknown,
		JudgeDispatchState::HandoffCommitted,
	] {
		match blocked_state {
			JudgeDispatchState::DispatchAuthorized => {}
			JudgeDispatchState::DispatchedOutcomeUnknown => {
				events.push(accept(&mut state, lease(1, JudgeAction::OutcomeUnknown)));
			}
			JudgeDispatchState::HandoffCommitted => {
				events.push(accept(&mut state, lease(1, JudgeAction::HandoffCommitted)));
			}
		}
		assert_eq!(
			state
				.current_attempt("q", "0")
				.unwrap()
				.judge_dispatch_state,
			Some(blocked_state)
		);
		let mut after_expiry = command(&state, lease(2, JudgeAction::Reserve));
		after_expiry.at = expires + chrono::Duration::minutes(1);
		assert!(
			matches!(
				decide(&state, after_expiry).unwrap(),
				Decision::Refused { .. }
			),
			"natural expiry must not reopen {blocked_state:?}"
		);
	}

	// Settling via Release clears both the lease and the dispatch marker. The
	// handed-off generation stays spent, so the item moves to the next one.
	events.push(accept(&mut state, lease(1, JudgeAction::Release)));
	assert!(state.queues["q"].executions["0"].judge_until.is_none());
	assert_eq!(
		state
			.current_attempt("q", "0")
			.unwrap()
			.judge_dispatch_state,
		None
	);
	assert_eq!(state.queues["q"].executions["0"].judge_generation, 2);
	events.push(accept(&mut state, lease(3, JudgeAction::Reserve)));
	assert_eq!(state.queues["q"].executions["0"].judge_generation, 3);

	// A lease ends even after its item went back to work.
	events.push(accept(
		&mut state,
		Change::ItemPhaseChanged {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			phase: ItemPhase::Running,
		},
	));
	assert!(matches!(
		decide(&state, command(&state, lease(3, JudgeAction::NotYet))).unwrap(),
		Decision::Refused { .. }
	));
	events.push(accept(&mut state, lease(3, JudgeAction::Release)));
	assert!(state.queues["q"].executions["0"].judge_until.is_none());
	let replayed = fold(&events).unwrap();
	assert_eq!(replayed.queues["q"].executions["0"].judge_generation, 3);
	assert_eq!(
		replayed.queues["q"].executions["0"].judge_not_yet_attempts,
		1
	);
}

#[test]
fn legacy_topology_requests_and_proposals_replay_without_opening_requests() {
	let (state, mut events) = setup(0);
	let task_a = state.members["a"].task;
	let legacy = [
		json!({"routed":{"topology_requested":{
			"from":"a","message":Uuid::from_u128(5),"reason":"Add a reviewer"
		}}}),
		json!({"routed":{"plan_proposed":{
			"from":"a","proposal":Uuid::from_u128(6),"reason":"Split the work"
		}}}),
	];
	for change in &legacy {
		let mut event = stored(&events, change.clone());
		event.sender_task = Some(task_a);
		events.push(event);
	}
	let replayed = fold(&events).unwrap();
	assert!(replayed.conductor_requests.is_empty());
	assert!(!replayed.has_outstanding_conductor_requests());
	assert_eq!(replayed.finished(), state.finished());
	// Rewriting the stored rows adds no key, so older readers still parse them.
	for (event, change) in events[events.len() - legacy.len()..].iter().zip(&legacy) {
		assert_eq!(&serde_json::to_value(&event.change).unwrap(), change);
	}
	let snapshot = serde_json::to_value(&replayed).unwrap();
	assert!(snapshot.get("conductor_requests").is_none(), "{snapshot}");
	let restored: State = serde_json::from_value(snapshot.clone()).unwrap();
	assert_eq!(serde_json::to_value(&restored).unwrap(), snapshot);
}

#[test]
fn profile_hold_events_do_not_cancel_healthy_siblings_and_fence_stale_releases() {
	let (mut state, mut events) = setup(2);
	let ext_worker = Uuid::from_u128(911);
	let ext_run = Uuid::from_u128(912);
	let healthy_run = Uuid::from_u128(913);
	for i in 0..2 {
		events.push(accept(&mut state, dispatch(i)));
	}
	events.push(accept(
		&mut state,
		Change::ItemParticipantBound {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			participant: "d".into(),
			task: ext_worker,
			run: Some(ext_run),
			external_agent: None,
		},
	));
	events.push(accept(
		&mut state,
		Change::ItemRunBound {
			queue: "q".into(),
			item: "1".into(),
			attempt: 1,
			task: task(1, 1),
			run: healthy_run,
		},
	));
	let profile = aidash_domain::external_agent::AcpProfileKey::new(
		"tenant-a",
		"alice",
		aidash_domain::external_agent::Harness::ClaudeCode,
	)
	.unwrap();
	let h1 = Uuid::from_u128(921);
	let h2 = Uuid::from_u128(922);

	let (open1, effects1) = accept_with_effects(
		&mut state,
		Change::ProfileHoldOpened {
			queue: "q".into(),
			hold: topology::work_queue::ProfileHoldRecord {
				hold_id: h1,
				profile: profile.clone(),
				kind: topology::work_queue::ProfileHoldKind::SignIn,
				hold_generation: 1,
				credential_generation: 0,
				reason: "sign in required".into(),
				resets_at: None,
				expired: false,
			},
			item: Some("0".into()),
			attempt: Some(1),
			participant: Some("d".into()),
		},
	);
	assert!(effects1.is_empty());
	events.push(open1);

	let (open2, effects2) = accept_with_effects(
		&mut state,
		Change::ProfileHoldOpened {
			queue: "q".into(),
			hold: topology::work_queue::ProfileHoldRecord {
				hold_id: h2,
				profile: profile.clone(),
				kind: topology::work_queue::ProfileHoldKind::SignIn,
				hold_generation: 2,
				credential_generation: 0,
				reason: "re-auth required".into(),
				resets_at: None,
				expired: false,
			},
			item: Some("0".into()),
			attempt: Some(1),
			participant: Some("d".into()),
		},
	);
	assert!(effects2.is_empty());
	events.push(open2);

	let (stale_rel, stale_effects) = accept_with_effects(
		&mut state,
		Change::ProfileHoldResolved {
			queue: "q".into(),
			hold_id: h1,
			hold_generation: 1,
			profile: profile.clone(),
			kind: topology::work_queue::ProfileHoldKind::SignIn,
			resolution: topology::work_queue::ProfileHoldResolution::Released {
				credential_generation: 1,
			},
			item: Some("0".into()),
			attempt: Some(1),
			participant: Some("d".into()),
		},
	);
	assert!(stale_effects.is_empty());
	events.push(stale_rel);
	assert_eq!(state.queues["q"].state.profile_holds[0].hold_id, h2);
	assert_eq!(
		state.queues["q"].state.items["0"].status,
		Status::WaitingSignIn
	);
	assert_eq!(state.queues["q"].state.items["1"].status, Status::Running);
	assert!(state.unconfirmed_ends().is_empty());

	let (rel2, effects_rel2) = accept_with_effects(
		&mut state,
		Change::ProfileHoldResolved {
			queue: "q".into(),
			hold_id: h2,
			hold_generation: 2,
			profile,
			kind: topology::work_queue::ProfileHoldKind::SignIn,
			resolution: topology::work_queue::ProfileHoldResolution::Released {
				credential_generation: 1,
			},
			item: Some("0".into()),
			attempt: Some(1),
			participant: Some("d".into()),
		},
	);
	assert!(effects_rel2.is_empty());
	events.push(rel2);

	let saved: Vec<Event> = serde_json::from_value(json!(events)).unwrap();
	let mut replayed = fold(&saved).unwrap();
	assert!(replayed.requires_lifecycle_writer());
	assert!(replayed.queues["q"].state.profile_holds.is_empty());
	assert_eq!(
		replayed.queues["q"].state.items["0"].status,
		Status::Pending
	);
	assert_eq!(
		replayed.queues["q"].state.items["1"].status,
		Status::Running
	);
	assert!(replayed.current_attempt("q", "1").unwrap().runs[&healthy_run].is_live());
	assert_eq!(
		replayed.current_attempt("q", "0").unwrap().participants["d"].status,
		ItemParticipantStatus::RetryPending
	);
	// The released attempt keeps its document until it takes a slot again.
	assert_eq!(
		replayed.queues["q"].executions["0"].phase,
		ItemPhase::WaitingForRecovery
	);
	accept(&mut replayed, serde_json::from_value(readmit()).unwrap());
	assert_eq!(
		replayed.queues["q"].executions["0"].phase,
		ItemPhase::Running
	);
}

fn hold(
	id: u128,
	generation: u64,
	kind: topology::work_queue::ProfileHoldKind,
) -> topology::work_queue::ProfileHoldRecord {
	topology::work_queue::ProfileHoldRecord {
		hold_id: Uuid::from_u128(id),
		profile: aidash_domain::external_agent::AcpProfileKey::new(
			"tenant-a",
			"alice",
			aidash_domain::external_agent::Harness::ClaudeCode,
		)
		.unwrap(),
		kind,
		hold_generation: generation,
		credential_generation: 0,
		reason: format!("{kind:?} {generation}"),
		resets_at: None,
		expired: false,
	}
}

fn open_hold(
	hold: &topology::work_queue::ProfileHoldRecord,
	item: usize,
	participant: &str,
) -> Change {
	Change::ProfileHoldOpened {
		queue: "q".into(),
		hold: hold.clone(),
		item: Some(item.to_string()),
		attempt: Some(1),
		participant: Some(participant.into()),
	}
}

/// The event names one waiter. The others wait for the same hold.
fn resolve_hold(
	hold: &topology::work_queue::ProfileHoldRecord,
	resolution: topology::work_queue::ProfileHoldResolution,
) -> Change {
	Change::ProfileHoldResolved {
		queue: "q".into(),
		hold_id: hold.hold_id,
		hold_generation: hold.hold_generation,
		profile: hold.profile.clone(),
		kind: hold.kind,
		resolution,
		item: Some("0".into()),
		attempt: Some(1),
		participant: Some("d".into()),
	}
}

fn seat_ids(item: usize, seat: &str) -> (Uuid, Uuid) {
	let base = 5000 + 100 * item as u128 + u128::from(seat.as_bytes()[0]);
	(Uuid::from_u128(base), Uuid::from_u128(base + 1000))
}

/// Items `0..items` run with seats `d` and `e`, each with a live Run.
fn running_pairs(items: usize) -> (State, Vec<Event>) {
	let mut doc = queue_topology(&["a", "c", "d"], "d");
	doc["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"e","agent":"worker@1.0.0","why":"review"}));
	for (from, to) in [("a", "e"), ("e", "c")] {
		doc["threads"].as_array_mut().unwrap().push(json!({
			"id":format!("{from}-{to}"), "participants":[from,to], "writers":[from,to],
			"ask":[], "pass":[[from,to]], "why":"review"
		}));
	}
	// `c` joins both seats now, so `a` may not ask it before they return.
	doc["threads"]
		.as_array_mut()
		.unwrap()
		.retain(|thread| thread["id"] != "a-c");
	doc["load_balancing"][0]["members"] = json!(["d", "e"]);
	let (mut state, mut events) = start_team(doc, &["a", "c", "d", "e"]);
	events.push(accept(&mut state, enqueue(0, items)));
	for i in 0..items {
		events.push(accept(&mut state, dispatch(i)));
		for seat in ["d", "e"] {
			let (task, run) = seat_ids(i, seat);
			events.push(accept(
				&mut state,
				Change::ItemParticipantBound {
					queue: "q".into(),
					item: i.to_string(),
					attempt: 1,
					participant: seat.into(),
					task,
					run: Some(run),
					external_agent: None,
				},
			));
		}
	}
	(state, events)
}

fn seat_status(state: &State, item: usize, seat: &str) -> ItemParticipantStatus {
	let item = item.to_string();
	let attempt = state.current_attempt("q", &item).unwrap();
	let status = attempt.participants[seat].status;
	assert_eq!(
		state.queues["q"].executions[&item].participants[seat].status, status,
		"the execution shows another status for {item}/{seat}"
	);
	status
}

#[test]
fn releasing_a_hold_wakes_every_participant_of_every_linked_item() {
	use topology::work_queue::{ProfileHoldKind, ProfileHoldResolution};
	let (mut state, mut events) = running_pairs(3);
	let first = hold(31, 1, ProfileHoldKind::SignIn);
	for (item, seat) in [(0, "d"), (0, "e"), (1, "d"), (1, "e")] {
		events.push(accept(&mut state, open_hold(&first, item, seat)));
		// The Run that hit the hold ends. Its seat keeps waiting.
		let (task, run) = seat_ids(item, seat);
		events.push(accept(
			&mut state,
			Change::RunEnded {
				run,
				task,
				phase: aidash_domain::RunPhase::Failed,
			},
		));
	}
	// A newer generation takes over only the seat that reported it. The others
	// still wait for the older one.
	let second = hold(32, 2, ProfileHoldKind::SignIn);
	events.push(accept(&mut state, open_hold(&second, 1, "e")));
	for (item, seat) in [(0, "d"), (0, "e"), (1, "d"), (1, "e")] {
		assert_eq!(
			seat_status(&state, item, seat),
			ItemParticipantStatus::Waiting
		);
	}
	assert_eq!(state.queues["q"].state.items["2"].status, Status::Running);

	// Seat e of item 1 also waits for the allowance of the same profile.
	let outage = hold(33, 1, ProfileHoldKind::AllowanceOutage);
	events.push(accept(&mut state, open_hold(&outage, 1, "e")));

	let (released, effects) = accept_with_effects(
		&mut state,
		resolve_hold(
			&second,
			ProfileHoldResolution::Released {
				credential_generation: 1,
			},
		),
	);
	events.push(released);
	assert!(effects.is_empty());
	for (item, seat) in [(0, "d"), (0, "e"), (1, "d"), (1, "e")] {
		assert_eq!(
			seat_status(&state, item, seat),
			ItemParticipantStatus::Waiting
		);
	}
	let (released, effects) = accept_with_effects(
		&mut state,
		resolve_hold(
			&first,
			ProfileHoldResolution::Released {
				credential_generation: 1,
			},
		),
	);
	events.push(released);
	assert!(effects.is_empty());
	for (item, seat) in [(0, "d"), (0, "e"), (1, "d")] {
		assert_eq!(
			seat_status(&state, item, seat),
			ItemParticipantStatus::RetryPending
		);
	}
	assert_eq!(seat_status(&state, 1, "e"), ItemParticipantStatus::Waiting);
	let items = &state.queues["q"].state.items;
	assert_eq!(items["0"].status, Status::Pending);
	assert_eq!(items["1"].status, Status::WaitingOutage);

	// The hold is gone, so an open that arrives late has nobody to resolve it.
	for late in [&first, &second] {
		let (event, reason) = step(&mut state, open_hold(late, 0, "d"));
		events.push(event);
		assert_eq!(reason, Some(Refusal::StaleHolder));
	}
	assert_eq!(state.queues["q"].state.items["0"].status, Status::Pending);
	assert_eq!(json!(fold(&events).unwrap()), json!(state));
}

#[test]
fn declining_a_hold_ends_every_linked_item_and_its_live_work() {
	use topology::work_queue::{ProfileHoldKind, ProfileHoldResolution};
	let (mut state, mut events) = running_pairs(3);
	let declined = hold(41, 1, ProfileHoldKind::ApiKey);
	for item in [0, 1] {
		events.push(accept(&mut state, open_hold(&declined, item, "d")));
	}
	let (event, effects) = accept_with_effects(
		&mut state,
		resolve_hold(
			&declined,
			ProfileHoldResolution::Declined {
				reason: "The requester declined.".into(),
			},
		),
	);
	events.push(event);
	for item in [0, 1] {
		assert!(effects.contains(&Effect::FailItemTask {
			task: task(item, 1)
		}));
		for seat in ["d", "e"] {
			let (task, run) = seat_ids(item, seat);
			assert!(effects.contains(&Effect::CancelParticipantTask { task }));
			assert!(effects.contains(&Effect::CancelRun { run }));
			assert!(
				state
					.unconfirmed_ends()
					.iter()
					.any(|end| end.kind == EndKind::Run && end.id == run)
			);
		}
		let id = item.to_string();
		let queue = &state.queues["q"];
		assert_eq!(queue.state.items[&id].status, Status::Failed);
		assert_eq!(queue.executions[&id].phase, ItemPhase::Failed);
		let attempt = state.current_attempt("q", &id).unwrap();
		assert!(attempt.item_task_ended);
		assert!(attempt.participants.values().all(|seat| seat.ended));
	}
	assert_eq!(effects.len(), 10);
	// The unrelated item keeps running, and the breaker did not count this.
	assert_eq!(state.queues["q"].state.items["2"].status, Status::Running);
	assert!(state.current_attempt("q", "2").unwrap().has_live_runs());
	assert_eq!(json!(fold(&events).unwrap()), json!(state));
}

fn release(credential_generation: u64) -> topology::work_queue::ProfileHoldResolution {
	topology::work_queue::ProfileHoldResolution::Released {
		credential_generation,
	}
}

fn run_ended(item: usize, seat: &str, phase: aidash_domain::RunPhase) -> Change {
	let (task, run) = seat_ids(item, seat);
	Change::RunEnded { run, task, phase }
}

#[test]
fn a_waiting_item_keeps_its_slot_until_its_last_sibling_stops() {
	use topology::work_queue::ProfileHoldKind;
	let (mut state, mut events) = running_pairs(1);
	events.push(accept(
		&mut state,
		Change::LimitChanged {
			queue: "q".into(),
			limit: Some(1),
		},
	));
	events.push(accept(&mut state, enqueue(1, 1)));
	let first = hold(51, 1, ProfileHoldKind::SignIn);
	events.push(accept(&mut state, open_hold(&first, 0, "d")));
	// Seat e still works, so the only slot stays taken.
	assert_eq!(
		state.queues["q"].state.items["0"].status,
		Status::WaitingSignIn
	);
	assert_eq!(state.queues["q"].state.running_count(), 1);
	assert!(step(&mut state.clone(), dispatch(1)).1.is_some());
	// The item continues in the slot that it never gave up.
	events.push(accept(&mut state, resolve_hold(&first, release(1))));
	let queue = &state.queues["q"];
	assert_eq!(queue.state.items["0"].status, Status::Running);
	assert_eq!(queue.executions["0"].phase, ItemPhase::Running);
	assert_eq!(queue.state.running_count(), 1);
	assert_eq!(
		seat_status(&state, 0, "d"),
		ItemParticipantStatus::RetryPending
	);
	assert_eq!(seat_status(&state, 0, "e"), ItemParticipantStatus::Working);
	assert!(
		step(
			&mut state.clone(),
			serde_json::from_value(readmit()).unwrap()
		)
		.1
		.is_some()
	);

	// Once the sibling stops as well, the slot is free for another item, and the
	// released item takes its turn like any other.
	let second = hold(52, 2, ProfileHoldKind::SignIn);
	events.push(accept(&mut state, open_hold(&second, 0, "d")));
	assert_eq!(state.queues["q"].state.running_count(), 1);
	events.push(accept(
		&mut state,
		run_ended(0, "e", aidash_domain::RunPhase::Completed),
	));
	assert_eq!(state.queues["q"].state.running_count(), 0);
	events.push(accept(&mut state, dispatch(1)));
	events.push(accept(&mut state, resolve_hold(&second, release(2))));
	assert_eq!(state.queues["q"].state.items["0"].status, Status::Pending);
	let (_, reason) = step(&mut state.clone(), dispatch_with(0, task(0, 2), false));
	assert!(reason.is_some());
	let (_, reason) = step(
		&mut state.clone(),
		serde_json::from_value(readmit()).unwrap(),
	);
	assert!(matches!(reason, Some(Refusal::Invalid(_))));
	events.push(accept(&mut state, settle(1, task(1, 1), done())));
	events.push(accept(
		&mut state,
		serde_json::from_value(readmit()).unwrap(),
	));
	assert_eq!(state.queues["q"].state.items["0"].status, Status::Running);
	assert_eq!(json!(fold(&events).unwrap()), json!(state));
}

#[test]
fn a_seat_waits_until_its_last_hold_is_released_in_either_order() {
	use topology::work_queue::ProfileHoldKind;
	let sign_in = hold(61, 1, ProfileHoldKind::SignIn);
	let outage = hold(62, 1, ProfileHoldKind::AllowanceOutage);
	for (first, last) in [(&sign_in, &outage), (&outage, &sign_in)] {
		let (mut state, mut events) = running_pairs(1);
		for hold in [&sign_in, &outage] {
			events.push(accept(&mut state, open_hold(hold, 0, "d")));
		}
		events.push(accept(&mut state, resolve_hold(first, release(1))));
		assert_eq!(seat_status(&state, 0, "d"), ItemParticipantStatus::Waiting);
		let seat = &state.current_attempt("q", "0").unwrap().participants["d"];
		assert_eq!(seat.held_by_hold_ids, BTreeSet::from([last.hold_id]));
		assert_eq!(seat.wait_reason.as_deref(), Some(last.reason.as_str()));
		events.push(accept(&mut state, resolve_hold(last, release(1))));
		assert_eq!(
			seat_status(&state, 0, "d"),
			ItemParticipantStatus::RetryPending
		);
		assert_eq!(json!(fold(&events).unwrap()), json!(state));
	}
}

#[test]
fn a_late_refusal_ends_only_the_items_that_waited_for_its_generation() {
	use topology::work_queue::{ProfileHoldKind, ProfileHoldResolution};
	let refused = hold(63, 1, ProfileHoldKind::ApiKey);
	let next = hold(64, 2, ProfileHoldKind::ApiKey);
	let (mut state, mut events) = running_pairs(2);
	events.push(accept(&mut state, open_hold(&refused, 0, "d")));
	// The refusal of the first hold is not delivered yet when item 1 opens the next.
	events.push(accept(&mut state, open_hold(&next, 1, "d")));
	let held = |state: &State, item: usize| {
		state.queues["q"].state.items[&item.to_string()]
			.held_by_hold_ids
			.clone()
	};
	assert_eq!(held(&state, 0), BTreeSet::from([refused.hold_id]));
	assert_eq!(held(&state, 1), BTreeSet::from([next.hold_id]));
	events.push(accept(
		&mut state,
		resolve_hold(
			&refused,
			ProfileHoldResolution::Declined {
				reason: "no key".into(),
			},
		),
	));
	let status = |state: &State, item: &str| state.queues["q"].state.items[item].status;
	assert_eq!(status(&state, "0"), Status::Failed);
	assert_eq!(status(&state, "1"), Status::WaitingApiKey);
	events.push(accept(&mut state, resolve_hold(&next, release(1))));
	assert_eq!(status(&state, "0"), Status::Failed);
	assert_eq!(
		seat_status(&state, 1, "d"),
		ItemParticipantStatus::RetryPending
	);
	assert!(state.queues["q"].state.profile_holds.is_empty());
	assert_eq!(json!(fold(&events).unwrap()), json!(state));
}

fn open_reconciliation(item: usize, participant: &str, request: Uuid) -> Change {
	Change::ItemReconciliationOpened {
		queue: "q".into(),
		item: item.to_string(),
		attempt: 1,
		participant: participant.into(),
		request,
		reason: "The connection was lost after the prompt.".into(),
	}
}

fn close_reconciliation(item: usize, request: Uuid) -> Change {
	Change::ItemReconciliationClosed {
		queue: "q".into(),
		item: item.to_string(),
		attempt: 1,
		request,
	}
}

#[test]
fn a_profile_hold_never_answers_an_unreconciled_operation() {
	use topology::work_queue::ProfileHoldKind;
	let request = Uuid::from_u128(71);
	let sign_in = hold(72, 1, ProfileHoldKind::SignIn);
	for reconciliation_first in [true, false] {
		let (mut state, mut events) = running_pairs(1);
		let mut opens = [
			open_reconciliation(0, "d", request),
			open_hold(&sign_in, 0, "e"),
		];
		if !reconciliation_first {
			opens.reverse();
		}
		for change in opens {
			events.push(accept(&mut state, change));
		}
		// The Run that hit the hold ends. The Run that asks stays alive.
		events.push(accept(
			&mut state,
			run_ended(0, "e", aidash_domain::RunPhase::Completed),
		));
		let status = |state: &State| state.queues["q"].state.items["0"].status;
		assert_eq!(status(&state), Status::NeedsReconciliation);
		// Both seats wait, so another item may use the slot.
		assert_eq!(state.queues["q"].state.running_count(), 0);
		events.push(accept(&mut state, resolve_hold(&sign_in, release(1))));
		assert_eq!(status(&state), Status::NeedsReconciliation);
		assert!(
			step(
				&mut state.clone(),
				serde_json::from_value(readmit()).unwrap()
			)
			.1
			.is_some()
		);
		events.push(accept(&mut state, close_reconciliation(0, request)));
		assert_eq!(status(&state), Status::Pending);
		// The Run that asked is still alive and continues with the answer.
		assert_eq!(seat_status(&state, 0, "d"), ItemParticipantStatus::Working);
		let (_, reason) = step(&mut state.clone(), close_reconciliation(0, request));
		assert_eq!(reason, Some(Refusal::StaleHolder));
		events.push(accept(
			&mut state,
			serde_json::from_value(readmit()).unwrap(),
		));
		assert_eq!(status(&state), Status::Running);
		assert_eq!(json!(fold(&events).unwrap()), json!(state));
	}
}

#[test]
fn an_item_that_gave_its_slot_back_takes_one_only_by_readmission() {
	let (mut state, mut events) = running_pairs(1);
	events.push(accept(
		&mut state,
		Change::LimitChanged {
			queue: "q".into(),
			limit: Some(1),
		},
	));
	let enqueued = accept(&mut state, enqueue(1, 1));
	events.push(enqueued);
	let requests = [Uuid::from_u128(91), Uuid::from_u128(92)];
	for (seat, request) in ["d", "e"].into_iter().zip(requests) {
		events.push(accept(&mut state, open_reconciliation(0, seat, request)));
	}
	assert_eq!(state.queues["q"].state.running_count(), 0);
	events.push(accept(&mut state, dispatch(1)));
	// One answer is not enough, and the slot belongs to item 1 now.
	events.push(accept(&mut state, close_reconciliation(0, requests[0])));
	let status = |state: &State| state.queues["q"].state.items["0"].status;
	assert_eq!(status(&state), Status::NeedsReconciliation);
	assert_eq!(state.queues["q"].state.running_count(), 1);
	events.push(accept(&mut state, close_reconciliation(0, requests[1])));
	assert_eq!(status(&state), Status::Pending);
	assert_eq!(state.queues["q"].state.running_count(), 1);
	let readmission = || serde_json::from_value::<Change>(readmit()).unwrap();
	assert!(step(&mut state.clone(), readmission()).1.is_some());
	events.push(accept(&mut state, settle(1, task(1, 1), done())));
	events.push(accept(&mut state, readmission()));
	assert_eq!(status(&state), Status::Running);
	assert_eq!(json!(fold(&events).unwrap()), json!(state));
}

#[test]
fn a_reconciliation_ends_with_the_run_that_asked() {
	let request = Uuid::from_u128(81);
	let (mut state, _) = running_pairs(1);
	accept(&mut state, open_reconciliation(0, "d", request));
	// Seat e still works, so the item keeps its slot.
	assert_eq!(state.queues["q"].state.running_count(), 1);
	accept(
		&mut state,
		run_ended(0, "d", aidash_domain::RunPhase::Cancelled),
	);
	let item = &state.queues["q"].state.items["0"];
	assert!(item.unreconciled.is_empty());
	assert_eq!(item.status, Status::Running);
	assert_eq!(
		seat_status(&state, 0, "d"),
		ItemParticipantStatus::Cancelled
	);
}

#[test]
fn a_sibling_failure_ends_a_waiting_item_as_failed() {
	use topology::work_queue::ProfileHoldKind;
	let sign_in = hold(91, 1, ProfileHoldKind::SignIn);
	for released_first in [false, true] {
		let (mut state, mut events) = running_pairs(1);
		events.push(accept(&mut state, open_hold(&sign_in, 0, "d")));
		events.push(accept(
			&mut state,
			run_ended(0, "e", aidash_domain::RunPhase::Failed),
		));
		if released_first {
			events.push(accept(&mut state, resolve_hold(&sign_in, release(1))));
		}
		// A retry or a success cannot come from an item that waits.
		let (_, reason) = step(
			&mut state.clone(),
			settle(0, task(0, 1), Outcome::Retry("again".into())),
		);
		assert_eq!(reason, Some(Refusal::StaleHolder));
		let (failed, effects) = accept_with_effects(
			&mut state,
			settle(
				0,
				task(0, 1),
				Outcome::Failed("The file is corrupt.".into()),
			),
		);
		events.push(failed);
		assert!(effects.contains(&Effect::FailItemTask { task: task(0, 1) }));
		assert!(effects.contains(&Effect::CancelRun {
			run: seat_ids(0, "d").1
		}));
		if !released_first {
			events.push(accept(&mut state, resolve_hold(&sign_in, release(1))));
		}
		let queue = &state.queues["q"];
		assert_eq!(queue.state.items["0"].status, Status::Failed);
		assert_eq!(queue.state.circuit_breaker.consecutive_logical_failures, 1);
		assert_eq!(json!(fold(&events).unwrap()), json!(state));
	}
}

#[test]
fn a_refused_item_fails_without_the_circuit_breaker_and_leaves_no_hold() {
	use topology::work_queue::ProfileHoldKind;
	let (mut state, mut events) = running_pairs(1);
	// The sibling waits for the account, so the item is parked when the seat that
	// drove the sign-in learns of the refusal.
	let api_key = hold(92, 1, ProfileHoldKind::ApiKey);
	events.push(accept(&mut state, open_hold(&api_key, 0, "d")));
	let (refused, effects) = accept_with_effects(
		&mut state,
		settle(
			0,
			task(0, 1),
			Outcome::Refused("The requester declined.".into()),
		),
	);
	events.push(refused);
	assert!(effects.contains(&Effect::FailItemTask { task: task(0, 1) }));
	let queue = &state.queues["q"];
	assert_eq!(queue.state.items["0"].status, Status::Failed);
	assert_eq!(queue.state.circuit_breaker.consecutive_logical_failures, 0);
	assert!(queue.state.circuit_breaker.unsettled.is_empty());
	assert!(queue.state.profile_holds.is_empty());
	assert_eq!(json!(fold(&events).unwrap()), json!(state));
}

#[test]
fn historical_external_agent_topology_and_legacy_outage_replay_cleanly() {
	let trace = Uuid::from_u128(77);
	let at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
	let doc: topology::Topology = serde_json::from_value(json!({
		"participants": [
			{"id": "ext", "external_agent": "claude-ext@1.0.0", "why": "legacy seat"},
			{"id": "helper", "agent": "worker@1.0.0", "why": "helper"},
			{"id": "collector", "agent": "collector@1.0.0", "why": "collector"}
		],
		"threads": [
			{
				"id": "t1",
				"participants": ["ext", "helper"],
				"writers": ["ext", "helper"],
				"ask": [["ext", "helper"]],
				"pass": [],
				"why": "pre-ADR-0252 outgoing ask"
			},
			{
				"id": "t2",
				"participants": ["ext", "collector"],
				"writers": ["ext"],
				"ask": [],
				"pass": [["ext", "collector"]],
				"why": "exit"
			}
		],
		"entry_points": ["ext"],
		"exit_points": ["collector"],
		"why_entry_exit": "historical replay"
	}))
	.unwrap();
	assert!(
		topology::validate(&doc, &topology::ALL_PARTICIPANTS)
			.iter()
			.any(|v| v.code == "external_agent_ask")
	);
	// A new command meets today's rules, whatever the caller checked before.
	let (_, reason) = step(
		&mut State::default(),
		Change::TopologyApplied(Box::new(AppliedTopology {
			document: doc.clone(),
			conductor: Uuid::from_u128(78),
			links: BTreeMap::new(),
			limits: BTreeMap::new(),
			bindings: BTreeMap::new(),
			confirmed_inputs: vec![],
		})),
	);
	assert!(matches!(reason, Some(Refusal::Invalid(_))));
	let applied = Event {
		sender_task: None,
		sequence: 1,
		cause: None,
		dedup_key: "hist-1".into(),
		trace_id: trace,
		at,
		change: Change::TopologyApplied(Box::new(AppliedTopology {
			document: doc,
			conductor: Uuid::from_u128(78),
			links: BTreeMap::new(),
			limits: BTreeMap::new(),
			bindings: BTreeMap::new(),
			confirmed_inputs: vec![],
		})),
		send_hold: None,
		additional_send_holds: vec![],
	};
	assert!(fold(&[applied]).is_ok());

	// Legacy Outcome::Outage, Outcome::Reconcile, and HoldReleased { sign_in: false } replay cleanly.
	let (mut state, mut events) = setup(2);
	events.push(accept(&mut state, dispatch(0)));
	events.push(accept(&mut state, dispatch(1)));
	push(
		&mut events,
		json!({"settled":{
			"queue":"q","item":"0","task":task(0,1),
			"outcome":{"outage":{
				"profile":{"requester":"alice","harness":"claude_code"},
				"reset_at":null,
				"reason":"legacy outage"
			}}
		}}),
	);
	push(
		&mut events,
		json!({"settled":{
			"queue":"q","item":"1","task":task(1,1),
			"outcome":{"reconcile":"legacy disconnect"}
		}}),
	);
	push(
		&mut events,
		json!({"hold_released":{"queue":"q","sign_in":false}}),
	);
	let replayed = fold(&events).unwrap();
	assert!(replayed.queues["q"].state.outage_hold.is_none());
	assert_eq!(
		replayed.queues["q"].state.items["0"].status,
		Status::Pending
	);
	assert_eq!(
		replayed.queues["q"].state.items["1"].status,
		Status::NeedsReconciliation
	);
}

#[test]
fn pinned_pass_only_wave_counts_actual_decisions_at_the_cutover_sequence() {
	let (_, mut events) = setup(146);
	let Change::TopologyApplied(applied) = &mut events[0].change else {
		panic!()
	};
	applied.document.load_balancing[0].acceptance = Some(topology::AcceptanceRequirement {
		recipients: vec!["c".into()],
		require_evidence: true,
	});
	let reference = Uuid::new_v4();
	push(&mut events, json!(dispatch(0)));
	push(
		&mut events,
		progress(json!({"item_id":"0","entries":["d"],"deliveries":{
			(reference.to_string()):{"recipient":"c","destination":{"member":{"task":Uuid::from_u128(12),"message":Uuid::new_v4()}},"requests":null,"decisions":[{"decision":"accept"}],"waiting_for_evidence":true}
		}})),
	);
	push(&mut events, json!(settle(0, task(0, 1), done())));
	let before = fold(&events).unwrap();
	assert!(!before.queues["q"].executions["0"].acceptance_met("q"));
	push(&mut events, json!("evidence_gates_retired"));
	let after = fold(&events).unwrap();
	assert_eq!(after.evidence_cutover, Some(after.sequence));
	let queue = &after.queues["q"];
	assert_eq!(queue.state.items.len(), 146);
	let first = &queue.executions["0"];
	assert!(first.acceptance_met("q"));
	assert!(
		first.pinned_document().unwrap().load_balancing[0]
			.acceptance
			.as_ref()
			.unwrap()
			.require_evidence
	);
	assert!(!first.deliveries[&reference].verified_at_acceptance);
	assert!(!first.deliveries[&reference].waiting_for_evidence);
	assert_eq!(first.deliveries[&reference].version(), 1);
	assert!(first.deliveries[&reference].requests.is_none());
}

#[test]
fn correction_count_survives_capacity_return_migration_and_predecessor_reenqueue() {
	let (mut state, mut events) = setup(1);
	for change in [
		Change::EvidenceGatesRetired,
		dispatch(0),
		Change::ItemPhaseChanged {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			phase: ItemPhase::ReadyToJudge,
		},
		Change::JudgeLease {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			task: task(0, 1),
			generation: 1,
			action: JudgeAction::Reserve,
		},
		Change::JudgeLease {
			queue: "q".into(),
			item: "0".into(),
			attempt: 1,
			task: task(0, 1),
			generation: 1,
			action: JudgeAction::NotYet,
		},
		settle(0, task(0, 1), Outcome::CapacityReturned),
		dispatch_with(0, task(0, 2), false),
	] {
		events.push(accept(&mut state, change));
	}
	let active = AdmissionPolicy {
		conductor_requests: true,
		image_hold_recovery: true,
		..AdmissionPolicy::default()
	};
	let Decision::Accepted {
		state: migrated,
		event,
		..
	} = decide_with(
		&state,
		command(
			&state,
			Change::ItemMigrated {
				queue: "q".into(),
				item: "0".into(),
				attempt: 1,
				task: task(0, 3),
				migration: "replace".into(),
			},
		),
		active,
	)
	.unwrap()
	else {
		panic!("item migration should be admitted")
	};
	state.apply(&event).unwrap();
	assert_eq!(
		serde_json::to_value(&*migrated).unwrap(),
		serde_json::to_value(&state).unwrap()
	);
	events.push(event);
	events.push(accept(
		&mut state,
		settle(0, task(0, 3), Outcome::Failed("failed".into())),
	));
	assert_eq!(state.queues["q"].executions["0"].judge_not_yet_attempts, 1);
	let (refusal, reason) = step(&mut state, enqueue(1, 1));
	assert!(reason.is_some());
	events.push(refusal);
	let Change::Enqueued {
		queue,
		waiter,
		wave,
		items,
	} = enqueue(1, 1)
	else {
		panic!()
	};
	events.push(accept(
		&mut state,
		Change::Reenqueued {
			queue,
			waiter,
			wave,
			items,
			predecessors: [("1".into(), "0".into())].into(),
		},
	));
	let restored = fold(&events).unwrap();
	let next = &restored.queues["q"].executions["1"];
	assert_eq!(next.predecessor.as_deref(), Some("0"));
	assert_eq!(next.judge_not_yet_attempts, 1);
}

#[test]
fn new_judgment_holds_have_a_safety_cause_and_release_without_a_correction() {
	use aidash_domain::goal::machine::HoldCause;
	let (mut state, mut events) = setup(1);
	let hold = |held, cause| Change::JudgmentHold {
		queue: "q".into(),
		item: "0".into(),
		task: task(0, 1),
		held,
		cause,
	};
	events.push(accept(&mut state, Change::EvidenceGatesRetired));
	events.push(accept(&mut state, dispatch(0)));
	let (rejected, reason) = step(&mut state, hold(true, None));
	assert!(reason.is_some());
	events.push(rejected);
	events.push(accept(
		&mut state,
		hold(true, Some(HoldCause::ContextOverflow)),
	));
	let restored = fold(&events).unwrap();
	assert_eq!(
		restored.queues["q"].executions["0"].judgment_hold_cause,
		Some(HoldCause::ContextOverflow)
	);
	events.push(accept(&mut state, hold(false, None)));
	let restored = fold(&events).unwrap();
	let exec = &restored.queues["q"].executions["0"];
	assert_eq!(exec.judgment_hold_cause, None);
	assert_eq!(exec.judge_not_yet_attempts, 0);
}

#[test]
fn replay_of_a_follow_up_preserves_one_wake_and_never_reopens_the_item() {
	use aidash_domain::{
		registry::EntityRef,
		settlement::{AttemptId, DeliverableId},
	};
	use topology::{
		team::deadlock::{WaitGraph, WaitNode},
		work_queue::{
			delivery::{Delivery, DeliveryProducer, Destination},
			follow_up as ask,
		},
	};
	let (_, mut events) = setup(1);
	let reference = Uuid::new_v4();
	let recipient = Uuid::from_u128(12);
	let binding = EntityRef::parse_short("worker@1.0.0").unwrap();
	let mut delivery = Delivery::new(
		"c".into(),
		None,
		DeliveryProducer {
			participant: "d".into(),
			task_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			agent_binding: binding.clone(),
			attempt_id: AttemptId::for_queue_item(task(0, 1)),
			deliverable_id: DeliverableId::new(),
		},
	);
	delivery.destination = Destination::Member {
		task: recipient,
		message: Uuid::new_v4(),
	};
	push(&mut events, json!(dispatch(0)));
	push(
		&mut events,
		progress(
			json!({"item_id":"0","entries":["d"],"deliveries":{(reference.to_string()):delivery}}),
		),
	);
	push(&mut events, json!(settle(0, task(0, 1), done())));
	push(&mut events, json!("evidence_gates_retired"));
	let mut state = fold(&events).unwrap();
	let question = ask::Question {
		origin: ask::Origin {
			participant: "c".into(),
			task_id: recipient,
			run_id: Uuid::new_v4(),
		},
		operation: "question-1".into(),
		delivery_ref: reference,
		question: "What is missing?".into(),
	};
	let graph = WaitGraph::default();
	let live = || ask::Admission {
		authorized: true,
		same_node: true,
		subnode_live: true,
		producer_binding: Some(&binding),
		queue: "q",
		item: "0",
		delivery: Some(&delivery),
		graph: &graph,
		requester: WaitNode::team("c"),
		resource_holder: None,
	};
	let now = DateTime::UNIX_EPOCH;
	let ask::Decision::Record(admission) = state.follow_ups.decide(question.clone(), live(), now)
	else {
		panic!()
	};
	events.push(accept(&mut state, Change::DeliveryFollowUp(admission)));
	let mut restored = fold(&events).unwrap();
	let id = question.request_id();
	assert_eq!(
		restored.follow_ups.decide(question, live(), now),
		ask::Decision::Replay(Ok(id.clone()))
	);
	assert_eq!(restored.follow_ups.pending_wakes(now).count(), 1);
	let item = &restored.queues["q"].executions["0"];
	assert_eq!(item.phase, ItemPhase::Completed);
	assert!(item.open_requests.is_empty());
	assert_eq!(item.deliveries[&reference].version(), 0);
	events.push(accept(
		&mut restored,
		Change::MemberTaskEnded {
			participant: "c".into(),
			task: recipient,
		},
	));
	let after = fold(&events).unwrap();
	assert!(after.follow_ups.request(&id).is_some());
	assert_eq!(after.follow_ups.pending_wakes(now).count(), 0);
}

#[test]
fn failure_delivery_reconciliation_returns_capacity_once_without_restarting_the_attempt() {
	let (mut state, mut events) = running_pairs(1);
	events.push(accept(
		&mut state,
		Change::LimitChanged {
			queue: "q".into(),
			limit: Some(1),
		},
	));
	events.push(accept(&mut state, enqueue(1, 1)));
	let capacity = || settle(0, task(0, 1), Outcome::CapacityReturned);
	for seat in ["d", "e"] {
		let (_, run) = seat_ids(0, seat);
		events.push(accept(&mut state, open_reconciliation(0, seat, run)));
		if seat == "d" {
			// Never surrender a sibling's working slot, or turn a different
			// reconciliation into an acknowledgement of this Run's delivery.
			assert_eq!(
				step(&mut state.clone(), capacity()).1,
				Some(Refusal::StaleHolder)
			);
			let mut unrelated = state.clone();
			accept(
				&mut unrelated,
				open_reconciliation(0, "e", Uuid::from_u128(71)),
			);
			assert_eq!(unrelated.queues["q"].state.running_count(), 0);
			assert_eq!(
				step(&mut unrelated, capacity()).1,
				Some(Refusal::StaleHolder)
			);
		}
		assert_eq!(
			state.queues["q"].state.running_count(),
			usize::from(seat == "d")
		);
	}
	let attempt = state.current_attempt("q", "0").unwrap();
	let row = &state.queues["q"].state.items["0"];
	assert!(attempt.can_return_delivery_capacity(row, Some(seat_ids(0, "d").0)));
	assert!(!attempt.can_return_delivery_capacity(row, Some(task(0, 1))));
	events.push(accept(&mut state, dispatch(1)));
	assert!(step(&mut state.clone(), dispatch(0)).1.is_some());
	events.push(accept(&mut state, capacity()));
	assert!(step(&mut state.clone(), capacity()).1.is_some());
	let q = &state.queues["q"].state;
	assert_eq!(q.running_count(), 1);
	assert_eq!(q.items["1"].status, Status::Running);
	assert_eq!(q.items["0"].capacity_returns, 1);
	assert!(q.items["0"].child_task_id.is_none());
	assert_eq!(json!(fold(&events).unwrap()), json!(state));
}

#[test]
fn failure_delivery_reconciliation_never_competes_with_the_intervention_writer() {
	let legacy = AdmissionPolicy::default();
	let writer = AdmissionPolicy {
		journal_outer_edges: true,
		..legacy
	};
	for fenced in [false, true] {
		let (mut state, mut events) = setup(1);
		events.push(accept(&mut state, dispatch(0)));
		let row = &state.queues["q"].state.items["0"];
		assert!(legacy.may_reconcile_blocked_delivery(row));
		assert!(!writer.may_reconcile_blocked_delivery(row));
		let park = || {
			command(
				&state,
				Change::InterventionParked {
					queue: "q".into(),
					item: "0".into(),
					attempt: 1,
					task: task(0, 1),
					intervention_id: Uuid::from_u128(150),
					generation: 1,
					kind: aidash_domain::intervention::Kind::RepeatPause,
					reason: "Check the Home Task before resuming delivery".into(),
					safety: topology::work_queue::SlotParkingSafety {
						attempt_uniquely_identified: true,
						writer_fenced: true,
						side_effects_settled_or_fenced: fenced,
						cannot_double_count: true,
					},
				},
			)
		};
		let Decision::Accepted { event, .. } = decide_with(&state, park(), writer).unwrap() else {
			panic!("expected the Card Writer to record the pause")
		};
		events.push(event);
		let replay = fold(&events).unwrap();
		let queue = &replay.queues["q"].state;
		assert_eq!(queue.running_count(), usize::from(!fenced));
		assert_eq!(queue.items["0"].slot_parked, fenced);
		assert!(!legacy.may_reconcile_blocked_delivery(&queue.items["0"]));
		assert!(matches!(
			decide_with(&replay, park(), writer),
			Ok(Decision::Duplicate)
		));
	}
}
