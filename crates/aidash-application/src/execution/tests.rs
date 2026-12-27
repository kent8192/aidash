use crate::Error;
use aidash_domain::{
	context::{ContextEvent, HistoryEntry},
	tool::{ResultFitting, ToolUseMode, builtin_contract},
};
use serde_json::json;
use uuid::Uuid;
fn typed_event(value: serde_json::Value) -> ContextEvent {
	serde_json::from_value(value).unwrap()
}

fn pending(value: serde_json::Value) -> aidash_domain::ToolCallState {
	let mut complete = serde_json::to_value(aidash_domain::ToolCallState::default()).unwrap();
	for (key, value) in value.as_object().unwrap() {
		if key == "response" {
			let mut response = json!(aidash_domain::provider::ModelResponse::default());
			for (name, value) in value.as_object().unwrap() {
				response[name] = value.clone();
			}
			complete[key] = response;
		} else {
			complete[key] = value.clone();
		}
	}
	serde_json::from_value(complete).unwrap()
}

fn media_model() -> aidash_domain::model::ModelConfig {
	serde_json::from_value(json!({
		"provider":"openai_compatible", "model_id":"fixture", "endpoint":"https://example.com",
		"context_window":128000, "provider_max_output_tokens":4096,
		"modalities":["text","image","audio"], "cost":{},
		"media_routes":[
			{"tag":"fixture/png", "formats":["image/png", "wav"],
			"source":"test", "verified_at":chrono::Utc::now() - chrono::Duration::hours(1),
			"expires_at":chrono::Utc::now() + chrono::Duration::hours(1)},
			{"tag":"fixture/jpeg", "formats":["image/jpeg"],
			"source":"test", "verified_at":chrono::Utc::now() - chrono::Duration::hours(1),
			"expires_at":chrono::Utc::now() + chrono::Duration::hours(1)}
		]
	}))
	.unwrap()
}

#[rstest::rstest]

fn stale_response_requeues_media_and_restores_its_inference_marker() {
	let first = json!({"file_id":Uuid::new_v4(),"expected_digest":"one"});
	let second = json!({"file_id":Uuid::new_v4(),"expected_digest":"two"});
	let mut context = aidash_domain::context::Context {
		media_inferred_seq: 5,
		..Default::default()
	};
	context.media_replay.left_out_through =
		Some(aidash_domain::media::MediaKey { seq: 4, index: 0 });
	context.journal.head = 4;
	for selection in [&first, &second] {
		context.push(ContextEvent::Tool {
			call: aidash_domain::provider::ToolCall {
				id: selection["file_id"].to_string(),
				name: "file_read".into(),
				arguments: json!({}),
			},
			result: json!({"status":"completed"}),
			media: Some(Box::new(aidash_domain::media::MediaReference {
				selection: serde_json::from_value(selection.clone()).unwrap(),
				name: selection["expected_digest"].as_str().unwrap().into(),
				audio: false,
				unavailable: false,
				format: None,
			})),
		});
	}
	let mut observed_input_seq = 5;
	let required = Uuid::new_v4();
	let pending = pending(json!({
		"media_inferred_seq_before_response":3,
		"observed_input_seq_before_response":3,
		"media_intake_through_seq":2,
		"required_run_message_reads":[required],
		"inferred_selected_media":[first],
		"selected_media":[second]
	}));
	let mut legacy = aidash_domain::context::Context::default();
	let retry = pending.stale(&mut legacy, &mut observed_input_seq);
	assert_eq!(json!(retry.selected_media), json!([first, second]));
	observed_input_seq = 5;
	let next = pending.stale(&mut context, &mut observed_input_seq);
	assert_eq!(context.media_inferred_seq, 3);
	assert_eq!(context.media_replay.left_out_through.unwrap().seq, 4);
	assert_eq!(observed_input_seq, 3);
	assert_eq!(json!(next.selected_media), json!([second]));
	assert_eq!(next.media_intake_through_seq, Some(2));
	assert_eq!(json!(next.deferred_run_message_reads), json!([required]));
}

#[test]

fn durable_media_observations_keep_recent_text_within_the_request_budget() {
	let mut context = aidash_domain::context::Context::default();
	context.push(aidash_domain::context::ContextEvent::tool(
		aidash_domain::provider::ToolCall {
			id: "keep".into(),
			name: "read".into(),
			arguments: json!({}),
		},
		json!("keep"),
	));
	let budget = super::media_observation_budget(&pending(json!({"request_window":8192})));
	assert_eq!(budget, 512);
	for seq in 1..=20 {
		super::record_media_observation(&mut context, &"あ\\\"".repeat(1000), Some(seq), budget);
	}
	let observations: Vec<_> = context
		.events()
		.filter(|event| matches!(event, ContextEvent::ModelMediaObservation { .. }))
		.collect();
	assert!(observations.len() < 20);
	assert_eq!(json!(observations.last().unwrap())["through_seq"], 20);
	assert_eq!(json!(observations.last().unwrap())["truncated"], true);
	assert!(
		observations
			.iter()
			.map(|event| event.to_string().len())
			.sum::<usize>()
			<= budget
	);
	assert_eq!(json!(context.history[0].event)["result"], "keep");
}

