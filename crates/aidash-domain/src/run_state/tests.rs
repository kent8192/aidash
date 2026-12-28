use super::*;
use serde_json::json;

// Handwritten fixtures are independent of the serializer/default constructors.
fn tool_data() -> Value {
	json!({
		"response":{"text":"answer","tool_calls":[{"id":"call-1","name":"echo","arguments":{"arbitrary":[1,null]}}],"input_tokens":1,"output_tokens":2,"usage_complete":true},
		"response_epoch":9,"cursor":0,"included_input_seq":3,"request_window":128000,"request_tokens":100,"finalizing":false,
		"media_inferred_seq_before_response":0,"observed_input_seq_before_response":0,"inferred_selected_media":[],"deferred_selected_media":[],"selected_media":[],"deferred_human_media":false,
		"media_inferred_through_seq":null,"media_intake_through_seq":0,"required_run_message_reads":[],"references_read_at_inference":true,"run_message_catchup":false,"run_message_summary_end_seq":0,"run_message_summary_limit":1024,
		"deferred_reads":thinking_data(),"thread_read_plan":null,"skill_read_plan":null,"workspace_observation_plan":null,"home_approval":null,"approval":null
	})
}
fn thinking_data() -> Value {
	json!({"force_thread_read_compaction":false,"deferred_thread_read":null,"deferred_skill_read":null,"deferred_thread_observation":null,"selected_media":[],"media_intake_through_seq":null,"deferred_run_message_reads":[]})
}
fn envelope(data: Value) -> Value {
	json!({"state_version":1,"data":data,"recovery":{"retry":null}})
}
#[rstest::rstest]
fn current_storage_covers_every_phase_and_wait_continuation() {
	let id = "0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf";
	let date = "2030-01-01T00:00:00Z";
	let resumes = [
		json!({"phase":"READY","data":{}}),
		json!({"phase":"THINKING","data":thinking_data()}),
		json!({"phase":"TOOL_CALL","data":tool_data()}),
	];
	let mut cases = vec![
		(RunPhase::Ready, json!({})),
		(RunPhase::Thinking, thinking_data()),
		(RunPhase::ToolCall, tool_data()),
		(RunPhase::Completed, json!({})),
		(RunPhase::Failed, json!({})),
		(RunPhase::Cancelled, json!({})),
	];
	for resume in resumes {
		cases.push((
			RunPhase::Waiting,
			json!({"reason":"human","request_id":id,"resume":resume}),
		));
		cases.push((
			RunPhase::Waiting,
			json!({"reason":"timer","wake_at":date,"resume":resume}),
		));
		cases.push((
			RunPhase::Waiting,
			json!({"reason":"task_wait","wake_at":date,"cursor":42,"resume":resume}),
		));
	}
	cases.extend([
		(RunPhase::Waiting,json!({"reason":"dependencies","wake_at":date,"resume":{}})),
		(RunPhase::Waiting,json!({"reason":"operation","operation_id":id,"wake_at":date,"resume":tool_data()})),
		(RunPhase::Waiting,json!({"reason":"approval","approval":{"source":"capability","approval_id":id},"resume":tool_data()})),
		(RunPhase::Waiting,json!({"reason":"approval","approval":{"source":"home","request_id":id,"key":"run:9:0","call":{"id":"call-1","name":"echo","arguments":{}},"expires_at":date},"resume":tool_data()})),
		(RunPhase::Waiting,json!({"reason":"reconciliation","request_id":id,"key":"run:9:0","resume":tool_data()})),
		(RunPhase::Waiting,json!({"reason":"failure_delivery","target":"FAILED","wake_at":date,"last_delivery_error":null}))
	]);
	for (phase, data) in cases {
		let event_wait = matches!(data["reason"].as_str(), Some("task_wait" | "operation"));
		let mut input = envelope(data);
		if event_wait {
			input["requires"] = json!(["event_wait"]);
		}
		let (state, recovery) = decode(phase, input.clone()).unwrap();
		assert_eq!(state.phase(), phase);
		assert_eq!(encode(&state, &recovery).unwrap(), input);
	}
}

