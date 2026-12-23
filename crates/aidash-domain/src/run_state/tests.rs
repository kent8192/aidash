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

#[rstest::rstest]
fn settle_wait_round_trips_all_resume_states_and_keeps_stint_open() {
	let id = "0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf";
	let resumes = [
		json!({"phase":"READY","data":{}}),
		json!({"phase":"THINKING","data":thinking_data()}),
		json!({"phase":"TOOL_CALL","data":tool_data()}),
	];
	for resume in resumes {
		let mut input = envelope(json!({"reason":"settle","request_id":id,"resume":resume}));
		input["requires"] = json!(["settle_wait"]);
		let (state, recovery) = decode(RunPhase::Waiting, input.clone()).unwrap();
		assert_eq!(state.phase(), RunPhase::Waiting);
		assert!(matches!(
			&state,
			RunState::Waiting(wait) if !wait.ends_stint() && wait.reason() == "settle" && wait.settle_request_id() == Some(Uuid::parse_str(id).unwrap())
		));
		assert_eq!(encode(&state, &recovery).unwrap(), input);
	}
	for invalid in [
		json!({"reason":"settle","resume":{"phase":"READY","data":{}}}),
		json!({"reason":"settle","request_id":id,"resume":{"phase":"COMPLETED","data":{}}}),
		json!({"reason":"settle","request_id":"not-a-uuid","resume":{"phase":"READY","data":{}}}),
	] {
		assert!(decode(RunPhase::Waiting, envelope(invalid)).is_err());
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
#[rstest::rstest]
fn unsupported_or_incomplete_machine_payloads_cannot_become_executable() {
	for input in [
		json!({}),
		json!([]),
		json!({"data":{}}),
		json!({"state_version":2,"data":{},"recovery":{"retry":null}}),
		json!({"state_version":1,"data":{},"recovery":{"retry":null},"future":true}),
	] {
		assert!(decode(RunPhase::Ready, input).is_err());
	}
	for data in [
		json!({"reason":"future_wait"}),
		json!({"reason":"timer","wake_at":"tomorrow","resume":{"phase":"READY","data":{}}}),
		json!({"reason":"human","request_id":"invalid","resume":{"phase":"READY","data":{}}}),
		json!({"reason":"human","request_id":"0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf","resume":{"phase":"COMPLETED","data":{}}}),
	] {
		assert!(decode(RunPhase::Waiting, envelope(data)).is_err());
	}
	for change in [
		"missing_epoch",
		"invalid_cursor",
		"unknown_response",
		"incomplete_tool",
	] {
		let mut data = tool_data();
		match change {
			"missing_epoch" => {
				data.as_object_mut().unwrap().remove("response_epoch");
			}
			"invalid_cursor" => data["cursor"] = json!(2),
			"unknown_response" => data["response"]["future"] = json!(true),
			_ => {
				data["response"]["tool_calls"][0]
					.as_object_mut()
					.unwrap()
					.remove("id");
			}
		}
		assert!(
			decode(RunPhase::ToolCall, envelope(data)).is_err(),
			"{change}"
		);
	}
}

#[rstest::rstest]
fn required_content_distinguishes_missing_fields_from_explicit_null() {
	let call = json!({"id":"call-1","name":"echo","arguments":null});
	assert!(serde_json::from_value::<ToolCall>(call.clone()).is_ok());
	assert!(serde_json::from_value::<ToolCall>(json!({"id":"call-1","name":"echo"})).is_err());
	for (mut event, field) in [
		(json!({"kind":"tool","call":call,"result":null}), "result"),
		(
			json!({"kind":"human","request":"Question","request_kind":"INFORMATION_REQUEST","response":null}),
			"response",
		),
	] {
		assert!(serde_json::from_value::<crate::context::ContextEvent>(event.clone()).is_ok());
		event.as_object_mut().unwrap().remove(field);
		assert!(serde_json::from_value::<crate::context::ContextEvent>(event).is_err());
	}
	let mut plan = json!({"step":9,"cursor":0,"call":call,"result":null});
	assert!(serde_json::from_value::<ReadPlan>(plan.clone()).is_ok());
	plan.as_object_mut().unwrap().remove("result");
	assert!(serde_json::from_value::<ReadPlan>(plan).is_err());
}

#[rstest::rstest]
#[case("configuration")]
#[case("authority")]
#[case("invalidated")]
#[case("provider_contract")]
#[case("context_budget")]
#[case("durable_memory_budget")]
#[case("allowance")]
#[case("unavailable")]
#[case("retries_exhausted")]
#[case("pending")]
fn semantic_recovery_retains_its_reason_and_retry_deadline(#[case] reason: &str) {
	let input = json!({"state_version":1,"data":thinking_data(),"recovery":{
		"retry":{"count":2,"at":"2030-01-01T00:00:00Z"},
		"semantic_reason":reason
	}});
	let (state, recovery) = decode(RunPhase::Thinking, input.clone()).unwrap();
	assert_eq!(recovery.retry.as_ref().unwrap().count, 2);
	assert_eq!(encode(&state, &recovery).unwrap(), input);
	let mut unknown = input;
	unknown["recovery"]["semantic_reason"] = json!("future_failure");
	assert!(decode(RunPhase::Thinking, unknown).is_err());
}

fn requiring(names: &[&str], data: Value) -> Value {
	let mut input = envelope(data);
	input["requires"] = json!(names);
	input
}
#[rstest::rstest]
fn a_state_without_requirements_keeps_the_legacy_envelope_bytes() {
	let (state, recovery) = decode(RunPhase::ToolCall, envelope(tool_data())).unwrap();

	let stored = encode(&state, &recovery).unwrap();

	assert!(stored.get("requires").is_none());
	assert_eq!(stored, envelope(tool_data()));
	assert!(StateRequirements::of(&state, &recovery).is_empty());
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
fn a_requirement_no_build_declares_is_a_capability_mismatch() {
	let error = decode(
		RunPhase::ToolCall,
		requiring(&["future_capability"], tool_data()),
	)
	.unwrap_err();

	assert!(matches!(&error, Error::UnsupportedState(m) if m.contains("future_capability")));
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
fn an_operation_wait_requires_a_worker_that_understands_event_waits() {
	let data = json!({"reason":"operation","operation_id":"0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf","wake_at":"2030-01-01T00:00:00Z","resume":tool_data()});
	let (state, recovery) =
		decode(RunPhase::Waiting, requiring(&["event_wait"], data.clone())).unwrap();
	assert_eq!(
		StateRequirements::of(&state, &recovery).names(),
		["event_wait"]
	);
	assert_eq!(
		encode(&state, &recovery).unwrap(),
		requiring(&["event_wait"], data)
	);
}
#[rstest::rstest]
fn degraded_context_requires_the_degraded_context_capability() {
	// Arrange: a step ran with Degraded context (ADR 0059).
	let mut degraded = envelope(json!({}));
	degraded["recovery"]["degraded"] =
		json!({"count":1,"recent":[{"step":0,"cause":"vector_backend"}],"outage":true});
	let mut reserved = degraded.clone();
	reserved["requires"] = json!(["degraded_context"]);

	// Act
	let (state, recovery) = decode(RunPhase::Ready, reserved.clone()).unwrap();
	let short = decode(RunPhase::Ready, degraded).unwrap_err();

	// Assert: the requirement is derived from the recovery state and written on
	// save, and an envelope that omits it would let an older worker claim it.
	assert_eq!(
		StateRequirements::of(&state, &recovery).names(),
		["degraded_context"]
	);
	assert_eq!(encode(&state, &recovery).unwrap(), reserved);
	assert!(matches!(&short, Error::Invalid(message) if message.contains("does not cover")));
}
#[test]
fn early_abandoned_tasks_require_a_worker_that_can_preserve_them() {
	let state = RunState::Thinking(ThinkingState::default());
	let mut recovery = RecoveryState::default();
	recovery
		.early_abandoned_tasks
		.push(crate::unassigned::UnassignedTask {
			id: Uuid::from_u128(1),
			title: "Abandoned".into(),
			abandonable: true,
			handed_over: false,
		});
	let pending = encode(&state, &recovery).unwrap();
	let requires = StateRequirements::from_pending(&pending).unwrap();
	assert_eq!(requires.names(), ["early_unassigned_abandonment"]);
	assert_eq!(requires.unmet(&[]), ["early_unassigned_abandonment"]);
	assert!(requires.unmet(PersistedCapability::supported()).is_empty());
	assert!(decode(RunPhase::Thinking, pending).is_ok());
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
#[case::parked_participant(true)]
#[case::refused_conductor(false)]
fn conductor_request_state_requires_a_worker_that_knows_conductor_requests(
	#[case] participant: bool,
) {
	// Arrange: a Participant parked on its Conductor Request, or a Conductor
	// counting refused turn ends over open requests (ADR 0240).
	let state = RunState::Thinking(ThinkingState::default());
	let mut recovery = RecoveryState::default();
	let request = crate::conductor_request::ConductorRequestId::mint(Uuid::from_u128(1), "ask");
	if participant {
		recovery.conductor_request =
			Some(crate::conductor_request::ConductorRequestGate::awaiting_decision(request));
	} else {
		crate::conductor_request::ConductorRefusals::record(
			&mut recovery.conductor_refusals,
			vec![request],
		);
	}

	// Act
	let pending = encode(&state, &recovery).unwrap();
	let requires = StateRequirements::from_pending(&pending).unwrap();

	// Assert: an older worker cannot lease it, and the state round-trips.
	assert_eq!(requires.names(), ["conductor_requests"]);
	assert_eq!(requires.unmet(&[]), ["conductor_requests"]);
	assert!(requires.unmet(PersistedCapability::supported()).is_empty());
	let (_, decoded) = decode(RunPhase::Thinking, pending).unwrap();
	assert_eq!(decoded.conductor_request, recovery.conductor_request);
	assert_eq!(decoded.conductor_refusals, recovery.conductor_refusals);
}

#[rstest::rstest]
fn a_requirement_that_falls_short_is_invalid() {
	// Arrange: a Tool Batch whose envelope does not declare `tool_batch_state`,
	// so a worker without that capability could lease it.
	let mut data = tool_data();
	data["batch_end"] = json!(1);

	// Act
	let error = decode(RunPhase::ToolCall, envelope(data)).unwrap_err();

	// Assert
	assert!(
		matches!(&error, Error::Invalid(message) if message.contains("does not cover")),
		"{error:?}"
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

#[rstest::rstest]
fn only_an_approval_asked_of_another_node_has_a_deadline_and_a_human_request() {
	let id = Uuid::from_u128(7);
	let date: DateTime<Utc> = "2026-10-19T00:00:00Z".parse().unwrap();
	let resume: ToolCallState = serde_json::from_value(tool_data()).unwrap();
	let capability = WaitingState::Approval {
		approval: ApprovalRef::Capability { approval_id: id },
		resume: Box::new(resume.clone()),
	};
	let home = WaitingState::Approval {
		approval: ApprovalRef::Home {
			request_id: id,
			key: "run:9:0".into(),
			call: resume.response.tool_calls[0].clone(),
			expires_at: date,
		},
		resume: Box::new(resume),
	};

	assert_eq!(
		(capability.deadline(), capability.request_id()),
		(None, None)
	);
	assert_eq!((home.deadline(), home.request_id()), (Some(date), Some(id)));
}

#[rstest::rstest]
fn a_question_with_an_answer_deadline_wakes_the_run_then_and_any_other_waits_for_its_answer() {
	let id = Uuid::from_u128(7);
	let date: DateTime<Utc> = "2026-10-19T00:00:00Z".parse().unwrap();
	let human = |answer_by| WaitingState::Human {
		request_id: id,
		answer_by,
		resume: ResumeState::Ready(ReadyState {}),
	};

	assert_eq!(human(Some(date)).deadline(), Some(date));
	assert_eq!(human(None).deadline(), None);
	assert_eq!(human(Some(date)).request_id(), Some(id));
}

#[rstest::rstest]
fn the_answer_deadline_is_stored_only_when_there_is_one() {
	let id = "0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf";
	let without = json!({"reason":"human","request_id":id,"resume":{"phase":"READY","data":{}}});
	let with = json!({"reason":"human","request_id":id,"answer_by":"2026-10-19T00:00:00Z","resume":{"phase":"READY","data":{}}});

	for data in [without, with] {
		let (state, recovery) = decode(RunPhase::Waiting, envelope(data.clone())).unwrap();
		let stored = encode(&state, &recovery).unwrap();
		assert_eq!(stored["data"], data);
	}
}

#[rstest::rstest]
fn the_retired_approval_waits_cannot_become_executable() {
	let id = "0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf";
	for data in [
		json!({"reason":"core_approval","approval_id":id,"resume":thinking_data()}),
		json!({"reason":"external_approval","request_id":id,"key":"run:9:0","call":{"id":"call-1","name":"echo","arguments":{}},"expires_at":"2026-10-19T00:00:00Z","resume":tool_data()}),
	] {
		assert!(decode(RunPhase::Waiting, envelope(data)).is_err());
	}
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

#[test]
fn a_connection_wait_round_trips_only_with_a_capable_worker() {
	let tool = ToolCallState {
		connection: Some(ConnectionCallState {
			attempt: 1,
			waited_millis: 321,
			refused: Some(json!({"error":"connection_required","resource":"https://mcp.example"})),
			cause: Some(crate::agent_plugin::ConnectionCause::ConnectionRequired {
				resource: "https://mcp.example".into(),
			}),
			..Default::default()
		}),
		..ToolCallState::default()
	};
	let state = RunState::ToolCall(Box::new(tool));
	let recovery = RecoveryState::default();
	let saved = encode(&state, &recovery).unwrap();
	assert_eq!(
		StateRequirements::from_pending(&saved).unwrap().names(),
		["connection_wait"]
	);
	let (resumed, recovered) = decode(RunPhase::ToolCall, saved.clone()).unwrap();
	assert_eq!(encode(&resumed, &recovered).unwrap(), saved);
	let mut incapable = saved;
	incapable["requires"] = json!([]);
	assert!(decode(RunPhase::ToolCall, incapable).is_err());
}

#[test]
fn lease_recovery_counter_defaults_to_zero_and_only_persists_nonzero() {
	let recovery: RecoveryState = serde_json::from_value(json!({"retry": null})).unwrap();
	assert_eq!(recovery.lease_recoveries, 0);
	assert!(
		serde_json::to_value(&recovery)
			.unwrap()
			.get("lease_recoveries")
			.is_none()
	);
	let recovery = RecoveryState {
		lease_recoveries: 3,
		..recovery
	};
	let saved = serde_json::to_value(&recovery).unwrap();
	assert_eq!(saved["lease_recoveries"], 3);
	assert_eq!(
		serde_json::from_value::<RecoveryState>(saved)
			.unwrap()
			.lease_recoveries,
		3
	);
}

#[test]
fn legacy_lease_flags_are_read_and_saved_as_counters() {
	for (flag, count) in [(false, 0), (true, 1)] {
		let mut pending = envelope(json!({}));
		pending["recovery"]["lease_recovered"] = json!(flag);
		let (state, recovery) = decode(RunPhase::Ready, pending).unwrap();
		assert_eq!(recovery.lease_recoveries, count);
		let saved = encode(&state, &recovery).unwrap();
		assert!(saved["recovery"].get("lease_recovered").is_none());
	}
}

#[test]
fn a_reads_block_names_a_definition_only_when_it_carries_one() {
	let named = RunReadsBlock::DefinitionNotApproved {
		definition: Some(crate::registry::EntityRef {
			id: "qa".into(),
			version: "2.1.0".into(),
		}),
	};
	assert_eq!(
		serde_json::to_value(&named).unwrap(),
		json!({"kind":"definition_not_approved","definition":{"id":"qa","version":"2.1.0"}})
	);
	assert_eq!(
		named.to_string(),
		"qa@2.1.0, which this Run uses, is no longer approved on this Node"
	);
	let unnamed = RunReadsBlock::DefinitionNotApproved { definition: None };
	assert_eq!(
		serde_json::to_value(&unnamed).unwrap(),
		json!({"kind":"definition_not_approved"})
	);
	assert_eq!(
		unnamed.to_string(),
		"a definition this Run uses is no longer approved on this Node"
	);
	assert_eq!(
		serde_json::to_value(RunReadsBlock::DefinitionNotUsable).unwrap(),
		json!({"kind":"definition_not_usable"})
	);
	assert_eq!(
		serde_json::to_value(RunReadsBlock::Source {
			source: "artifact".into()
		})
		.unwrap(),
		json!({"kind":"source","source":"artifact"})
	);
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

#[test]
fn outage_wait_with_optional_outage_id_keeps_legacy_capability() {
	let date = "2030-01-01T00:00:00Z";
	let resume = json!({"phase":"READY","data":{}});
	let legacy = json!({
		"state_version": 1,
		"data": {
			"reason": "outage",
			"service": "Provider",
			"started_at": date,
			"wake_at": date,
			"cadence": "service",
			"resume": resume
		},
		"recovery": {"retry": null},
		"requires": ["outage_wait"]
	});
	let (state, recovery) = decode(RunPhase::Waiting, legacy.clone()).unwrap();
	assert!(matches!(
		&state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { outage_id: None, .. })
	));
	assert_eq!(encode(&state, &recovery).unwrap(), legacy);

	let mut coordinated = legacy;
	coordinated["data"]["outage_id"] = json!("outage-abc");
	let (state, recovery) = decode(RunPhase::Waiting, coordinated.clone()).unwrap();
	assert!(matches!(
		&state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { outage_id: Some(id), .. } if id == "outage-abc")
	));
	assert_eq!(encode(&state, &recovery).unwrap(), coordinated);
}

/// `pending` as 9a387f8372 wrote it, before the Workspace became the Thread
/// (#1008): nothing rewrote stored Runs, so a Run saved then must still load,
/// whether it is thinking, calling a tool, waiting in `workspace_wait` or
/// ended with a recovery cursor. Handwritten in the old names.
#[rstest::rstest]
fn pending_saved_before_the_thread_rename_still_decodes() {
	let id = "0b31d0f7-cd83-4f5a-adb8-0d23abb44ebf";
	let thread = "6f0d7d1e-30a5-4f69-9a8e-1d2b0c3e4f50";
	let call = json!({"id":"call-1","name":"workspace_read","arguments":{}});
	let file = json!({"file_id":id,"expected_digest":"sha256:0","workspace_id":thread});
	let thinking = json!({
		"force_workspace_read_compaction":true,
		"deferred_workspace_read":{"message":"read later","call":call},
		"deferred_skill_read":null,
		"deferred_workspace_observation":{"message":"observe later","call":call},
		"selected_media":[file],"media_intake_through_seq":null,"deferred_run_message_reads":[]
	});
	let tool = json!({
		"response":{"text":"answer","tool_calls":[call],"input_tokens":1,"output_tokens":2,"usage_complete":true},
		"response_epoch":9,"cursor":0,"included_input_seq":3,"request_window":128000,"request_tokens":100,"finalizing":false,
		"media_inferred_seq_before_response":0,"observed_input_seq_before_response":0,"inferred_selected_media":[],"deferred_selected_media":[],"selected_media":[],"deferred_human_media":false,
		"media_inferred_through_seq":null,"media_intake_through_seq":0,"required_run_message_reads":[],"references_read_at_inference":true,"run_message_catchup":false,"run_message_summary_end_seq":0,"run_message_summary_limit":1024,
		"deferred_reads":thinking.clone(),
		"workspace_read_plan":{"step":2,"cursor":0,"call":call,"result":{"ok":true}},
		"skill_read_plan":null,"workspace_observation_plan":null,"home_approval":null,"approval":null
	});
	// The event cursor needs `event_wait`, which the old encoder also declared.
	let saved = |data: Value| json!({"state_version":1,"data":data,"recovery":{"retry":null,"workspace_event_cursor":41},"requires":["event_wait"]});
	let expect_thinking = |state: &ThinkingState| {
		assert!(state.force_thread_read_compaction);
		assert_eq!(
			state.deferred_thread_read.as_ref().unwrap().message,
			"read later"
		);
		assert_eq!(
			state.deferred_thread_observation.as_ref().unwrap().message,
			"observe later"
		);
		let [ModelMedia::File(file)] = state.selected_media.as_slice() else {
			panic!("the saved file selection is kept: {state:?}");
		};
		assert_eq!(file.thread_id, Some(thread.parse().unwrap()));
		assert_eq!(
			json!(state.selected_media)[0]["expected_digest"],
			"sha256:0"
		);
	};

	// Thinking.
	let (state, recovery) = decode(RunPhase::Thinking, saved(thinking.clone())).unwrap();
	let RunState::Thinking(state) = state else {
		panic!("thinking: {state:?}");
	};
	expect_thinking(&state);
	assert_eq!(recovery.thread_event_cursor, Some(41));

	// Calling a tool.
	let (state, _) = decode(RunPhase::ToolCall, saved(tool.clone())).unwrap();
	let RunState::ToolCall(state) = state else {
		panic!("tool call: {state:?}");
	};
	assert_eq!(state.thread_read_plan.as_ref().unwrap().step, 2);
	expect_thinking(&state.deferred_reads);

	// Waiting in `workspace_wait`, which saved the reason `workspace`.
	let pending = saved(json!({
		"reason":"workspace","wake_at":"2030-01-01T00:00:00Z","cursor":42,
		"resume":{"phase":"TOOL_CALL","data":tool}
	}));
	let (state, recovery) = decode(RunPhase::Waiting, pending).unwrap();
	let RunState::Waiting(wait) = state else {
		panic!("waiting: {state:?}");
	};
	let WaitingState::TaskWait { cursor, resume, .. } = *wait else {
		panic!("the saved wait is a task wait: {wait:?}");
	};
	assert_eq!(cursor, 42);
	assert!(matches!(resume, ResumeState::ToolCall(_)));
	assert_eq!(recovery.thread_event_cursor, Some(41));
	// It is saved again in the current names.
	let encoded = encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: "2030-01-01T00:00:00Z".parse().unwrap(),
			cursor,
			resume,
		})),
		&recovery,
	)
	.unwrap()
	.to_string();
	for current in ["\"task_wait\"", "thread_event_cursor", "thread_read_plan"] {
		assert!(encoded.contains(current), "{current}: {encoded}");
	}
	assert!(!encoded.contains("workspace_read_plan"), "{encoded}");

	// A finished Run keeps its recovery cursor.
	let (state, recovery) = decode(RunPhase::Completed, saved(json!({}))).unwrap();
	assert_eq!(state.phase(), RunPhase::Completed);
	assert_eq!(recovery.thread_event_cursor, Some(41));
}

/// Other records stored before #1008 named the Thread `workspace`: a memory
/// Source's scope in the Registry and the unconfirmed counts of a remote search receipt.
#[rstest::rstest]
fn records_saved_before_the_thread_rename_still_decode() {
	let thread: Uuid = "6f0d7d1e-30a5-4f69-9a8e-1d2b0c3e4f50".parse().unwrap();
	let scope: crate::memory::SourceScope = serde_json::from_value(json!("workspace")).unwrap();
	assert_eq!(scope, crate::memory::SourceScope::Thread);
	let unconfirmed: crate::unconfirmed::Unconfirmed = serde_json::from_value(
		json!({"node":"brave-otter-k3m9q2xa","kind":"task","workspace_id":thread,"count":2}),
	)
	.unwrap();
	assert_eq!(unconfirmed.thread_id, thread);
}