#[test]
fn pinned_native_media_observations_preserve_history_prefix_without_eviction() {
	use aidash_domain::projection::{
		ProjectionVersion,
		rollout::{Features, Pin},
	};
	let mut context = aidash_domain::context::Context {
		native_revision: ProjectionVersion::NativeV5,
		cache_pin: Some(Pin {
			features: Features {
				rendering: true,
				..Default::default()
			},
			task_state: false,
			salt_version: 1,
		}),
		..Default::default()
	};
	context.push(aidash_domain::context::ContextEvent::tool(
		aidash_domain::provider::ToolCall {
			id: "keep".into(),
			name: "read".into(),
			arguments: json!({}),
		},
		json!("keep"),
	));
	let budget = super::media_observation_budget(&pending(json!({"request_window":8192})));
	assert_eq!(budget, 512);
	for seq in 1..=20 {
		let prior_len = context.history.len();
		let prior = serde_json::to_vec(&context.history).unwrap();
		super::record_media_observation(&mut context, &"あ\\\"".repeat(1000), Some(seq), budget);
		assert_eq!(context.history.len(), prior_len + 1);
		assert_eq!(
			serde_json::to_vec(&context.history[..prior_len]).unwrap(),
			prior
		);
		assert!(context.history.last().unwrap().event.encoded_len() <= budget);
	}
	let observations: Vec<_> = context
		.events()
		.filter(|event| matches!(event, ContextEvent::ModelMediaObservation { .. }))
		.collect();
	assert_eq!(observations.len(), 20);
	assert!(
		observations
			.iter()
			.map(|event| event.to_string().len())
			.sum::<usize>()
			> budget
	);
	assert_eq!(json!(observations.last().unwrap())["through_seq"], 20);
	assert_eq!(json!(observations.last().unwrap())["truncated"], true);
	assert_eq!(json!(context.history[0].event)["result"], "keep");
}

#[rstest::rstest]

fn selected_and_human_media_go_together_without_a_count_cap() {
	// #1168 decision 12: nine images are not deferred for their number.
	let image = || aidash_domain::provider::ContentPart::Image {
		media_type: "image/png".into(),
		bytes: vec![1],
	};
	let (parts, deferred) = super::choose_inference_media(
		(0..8).map(|_| image()).collect(),
		vec![image()],
		true,
		&media_model(),
	);
	assert!(!deferred);
	assert_eq!(parts.len(), 9);
}

#[rstest::rstest]

fn human_and_selected_audio_share_a_compatible_route() {
	let audio = || aidash_domain::provider::ContentPart::Audio {
		format: "wav".into(),
		bytes: vec![0; 1024 * 1024],
	};
	let (parts, deferred) =
		super::choose_inference_media(vec![audio()], vec![audio()], true, &media_model());
	assert!(!deferred);
	assert_eq!(parts.len(), 2);
}

#[rstest::rstest]

fn text_only_batch_does_not_defer_media_for_local_estimates() {
	let selected = aidash_domain::provider::ContentPart::Audio {
		format: "wav".into(),
		bytes: vec![0; 64 * 1024],
	};
	let (parts, deferred) =
		super::choose_inference_media(vec![selected], Vec::new(), true, &media_model());
	assert!(!deferred);
	assert_eq!(parts.len(), 1);
}

#[rstest::rstest]

fn selected_media_waits_when_human_media_needs_another_route() {
	let selected = aidash_domain::provider::ContentPart::Image {
		media_type: "image/jpeg".into(),
		bytes: vec![1],
	};
	let human = aidash_domain::provider::ContentPart::Image {
		media_type: "image/png".into(),
		bytes: vec![2],
	};
	let (parts, deferred) =
		super::choose_inference_media(vec![selected], vec![human], true, &media_model());
	assert!(deferred);
	assert!(
		matches!(parts.as_slice(), [aidash_domain::provider::ContentPart::Image {media_type, ..}] if media_type == "image/png")
	);
}

#[rstest::rstest]

fn selected_files_must_share_one_current_route() {
	let png = aidash_domain::provider::ContentPart::Image {
		media_type: "image/png".into(),
		bytes: b"\x89PNG\r\n\x1a\nfirst".to_vec(),
	};
	let jpeg = aidash_domain::provider::ContentPart::Image {
		media_type: "image/jpeg".into(),
		bytes: b"\xff\xd8\xffsecond".to_vec(),
	};
	let model = media_model();
	assert!(super::validate_selected_media(vec![png.clone()], &model,).is_ok());
	assert!(super::validate_selected_media(vec![jpeg.clone()], &model,).is_ok());
	assert!(matches!(
		super::validate_selected_media(vec![png, jpeg], &model,),
		Err(Error::Invalid(message)) if message.contains("no current media route")
	));
}

#[rstest::rstest]

fn selected_media_defers_thread_mutations_until_the_next_inference() {
	let permitted = |name| {
		builtin_contract(name)
			.unwrap()
			.behavior
			.permits(ToolUseMode::MediaPending)
	};
	for name in ["file_read", "file_search", "workspace_read", "skill_read"] {
		assert!(permitted(name), "{name}");
	}
	for name in ["skill_load", "apply_patch", "shell", "code_interpreter"] {
		assert!(!permitted(name), "{name}");
	}
	assert!(builtin_contract("plugin_0").is_none());
}

#[rstest::rstest]

fn deferred_tool_transitions_keep_selected_media() {
	let first = json!({"file_id":Uuid::new_v4(),"expected_digest":"first"});
	let second = json!({"file_id":Uuid::new_v4(),"expected_digest":"second"});
	let pending = pending(json!({
		"deferred_selected_media":[first],
		"selected_media":[second]
	}));
	assert_eq!(json!(pending.selected_media()), json!([first, second]));
}

