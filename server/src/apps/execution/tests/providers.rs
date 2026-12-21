use crate::provider_fixtures::fixture_provider;
use crate::provider_fixtures::upstream_fixtures;
use crate::provider_fixtures::{CompletionFixture, completion_server, unavailable_server};
use aidash_application::ports::NoProgress;
use aidash_server::{
	provider::{ContentPart, ModelRequest, ToolSpec},
	registry::{Entry, MediaRouteEvidence, ModelConfig, validate},
};
use http::StatusCode;
use reinhardt::ServerRouter as Router;
use reinhardt::test::fixtures::server::TestServerGuard;
use std::sync::{Arc, Mutex};
use upstream_fixtures::{reply, upstream};

use reinhardt::test::fixtures::http_client;
use reqwest::Client;
use rstest::fixture;
use serde_json::{Value, json};

#[fixture]
fn config(
	#[default("openrouter")] provider: &str,
	#[default("http://localhost/v1".into())] endpoint: String,
) -> ModelConfig {
	ModelConfig {
		provider: provider.into(),
		model_id: "vendor/fixture-model".into(),
		endpoint,
		provider_credential: None,
		plan_connection: None,
		wire_api: None,
		request_timeout_secs: None,
		streaming: None,
		stream_stall_timeout_secs: None,
		reasoning_effort: None,
		context_window: 128000,
		compaction_threshold: None,
		provider_max_output_tokens: 65536,
		max_images_per_request: None,
		modalities: vec!["text".into()],
		media_routes: vec![],
		cost: json!({}),
		cache_mode: None,
		provider_route: None,
		estimate_diagnostics: None,
		reasoning_passback: None,
	}
}

#[rstest::rstest]
fn model_configuration_uses_the_catalog_limit_and_preserves_legacy_records() {
	let selected: ModelConfig = serde_json::from_value(json!({
		"provider":"openai_compatible", "model_id":"google/gemini-3.8-flash",
		"endpoint":"https://openrouter.ai/api/v1", "context_window":1048576, "provider_max_output_tokens":65536,
		"modalities":["text"], "cost":{}
	}))
	.unwrap();
	assert_eq!(selected.provider_max_output_tokens, 65536);

	let mut missing = json!(selected);
	missing
		.as_object_mut()
		.unwrap()
		.remove("provider_max_output_tokens");
	assert!(serde_json::from_value::<ModelConfig>(missing).is_err());
}

#[rstest::rstest]
fn local_model_registration_requires_a_valid_catalog_output_limit() {
	let mut entry: Entry = serde_json::from_value(json!({
		"id":"router-model","version":"1.0.0","kind":"model",
		"name":{"en":"Router model"},"description":{"en":"Test model"},
		"config":config("openai_compatible","https://openrouter.ai/api/v1".into())
	}))
	.unwrap();
	for maximum in [1, 65536, 128000, 131072] {
		entry.config["provider_max_output_tokens"] = json!(maximum);
		validate(&entry).unwrap();
	}
	entry.config["provider_max_output_tokens"] = json!(0);
	assert!(validate(&entry).is_err());
	entry
		.config
		.as_object_mut()
		.unwrap()
		.remove("provider_max_output_tokens");
	assert!(validate(&entry).is_err());
}

#[rstest::rstest]
fn registry_accepts_keyless_models_and_rejects_unknown_providers(http_client: Client) {
	let mut entry: Entry = serde_json::from_value(json!({
		"id":"router-model","version":"1.0.0","kind":"model",
		"name":{"en":"Router model"},"description":{"en":"Test model"},
		"config":config("openai_compatible","https://openrouter.ai/api/v1".into())
	}))
	.unwrap();
	validate(&entry).unwrap();
	for unsupported in ["openai", "anthropic", "unsupported"] {
		entry.config["provider"] = json!(unsupported);
		assert!(validate(&entry).is_err());
		assert!(
			fixture_provider(
				http_client.clone(),
				config(unsupported, "http://localhost".into())
			)
			.is_err()
		);
	}
}