/// Every wait that continues from a ToolCall checks its progress, also the waits
/// for an Operation and for the team.
#[rstest::rstest]
#[case::operation(json!({"reason":"operation","operation_id":"0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf","wake_at":"2030-01-01T00:00:00Z"}), false)]
#[case::task_wait(json!({"reason":"task_wait","cursor":1,"wake_at":"2030-01-01T00:00:00Z"}), true)]
#[case::settle(json!({"reason":"settle","request_id":"0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf"}), true)]
fn a_wait_with_a_cursor_past_its_calls_is_invalid(#[case] wait: Value, #[case] tagged: bool) {
	let mut wait = wait;
	for (cursor, valid) in [(1, true), (2, false)] {
		let mut tool = tool_data();
		tool["cursor"] = json!(cursor);
		wait["resume"] = if tagged {
			json!({"phase":"TOOL_CALL","data":tool})
		} else {
			tool
		};
		let state = RunState::Waiting(Box::new(serde_json::from_value(wait.clone()).unwrap()));
		assert_eq!(state.validate().is_ok(), valid, "cursor {cursor}");
	}
}

fn requiring(names: &[&str], data: Value) -> Value {
	let mut input = envelope(data);
	input["requires"] = json!(names);
	input
}
#[rstest::rstest]
fn fields_a_worker_does_not_know_are_a_capability_mismatch_not_a_corrupt_run() {
	// Arrange: a newer build persisted a field this build's `deny_unknown_fields` rejects.
	let mut data = tool_data();
	data["future_field"] = json!(2);

	// Act
	let undeclared = decode(RunPhase::ToolCall, envelope(data.clone())).unwrap_err();
	let declared = decode(RunPhase::ToolCall, requiring(&["future_capability"], data)).unwrap_err();
	let future_variant =
		decode(RunPhase::Waiting, envelope(json!({"reason":"future_wait"}))).unwrap_err();
	let future_envelope = decode(
		RunPhase::Ready,
		json!({"state_version":1,"data":{},"recovery":{"retry":null},"future":true}),
	)
	.unwrap_err();
	let future_version = decode(
		RunPhase::Ready,
		json!({"state_version":2,"data":{},"recovery":{"retry":null}}),
	)
	.unwrap_err();

	// Assert: each is the typed mismatch, while real damage stays `Invalid`.
	for error in [
		undeclared,
		declared,
		future_variant,
		future_envelope,
		future_version,
	] {
		assert!(matches!(error, Error::UnsupportedState(_)), "{error:?}");
	}
	let mut damaged = tool_data();
	damaged.as_object_mut().unwrap().remove("response_epoch");
	assert!(matches!(
		decode(RunPhase::ToolCall, envelope(damaged)),
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		decode(
			RunPhase::Ready,
			json!({"state_version":0,"data":{},"recovery":{"retry":null}}),
		),
		Err(Error::Invalid(_))
	));
}
#[rstest::rstest]
fn a_stored_requirement_may_exceed_what_the_state_derives() {
	// Arrange: a newer build reserved a state for capable workers only.
	let reserved = requiring(&["tool_batch_state"], tool_data());

	// Act
	let (state, recovery) = decode(RunPhase::ToolCall, reserved).unwrap();

	// Assert: this build derives nothing, so re-saving drops the reservation.
	assert!(StateRequirements::of(&state, &recovery).is_empty());
	assert_eq!(encode(&state, &recovery).unwrap(), envelope(tool_data()));
	assert!(StateRequirements::default().covered_by(&StateRequirements::default()));
	assert!(
		!StateRequirements::from_pending(&requiring(&["tool_batch_state"], json!({})))
			.unwrap()
			.covered_by(&StateRequirements::default())
	);
}
#[rstest::rstest]
fn a_tool_batch_end_requires_the_tool_batch_capability() {
	// Arrange: a Tool Batch admitted calls up to `batch_end` (#119).
	let mut data = tool_data();
	data["batch_end"] = json!(1);

	// Act
	let (state, recovery) = decode(
		RunPhase::ToolCall,
		requiring(&["tool_batch_state"], data.clone()),
	)
	.unwrap();
	let saved = encode(&state, &recovery).unwrap();

	// Assert: the requirement is derived from the state and written on save.
	assert_eq!(
		StateRequirements::of(&state, &recovery).names(),
		["tool_batch_state"]
	);
	assert_eq!(saved, requiring(&["tool_batch_state"], data));
	let (plain, recovery) = decode(RunPhase::ToolCall, envelope(tool_data())).unwrap();
	assert!(StateRequirements::of(&plain, &recovery).is_empty());
}