#[rstest::rstest]

fn selected_audio_does_not_require_local_token_headroom() {
	let mut bytes = vec![0_u8; 8 * 1024 * 1024];
	bytes[..12].copy_from_slice(b"RIFF\0\0\0\0WAVE");
	let part = aidash_domain::provider::ContentPart::from_media("audio/wav", bytes).unwrap();
	super::validate_selected_media(vec![part], &media_model()).unwrap();
}

#[rstest::rstest]

fn discarded_response_keeps_a_fresh_effect_namespace_at_the_step_limit() {
	let last_step = 63;
	let old_response = super::response_epoch(20, last_step);
	let revision_after_discard = 21;
	let corrected_response = super::response_epoch(revision_after_discard, last_step);

	assert!(corrected_response > old_response);
}

#[rstest::rstest]

fn uninformed_responses_may_only_read_required_unread_messages() {
	let id = Uuid::new_v4();
	let unrelated_id = Uuid::new_v4();
	let required = [id];
	let context = aidash_domain::context::Context::default();
	let read_required = aidash_domain::provider::ToolCall {
		id: "required-read".into(),
		name: "workspace_read".into(),
		arguments: json!({"kind":"message","id":id}),
	};
	let contract = builtin_contract(&read_required.name).unwrap();
	assert!(super::is_required_message_read_for(
		&contract,
		&read_required,
		&required,
		&context
	));
	let unrelated_read = aidash_domain::provider::ToolCall {
		arguments: json!({"kind":"message","id":unrelated_id}),
		..read_required.clone()
	};
	assert!(!super::is_required_message_read_for(
		&contract,
		&unrelated_read,
		&required,
		&context
	));
	let mutation = aidash_domain::provider::ToolCall {
		name: "workspace_message".into(),
		arguments: json!({"content":"change the thread"}),
		..read_required.clone()
	};
	assert!(!super::is_required_message_read_for(
		&builtin_contract(&mutation.name).unwrap(),
		&mutation,
		&required,
		&context
	));
	let mut read_context = context;
	read_context.message_read_coverage.insert(
		id,
		aidash_domain::context::MessageReadCoverage {
			total_chars: 10,
			ranges: vec![[0, 4]],
		},
	);
	assert!(!super::is_required_message_read_for(
		&contract,
		&read_required,
		&required,
		&read_context
	));
	let next_chunk = aidash_domain::provider::ToolCall {
		arguments: json!({"kind":"message","id":id,"offset":4}),
		..read_required.clone()
	};
	assert!(super::is_required_message_read_for(
		&contract,
		&next_chunk,
		&required,
		&read_context
	));
	let redundant_chunk = aidash_domain::provider::ToolCall {
		arguments: json!({"kind":"message","id":id,"offset":0}),
		..read_required
	};
	assert!(!super::is_required_message_read_for(
		&contract,
		&redundant_chunk,
		&required,
		&read_context
	));
}

#[rstest::rstest]

fn tight_windows_leave_room_for_the_pinned_thread_context() {
	for snapshot_budget in [512, 1024, 2048] {
		let mut pinned = serde_json::json!({
			"identity":{"node_id":"node-1","agent_id":"agent-1","agent_version":"1"},
			"task":{"id":"00000000-0000-0000-0000-000000000001","title":"task"},
			"thread":{"thread":{"id":"00000000-0000-0000-0000-000000000002","title":"thread"}}
		});
		aidash_domain::context::bound_snapshot(&mut pinned, snapshot_budget).unwrap();
		assert!(aidash_domain::context::estimated_tokens(&pinned.to_string()) <= snapshot_budget);
		assert_eq!(pinned["identity"]["agent_id"], "agent-1");
		assert_eq!(pinned["task"]["id"], "00000000-0000-0000-0000-000000000001");
		assert_eq!(
			pinned["thread"]["thread"]["id"],
			"00000000-0000-0000-0000-000000000002"
		);
	}
}

#[rstest::rstest]

fn skill_read_fits_utf8_chunks_to_the_remaining_request_budget() {
	let call = aidash_domain::provider::ToolCall {
		id: "skill-1".into(),
		name: "skill_read".into(),
		arguments: serde_json::json!({"skill":{"id":"research","version":"1.0.0"},"path":"references/guide.md","offset":0,"max_chars":16000}),
	};
	let context = aidash_domain::context::Context::default();
	let output = serde_json::json!({"path":"references/guide.md","text":"界".repeat(5000),"encoding":"utf8","offset":0,"total_chars":5000,"next_offset":null});
	let full_event = typed_event(
		serde_json::json!({"kind":"tool","call":call,"result":super::skill_read_result(&output, 16000)}),
	);
	let full_growth = aidash_domain::context::tool_event_growth(&context, &full_event);
	let minimum_event = typed_event(
		serde_json::json!({"kind":"tool","call":call,"result":super::skill_read_result(&output, 0)}),
	);
	let minimum_growth = aidash_domain::context::tool_event_growth(&context, &minimum_event);
	assert!(full_growth > minimum_growth);
	let request_window = 100_000;
	let request_tokens = request_window - (full_growth + minimum_growth) / 2;
	let budget = super::ThreadReadFitBudget {
		requested: 16000,
		offset: 0,
		request_tokens,
		request_window,
		remaining_calls: 0,
	};
	let chars = fit_skill_read_chars(&context, &call, &output, budget).unwrap();
	assert!(chars > 0 && chars < 5000);
	let result = super::skill_read_result(&output, chars);
	let end = result["next_offset"].as_u64().unwrap() as usize;
	assert_eq!(end, result["text"].as_str().unwrap().chars().count());
	assert_eq!(result["budget_limited"], true);
	let mut bounded_call = call.clone();
	bounded_call.arguments["max_chars"] = serde_json::json!(chars);
	let event = typed_event(serde_json::json!({"kind":"tool","call":bounded_call,"result":result}));
	assert!(
		request_tokens + aidash_domain::context::tool_event_growth(&context, &event)
			<= request_window
	);
	assert!(
		fit_skill_read_chars(
			&context,
			&call,
			&output,
			super::ThreadReadFitBudget {
				request_tokens: request_window,
				..budget
			}
		)
		.is_none()
	);
	assert_eq!(super::skill_read_result(&output, 0)["deferred"], true);
}