#[rstest::rstest]
fn media_admission_requires_a_current_route_covering_every_selected_format() {
	let mut model = config("openrouter", "https://openrouter.ai/api/v1".into());
	model.modalities = vec!["text".into(), "image".into(), "audio".into()];
	let route = MediaRouteEvidence {
		tag: "provider/exact".into(),
		formats: vec!["image/png".into(), "wav".into()],
		source: "bounded verification".into(),
		verified_at: chrono::Utc::now() - chrono::Duration::hours(1),
		expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
	};
	assert!(model.require_media_types(["image/png"]).is_err());
	model.media_routes.push(route);
	model
		.require_media_types(["image/png", "audio/wav"])
		.unwrap();
	assert!(
		model
			.require_media_types(["image/png", "audio/mpeg"])
			.is_err()
	);
	model.media_routes[0].expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
	assert!(model.require_media_types(["audio/wav"]).is_err());
}

#[rstest::rstest]
#[tokio::test]
async fn openrouter_enforces_zdr_and_preserves_reasoning_tools_and_usage(
	#[future] completion_server: CompletionFixture,
	http_client: Client,
) {
	let mut fixture = completion_server.await;
	let endpoint = format!("{}/api/v1/", fixture.server.url);
	let client = http_client;
	for effort in [
		None,
		Some(aidash_server::registry::ReasoningEffort::High),
		Some(aidash_server::registry::ReasoningEffort::None),
	] {
		let mut model_config = config("openrouter", endpoint.clone());
		model_config.reasoning_effort = effort;
		let max_output_tokens = model_config.provider_max_output_tokens;
		let model = fixture_provider(client.clone(), model_config).unwrap();
		for with_tools in [true, false] {
			let response = aidash_application::OutsideTx::with_owner(
				aidash_application::OutsideTx::with_root(
					|_| {},
					async |outside| {
						model
							.infer(
								outside,
								ModelRequest {
									provider_tools: vec![],
									instructions: "Follow the task".into(),
									context: json!({"task":"Read notes"}).into(),
									tools: if with_tools {
										vec![ToolSpec {
											name: "read".into(),
											description: "Read notes".into(),
											parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}),
										}]
									} else {
										vec![]
									},
									max_output_tokens,
									response_format: None,
									media_anchors: Default::default(),
									content_parts: vec![],
									cache_scope: None,
									cache_breakpoints: false,
									tool_choice_none: false,
									in_history_exposure: false,
									routing_run: None,
									disable_provider_transforms: false,
									input_format: Default::default(),
									estimate: Default::default(),
								},
								&NoProgress,
							)
							.await
					},
				),
			)
			.await
			.unwrap();
			let request = fixture.received.recv().await.unwrap();
			assert_eq!(request["model"], "vendor/fixture-model");
			assert_eq!(request["messages"][0]["content"], "Follow the task");
			assert_eq!(
				serde_json::from_str::<Value>(request["messages"][1]["content"].as_str().unwrap())
					.unwrap(),
				json!({"task":"Read notes"})
			);
			assert_eq!(request["max_tokens"], 65536);
			assert!(request.get("max_completion_tokens").is_none());
			assert_eq!(request["stream"], true);
			assert_eq!(request["stream_options"], json!({"include_usage": true}));
			assert_eq!(request["provider"]["zdr"], true);
			assert_eq!(request["provider"]["require_parameters"], true);
			// OpenRouter disables reasoning with `enabled: false`, not effort "none".
			if matches!(effort, Some(aidash_server::registry::ReasoningEffort::None)) {
				assert_eq!(request["reasoning"], json!({"enabled": false}));
			} else if let Some(effort) = effort {
				assert_eq!(request["reasoning"]["effort"], json!(effort));
			} else {
				assert!(request.get("reasoning").is_none());
			}
			assert_eq!((response.input_tokens, response.output_tokens), (12, 7));
			if with_tools {
				assert_eq!(request["tools"][0]["function"]["name"], "read");
				assert_eq!(response.tool_calls.len(), 1);
				assert_eq!(response.tool_calls[0].arguments, json!({"path":"notes"}));
			} else {
				assert!(request.get("tools").is_none());
				assert_eq!(response.text, "Completed");
				assert!(response.tool_calls.is_empty());
			}
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn openrouter_sends_cache_control_only_to_opted_in_explicit_routes(
	#[future] completion_server: CompletionFixture,
	http_client: Client,
) {
	use aidash_domain::{
		model::CacheMode,
		projection::native::{self, NativeContext},
		provider::ModelContext,
	};
	let mut fixture = completion_server.await;
	let endpoint = format!("{}/api/v1/", fixture.server.url);
	let request_for_step = |cache_breakpoints| ModelRequest {
		provider_tools: vec![],
		instructions: "Follow the task".into(),
		context: ModelContext::Native(NativeContext {
			volatile: r#"{"semantic_memory":{"value":"fixture"}}"#.into(),
			..native::native_context(&Default::default(), &json!({"task":"Read notes"}))
		}),
		tools: vec![],
		max_output_tokens: 1024,
		response_format: None,
		media_anchors: Default::default(),
		content_parts: vec![],
		cache_scope: None,
		cache_breakpoints,
		tool_choice_none: false,
		in_history_exposure: false,
		routing_run: None,
		disable_provider_transforms: false,
		input_format: Default::default(),
		estimate: Default::default(),
	};
	let mut explicit = config("openrouter", endpoint.clone());
	explicit.model_id = "anthropic/claude-fixture".into();
	explicit.cache_mode = Some(CacheMode::Explicit);
	let model = fixture_provider(http_client.clone(), explicit).unwrap();

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			model
				.infer(outside, request_for_step(true), &NoProgress)
				.await
		},
	))
	.await
	.unwrap();
	let request = fixture.received.recv().await.unwrap();
	let ephemeral = json!({"type":"ephemeral"});
	assert_eq!(
		request["messages"][0]["content"][0]["cache_control"],
		ephemeral
	);
	let marked = request["messages"][1]["content"]
		.as_array()
		.unwrap()
		.iter()
		.map(|part| part.get("cache_control").is_some())
		.collect::<Vec<_>>();
	assert_eq!(marked, [true]);
	assert!(!request["messages"][2].to_string().contains("cache_control"));
	assert_eq!(request["provider"]["zdr"], true);

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			model
				.infer(outside, request_for_step(false), &NoProgress)
				.await
		},
	))
	.await
	.unwrap();
	let request = fixture.received.recv().await.unwrap();
	assert!(!request.to_string().contains("cache_control"));

	let mut automatic = config("openrouter", endpoint);
	automatic.cache_mode = Some(CacheMode::Automatic);
	let model = fixture_provider(http_client, automatic).unwrap();
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| model
				.infer(outside, request_for_step(true), &NoProgress)
				.await
		))
		.await
		.is_err()
	);
	assert!(
		fixture.received.try_recv().is_err(),
		"nothing reaches the route"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn openrouter_sends_ordered_native_image_and_audio_parts(
	captured_requests: CapturedRequests,
	#[from(sends_ordered_native_image_and_audio_parts_router)]
	#[with(captured_requests.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
	http_client: Client,
) {
	let mut received = captured_requests.receiver.lock().unwrap().take().unwrap();

	let endpoint = format!("{}/api/v1", server.url);
	let mut model_config = config("openrouter", endpoint);
	model_config.modalities = vec!["text".into(), "image".into(), "audio".into()];
	model_config.media_routes.push(MediaRouteEvidence {
		tag: "fixture/verified".into(),
		formats: vec!["image/png".into(), "wav".into()],
		source: "bounded fixture verification".into(),
		verified_at: chrono::Utc::now() - chrono::Duration::hours(1),
		expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
	});
	let model = fixture_provider(http_client.clone(), model_config).unwrap();
	let image = b"\x89PNG\r\n\x1a\nimage".to_vec();
	let audio = b"RIFF\0\0\0\0WAVEaudio".to_vec();
	let response =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				model
					.infer(
						outside,
						ModelRequest {
							provider_tools: vec![],
							instructions: "Inspect the media".into(),
							context: json!({"run_message":"Describe the attachment"}).into(),
							tools: vec![],
							max_output_tokens: 512,
							response_format: None,
							media_anchors: Default::default(),
							content_parts: vec![
								ContentPart::Text("first attachment".into()),
								ContentPart::Image {
									media_type: "image/png".into(),
									bytes: image,
								},
								ContentPart::Text("second attachment".into()),
								ContentPart::Audio {
									format: "wav".into(),
									bytes: audio,
								},
							],
							cache_scope: None,
							cache_breakpoints: false,
							tool_choice_none: false,
							in_history_exposure: false,
							routing_run: None,
							disable_provider_transforms: false,
							input_format: Default::default(),
							estimate: Default::default(),
						},
						&NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(response.text, "I saw and heard the input");
	let body = received.recv().await.unwrap();
	let parts = body["messages"][1]["content"].as_array().unwrap();
	assert_eq!(
		parts
			.iter()
			.map(|part| part["type"].as_str().unwrap())
			.collect::<Vec<_>>(),
		["text", "text", "image_url", "text", "input_audio"]
	);
	assert!(
		parts[2]["image_url"]["url"]
			.as_str()
			.unwrap()
			.starts_with("data:image/png;base64,")
	);
	assert_eq!(parts[4]["input_audio"]["format"], "wav");
	assert_eq!(parts[4]["input_audio"]["data"], "UklGRgAAAABXQVZFYXVkaW8=");
	assert_eq!(body["provider"]["zdr"], true);
	assert_eq!(body["provider"]["only"], json!(["fixture/verified"]));
	drop(server);
}

#[rstest::rstest]
fn mp3_signature_accepts_crc_and_mpeg_25_layer_three_frames() {
	for second in [0xfa, 0xfb, 0xf2, 0xf3, 0xe2, 0xe3] {
		assert!(
			ContentPart::from_media("audio/mpeg", vec![0xff, second, 0x90, 0x64]).is_ok(),
			"valid MPEG header second byte {second:#x}"
		);
	}
	assert!(ContentPart::from_media("audio/mpeg", b"ID3fixture".to_vec()).is_ok());
	for invalid in [
		vec![0xff, 0xfe, 0x90, 0x64], // Layer I
		vec![0xff, 0xea, 0x90, 0x64], // reserved MPEG version
		vec![0xff, 0xfa, 0xf0, 0x64], // reserved bitrate
		vec![0xff, 0xfa, 0x9c, 0x64], // reserved sample rate
		vec![0xff, 0xfa, 0x90],
	] {
		assert!(ContentPart::from_media("audio/mpeg", invalid).is_err());
	}
}

#[rstest::rstest]
fn aac_signature_accepts_crc_protected_adts_headers() {
	for second in [0xf0, 0xf1, 0xf8, 0xf9] {
		assert!(
			ContentPart::from_media("audio/aac", vec![0xff, second, 0x50, 0x80]).is_ok(),
			"valid ADTS header second byte {second:#x}"
		);
	}
	for second in [0xe0, 0xf2, 0xf4, 0xf6, 0xfa] {
		assert!(
			ContentPart::from_media("audio/aac", vec![0xff, second, 0x50, 0x80]).is_err(),
			"invalid ADTS header second byte {second:#x}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn media_route_lookup_obeys_the_total_inference_deadline(
	#[from(media_route_lookup_obeys_the_total_inference_deadline_router)] _router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
	http_client: Client,
) {
	let endpoint = format!("{}/api/v1", server.url);
	let mut model_config = config("openrouter", endpoint);
	model_config.request_timeout_secs = Some(1);
	model_config.modalities.push("image".into());
	model_config.media_routes.push(MediaRouteEvidence {
		tag: "fixture/verified".into(),
		formats: vec!["image/png".into()],
		source: "fixture verification".into(),
		verified_at: chrono::Utc::now() - chrono::Duration::hours(1),
		expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
	});
	let model = fixture_provider(http_client.clone(), model_config).unwrap();
	let result = tokio::time::timeout(
		Duration::from_secs(3),
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				model
					.infer(
						outside,
						ModelRequest {
							provider_tools: vec![],
							instructions: String::new(),
							context: json!({}).into(),
							tools: vec![],
							max_output_tokens: 128,
							response_format: None,
							media_anchors: Default::default(),
							content_parts: vec![ContentPart::Image {
								media_type: "image/png".into(),
								bytes: b"\x89PNG\r\n\x1a\nfixture".to_vec(),
							}],
							cache_scope: None,
							cache_breakpoints: false,
							tool_choice_none: false,
							in_history_exposure: false,
							routing_run: None,
							disable_provider_transforms: false,
							input_format: Default::default(),
							estimate: Default::default(),
						},
						&NoProgress,
					)
					.await
			},
		)),
	)
	.await
	.expect("the configured inference deadline was exceeded");
	assert!(
		matches!(result, Err(aidash_application::Error::Upstream(failure)) if failure.to_string() == "model inference timed out")
	);
	drop(server);
}

#[rstest::rstest]
fn refunds_require_complete_usage() {
	let incomplete = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}],"usage":{"completion_tokens":1}});
	assert!(
		!aidash_server::provider::parse_openai(incomplete.to_string().as_bytes())
			.unwrap()
			.usage_complete
	);
}