#[test]
fn a_public_skill_rendering_keeps_pinned_renderers_away_for_the_rest_of_the_run() {
	// Arrange: a provider saw the Run's Skill envelopes without their pins (#2014).
	let state = RunState::Thinking(ThinkingState::default());
	let recovery = RecoveryState {
		public_skill_rendering: true,
		..Default::default()
	};
	let pinned_renderer: Vec<_> = PersistedCapability::ALL
		.iter()
		.copied()
		.filter(|capability| *capability != PersistedCapability::PublicSkillRendering)
		.collect();

	// Act
	let pending = encode(&state, &recovery).unwrap();
	let requires = StateRequirements::from_pending(&pending).unwrap();

	// Assert: only a Worker that renders envelopes without pins may lease it, the
	// marker survives a reload, and an envelope that omits the requirement is corrupt.
	assert_eq!(requires.names(), ["public_skill_rendering"]);
	assert_eq!(requires.unmet(&pinned_renderer), ["public_skill_rendering"]);
	assert!(requires.unmet(PersistedCapability::supported()).is_empty());
	let (_, reloaded) = decode(RunPhase::Thinking, pending.clone()).unwrap();
	assert!(reloaded.public_skill_rendering);
	let mut short = pending;
	short.as_object_mut().unwrap().remove("requires");
	assert!(matches!(
		decode(RunPhase::Thinking, short).unwrap_err(),
		Error::Invalid(message) if message.contains("does not cover")
	));
	assert!(
		encode(&state, &RecoveryState::default())
			.unwrap()
			.get("requires")
			.is_none()
	);
}

#[rstest::rstest]
fn requirements_are_read_without_decoding_the_state() {
	let pending = requiring(&["tool_batch_state", "alpha", "alpha"], json!({"future":1}));

	let requires = StateRequirements::from_pending(&pending).unwrap();

	assert_eq!(requires.names(), ["alpha", "tool_batch_state"]);
	assert_eq!(requires.unmet(&[]), ["alpha", "tool_batch_state"]);
	assert_eq!(requires.unmet(PersistedCapability::supported()), ["alpha"]);
	assert!(
		StateRequirements::from_pending(&envelope(json!({})))
			.unwrap()
			.is_empty()
	);
	assert!(StateRequirements::from_pending(&json!({"requires":"tool_batch_state"})).is_err());
}
#[rstest::rstest]
fn a_runnable_run_that_needs_capabilities_is_waiting_for_a_capable_worker() {
	let requires =
		StateRequirements::from_pending(&requiring(&["tool_batch_state"], json!({}))).unwrap();
	let mut run = RunMetadata {
		id: Uuid::nil(),
		task_id: Uuid::nil(),
		thread_id: Uuid::nil(),
		node: crate::nodes::NodeName::parse("brave-otter-k3m9q2xa").unwrap(),
		home_node: "aidash://home".into(),
		agent_id: "fixture".into(),
		agent_version: "1.0.0".into(),
		phase: RunPhase::ToolCall,
		control: crate::RunControl::Active,
		step: 0,
		revision: 0,
		observed_input_seq: 0,
		ledger_worker_ready: false,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: Utc::now(),
	};

	assert_eq!(
		run.lease_wait(&requires),
		Some(LeaseWait::CapableWorker {
			capabilities: vec!["tool_batch_state".into()]
		})
	);
	assert_eq!(run.lease_wait(&StateRequirements::default()), None);
	run.lease_owner = Some(Uuid::nil());
	assert_eq!(run.lease_wait(&requires), None);
	run.lease_owner = None;
	run.control = crate::RunControl::Paused;
	assert_eq!(run.lease_wait(&requires), None);
	run.control = crate::RunControl::Cancelled;
	assert_eq!(run.lease_wait(&requires), None);
}