#[rstest::rstest]

fn skill_read_can_fit_one_character_when_the_deferred_envelope_cannot_fit() {
	let call = aidash_domain::provider::ToolCall {
		id: "skill-1".into(),
		name: "skill_read".into(),
		arguments: serde_json::json!({"skill":{"id":"research","version":"1.0.0"},"path":"references/guide.md","offset":0,"max_chars":1}),
	};
	let context = aidash_domain::context::Context::default();
	let output = serde_json::json!({"path":"references/guide.md","text":"界more","encoding":"utf8","offset":0,"total_chars":5,"next_offset":null});
	let event_growth = |chars| {
		let mut bounded_call = call.clone();
		bounded_call.arguments["max_chars"] = serde_json::json!(chars);
		let event = typed_event(serde_json::json!({
			"kind":"tool",
			"call":bounded_call,
			"result":super::skill_read_result(&output, chars)
		}));
		aidash_domain::context::tool_event_growth(&context, &event)
	};
	let deferred_growth = event_growth(0);
	let one_character_growth = event_growth(1);
	assert_eq!(super::skill_read_result(&output, 1)["text"], "界");
	assert!(deferred_growth > one_character_growth);

	let request_window = 10_000;
	let request_tokens = request_window - one_character_growth;
	assert!(request_tokens + deferred_growth > request_window);
	let chars = fit_skill_read_chars(
		&context,
		&call,
		&output,
		super::ThreadReadFitBudget {
			requested: 1,
			offset: 0,
			request_tokens,
			request_window,
			remaining_calls: 0,
		},
	)
	.unwrap();
	assert_eq!(chars, 1);
	assert_eq!(super::skill_read_result(&output, chars)["text"], "界");
}

#[rstest::rstest]
fn skill_asset_pages_fit_and_continue_from_the_cut() {
	let output = serde_json::json!({"alias":"guide","path":"guide.md","digest":"sha256:a","offset":4,"content":"界abc","next_offset":null,"truncated":false});
	assert_eq!(super::skill_asset_result(&output, 4), output);
	let cut = super::skill_asset_result(&output, 2);
	assert_eq!(cut["content"], "界a");
	assert_eq!(cut["next_offset"], 6);
	assert_eq!(cut["truncated"], true);
	assert_eq!(cut["budget_limited"], true);
	assert!(cut.get("deferred").is_none());
	assert_eq!(super::skill_asset_result(&output, 0)["deferred"], true);
	let binary = serde_json::json!({"alias":"guide","path":"blob.bin","encoding":"binary","truncated":false});
	assert_eq!(super::skill_asset_result(&binary, 0), binary);
	let call = |arguments| aidash_domain::provider::ToolCall {
		id: "asset-1".into(),
		name: "skill_asset_read".into(),
		arguments,
	};
	let range = super::skill_asset_range(&call(serde_json::json!({"offset":3}))).unwrap();
	assert_eq!((range.offset, range.requested), (3, usize::MAX));
	assert!(super::skill_asset_range(&call(serde_json::json!({"max_chars":-1}))).is_err());
}

#[rstest::rstest]

fn thread_read_chunks_fit_remaining_complete_request_budget() {
	let call = aidash_domain::provider::ToolCall {
		id: "read-1".into(),
		name: "workspace_read".into(),
		arguments: serde_json::json!({
			"kind":"message",
			"id":"00000000-0000-0000-0000-000000000001",
			"offset":0,
			"max_chars":16000
		}),
	};
	let context = aidash_domain::context::Context::default();
	let record = serde_json::json!({"content":"界".repeat(20000)});
	let output = aidash_domain::context::observation::chunk_record(
		record,
		"message",
		"00000000-0000-0000-0000-000000000001",
		0,
		16000,
	)
	.unwrap();
	let window = 100_000;
	let request_window = window - 8192;
	let allowed = request_window - 2 * super::TOOL_EVENT_RESERVE;
	let request_tokens = request_window - 4_000;
	let chars = fit_thread_read_chars(
		&context,
		&call,
		&output,
		super::ThreadReadFitBudget {
			requested: 16_000,
			offset: 0,
			request_tokens,
			request_window,
			remaining_calls: 2,
		},
	)
	.unwrap()
	.unwrap();
	assert!(chars > 0 && chars < 16000);
	let mut bounded_call = call.clone();
	bounded_call.arguments["max_chars"] = serde_json::json!(chars);
	let result = super::thread_read_result(&output, 16000, 0, chars);
	let event = typed_event(serde_json::json!({"kind":"tool","call":bounded_call,"result":result}));
	assert!(
		request_tokens + aidash_domain::context::tool_event_growth(&context, &event) <= allowed
	);
	let mut old_quota_call = call.clone();
	old_quota_call.arguments["max_chars"] = serde_json::json!(chars + 1);
	let old_quota_result = super::thread_read_result(&output, 16000, 0, chars + 1);
	let old_quota_event = typed_event(
		serde_json::json!({"kind":"tool","call":old_quota_call,"result":old_quota_result}),
	);
	let old_hard_window_quota =
		window - super::POST_TOOL_CONTEXT_RESERVE - 2 * super::TOOL_EVENT_RESERVE;
	assert!(
		request_tokens + aidash_domain::context::tool_event_growth(&context, &old_quota_event)
			<= old_hard_window_quota
	);
	assert!(
		request_tokens + aidash_domain::context::tool_event_growth(&context, &old_quota_event)
			> allowed
	);
	let mut too_large = call;
	too_large.arguments["max_chars"] = serde_json::json!(chars + 1);
	let result = super::thread_read_result(&output, 16000, 0, chars + 1);
	let event = typed_event(serde_json::json!({"kind":"tool","call":too_large,"result":result}));
	assert!(request_tokens + aidash_domain::context::tool_event_growth(&context, &event) > allowed);
}