#[rstest::rstest]
fn inconsistent_stop_reasons_are_retryable() {
	use aidash_server::{Error, provider::parse_openai};
	for (finish_reason, message) in [
		("tool_calls", json!({"content":"text"})),
		(
			"stop",
			json!({"tool_calls":[{"id":"one","function":{"name":"tool","arguments":"{}"}}]}),
		),
	] {
		assert!(matches!(
			parse_openai(
				json!({"choices":[{"finish_reason":finish_reason,"message":message}]})
					.to_string()
					.as_bytes()
			),
			Err(Error::Upstream(_))
		));
	}
}

#[rstest::rstest]
fn malformed_arguments_are_preserved_for_rejection() {
	let response = aidash_server::provider::parse_openai(
		json!({"choices":[{"finish_reason":"tool_calls","message":{
			"tool_calls":[{"id":"one","function":{"name":"tool","arguments":"{"}}]
		}}]})
		.to_string()
		.as_bytes(),
	)
	.unwrap();
	let [call] = response.tool_calls.as_slice() else {
		panic!("expected exactly one Tool Call");
	};
	assert_eq!(call.id, "one");
	assert_eq!(call.name, "tool");
	assert!(
		call.unparsed_arguments()
			.unwrap()
			.starts_with("invalid arguments: not valid JSON (")
	);
	assert_eq!(*call.model_arguments(), json!({}));
}