#[rstest::rstest]
fn advancing_the_cursor_leaves_the_approvals_of_earlier_calls_behind() {
	let mut state: ToolCallState = serde_json::from_value(tool_data()).unwrap();
	state.approval = Some(Uuid::from_u128(1));
	state.home_approval = Some(HomeApproval {
		key: "run:9:0".into(),
		call: state.response.tool_calls[0].clone(),
		approved: true,
	});

	state.advance(1);

	assert_eq!(state.cursor, 1);
	assert!(state.approval.is_none() && state.home_approval.is_none());
}

#[test]
fn a_saved_mcp_checkpoint_requires_a_worker_that_understands_its_continuation() {
	let mut data = tool_data();
	data["mcp"] = json!({"key":"call","continuation_sends":1,"wire_pending":false,"input":{"request_state":"opaque","requests":{}},"responses":{},"active":null,"waited_millis":5000});
	let mut sent_data = data.clone();
	sent_data["mcp"]["sent"] = json!({"key":"call:mcp:round:1","input":{"call":{"id":"call-1","name":"echo","arguments":{}},"request_state":"opaque","input_responses":{}}});
	for (data, requirements) in [
		(data, vec!["mcp_call_state"]),
		(sent_data, vec!["mcp_call_state", "mcp_sent_round"]),
	] {
		let pending = requiring(&requirements, data.clone());
		let (state, recovery) = decode(RunPhase::ToolCall, pending.clone()).unwrap();
		assert_eq!(
			StateRequirements::of(&state, &recovery).names(),
			requirements
		);
		assert_eq!(encode(&state, &recovery).unwrap(), pending);
		assert!(decode(RunPhase::ToolCall, envelope(data)).is_err());
	}
}

#[rstest::rstest]
fn child_task_summary_has_a_bounded_round_trip_and_validates_its_fingerprint() {
	let mut summary = crate::ChildTaskSummary::default();
	for id in 0..1_000 {
		summary.include_task(Uuid::from_u128(id), crate::TaskStatus::Completed, 1);
	}
	let encoded = serde_json::to_value(&summary).unwrap();
	assert!(serde_json::to_vec(&encoded).unwrap().len() < 128);
	assert_eq!(encoded["terminal_fingerprint"].as_str().unwrap().len(), 32);
	assert_eq!(
		serde_json::from_value::<crate::ChildTaskSummary>(encoded.clone()).unwrap(),
		summary
	);
	for invalid in [
		"abc",
		"G0000000000000000000000000000000",
		"００００００００００００００００",
	] {
		let mut value = encoded.clone();
		value["terminal_fingerprint"] = json!(invalid);
		assert!(serde_json::from_value::<crate::ChildTaskSummary>(value).is_err());
	}
}
#[test]
fn outage_wakes_at_cadence_and_never_after_its_bound() {
	use super::OutageCadence;
	use chrono::{Duration, TimeZone, Utc};
	let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	assert_eq!(
		OutageCadence::Service.next_wake(start, start),
		Some(start + Duration::minutes(5))
	);
	assert_eq!(
		OutageCadence::PlanAllowance.next_wake(start, start),
		Some(start + Duration::hours(1))
	);
	assert_eq!(
		OutageCadence::Service.next_wake(start, start + Duration::hours(24) - Duration::minutes(1)),
		Some(start + Duration::hours(24))
	);
	assert_eq!(
		OutageCadence::Service.next_wake(start, start + Duration::hours(24)),
		None
	);

	// Safety-net intervals follow ADR 0184 with ±20% jitter and 24-hour bound.
	for _ in 0..16 {
		let pod = OutageCadence::Service
			.safety_net_wake("Execution Pod", start, start)
			.unwrap();
		assert!(
			(start + Duration::seconds(24)..=start + Duration::seconds(36)).contains(&pod),
			"{pod}"
		);
		let provider = OutageCadence::Service
			.safety_net_wake("Provider", start, start)
			.unwrap();
		assert!(
			(start + Duration::seconds(240)..=start + Duration::seconds(360)).contains(&provider),
			"{provider}"
		);
		let plan = OutageCadence::PlanAllowance
			.safety_net_wake("ChatGPT plan usage limit", start, start)
			.unwrap();
		assert!(
			(start + Duration::seconds(2880)..=start + Duration::seconds(4320)).contains(&plan),
			"{plan}"
		);
	}
	assert_eq!(
		OutageCadence::Service.safety_net_wake("Provider", start, start + Duration::hours(24)),
		None
	);
}