#[rstest::rstest]

fn thread_read_fit_uses_the_persisted_request_window() {
	let call = aidash_domain::provider::ToolCall {
		id: "read-1".into(),
		name: "workspace_read".into(),
		arguments: serde_json::json!({
			"kind":"message",
			"id":"00000000-0000-0000-0000-000000000001",
			"offset":0,
			"max_chars":16000
		}),
	};
	let context = aidash_domain::context::Context::default();
	let output = aidash_domain::context::observation::chunk_record(
		serde_json::json!({"content":"界".repeat(20000)}),
		"message",
		"00000000-0000-0000-0000-000000000001",
		0,
		16000,
	)
	.unwrap();
	let request_window = 24_000;
	let request_tokens = request_window - 2_000;
	let chars = fit_thread_read_chars(
		&context,
		&call,
		&output,
		super::ThreadReadFitBudget {
			requested: 16_000,
			offset: 0,
			request_tokens,
			request_window,
			remaining_calls: 0,
		},
	)
	.unwrap()
	.expect("the persisted request quota is used without a duplicate reserve");
	assert!(chars > 0);
}

#[rstest::rstest]

fn workspace_observation_fit_includes_the_adjusted_call_and_following_events() {
	let context = aidash_domain::context::Context::default();
	let call = aidash_domain::provider::ToolCall {
		id: "observe-1".into(),
		name: "workspace_observe".into(),
		arguments: serde_json::json!({"offset":0,"limit":20}),
	};
	let output = serde_json::json!({
		"view":"workspace_observation_v1",
		"tasks":[{"description_preview":"x".repeat(512),"dependencies":vec!["00000000-0000-0000-0000-000000000001";50]}],
		"pages":{"tasks":{"limit":1}}
	});
	let request_window = 32_000;
	let remaining_calls = 2;
	let target = request_window - remaining_calls * super::TOOL_EVENT_RESERVE;
	let growth = aidash_domain::context::tool_event_growth(
		&context,
		&typed_event(serde_json::json!({
			"kind":"tool",
			"call":{"id":"observe-1","name":"workspace_observe","arguments":{"offset":0,"limit":1}},
			"result":output
		})),
	);
	assert!(observation_event_fits(
		&context,
		&call,
		1,
		&output,
		target - growth,
		request_window,
		remaining_calls
	));
	assert!(!observation_event_fits(
		&context,
		&call,
		1,
		&output,
		target - growth + 1,
		request_window,
		remaining_calls
	));
}

#[rstest::rstest]

fn thread_read_rejects_negative_offset_before_fitting() {
	let call = aidash_domain::provider::ToolCall {
		id: "read-1".into(),
		name: "workspace_read".into(),
		arguments: serde_json::json!({"kind":"event","id":"event-id","offset":-1}),
	};
	assert!(matches!(
		super::thread_read_range(&call),
		Err(crate::Error::Invalid(message)) if message.contains("offset")
	));
}

#[rstest::rstest]

fn thread_read_rejects_oversized_max_chars_before_fitting() {
	let call = aidash_domain::provider::ToolCall {
		id: "read-1".into(),
		name: "workspace_read".into(),
		arguments: serde_json::json!({"kind":"event","id":"event-id","max_chars":16001}),
	};
	assert!(matches!(
		super::thread_read_range(&call),
		Err(crate::Error::Invalid(message)) if message.contains("16000")
	));
}

#[rstest::rstest]

fn cached_thread_read_plans_still_validate_the_original_call() {
	let pending = pending(serde_json::json!({
		"thread_read_plan": {
			"step": 4,
			"cursor": 0,
			"call":{"id":"read-1","name":"workspace_read","arguments":{}},
			"result": {"content":"previously prepared"}
		}
	}));
	let mut call = aidash_domain::provider::ToolCall {
		id: "read-1".into(),
		name: "workspace_read".into(),
		arguments: serde_json::json!({"kind":"event","id":"event-id","offset":-1}),
	};
	assert!(matches!(
		super::tool_result_plan(&pending, ResultFitting::ThreadRecord, &call, 4, 0),
		Err(crate::Error::Invalid(message)) if message.contains("offset")
	));

	call.arguments["offset"] = serde_json::json!(0);
	call.arguments["max_chars"] = serde_json::json!(16001);
	assert!(matches!(
		super::tool_result_plan(&pending, ResultFitting::ThreadRecord, &call, 4, 0),
		Err(crate::Error::Invalid(message)) if message.contains("16000")
	));
}