#[rstest::rstest]
fn registry_and_transport_configs_reject_misspelled_optional_fields() {
	use aidash_server::{registry::AgentConfig, tool::ToolConfig};
	let mut model =
		serde_json::to_value(config("openrouter", "http://localhost/v1".into())).unwrap();
	model["credential_en"] = json!("AIDASH_SECRET_MISSING");
	assert!(serde_json::from_value::<ModelConfig>(model).is_err());
	assert!(
		serde_json::from_value::<AgentConfig>(
			json!({"model":{"id":"m","version":"1.0.0"},"instructions":"test","tool":[]})
		)
		.is_err()
	);
	assert!(serde_json::from_value::<ToolConfig>(json!({"transport":"http","endpoint":"http://localhost","replay":"unsafe","credential_en":"typo"})).is_err());
	assert!(serde_json::from_value::<Entry>(json!({"id":"a","version":"1.0.0","kind":"skill","name":{"en":"a"},"description":{},"capabilty":[]})).is_err());
}

#[rstest::rstest]
fn reasoning_effort_is_optional_and_rejects_unknown_values() {
	let mut value =
		serde_json::to_value(config("openrouter", "http://localhost/v1".into())).unwrap();
	value.as_object_mut().unwrap().remove("reasoning_effort");
	assert!(
		serde_json::from_value::<ModelConfig>(value.clone())
			.unwrap()
			.reasoning_effort
			.is_none()
	);
	value["reasoning_effort"] = json!("ultra");
	assert!(serde_json::from_value::<ModelConfig>(value).is_err());
}