#[rstest::rstest]
fn prepared_result_views_share_fences_and_deferral() {
	use aidash_domain::{ReadPlan, ToolCallState};
	let call = aidash_domain::provider::ToolCall {
		id: "read".into(),
		name: "arbitrary_alias".into(),
		arguments: json!({"offset":0, "max_chars":3}),
	};
	for fitting in [
		ResultFitting::ThreadRecord,
		ResultFitting::SkillText,
		ResultFitting::JournalText,
		ResultFitting::JournalSearch,
		ResultFitting::SkillAsset,
		ResultFitting::CapabilityDescription,
		ResultFitting::CapabilitySearch,
		ResultFitting::Observation,
	] {
		let mut pending = ToolCallState::default();
		*super::result_plan_mut(&mut pending, fitting) = Some(ReadPlan {
			step: 4,
			cursor: 2,
			call: call.clone(),
			result: json!({"content":"saved"}),
		});
		assert_eq!(
			super::tool_result_plan(&pending, fitting, &call, 4, 2)
				.unwrap()
				.1,
			Some(json!({"content":"saved"}))
		);
		assert_eq!(
			super::tool_result_plan(&pending, fitting, &call, 5, 2)
				.unwrap()
				.1,
			None
		);
		assert_eq!(
			super::tool_result_plan(&pending, fitting, &call, 4, 3)
				.unwrap()
				.1,
			None
		);
		let mut changed = call.clone();
		changed.arguments["offset"] = json!(1);
		assert_eq!(
			super::tool_result_plan(&pending, fitting, &changed, 4, 2)
				.unwrap()
				.1,
			None
		);
		let (next, event) = super::defer_result(fitting, &call, vec![]);
		assert!(next.force_thread_read_compaction);
		let (deferred, expected_event) = match fitting {
			ResultFitting::ThreadRecord => (next.deferred_thread_read, "execution.read_deferred"),
			ResultFitting::SkillText | ResultFitting::SkillAsset => {
				(next.deferred_skill_read, "execution.skill_read_deferred")
			}
			ResultFitting::JournalText | ResultFitting::JournalSearch => {
				(next.deferred_skill_read, "execution.journal_read_deferred")
			}
			ResultFitting::CapabilityDescription => {
				(next.deferred_skill_read, "execution.description_deferred")
			}
			ResultFitting::CapabilitySearch => {
				(next.deferred_skill_read, "execution.search_deferred")
			}
			ResultFitting::Observation => (
				next.deferred_thread_observation,
				"execution.observation_deferred",
			),
		};
		assert_eq!(event.as_str(), expected_event);
		assert_eq!(deferred.unwrap().call, call);
	}
}

#[test]
fn journal_read_fitting_uses_the_same_limit_as_the_tool() {
	let mut call = aidash_domain::provider::ToolCall {
		id: "read".into(),
		name: "journal_read".into(),
		arguments: json!({"from_seq":1,"through_seq":4}),
	};
	assert_eq!(super::journal_read_range(&call).unwrap().requested, 4000);
	call.arguments["max_chars"] = json!(4001);
	assert!(super::journal_read_range(&call).is_err());
}

#[rstest::rstest]
fn capability_search_pages_are_cut_at_a_result_boundary() {
	// Arrange: a page that starts at offset 16 with three results.
	let page = json!({"results": [{"alias":"a"},{"alias":"b"},{"alias":"c"}], "next_cursor": null, "truncated": false});
	let call = aidash_domain::provider::ToolCall {
		id: "search".into(),
		name: "capability_search".into(),
		arguments: json!({"cursor":"16"}),
	};
	// Act / Assert: whole pages are unchanged; cut pages resume after the last kept result.
	assert_eq!(super::capability_search_offset(&call), 16);
	assert_eq!(super::capability_search_result(&page, 16, 3), page);
	let cut = super::capability_search_result(&page, 16, 2);
	assert_eq!(cut["results"], json!([{"alias":"a"},{"alias":"b"}]));
	assert_eq!(cut["next_cursor"], "18");
	assert_eq!(
		(cut["truncated"].clone(), cut["budget_limited"].clone()),
		(json!(true), json!(true))
	);
	assert!(cut.get("deferred").is_none());
	// An empty cut page asks for a later continuation from the same cursor.
	let empty = super::capability_search_result(&page, 16, 0);
	assert_eq!(empty["results"], json!([]));
	assert_eq!(empty["next_cursor"], "16");
	assert_eq!(empty["deferred"], true);
}

#[rstest::rstest]

fn zero_length_envelope_is_checked_before_deferring_a_read() {
	let call = aidash_domain::provider::ToolCall {
		id: "read-1".into(),
		name: "workspace_read".into(),
		arguments: serde_json::json!({
			"kind":"message",
			"id":"00000000-0000-0000-0000-000000000001",
			"offset":0,
			"max_chars":16000
		}),
	};
	let context = aidash_domain::context::Context::default();
	let record = serde_json::json!({"content":"界".repeat(20000)});
	let output = aidash_domain::context::observation::chunk_record(
		record,
		"message",
		"00000000-0000-0000-0000-000000000001",
		0,
		16000,
	)
	.unwrap();
	let zero = super::thread_read_result(&output, 16000, 0, 0);
	assert_eq!(zero["deferred"], true);
	assert!(
		fit_thread_read_chars(
			&context,
			&call,
			&output,
			super::ThreadReadFitBudget {
				requested: 16_000,
				offset: 0,
				request_tokens: 0,
				request_window: 1,
				remaining_calls: 0,
			},
		)
		.unwrap()
		.is_none()
	);
	let next_window = super::force_thread_read_compaction_window(32_000, 8_000);
	assert_eq!(next_window, 32_000 - super::POST_TOOL_CONTEXT_RESERVE);
	assert!(next_window < 32_000);
	let deferred = super::deferred_thread_read(&call);
	assert_eq!(json!(deferred.call)["arguments"]["offset"], 0);
	assert_eq!(
		json!(deferred.call)["arguments"]["id"],
		call.arguments["id"]
	);
}

#[rstest::rstest]

fn referenced_run_message_requires_every_record_chunk() {
	let id = uuid::Uuid::new_v4();
	let event = |offset: usize, content: &str, next: Option<usize>| {
		typed_event(serde_json::json!({
			"kind":"tool",
			"call":{"id":"read-message","name":"workspace_read","arguments":{"kind":"message","id":id}},
			"result":{"status":"done","data":{"kind":"message","id":id,"encoding":"json","offset":offset,"total_chars":6,"content":content,"next_offset":next}}
		}))
	};
	let contract = builtin_contract("workspace_read").unwrap();
	let record = |history: &[HistoryEntry], coverage: &mut _| {
		for entry in history {
			super::record_message_read_for(coverage, &contract, &entry.event);
		}
	};
	let mut context = aidash_domain::context::Context::default();
	context.push(event(0, "abc", Some(3)));
	record(&context.history, &mut context.message_read_coverage);
	assert!(!super::referenced_message_read(&context, id));
	context.push(event(4, "ef", None));
	record(&context.history, &mut context.message_read_coverage);
	assert!(!super::referenced_message_read(&context, id));
	context.push(event(3, "def", None));
	record(&context.history, &mut context.message_read_coverage);
	assert!(super::referenced_message_read(&context, id));
	context.history.clear();
	assert!(super::referenced_message_read(&context, id));
	// Completed reads alone are not evidence that compaction left their
	// content in a provider request.
	record(&context.history, &mut context.message_inference_coverage);
	assert!(!super::referenced_message_inferred(&context, id));
	context.push(event(0, "abc", Some(3)));
	record(&context.history, &mut context.message_inference_coverage);
	assert!(!super::referenced_message_inferred(&context, id));
	context.history.clear();
	context.push(event(3, "def", None));
	record(&context.history, &mut context.message_inference_coverage);
	assert!(super::referenced_message_inferred(&context, id));
	context.history.clear();
	assert!(super::referenced_message_inferred(&context, id));
}

#[rstest::rstest]
fn declared_continuations_keep_approval_precedence() {
	use aidash_domain::{BoundedWaitSeconds, ToolContinuation, WaitReceipt};
	let human = aidash_domain::tool::builtin_contract("human_request").unwrap();
	let wait = aidash_domain::tool::builtin_contract("workspace_wait").unwrap();
	let approval = uuid::Uuid::from_u128(17);
	let request = uuid::Uuid::from_u128(18);
	let decode = |contract, output: serde_json::Value| {
		super::decode_continuation(
			contract,
			&output,
			&serde_json::json!({}),
			WaitReceipt::TaskWait,
		)
	};
	assert_eq!(
		decode(&human, serde_json::json!({"human_request_id":request})).unwrap(),
		ToolContinuation::AwaitHuman {
			request_id: request
		}
	);
	assert_eq!(
		decode(&wait, serde_json::json!({"wait_seconds":7})).unwrap(),
		ToolContinuation::AwaitTaskWait {
			duration: BoundedWaitSeconds::try_new(7).unwrap()
		}
	);
	for contract in [&human, &wait] {
		assert_eq!(
			decode(contract, serde_json::json!({"status":"approval_required", "approval_id":approval, "human_request_id":request, "wait_seconds":7})).unwrap(),
			ToolContinuation::AwaitApproval { approval_id: approval }
		);
		assert!(decode(contract, serde_json::json!({"status":"approval_required"})).is_err());
	}
}

/// ADR 0240 defects #7 and #8: a team receipt that continues never becomes a
/// 300 or 3600 second Task Wait, whatever its legacy `wait_seconds` says.
#[rstest::rstest]
#[case::more_held_work_override(serde_json::json!({"team_wait":false,"wait_seconds":3600,"status":"returned"}))]
#[case::incomplete_reading_zero(serde_json::json!({"team_wait":false,"wait_seconds":0}))]
#[case::incomplete_reading(serde_json::json!({"status":"more_pages"}))]
#[case::typed_more_held_work(aidash_domain::ToolOutcome::WorkReturn(aidash_domain::WorkReturnOutcome::MoreHeldWork).receipt())]
#[case::typed_more_pages(aidash_domain::ToolOutcome::IndependentReading(aidash_domain::media::IndependentReadingReceipt::MorePages).receipt())]
fn continuing_team_receipts_never_become_a_task_wait(#[case] output: serde_json::Value) {
	use aidash_domain::{ToolContinuation, WaitReceipt};
	let work_return = aidash_domain::tool::builtin_contract("work_return").unwrap();
	assert_eq!(
		work_return.behavior.continuation,
		aidash_domain::tool::Continuation::Wait
	);
	assert_eq!(
		super::decode_continuation(
			&work_return,
			&output,
			&serde_json::json!({}),
			WaitReceipt::for_call(false, "work_return"),
		)
		.unwrap(),
		ToolContinuation::Continue,
		"{output}"
	);
}