#[rstest::rstest]
#[tokio::test]
async fn unavailable_zdr_endpoint_does_not_retry_without_zdr(
	#[future] unavailable_server: CompletionFixture,
	http_client: Client,
) {
	let mut fixture = unavailable_server.await;
	let model = fixture_provider(
		http_client,
		config("openrouter", fixture.server.url.clone()),
	)
	.unwrap();
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| model
				.infer(
					outside,
					ModelRequest {
						provider_tools: vec![],
						instructions: "test".into(),
						context: json!({}).into(),
						tools: vec![],
						max_output_tokens: 512,
						response_format: None,
						media_anchors: Default::default(),
						content_parts: vec![],
						cache_scope: None,
						cache_breakpoints: false,
						tool_choice_none: false,
						in_history_exposure: false,
						routing_run: None,
						disable_provider_transforms: false,
						input_format: Default::default(),
						estimate: Default::default(),
					},
					&NoProgress,
				)
				.await
		))
		.await
		.is_err()
	);
	assert_eq!(
		fixture.received.recv().await.unwrap()["provider"]["zdr"],
		true
	);
	assert!(fixture.received.try_recv().is_err());
}

#[rstest::rstest]
#[tokio::test]
async fn upstream_media_rejection_keeps_its_status_and_safe_reason(
	#[from(media_rejection_keeps_its_status_and_safe_reason_router)] _router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
	http_client: Client,
) {
	let endpoint = server.url.clone();
	let model = fixture_provider(http_client.clone(), config("openrouter", endpoint)).unwrap();
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				model
					.infer(
						outside,
						ModelRequest {
							provider_tools: vec![],
							instructions: "test".into(),
							context: json!({}).into(),
							tools: vec![],
							max_output_tokens: 512,
							response_format: None,
							media_anchors: Default::default(),
							content_parts: vec![],
							cache_scope: None,
							cache_breakpoints: false,
							tool_choice_none: false,
							in_history_exposure: false,
							routing_run: None,
							disable_provider_transforms: false,
							input_format: Default::default(),
							estimate: Default::default(),
						},
						&NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(
		matches!(error, aidash_application::Error::ProviderRejected { status: 413, ref reason } if reason == "provider_input_too_large: openrouter refused the input to vendor/fixture-model as too large: Audio exceeds the provider limit"),
		"{error:?}"
	);
	drop(server);
}

#[rstest::rstest]
#[tokio::test]
async fn upstream_errors_cannot_echo_unrecognized_media_or_secret_data(
	#[from(errors_cannot_echo_unrecognized_media_or_secret_data_router)] _router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
	http_client: Client,
) {
	let endpoint = server.url.clone();
	let model = fixture_provider(http_client.clone(), config("openrouter", endpoint)).unwrap();
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				model
					.infer(
						outside,
						ModelRequest {
							provider_tools: vec![],
							instructions: "test".into(),
							context: json!({}).into(),
							tools: vec![],
							max_output_tokens: 512,
							response_format: None,
							media_anchors: Default::default(),
							content_parts: vec![],
							cache_scope: None,
							cache_breakpoints: false,
							tool_choice_none: false,
							in_history_exposure: false,
							routing_run: None,
							disable_provider_transforms: false,
							input_format: Default::default(),
							estimate: Default::default(),
						},
						&NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(matches!(
		error,
		aidash_application::Error::ProviderRejected { status: 503, reason }
			if reason == "upstream rejected the request"
	));
	drop(server);
}

use std::time::Duration;

#[derive(Clone)]
struct CapturedRequests {
	sender: tokio::sync::mpsc::UnboundedSender<Value>,
	receiver: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Value>>>>,
}
#[fixture]
fn captured_requests() -> CapturedRequests {
	let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
	CapturedRequests {
		sender,
		receiver: Arc::new(Mutex::new(Some(receiver))),
	}
}

#[fixture]
fn sends_ordered_native_image_and_audio_parts_router(
	captured_requests: CapturedRequests,
) -> Arc<Router> {
	let tx = captured_requests.sender;
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/api/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let body = request.json::<Value>().unwrap();
		let tx = tx.clone();
		async move {
			tx.send(body).unwrap();
			reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"stop","message":{"content":"I saw and heard the input"}}]})).unwrap()
		}
	}))
.route("/api/v1/models/vendor/fixture-model/endpoints", http::Method::GET, reply(|_request: reinhardt::Request| async {
		reinhardt::Response::ok().with_json(&json!({"data":{"architecture":{"input_modalities":["text","image","audio"]},"endpoints":[{"tag":"fixture/verified","context_length":128000}]}})).unwrap()
	}))
.route("/api/v1/endpoints/zdr", http::Method::GET, reply(|_request: reinhardt::Request| async {
		reinhardt::Response::ok().with_json(&json!({"data":[{"model_id":"vendor/fixture-model","tag":"fixture/verified"}]})).unwrap()
	})).into_server_router())
}

#[fixture]
fn media_route_lookup_obeys_the_total_inference_deadline_router() -> Arc<Router> {
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/api/v1/models/vendor/fixture-model/endpoints",
				http::Method::GET,
				reply(|_request: reinhardt::Request| async {
					tokio::time::sleep(Duration::from_secs(5)).await;
					reinhardt::Response::ok()
						.with_json(
							&json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":[]}}),
						)
						.unwrap()
				}),
			)
			.route(
				"/api/v1/endpoints/zdr",
				http::Method::GET,
				reply(|_request: reinhardt::Request| async {
					reinhardt::Response::ok()
						.with_json(&json!({"data":[]}))
						.unwrap()
				}),
			)
			.into_server_router(),
	)
}