#[test]
fn running_commands_suspend_but_completed_or_opted_out_commands_return() {
	use aidash_domain::{BoundedWaitSeconds, ToolContinuation, WaitReceipt};
	let contract = aidash_domain::tool::builtin_contract("shell_poll").unwrap();
	let operation = uuid::Uuid::from_u128(19);
	let decode = |output: &serde_json::Value, input: &serde_json::Value| {
		super::decode_continuation(&contract, output, input, WaitReceipt::TaskWait).unwrap()
	};
	for status in ["prepared", "submitted", "running", "cancelling"] {
		let output = serde_json::json!({"operation_id":operation,"status":status});
		assert_ne!(
			decode(&output, &serde_json::json!({})),
			ToolContinuation::Continue
		);
	}
	let running = serde_json::json!({"operation_id":operation,"status":"running"});
	for (input, expected) in [
		(serde_json::json!({}), 300),
		(serde_json::json!({"wait_seconds":9999}), 3600),
	] {
		assert_eq!(
			decode(&running, &input),
			ToolContinuation::AwaitOperation {
				operation_id: operation,
				poll_after: BoundedWaitSeconds::try_new(expected).unwrap(),
			}
		);
	}
	for (output, input) in [
		(
			serde_json::json!({"operation_id":operation,"status":"completed"}),
			serde_json::json!({}),
		),
		(
			serde_json::json!({"operation_id":operation,"status":"running"}),
			serde_json::json!({"wait_seconds":0}),
		),
	] {
		assert_eq!(decode(&output, &input), ToolContinuation::Continue);
	}
}

#[rstest::rstest]
fn renamed_record_tool_retains_message_coverage_and_required_read_behavior() {
	let contract = aidash_domain::tool::builtin_contract("workspace_read").unwrap();
	let id = uuid::Uuid::from_u128(1);
	let call = aidash_domain::provider::ToolCall {
		id: "read".into(),
		name: "renamed_reader".into(),
		arguments: serde_json::json!({"kind":"message", "id":id, "offset":0}),
	};
	let mut context = aidash_domain::context::Context::default();
	assert!(super::is_required_message_read_for(
		&contract,
		&call,
		&[id],
		&context
	));
	let event = aidash_domain::context::ContextEvent::tool(
		call,
		serde_json::json!({"status":"done", "data":{"kind":"message", "id":id, "encoding":"json", "offset":0, "content":"😀界", "total_chars":2, "next_offset":null}}),
	);
	assert_eq!(
		super::message_read_range_for(&contract, &event),
		Some((id, 0, 2, 2))
	);
	super::record_message_read_for(&mut context.message_read_coverage, &contract, &event);
	assert!(super::referenced_message_read(&context, id));
}

#[test]
fn zero_optional_message_quota_still_delivers_one_required_reference_per_step() {
	let inputs = (1..=2)
		.map(|seq| aidash_domain::run_input::RunInput {
			seq,
			sender: "human".into(),
			content: "Read the attachment".into(),
			idempotency_key: format!("message-{seq}"),
			message_id: Some(Uuid::new_v4()),
			reference_only: false,
			is_data: false,
		})
		.collect::<Vec<_>>();
	let first = super::run_message_page(&inputs, 0, 0, false).unwrap();
	assert_eq!(first.entries, [(0, true)]);
	assert!(first.has_more);
	let next = super::run_message_page(&inputs, 1, 0, true).unwrap();
	assert_eq!(next.entries, [(1, true)]);
	assert!(!next.has_more);
}

/// The event the fit helpers below measure: the receipt as it is.
fn raw_event(
	call: &aidash_domain::provider::ToolCall,
	output: serde_json::Value,
) -> crate::Result<aidash_domain::context::ContextEvent> {
	Ok(aidash_domain::context::ContextEvent::tool(
		call.clone(),
		output,
	))
}

fn fit_thread_read_chars(
	context: &aidash_domain::context::Context,
	call: &aidash_domain::provider::ToolCall,
	output: &serde_json::Value,
	budget: super::ThreadReadFitBudget,
) -> crate::Result<Option<usize>> {
	super::fit_tool_result(
		context,
		call,
		"max_chars",
		budget,
		0,
		|chars| super::thread_read_result(output, budget.requested, budget.offset, chars),
		&raw_event,
	)
}

fn fit_skill_read_chars(
	context: &aidash_domain::context::Context,
	call: &aidash_domain::provider::ToolCall,
	output: &serde_json::Value,
	budget: super::ThreadReadFitBudget,
) -> Option<usize> {
	super::fit_tool_result(
		context,
		call,
		"max_chars",
		budget,
		1,
		|chars| super::skill_read_result(output, chars),
		&raw_event,
	)
	.unwrap()
}

fn observation_event_fits(
	context: &aidash_domain::context::Context,
	call: &aidash_domain::provider::ToolCall,
	limit: usize,
	output: &serde_json::Value,
	request_tokens: usize,
	request_window: usize,
	remaining_calls: usize,
) -> bool {
	super::tool_result_fits(
		context,
		call,
		"limit",
		limit,
		output.clone(),
		&raw_event,
		super::ThreadReadFitBudget {
			requested: limit,
			offset: 0,
			request_tokens,
			request_window,
			remaining_calls,
		},
	)
	.unwrap()
}