#[fixture]
fn media_rejection_keeps_its_status_and_safe_reason_router() -> Arc<Router> {
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/chat/completions",
				http::Method::POST,
				reply(|_request: reinhardt::Request| async {
					reinhardt::Response::new(StatusCode::PAYLOAD_TOO_LARGE)
						.with_json(&json!({"error":{"message":"Audio exceeds the provider limit"}}))
						.unwrap()
				}),
			)
			.into_server_router(),
	)
}

#[fixture]
fn errors_cannot_echo_unrecognized_media_or_secret_data_router() -> Arc<Router> {
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/chat/completions",
				http::Method::POST,
				reply(|_request: reinhardt::Request| async {
					reinhardt::Response::new(StatusCode::SERVICE_UNAVAILABLE)
						.with_json(
							&json!({"error":{"message":"input_audio.data=U2Vuc2l0aXZlQnl0ZXM=; token=private"}}),
						)
						.unwrap()
				}),
			)
			.into_server_router(),
	)
}

/// A Keyless endpoint on a private address the Deployment does not permit is
/// refused before any request leaves the node (ADR 0036).
#[rstest::rstest]
#[tokio::test]
async fn keyless_inference_to_an_unpermitted_private_origin_sends_nothing(
	#[future] completion_server: CompletionFixture,
	http_client: Client,
) {
	// Arrange
	let mut fixture = completion_server.await;
	let model = aidash_server::provider::provider(
		http_client,
		config("openrouter", format!("{}/api/v1/", fixture.server.url)),
		aidash_application::provider_access::KeylessAccess::default(),
	)
	.unwrap();
	// Act
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				model
					.infer(
						outside,
						ModelRequest {
							provider_tools: vec![],
							instructions: "Follow the task".into(),
							context: json!({"task":"Read notes"}).into(),
							tools: vec![],
							max_output_tokens: 64,
							response_format: None,
							media_anchors: Default::default(),
							content_parts: vec![],
							cache_scope: None,
							cache_breakpoints: false,
							tool_choice_none: false,
							in_history_exposure: false,
							routing_run: None,
							disable_provider_transforms: false,
							input_format: Default::default(),
							estimate: Default::default(),
						},
						&NoProgress,
					)
					.await
			},
		))
		.await;
	// Assert
	assert!(matches!(result, Err(aidash_application::Error::Forbidden)));
	assert!(fixture.received.try_recv().is_err());
}
