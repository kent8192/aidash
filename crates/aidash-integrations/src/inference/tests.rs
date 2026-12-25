use super::*;
use aidash_domain::projection::native::NativeContext;

#[test]
fn closing_replay_reuses_legacy_prefixes_only_when_reasoning_and_compression_match() {
	use aidash_domain::{
		memory::closing::ReplayRequest, model::WireApi, provider::progress::InferenceProgress,
	};

	struct RetainedRequest(Value);

	impl InferenceProgressSink for RetainedRequest {
		fn offer(&self, _: InferenceProgress) {}

		fn replay_request(
			&self,
			wire: WireApi,
			provider: &str,
			model: &str,
		) -> aidash_application::Result<Option<ReplayRequest>> {
			let retained = aidash_domain::memory::closing::WireRequest {
				provider: provider.into(),
				wire,
				body: self.0.to_string(),
				session: Some("run-session".into()),
			};
			Ok(retained
				.append_user(wire, provider, model, "extract facts")?
				.map(|body| ReplayRequest {
					body,
					session: retained.session,
				}))
		}
	}

	let config: ModelConfig = serde_json::from_value(json!({
		"provider": "openrouter",
		"model_id": "fixture",
		"endpoint": "https://openrouter.ai/api/v1",
		"context_window": 62000,
		"provider_max_output_tokens": 1024,
		"modalities": ["text"],
		"cost": {},
		"reasoning_effort": "low"
	}))
	.unwrap();
	for (wire, field, low, high) in [
		(
			WireApi::Chat,
			"reasoning_effort",
			json!("low"),
			json!("high"),
		),
		(
			WireApi::Chat,
			"reasoning",
			json!({"effort":"low"}),
			json!({"effort":"high"}),
		),
		(
			WireApi::Responses,
			"reasoning",
			json!({"effort":"low"}),
			json!({"effort":"high"}),
		),
	] {
		let mut fallback =
			json!({"model":"fixture","plugins":[{"id":"context-compression","enabled":false}]});
		fallback[field] = low.clone();
		let mut retained = json!({"model":"fixture","tools":[{"type":"function"}]});
		let input = match wire {
			WireApi::Chat => {
				retained["max_tokens"] = json!(128);
				fallback["transforms"] = json!([]);
				"messages"
			}
			WireApi::Responses => {
				retained["max_output_tokens"] = json!(128);
				fallback["truncation"] = json!("disabled");
				"input"
			}
		};
		retained[input] = json!([{"role":"user", "content":"original"}]);
		let replay = |body: &Value| {
			closing_replay(
				&config,
				wire,
				fallback.clone(),
				None,
				&RetainedRequest(body.clone()),
			)
			.unwrap()
		};
		retained[field] = high;
		assert_eq!(
			replay(&retained),
			(fallback.clone(), None),
			"{wire:?} {field}"
		);

		retained[field] = low;
		let (actual, session) = replay(&retained);
		assert_eq!(session.as_deref(), Some("run-session"));
		assert_eq!(actual[field], fallback[field]);
		assert_eq!(actual["plugins"], fallback["plugins"]);
		assert_eq!(actual[input][0], retained[input][0]);
		assert_eq!(actual[input].as_array().unwrap().len(), 2);
		assert!(actual.get("max_tokens").is_none());
		assert!(actual.get("max_output_tokens").is_none());

		retained["plugins"] = json!([{"id":"context-compression","enabled":true}]);
		assert_eq!(
			replay(&retained),
			(fallback.clone(), None),
			"{wire:?} {field}"
		);
	}
}

#[rstest::rstest]
#[case("none", json!({"enabled": false}))]
#[case("medium", json!({"effort": "medium"}))]
fn openrouter_reasoning_request_shape(#[case] effort: &str, #[case] expected: Value) {
	let config: ModelConfig = serde_json::from_value(json!({"provider":"openrouter","model_id":"fixture","endpoint":"https://openrouter.ai/api/v1","context_window":62000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{},"reasoning_effort":effort})).unwrap();
	let body = request_body(
		&config,
		&ModelRequest::default(),
		vec![],
		None,
		None,
		Default::default(),
	);
	assert_eq!(body["reasoning"], expected);
}

fn body_for(provider: &str, effort: &str) -> Value {
	let config: ModelConfig = serde_json::from_value(json!({"provider":provider,"model_id":"openai/gpt-6","endpoint":"https://openrouter.ai/api/v1","context_window":62000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{},"reasoning_effort":effort,"cache_mode":"none"})).unwrap();
	let request = ModelRequest {
		instructions: "Be brief".into(),
		..Default::default()
	};
	request_body(
		&config,
		&request,
		vec!["vendor/route".into()],
		Some("SALT\n"),
		Some("session"),
		Default::default(),
	)
}

/// A Keyless endpoint receives only Chat Completions fields; the effort is
/// passed through unchanged as `reasoning_effort` (#1169).
#[rstest::rstest]
#[case("none")]
#[case("minimal")]
#[case("xhigh")]
#[case("max")]
fn keyless_request_carries_only_chat_completions_fields(#[case] effort: &str) {
	let body = body_for("openai_compatible", effort);
	for field in [
		"provider",
		"session_id",
		"transforms",
		"prompt_cache_options",
		"reasoning",
	] {
		assert!(
			body.get(field).is_none(),
			"{field} reached a Keyless endpoint"
		);
	}
	assert_eq!(body["reasoning_effort"], effort);
	assert_eq!(body["model"], "openai/gpt-6");
	// The Cache Salt is content, not a field, so it stays.
	assert_eq!(body["messages"][0]["content"], "SALT\nBe brief");
	assert!(!body.to_string().contains("cache_control"));
}

#[test]
fn openrouter_request_keeps_its_routing_fields() {
	let body = body_for("openrouter", "high");
	assert_eq!(body["provider"]["only"], json!(["vendor/route"]));
	assert_eq!(body["provider"]["require_parameters"], true);
	assert_eq!(body["session_id"], "session");
	assert_eq!(body["transforms"], json!([]));
	assert_eq!(body["prompt_cache_options"], json!({"mode": "explicit"}));
	assert_eq!(body["reasoning"], json!({"effort": "high"}));
	assert!(body.get("reasoning_effort").is_none());
}

/// The adapter's clients with production-like deadlines.
fn test_clients() -> crate::keyless::Clients {
	crate::keyless::Clients::new(
		reqwest::Client::new(),
		std::time::Duration::from_secs(120),
		std::time::Duration::from_secs(10),
	)
	.unwrap()
}

/// Keyless access that permits this fixture's loopback origin (ADR 0036).
fn permitting(endpoint: &str) -> aidash_application::provider_access::KeylessAccess {
	let origin = reqwest::Url::parse(endpoint)
		.unwrap()
		.origin()
		.ascii_serialization();
	aidash_application::provider_access::KeylessAccess::permitting(
		aidash_domain::keyless::PermittedOrigins::parse([origin]).unwrap(),
	)
}

// Native envelopes text labels as data, adding a layer of JSON escaping.
#[test]
fn media_frames_do_not_count_base64_as_projection_text() {
	let history = json!({"history":"quoted \\\"text\\\" and 日本語"});
	let context = aidash_domain::provider::ModelContext::Native(NativeContext {
		revision: Default::default(),
		run_message_summary: None,
		standalone: false,
		attachments: Vec::new(),
		history: Vec::new(),
		volatile: history.to_string(),
		harness: None,
	});
	let mut request = ModelRequest {
		provider_tools: vec![],
		instructions: "Inspect the media".into(),
		context,
		tools: vec![],
		max_output_tokens: Some(512),
		response_format: None,
		media_anchors: Default::default(),
		content_parts: vec![],
		cache_scope: None,
		cache_breakpoints: false,
		cache_ttl: None,
		tool_choice_none: false,
		in_history_exposure: false,
		routing_run: None,
		input_format: Default::default(),
	};
	let without_media = request.projection_bytes();
	request.content_parts = vec![
		ContentPart::Text("attachment: \\\"sample\\\"".into()),
		ContentPart::Image {
			media_type: "image/png".into(),
			bytes: vec![0; 8192],
		},
		ContentPart::Audio {
			format: "wav".into(),
			bytes: vec![0; 32_768],
		},
	];
	assert!(
		request.projection_bytes() > without_media
			&& request.projection_bytes() < without_media + 1024
	);
}

#[rstest::rstest]
fn parses_openrouter_tool_calls() {
	let result = parse(json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[{"id":"one","function":{"name":"search","arguments":"{\"q\":\"Rust\"}"}}]}}]})).unwrap();
	assert_eq!(result.tool_calls[0].arguments, json!({"q":"Rust"}));
}
/// A complete response whose argument text is not a JSON object is a Rejected
/// Call, not a failed model call; blank text is a call without arguments
/// (#1193). Other calls of the response are unaffected.
#[rstest::rstest]
#[case::not_json(
	"{\"q\":\"Rust",
	Some("invalid arguments: not valid JSON (EOF while parsing")
)]
#[case::not_an_object("null", Some("invalid arguments: expected a JSON object, got null"))]
#[case::blank(" ", None)]
fn broken_tool_arguments_are_rejected_calls(#[case] arguments: &str, #[case] error: Option<&str>) {
	let result = parse(
		json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[
			{"id":"one","function":{"name":"search","arguments":arguments}},
			{"id":"two","function":{"name":"search","arguments":"{\"q\":\"Rust\"}"}}
		]}}]}),
	)
	.unwrap();
	match error {
		Some(error) => assert!(
			result.tool_calls[0]
				.unparsed_arguments()
				.unwrap()
				.starts_with(error)
		),
		None => assert_eq!(result.tool_calls[0].arguments, json!({})),
	}
	assert_eq!(result.tool_calls[1].arguments, json!({"q":"Rust"}));
}
#[rstest::rstest]
fn missing_tool_arguments_still_fail_the_model_call() {
	assert!(
		parse(
			json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[
				{"id":"one","function":{"name":"search"}}
			]}}]})
		)
		.is_err()
	);
}
#[rstest::rstest]
fn whitespace_only_tool_call_content_is_not_a_thread_message() {
	let result = parse(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":" \n\t ","tool_calls":[{"id":"one","function":{"name":"search","arguments":"{}"}}]}}]})).unwrap();
	assert!(result.text.is_empty());
	assert_eq!(result.tool_calls.len(), 1);
	assert!(
		parse(json!({"choices":[{"finish_reason":"stop","message":{"content":" \n\t "}}]}))
			.is_err()
	);
}
#[rstest::rstest]
fn truncation_cannot_complete_a_task() {
	assert!(matches!(
		parse(json!({"choices":[{"finish_reason":"length","message":{"content":"partial"}}]})),
		Err(Error::TerminalResponse(Failure::OutputTruncated, _))
	));
}
#[rstest::rstest]
fn a_truncated_response_keeps_text_and_usage_without_exposing_tool_calls() {
	let error = parse(json!({
		"choices":[{"finish_reason":"length","message":{"content":"partial","tool_calls":[{"id":"unfinished","function":{"name":"write","arguments":"{"}}]}}],
		"usage":{"prompt_tokens":1200,"completion_tokens":256}
	}))
	.unwrap_err();
	let usage = error.terminal_usage().unwrap();
	assert_eq!((usage.input_tokens, usage.output_tokens), (1200, 256));
	assert!(usage.usage_complete);
	assert_eq!(usage.text, "partial");
	assert!(usage.tool_calls.is_empty());
	assert!(matches!(
		error.settled(),
		Error::Context(Failure::OutputTruncated)
	));
}
#[rstest::rstest]
fn token_metrics_count_terminal_responses_but_not_failures() {
	let truncated = parse(json!({
		"choices":[{"finish_reason":"length","message":{"content":"partial"}}],
		"usage":{"prompt_tokens":1200,"completion_tokens":256}
	}));
	let usage = billed_usage(&truncated).unwrap();
	assert_eq!((usage.input_tokens, usage.output_tokens), (1200, 256));
	let failed = parse(json!({"choices":[]}));
	assert!(billed_usage(&failed).is_none());
}
#[rstest::rstest]
#[case::length("length", Failure::OutputTruncated)]
#[case::content_filter("content_filter", Failure::Refused)]
fn truncated_or_filtered_output_never_yields_tool_calls(
	#[case] finish_reason: &str,
	#[case] expected: Failure,
) {
	let result = parse(json!({"choices":[{"finish_reason":finish_reason,"message":{
		"tool_calls":[{"id":"one","function":{"name":"search","arguments":"{}"}}]}}]}));
	assert!(matches!(result, Err(Error::TerminalResponse(actual, _)) if actual == expected));
}
#[rstest::rstest]
#[case::stop("stop")]
#[case::tool_calls("tool_calls")]
fn a_refusal_is_typed_whatever_the_finish_reason(#[case] finish_reason: &str) {
	let result = parse(json!({"choices":[{"finish_reason":finish_reason,"message":{
		"refusal":"I can't help with that",
		"tool_calls":[{"id":"one","function":{"name":"search","arguments":"{}"}}]}}]}));
	assert!(matches!(
		result,
		Err(Error::TerminalResponse(Failure::Refused, _))
	));
}
#[rstest::rstest]
fn other_unexpected_finish_reasons_remain_external() {
	assert!(matches!(
		parse(json!({"choices":[{"finish_reason":"error","message":{"content":"x"}}]})),
		Err(Error::Upstream(_))
	));
}
#[rstest::rstest]
#[case::openrouter(400, json!({"error":{"code":400,"message":"This endpoint's maximum context length is 8192 tokens. However, you requested about 9001 tokens (8000 of text input, 1001 in the output). Please reduce the length of either one."}}))]
#[case::code(400, json!({"error":{"code":"context_length_exceeded","message":"Input is too large"}}))]
#[case::message(400, json!({"error":{"message":"context_length_exceeded"}}))]
#[case::anthropic(400, json!({"error":{"code":400,"message":"Provider returned error","metadata":{"raw":"prompt is too long: 210000 tokens > 200000 maximum"}}}))]
#[case::payload_too_large(413, json!({"error":{"message":"prompt is too long"}}))]
#[case::openrouter_type(400, json!({"error":{"code":400,"message":"Provider returned error","metadata":{"error_type":"context_length_exceeded"}}}))]
fn provider_proven_overflow_is_typed(#[case] status: u16, #[case] body: Value) {
	for byok in [false, true] {
		assert!(matches!(
			rejection(status, Some(&body), &rejecting_model(byok)),
			Error::ContextOverflow
		));
	}
}
/// The Credential Broker relays only the classification, so OpenRouter's
/// canonical type must classify there without relying on provider prose.
#[rstest::rstest]
#[case::context(400, "context_length_exceeded", Some("provider_context_overflow"))]
#[case::payload(413, "payload_too_large", Some("provider_payload_too_large"))]
#[case::other(400, "invalid_request", None)]
fn broker_classifies_openrouter_typed_refusals(
	#[case] status: u16,
	#[case] kind: &str,
	#[case] expected: Option<&str>,
) {
	let body = json!({"error":{"code":status,"message":"Provider returned error","metadata":{"error_type":kind}}});
	assert_eq!(input_rejection_code(status, Some(&body)), expected);
}
/// The model a rejected call was sent to, with or without a Provider Credential.
fn rejecting_model(byok: bool) -> ModelConfig {
	let mut config = json!({"provider":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1","context_window":100000,"provider_max_output_tokens":1000,"modalities":["text"],"cost":{}});
	if byok {
		config["provider_credential"] = json!("openrouter");
	}
	serde_json::from_value(config).unwrap()
}
#[rstest::rstest]
#[case::media(413, Some(json!({"error":{"message":"Audio exceeds the provider limit"}})), "Audio exceeds the provider limit")]
#[case::entity(413, Some(json!({"error":{"message":"Request Entity Too Large"}})), "Request Entity Too Large")]
#[case::unreadable(413, None, "HTTP 413")]
#[case::file_size(400, Some(json!({"error":{"message":"Image file size exceeds the maximum allowed size of 20 MB"}})), "Image file size exceeds the maximum allowed size of 20 MB")]
fn a_provider_size_refusal_names_the_provider_model_and_message(
	#[case] status: u16,
	#[case] body: Option<Value>,
	#[case] message: &str,
) {
	// #1168 decision 12: nothing is checked beforehand, so the provider's
	// own refusal says what was too large.
	let error = rejection(status, body.as_ref(), &rejecting_model(false));
	let expected = format!(
		"provider_input_too_large: openrouter refused the input to vendor/model as too large: {message}"
	);
	assert!(
		matches!(&error, Error::ProviderInputTooLarge { status: actual, reason } if *actual == status && *reason == expected),
		"{error:?}"
	);
}
#[rstest::rstest]
#[case::invalid(400, Some(json!({"error":{"message":"Invalid tool schema: secret detail"}})))]
#[case::parameter(400, Some(json!({"error":{"message":"max_tokens is too large: secret detail"}})))]
#[case::malformed(400, Some(json!({"error":{"message":"Invalid JSON payload received. Unknown name: secret detail"}})))]
#[case::unreadable(400, None)]
#[case::overflow_wording_on_other_status(401, Some(json!({"error":{"message":"maximum context length is 10 tokens"}})))]
fn unrelated_rejections_stay_provider_rejected_without_the_body(
	#[case] status: u16,
	#[case] body: Option<Value>,
) {
	let error = rejection(status, body.as_ref(), &rejecting_model(false));
	assert!(
		matches!(&error, Error::ProviderRejected { status: actual, reason } if *actual == status && reason == "upstream rejected the request"),
		"{error:?}"
	);
	assert!(!error.to_string().contains("secret"));
}

fn parse(value: Value) -> Result<ModelResponse> {
	parse_openai(value.to_string().as_bytes())
}

fn completion(usage: Value) -> Value {
	json!({"choices":[{"finish_reason":"stop","message":{"content":"done"}}],"usage":usage})
}

#[rstest::rstest]
#[case::reported(json!({"model":"actual/model","provider":"Actual Provider","provider_route":"actual/region","id":"generation-7","metadata":{"prompt":"private"}}), Some(ProviderIdentity {
	reported_model: Some("actual/model".into()), reported_provider: Some("Actual Provider".into()), reported_route: Some("actual/region".into()), provider_request_id: Some("generation-7".into())
}))]
#[case::missing(json!({"requested_model":"configured/model","route":"requested/region","metadata":{"provider":"requested"}}), None)]
#[case::invalid(json!({"model":[],"provider":"\nprivate","provider_route":" ","id":"x".repeat(PROVIDER_IDENTITY_FIELD_BYTES + 1)}), None)]
#[case::provider_is_not_route(json!({"provider":"Actual Provider"}), Some(ProviderIdentity { reported_provider: Some("Actual Provider".into()), ..Default::default() }))]
fn completion_preserves_only_bounded_explicit_identity(
	#[case] metadata: Value,
	#[case] expected: Option<ProviderIdentity>,
) {
	let mut body = completion(Value::Null);
	body.as_object_mut()
		.unwrap()
		.extend(metadata.as_object().unwrap().clone());
	let response = parse(body).unwrap();
	assert_eq!(response.reported.provider_identity, expected);
	assert_eq!(response.reported.input_tokens, None);
}

mod exact_routes {
	use super::*;
	use aidash_application::ports::NoProgress;
	use aidash_domain::model::{MediaRouteEvidence, ProviderRouteEvidence};
	use axum::{
		Json, Router,
		routing::{get, post},
	};
	use std::sync::atomic::{AtomicUsize, Ordering};

	struct TestServer(tokio::task::JoinHandle<()>);
	impl Drop for TestServer {
		fn drop(&mut self) {
			self.0.abort();
		}
	}

	/// Both discovery APIs are independent inputs; only the completion
	/// handler records dispatched traffic.
	#[rstest::rstest]
	#[case::exact_leaf(vec!["fixture/variant/us"], true, 8192, false, true, true)]
	#[case::missing_catalog(vec!["other/region"], true, 8192, false, true, false)]
	#[case::not_zdr(vec!["fixture/variant/us"], false, 8192, false, true, false)]
	#[case::descendant_region(vec!["fixture/variant/us", "fixture/variant/us/priority"], true, 8192, false, true, false)]
	#[case::small_catalog_window_is_not_a_route_filter(vec!["fixture/variant/us"], true, 1, false, true, true)]
	#[case::media_exact(vec!["fixture/variant/us"], true, 8192, true, true, true)]
	#[case::media_other_approval(vec!["fixture/variant/us"], true, 8192, true, false, false)]
	#[tokio::test]
	async fn pinned_inference_requires_current_exact_zdr_and_media_approval(
		#[case] tags: Vec<&str>,
		#[case] private: bool,
		#[case] limit: u64,
		#[case] media: bool,
		#[case] approve_media: bool,
		#[case] accepted: bool,
	) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
		let catalog = json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":tags.iter().map(|tag| json!({"tag":tag,"context_length":limit})).collect::<Vec<_>>()}});
		let zdr = json!({"data": if private { vec![json!({"model_id":"vendor/model","tag":"fixture/variant/us"})] } else { vec![] }});
		let sent = Arc::new(AtomicUsize::new(0));
		let recorded = Arc::new(std::sync::Mutex::new(None));
		let (sent_handler, recorded_handler) = (sent.clone(), recorded.clone());
		let app = Router::new()
			.route("/v1/models/vendor/model/endpoints", get(move || { let catalog = catalog.clone(); async move { Json(catalog) } }))
			.route("/v1/endpoints/zdr", get(move || { let zdr = zdr.clone(); async move { Json(zdr) } }))
			.route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
				let (sent, recorded) = (sent_handler.clone(), recorded_handler.clone());
				async move {
					sent.fetch_add(1, Ordering::SeqCst);
					*recorded.lock().unwrap() = Some(body);
					Json(json!({"model":"actual/model","provider":"Actual Provider","id":"generation-1","choices":[{"finish_reason":"stop","message":{"content":"done"}}]}))
				}
			}));
		let _server = TestServer(tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap()
		}));
		let now = chrono::Utc::now();
		let mut config: ModelConfig = serde_json::from_value(json!({"provider":"openrouter","model_id":"vendor/model","endpoint":endpoint,"context_window":8192,"provider_max_output_tokens": 1024,"modalities":["text","image"],"cost":{},"streaming":false})).unwrap();
		config.provider_route = Some(ProviderRouteEvidence {
			tag: "fixture/variant/us".into(),
			source: "administrator approval".into(),
			verified_at: now - chrono::Duration::minutes(1),
			expires_at: now + chrono::Duration::hours(1),
		});
		config.media_routes = vec![MediaRouteEvidence {
			compression_opt_out: None,
			tag: if approve_media {
				"fixture/variant/us"
			} else {
				"other/region"
			}
			.into(),
			formats: vec!["image/png".into()],
			source: "media probe".into(),
			verified_at: now - chrono::Duration::minutes(1),
			expires_at: now + chrono::Duration::hours(1),
		}];
		let provider = provider(
			test_clients(),
			config,
			Arc::new(permitting(&endpoint)),
			Default::default(),
		)
		.unwrap();
		let request = ModelRequest {
			instructions: "Inspect".into(),
			max_output_tokens: Some(64),
			media_anchors: Default::default(),
			content_parts: if media {
				vec![ContentPart::Image {
					media_type: "image/png".into(),
					bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
				}]
			} else {
				vec![]
			},
			..Default::default()
		};
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider.infer(outside, request, &NoProgress).await,
			))
			.await;
		assert_eq!(result.is_ok(), accepted, "{result:?}");
		assert_eq!(sent.load(Ordering::SeqCst), usize::from(accepted));
		if accepted {
			let body = recorded.lock().unwrap().take().unwrap();
			assert_eq!(
				body["provider"],
				json!({"only":["fixture/variant/us"],"allow_fallbacks":false,"zdr":true,"require_parameters":true})
			);
			let identity = result.unwrap().reported.provider_identity.unwrap();
			assert_eq!(identity.reported_model.as_deref(), Some("actual/model"));
			assert_eq!(identity.reported_route, None);
		} else {
			let message = result.unwrap_err().to_string();
			let expected = if !approve_media {
				"media formats"
			} else if tags.iter().any(|tag| tag.ends_with("/priority")) {
				"fixture/variant/us/priority"
			} else if !tags.contains(&"fixture/variant/us") {
				"endpoint missing"
			} else if limit == 1 {
				"estimated"
			} else {
				"zero data retention"
			};
			assert!(message.contains(expected), "{message}");
		}
	}

	#[rstest::rstest]
	#[case::pinned(false)]
	#[case::media(true)]
	#[tokio::test]
	async fn opted_out_routes_remain_usable_when_zdr_catalog_is_unavailable(#[case] media: bool) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
		let app = Router::new().route(
			"/v1/models/vendor/model/endpoints",
			get(|| async { Json(json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":[{"tag":"fixture/us","context_length":8192}]}})) }),
		);
		let _server = TestServer(tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap()
		}));
		let now = chrono::Utc::now();
		let mut config: ModelConfig = serde_json::from_value(json!({"provider":"openrouter","model_id":"vendor/model","endpoint":endpoint,"context_window":8192,"provider_max_output_tokens": 1024,"modalities":["text","image"],"cost":{},"streaming":false})).unwrap();
		if media {
			config.media_routes = vec![MediaRouteEvidence {
				compression_opt_out: None,
				tag: "fixture/us".into(),
				formats: vec!["image/png".into()],
				source: "approval".into(),
				verified_at: now - chrono::Duration::minutes(1),
				expires_at: now + chrono::Duration::hours(1),
			}];
		} else {
			config.provider_route = Some(ProviderRouteEvidence {
				tag: "fixture/us".into(),
				source: "approval".into(),
				verified_at: now - chrono::Duration::minutes(1),
				expires_at: now + chrono::Duration::hours(1),
			});
		}
		let context = Context {
			data_protection: aidash_domain::data_protection::DataProtection {
				level: aidash_domain::data_protection::Level::NoRestriction,
				..Default::default()
			},
			..Default::default()
		};
		let request = ModelRequest {
			instructions: "inspect".into(),
			max_output_tokens: Some(64),
			media_anchors: Default::default(),
			content_parts: if media {
				vec![ContentPart::Image {
					media_type: "image/png".into(),
					bytes: vec![0],
				}]
			} else {
				vec![]
			},
			..Default::default()
		};
		let routes =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					verified_routes(
						outside,
						&test_clients(),
						&config,
						&permitting(&endpoint),
						&context,
						&request,
					)
					.await
				},
			))
			.await
			.unwrap();
		assert_eq!(routes, vec!["fixture/us"]);
	}

	async fn refusal_fixture(
		pinned: Option<(&str, i64, i64)>,
		media: Vec<(&str, Vec<&str>, i64, i64)>,
		catalog_tags: Vec<(&str, u64)>,
		zdr_tags: Vec<&str>,
		with_media: bool,
	) -> (Error, usize) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
		let catalog = json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":catalog_tags.iter().map(|(tag, limit)| json!({"tag":tag,"context_length":limit})).collect::<Vec<_>>()}});
		let zdr = json!({"data":zdr_tags.iter().map(|tag| json!({"model_id":"vendor/model","tag":tag})).collect::<Vec<_>>()});
		let calls = Arc::new(AtomicUsize::new(0));
		let catalog_calls = calls.clone();
		let zdr_calls = calls.clone();
		let app = Router::new()
			.route(
				"/v1/models/vendor/model/endpoints",
				get(move || {
					let value = catalog.clone();
					let calls = catalog_calls.clone();
					async move {
						calls.fetch_add(1, Ordering::SeqCst);
						Json(value)
					}
				}),
			)
			.route(
				"/v1/endpoints/zdr",
				get(move || {
					let value = zdr.clone();
					let calls = zdr_calls.clone();
					async move {
						calls.fetch_add(1, Ordering::SeqCst);
						Json(value)
					}
				}),
			);
		let _server = TestServer(tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap()
		}));
		let now = chrono::Utc::now();
		let mut config: ModelConfig = serde_json::from_value(json!({"provider":"openrouter","model_id":"vendor/model","endpoint":endpoint,"context_window":8192,"provider_max_output_tokens": 1024,"modalities":["text","image"],"cost":{},"streaming":false})).unwrap();
		config.provider_route = pinned.map(|(tag, verified, expires)| ProviderRouteEvidence {
			tag: tag.into(),
			source: "approval".into(),
			verified_at: now + chrono::Duration::seconds(verified),
			expires_at: now + chrono::Duration::seconds(expires),
		});
		config.media_routes = media
			.into_iter()
			.map(|(tag, formats, verified, expires)| MediaRouteEvidence {
				compression_opt_out: None,
				tag: tag.into(),
				formats: formats.into_iter().map(str::to_owned).collect(),
				source: "probe".into(),
				verified_at: now + chrono::Duration::seconds(verified),
				expires_at: now + chrono::Duration::seconds(expires),
			})
			.collect();
		if config
			.provider_route
			.as_ref()
			.is_some_and(|route| route.verified_at > now || route.expires_at <= now)
		{
			assert!(config.validate_provider_route().is_err());
			assert!(
				provider(
					test_clients(),
					config.clone(),
					Arc::new(permitting(&endpoint)),
					Default::default()
				)
				.is_ok()
			);
		}
		let provider = OpenRouterProvider {
			clients: test_clients(),
			config,
			access: Arc::new(permitting(&endpoint)),
			context: Default::default(),
			cache_salt: None,
			media_opener: None,
		};
		let request = ModelRequest {
			instructions: "inspect".into(),
			max_output_tokens: Some(64),
			media_anchors: Default::default(),
			content_parts: if with_media {
				vec![ContentPart::Image {
					media_type: "image/png".into(),
					bytes: vec![0],
				}]
			} else {
				vec![]
			},
			..Default::default()
		};
		let error =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					verified_media_routes(
						outside,
						&provider.clients,
						&provider.config,
						provider.access.as_ref(),
						&provider.context,
						&request,
					)
					.await
				},
			))
			.await
			.unwrap_err();
		(error, calls.load(Ordering::SeqCst))
	}

	#[rstest::rstest]
	#[case::expired(-7200, -3600, "expired")]
	#[case::future(3600, 7200, "not yet valid")]
	#[tokio::test]
	async fn invalid_evidence_never_contacts_openrouter(
		#[case] verified: i64,
		#[case] expires: i64,
		#[case] expected: &str,
	) {
		let (error, calls) = refusal_fixture(
			Some(("fixture/us", verified, expires)),
			vec![],
			vec![],
			vec![],
			false,
		)
		.await;
		assert!(matches!(error, Error::ProviderRouteUnavailable { .. }));
		assert!(error.to_string().contains(expected));
		assert_eq!(calls, 0);
	}

	#[tokio::test]
	async fn expired_pin_and_unapproved_media_report_both_before_discovery() {
		let (error, calls) = refusal_fixture(
			Some(("fixture/us", -7200, -3600)),
			vec![],
			vec![],
			vec![],
			true,
		)
		.await;
		let message = error.to_string();
		let expired = message.find("approval evidence has expired").unwrap();
		let media = message
			.find("media formats not approved: image/png")
			.unwrap();
		assert!(expired < media, "{message}");
		assert_eq!(calls, 0);
	}

	#[tokio::test]
	async fn pinned_route_reports_all_catalog_reasons_in_order() {
		let (error, calls) = refusal_fixture(
			Some(("google-vertex/global", -60, 3600)),
			vec![],
			vec![
				("google-vertex/global/priority", 1),
				("google-vertex/global", 1),
			],
			vec![],
			false,
		)
		.await;
		let message = error.to_string();
		let tags = message
			.find("sub-tags exist: google-vertex/global/priority")
			.unwrap();
		assert!(!message.contains("context too long"));
		let zdr = message.find("zero data retention").unwrap();
		assert!(tags < zdr, "{message}");

		assert!(message.contains("leaf tag"));
		assert_eq!(calls, 2);
	}

	#[tokio::test]
	async fn media_route_refusals_name_each_candidate_and_skip_unneeded_discovery() {
		let (error, calls) = refusal_fixture(
			None,
			vec![
				("fixture/expired", vec!["image/png"], -7200, -3600),
				("fixture/wrong-format", vec!["image/jpeg"], -60, 3600),
			],
			vec![],
			vec![],
			true,
		)
		.await;
		let message = error.to_string();
		assert!(matches!(error, Error::MediaRouteUnavailable { .. }));
		assert!(
			message.contains("fixture/expired: approval evidence has expired"),
			"{message}"
		);
		assert!(
			message.contains("fixture/wrong-format: media formats not approved: image/png"),
			"{message}"
		);
		assert_eq!(calls, 0);
	}

	/// Discovery may take seconds; evidence that lapses meanwhile must not
	/// authorize the route even though both catalogs accept it.
	#[tokio::test]
	async fn evidence_expiring_during_discovery_is_rechecked() {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
		let catalog = json!({"data":{"architecture":{"input_modalities":["text"]},"endpoints":[{"tag":"fixture/us","context_length":8192}]}});
		let zdr = json!({"data":[{"model_id":"vendor/model","tag":"fixture/us"}]});
		let calls = Arc::new(AtomicUsize::new(0));
		let (catalog_calls, zdr_calls) = (calls.clone(), calls.clone());
		let app = Router::new()
			.route(
				"/v1/models/vendor/model/endpoints",
				get(move || {
					let value = catalog.clone();
					let calls = catalog_calls.clone();
					async move {
						calls.fetch_add(1, Ordering::SeqCst);
						tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
						Json(value)
					}
				}),
			)
			.route(
				"/v1/endpoints/zdr",
				get(move || {
					let value = zdr.clone();
					let calls = zdr_calls.clone();
					async move {
						calls.fetch_add(1, Ordering::SeqCst);
						Json(value)
					}
				}),
			);
		let _server = TestServer(tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap()
		}));
		let now = chrono::Utc::now();
		let mut config: ModelConfig = serde_json::from_value(json!({"provider":"openrouter","model_id":"vendor/model","endpoint":endpoint,"context_window":8192,"provider_max_output_tokens": 1024,"modalities":["text"],"cost":{},"streaming":false})).unwrap();
		config.provider_route = Some(ProviderRouteEvidence {
			tag: "fixture/us".into(),
			source: "approval".into(),
			verified_at: now - chrono::Duration::minutes(1),
			expires_at: now + chrono::Duration::milliseconds(750),
		});
		let provider = OpenRouterProvider {
			clients: test_clients(),
			config,
			access: Arc::new(permitting(&endpoint)),
			context: Default::default(),
			cache_salt: None,
			media_opener: None,
		};
		let request = ModelRequest {
			instructions: "inspect".into(),
			max_output_tokens: Some(64),
			..Default::default()
		};
		let error =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					verified_media_routes(
						outside,
						&provider.clients,
						&provider.config,
						provider.access.as_ref(),
						&provider.context,
						&request,
					)
					.await
				},
			))
			.await
			.unwrap_err();
		assert!(matches!(error, Error::ProviderRouteUnavailable { .. }));
		assert!(
			error.to_string().contains("approval evidence has expired"),
			"{error}"
		);
		assert_eq!(calls.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn media_refusals_combine_evidence_and_catalog_failures() {
		let (error, calls) = refusal_fixture(
			None,
			vec![
				("fixture/expired", vec!["image/png"], -7200, -3600),
				("fixture/missing", vec!["image/png"], -60, 3600),
			],
			vec![],
			vec![],
			true,
		)
		.await;
		let message = error.to_string();
		assert!(
			message.contains("fixture/expired: approval evidence has expired"),
			"{message}"
		);
		assert!(
			message.contains("fixture/missing: endpoint missing"),
			"{message}"
		);
		assert!(message.contains("zero data retention"));
		assert_eq!(calls, 2);
	}
}

#[rstest::rstest]
#[case::complete(
	json!({"prompt_tokens":120,"completion_tokens":30,"total_tokens":150}),
	ReportedUsage { input_tokens: Some(120), output_tokens: Some(30), ..Default::default() },
	(120, 30, true)
)]
#[case::missing_prompt(
	json!({"completion_tokens":30}),
	ReportedUsage { output_tokens: Some(30), ..Default::default() },
	(0, 30, false)
)]
#[case::missing_completion(
	json!({"prompt_tokens":120}),
	ReportedUsage { input_tokens: Some(120), ..Default::default() },
	(120, 0, false)
)]
#[case::invalid_counts(
	json!({"prompt_tokens":-1,"completion_tokens":"30","prompt_tokens_details":{"cached_tokens":1.5}}),
	ReportedUsage::default(),
	(0, 0, false)
)]
#[case::cache_read_and_write(
	json!({"prompt_tokens":2000,"completion_tokens":40,"prompt_tokens_details":{"cached_tokens":1500,"cache_write_tokens":400},"completion_tokens_details":{"reasoning_tokens":12}}),
	ReportedUsage { input_tokens: Some(2000), output_tokens: Some(40), cache_read_tokens: Some(1500), cache_write_tokens: Some(400), reasoning_tokens: Some(12), ..Default::default() },
	(2000, 40, true)
)]
#[case::cache_absent(
	json!({"prompt_tokens":2000,"completion_tokens":40,"prompt_tokens_details":{},"completion_tokens_details":null}),
	ReportedUsage { input_tokens: Some(2000), output_tokens: Some(40), ..Default::default() },
	(2000, 40, true)
)]
#[case::cost_present(
	json!({"prompt_tokens":10,"completion_tokens":5,"cost":0.0001234,"cost_details":{"upstream_inference_cost":0.0001}}),
	ReportedUsage { input_tokens: Some(10), output_tokens: Some(5), cost: Some(ProviderCost { nanocredits: 123_400, upstream_nanocredits: Some(100_000) }), ..Default::default() },
	(10, 5, true)
)]
#[case::cost_absent(
	json!({"prompt_tokens":10,"completion_tokens":5,"cost_details":{"upstream_inference_cost":0.0001}}),
	ReportedUsage { input_tokens: Some(10), output_tokens: Some(5), ..Default::default() },
	(10, 5, true)
)]
#[case::cost_exponent(
	json!({"prompt_tokens":10,"completion_tokens":5,"cost":1.5e-7,"cost_details":{"upstream_inference_cost":null}}),
	ReportedUsage { input_tokens: Some(10), output_tokens: Some(5), cost: Some(ProviderCost { nanocredits: 150, upstream_nanocredits: None }), ..Default::default() },
	(10, 5, true)
)]
#[case::cost_invalid(
	json!({"prompt_tokens":10,"completion_tokens":5,"cost":"0.1"}),
	ReportedUsage { input_tokens: Some(10), output_tokens: Some(5), ..Default::default() },
	(10, 5, true)
)]
fn openrouter_usage_keeps_unknown_fields_absent(
	#[case] usage: Value,
	#[case] reported: ReportedUsage,
	#[case] legacy: (u64, u64, bool),
) {
	let result = parse(completion(usage)).unwrap();
	assert_eq!(result.reported, reported);
	assert_eq!(
		(
			result.input_tokens,
			result.output_tokens,
			result.usage_complete
		),
		legacy
	);
}

#[rstest::rstest]
fn missing_usage_object_is_unknown() {
	let result =
		parse(json!({"choices":[{"finish_reason":"stop","message":{"content":"done"}}]})).unwrap();
	assert_eq!(result.reported, ReportedUsage::default());
	assert!(!result.usage_complete);
}

/// Costs keep their raw decimal text: rounding through `f64` first would turn
/// `0.1234567890000000000000000001` into `0.123456789` and understate the cost.
#[rstest::rstest]
#[case::cost_beyond_f64_precision(
	r#"{"choices":[{"finish_reason":"stop","message":{"content":"done"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"cost":0.1234567890000000000000000001,"cost_details":{"upstream_inference_cost":1.0000000000000000000000000001e-9}}}"#,
	Some(ProviderCost { nanocredits: 123_456_790, upstream_nanocredits: Some(2) })
)]
#[case::unexpected_cost_shape(
	r#"{"choices":[{"finish_reason":"stop","message":{"content":"done"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"cost":{"total":1},"cost_details":"none"}}"#,
	None
)]
fn openrouter_cost_uses_the_raw_decimal(#[case] body: &str, #[case] cost: Option<ProviderCost>) {
	let result = parse_openai(body.as_bytes()).unwrap();
	assert_eq!(result.reported.cost, cost);
	assert!(result.usage_complete);
}

/// Usage shape OpenRouter returns for an explicit `cache_control` request on an
/// Anthropic route: the cache counts are breakdowns of `prompt_tokens`.
#[rstest::rstest]
#[case::cache_write(json!({"prompt_tokens":4120,"completion_tokens":96,"total_tokens":4216,"cost":0.0277,"prompt_tokens_details":{"cached_tokens":0,"cache_write_tokens":4096},"completion_tokens_details":{"reasoning_tokens":0},"cost_details":{"upstream_inference_cost":0.0277}}), 4216)]
#[case::cache_read(json!({"prompt_tokens":4120,"completion_tokens":88,"total_tokens":4208,"cost":0.00268,"prompt_tokens_details":{"cached_tokens":4096,"cache_write_tokens":0},"completion_tokens_details":{"reasoning_tokens":0},"cost_details":{"upstream_inference_cost":0.00268}}), 4208)]
fn explicit_cache_settlement_charges_prompt_and_completion_once(
	#[case] usage: Value,
	#[case] total: i64,
) {
	let response = parse(completion(usage)).unwrap();
	assert_eq!(
		aidash_domain::generation::inference::complete_reported_usage(&response),
		Some(total)
	);
}
#[rstest::rstest]
fn byok_chat_keeps_broker_capability_failures_typed() {
	let body = json!({"error":{"code":"capability_expired","message":"maximum context length"}});
	assert!(matches!(
		rejection(401, Some(&body), &rejecting_model(true)),
		Error::Invalid(message) if message.contains("capability_expired")
	));
	assert!(matches!(
		rejection(401, Some(&body), &rejecting_model(false)),
		Error::ProviderRejected { status: 401, .. }
	));
}
#[rstest::rstest]
fn ordinary_requests_disable_openrouter_compression_without_output_caps(
	#[values(vec![], vec!["google-vertex".to_owned()])] routes: Vec<String>,
) {
	let config: ModelConfig = serde_json::from_value(json!({
		"provider":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1",
		"context_window":8192,"provider_max_output_tokens": 1024,"modalities":["text"],"cost":{}
	}))
	.unwrap();
	let request = ModelRequest {
		provider_tools: vec![],
		instructions: "Answer".into(),
		context: json!({"history":[]}).into(),
		tools: vec![],
		max_output_tokens: None,
		..Default::default()
	};
	let body = request_body(&config, &request, routes, None, None, Default::default());
	assert!(body.get("max_tokens").is_none());
	assert_eq!(
		body["plugins"],
		json!([{"id":"context-compression","enabled":false}])
	);
	assert_eq!(body["transforms"], json!([]));

	assert_eq!(body["model"], json!("vendor/model"));
	assert_eq!(body["provider"]["zdr"], json!(true));
}

mod cache_salt {
	use super::*;
	use aidash_domain::{projection::CacheScope, provider::ModelContext};
	use axum::{Json, Router, routing::post};

	const SECRET_ONE: &str = "fixture-cache-salt-secret-one";
	const SECRET_TWO: &str = "fixture-cache-salt-secret-two";

	struct TestServer(tokio::task::JoinHandle<()>);
	impl Drop for TestServer {
		fn drop(&mut self) {
			self.0.abort();
		}
	}

	/// An OpenRouter stand-in that records every completion body it receives.
	struct Upstream {
		endpoint: String,
		bodies: tokio::sync::mpsc::UnboundedReceiver<Value>,
		_server: TestServer,
	}

	impl Upstream {
		async fn start() -> Self {
			Self::with_disconnect(false).await
		}

		async fn with_disconnect(disconnect: bool) -> Self {
			use axum::response::IntoResponse;
			use std::sync::atomic::{AtomicBool, Ordering};
			let disconnect = Arc::new(AtomicBool::new(disconnect));
			let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
			let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
			let (seen, bodies) = tokio::sync::mpsc::unbounded_channel();
			let app = Router::new().route(
				"/v1/chat/completions",
				post(move |Json(body): Json<Value>| {
					let seen = seen.clone();
                    let disconnect=disconnect.clone();
                    async move {
                        seen.send(body).unwrap();
                        if disconnect.swap(false,Ordering::SeqCst) {
                            // Break the first response before its finish reason
                            // and usage. The real HTTP client must see an error.
                            return axum::body::Body::from_stream(futures_util::stream::iter([
                                Ok(bytes::Bytes::from_static(br#"{"choices":["#)),
                                Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
                            ])).into_response();
                        }
                        Json(json!({"choices":[{"finish_reason":"stop","message":{"content":"done"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).into_response()
					}
				}),
			);
			let server = TestServer(tokio::spawn(async move {
				axum::serve(listener, app).await.unwrap()
			}));
			Self {
				endpoint,
				bodies,
				_server: server,
			}
		}

		fn provider(&self, keys: Option<CacheSaltKeys>) -> Arc<dyn ModelProvider> {
			self.route(keys, "fixture", None)
		}

		/// A provider for `model_id` declaring `cache_mode`, if any.
		fn route(
			&self,
			keys: Option<CacheSaltKeys>,
			model_id: &str,
			cache_mode: Option<&str>,
		) -> Arc<dyn ModelProvider> {
			let mut config = json!({
				"provider": "openrouter",
				"model_id": model_id,
				"endpoint": self.endpoint,
				"context_window": 100_000,
				"provider_max_output_tokens": 1024,
				"modalities": ["text"],
				"cost": {},

			});
			if let Some(mode) = cache_mode {
				config["cache_mode"] = json!(mode);
			}
			let config: ModelConfig = serde_json::from_value(config).unwrap();
			salted_provider(
				test_clients(),
				config,
				Arc::new(permitting(&self.endpoint)),
				Default::default(),
				keys,
			)
			.unwrap()
		}

		/// Every body received so far, in arrival order.
		fn bodies(&mut self) -> Vec<Value> {
			let mut bodies = Vec::new();
			while let Ok(body) = self.bodies.try_recv() {
				bodies.push(body);
			}
			bodies
		}
	}

	fn keys() -> CacheSaltKeys {
		CacheSaltKeys::new(
			&[
				CacheSaltKey {
					version: 1,
					secret: SECRET_ONE.into(),
				},
				CacheSaltKey {
					version: 2,
					secret: SECRET_TWO.into(),
				},
			],
			2,
		)
		.unwrap()
	}

	fn scope(tenant: &str, key_version: u32) -> CacheScope {
		CacheScope {
			tenant: tenant.into(),
			key_version,
		}
	}

	fn standalone() -> ModelRequest {
		ModelRequest {
			provider_tools: vec![],
			instructions: "Shared instructions".into(),
			context: json!({"task":{"title":"Summarize"}}).into(),
			tools: vec![],
			max_output_tokens: Some(64),
			response_format: None,
			media_anchors: Default::default(),
			content_parts: vec![],
			cache_scope: None,
			cache_breakpoints: false,
			cache_ttl: None,
			tool_choice_none: false,
			in_history_exposure: false,
			routing_run: None,
			input_format: Default::default(),
		}
	}

	/// A Native request with one complete Model Turn.
	fn native(scope: CacheScope) -> ModelRequest {
		let mut context = aidash_domain::context::Context::default();
		context.push(aidash_domain::context::ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 1,
			text: String::new(),
			calls: vec!["call-1".into()],
			reasoning: None,
		});
		context.push(aidash_domain::context::ContextEvent::tool(
			aidash_domain::provider::ToolCall {
				id: "call-1".into(),
				name: "workspace_read".into(),
				arguments: json!({"kind":"task"}),
			},
			json!({"title":"Task"}),
		));
		ModelRequest {
			context: ModelContext::Native(aidash_domain::projection::native::native_context(
				&context,
				&json!({"identity":"fixture","thread":{}}),
			)),
			cache_scope: Some(scope),
			..standalone()
		}
	}

	fn system(body: &Value) -> &str {
		body["messages"][0]["content"].as_str().unwrap()
	}

	fn first_line(body: &Value) -> &str {
		system(body).split_inclusive('\n').next().unwrap()
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn standalone_requests_are_sent_without_a_salt() {
		let mut upstream = Upstream::start().await;
		let request = standalone();
		for keys in [Some(keys()), None] {
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					upstream
						.provider(keys)
						.infer(
							outside,
							request.clone(),
							&aidash_application::ports::NoProgress,
						)
						.await
				},
			))
			.await
			.unwrap();
		}
		let bodies = upstream.bodies();
		assert_eq!(bodies.len(), 2);
		for body in &bodies {
			assert_eq!(body["messages"], request.input_body()["messages"]);
			assert_eq!(system(body), "Shared instructions");
		}
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn native_requests_start_system_with_the_tenant_salt() {
		let mut upstream = Upstream::start().await;
		let request = native(scope("tenant-a", 1));
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				upstream
					.provider(Some(keys()))
					.infer(
						outside,
						request.clone(),
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
		let bodies = upstream.bodies();
		let body = &bodies[0];
		// The ADR 0016 derivation: HMAC-SHA256(key secret, Tenant id), 128 bits.
		use hmac::Mac as _;
		let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET_ONE.as_bytes()).unwrap();
		mac.update(b"tenant-a");
		let digest = mac.finalize().into_bytes();
		let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
		assert_eq!(
			system(body),
			format!("aidash-cache-scope:v1:{hex}\nShared instructions")
		);
		let line = first_line(body);
		let digest = line
			.strip_prefix("aidash-cache-scope:v1:")
			.and_then(|rest| rest.strip_suffix('\n'))
			.unwrap();
		assert_eq!(digest.len(), 32);
		assert!(
			digest
				.bytes()
				.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
		);
		// Only `system` changes; the user parts and tools are the request's own.
		assert_eq!(body["messages"][1], request.input_body()["messages"][1]);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn salts_separate_tenants_and_key_versions_but_repeat_for_the_same_scope() {
		let mut upstream = Upstream::start().await;
		let provider = upstream.provider(Some(keys()));
		for scope in [
			scope("tenant-a", 2),
			scope("tenant-b", 2),
			scope("tenant-a", 2),
			scope("tenant-a", 1),
		] {
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(
							outside,
							native(scope),
							&aidash_application::ports::NoProgress,
						)
						.await
				},
			))
			.await
			.unwrap();
		}
		let bodies = upstream.bodies();
		let lines: Vec<&str> = bodies.iter().map(first_line).collect();
		assert_ne!(
			lines[0], lines[1],
			"identical instructions, different Tenants"
		);
		assert_eq!(lines[0], lines[2], "same Tenant and key");
		assert_ne!(lines[0], lines[3], "rotated key version");
		assert!(lines[0].starts_with("aidash-cache-scope:v2:"));
		assert!(lines[3].starts_with("aidash-cache-scope:v1:"));
	}

	#[rstest::rstest]
	#[case::unknown_version(Some(keys()), 3)]
	#[case::node_without_keys(None, 1)]
	#[tokio::test]
	async fn a_missing_key_version_fails_before_any_request(
		#[case] keys: Option<CacheSaltKeys>,
		#[case] version: u32,
	) {
		let mut upstream = Upstream::start().await;
		let error =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					upstream
						.provider(keys)
						.infer(
							outside,
							native(scope("tenant-a", version)),
							&aidash_application::ports::NoProgress,
						)
						.await
				},
			))
			.await
			.unwrap_err();
		assert!(matches!(error, Error::Invalid(_)), "{error:?}");
		assert!(upstream.bodies().is_empty());
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn explicit_routes_receive_breakpoints_after_the_tenant_salt() {
		// Arrange
		let mut upstream = Upstream::start().await;
		let provider = upstream.route(Some(keys()), "anthropic/claude-fixture", Some("explicit"));
		let marked = ModelRequest {
			cache_breakpoints: true,
			tool_choice_none: false,
			in_history_exposure: false,
			..native(scope("tenant-a", 1))
		};
		let expected_line = keys().line(&scope("tenant-a", 1)).unwrap();
		// Act
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(
						outside,
						marked.clone(),
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(
						outside,
						native(scope("tenant-a", 1)),
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
		// Assert
		let bodies = upstream.bodies();
		let ephemeral = json!({"type":"ephemeral"});
		assert_eq!(
			bodies[0]["messages"][0]["content"],
			json!([{"type":"text","text":format!("{expected_line}Shared instructions"),"cache_control":ephemeral}])
		);
		let parts = bodies[0]["messages"][1]["content"].as_array().unwrap();
		assert!(parts[0].get("cache_control").is_none());
		assert_eq!(
			bodies[0]["messages"][3]["content"][0]["cache_control"], ephemeral,
			"the last tool result marks the Stable Prefix"
		);
		assert_eq!(bodies[0]["messages"][1], marked.input_body()["messages"][1]);
		assert_eq!(bodies[0]["provider"]["zdr"], true);
		assert!(!bodies[1].to_string().contains("cache_control"));
		assert_eq!(
			first_line(&bodies[1]),
			expected_line,
			"the same Tenant salt with or without breakpoints"
		);
	}

	/// Delegates to `KeylessAccess` and records the signed-scope request of every call.
	struct Recording(std::sync::Mutex<Vec<(aidash_application::provider_access::Operation, bool)>>);
	#[async_trait::async_trait]
	impl ProviderAccess for Recording {
		async fn resolve(
			&self,
			outside: &mut aidash_application::OutsideTx,
			context: &Context,
			endpoint: &str,
			source: &Source,
		) -> Result<aidash_application::provider_access::Access> {
			let inference = context.inference.as_ref().unwrap();
			self.0
				.lock()
				.unwrap()
				.push((inference.operations[0], inference.cache_breakpoints));
			permitting(endpoint)
				.resolve(outside, context, endpoint, source)
				.await
		}
		async fn check(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &Context,
			_: &str,
			_: &Source,
		) -> Result<()> {
			unreachable!("inference never preflights a credential")
		}
	}

	#[rstest::rstest]
	#[case::opted_in(true)]
	#[case::opted_out(false)]
	#[tokio::test]
	async fn chat_asks_the_issuer_for_cache_breakpoints_only_when_the_request_carries_them(
		#[case] breakpoints: bool,
	) {
		// Arrange
		let mut upstream = Upstream::start().await;
		let access = Arc::new(Recording(Default::default()));
		let config = json!({
			"provider": "openrouter",
			"model_id": "anthropic/claude-fixture",
			"endpoint": upstream.endpoint,
			"context_window": 100_000,
			"provider_max_output_tokens": 1024,
			"modalities": ["text"],
			"cost": {},
			"cache_mode": "explicit",

		});
		let provider = salted_provider(
			test_clients(),
			serde_json::from_value(config).unwrap(),
			access.clone(),
			Default::default(),
			Some(keys()),
		)
		.unwrap();
		// Act
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(
						outside,
						ModelRequest {
							cache_breakpoints: breakpoints,
							..native(scope("tenant-a", 1))
						},
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
		// Assert
		assert_eq!(
			*access.0.lock().unwrap(),
			vec![(
				aidash_application::provider_access::Operation::Chat,
				breakpoints
			)]
		);
		assert_eq!(
			upstream.bodies()[0].to_string().contains("cache_control"),
			breakpoints
		);
	}

	/// Closing Extraction resends a captured prefix with the markers it was
	/// first sent with, although its own request asks for none. The issuer
	/// must sign them, or the Cloud Broker refuses the replay (#2149).
	#[rstest::rstest]
	#[case::marked(true)]
	#[case::unmarked(false)]
	#[tokio::test]
	async fn a_replayed_chat_prefix_asks_the_issuer_for_the_breakpoints_it_carries(
		#[case] marked: bool,
	) {
		use aidash_domain::{
			memory::closing::{ReplayRequest, WireRequest},
			model::WireApi,
			provider::progress::InferenceProgress,
		};

		struct Retained(Value);
		impl InferenceProgressSink for Retained {
			fn offer(&self, _: InferenceProgress) {}
			fn replay_request(
				&self,
				wire: WireApi,
				provider: &str,
				model: &str,
			) -> aidash_application::Result<Option<ReplayRequest>> {
				let retained = WireRequest {
					provider: provider.into(),
					wire,
					body: self.0.to_string(),
					session: Some("run-session".into()),
				};
				Ok(retained
					.append_user(wire, provider, model, "extract facts")?
					.map(|body| ReplayRequest {
						body,
						session: retained.session,
					}))
			}
		}

		// Arrange
		let mut upstream = Upstream::start().await;
		let access = Arc::new(Recording(Default::default()));
		let config = json!({
			"provider": "openrouter",
			"model_id": "anthropic/claude-fixture",
			"endpoint": upstream.endpoint,
			"context_window": 100_000,
			"provider_max_output_tokens": 1024,
			"modalities": ["text"],
			"cost": {},
			"cache_mode": "explicit",
		});
		let provider = salted_provider(
			test_clients(),
			serde_json::from_value(config).unwrap(),
			access.clone(),
			Default::default(),
			Some(keys()),
		)
		.unwrap();
		let step = |cache_breakpoints| ModelRequest {
			cache_breakpoints,
			max_output_tokens: None,
			..native(scope("tenant-a", 1))
		};
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(
						outside,
						step(marked),
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
		let captured = upstream.bodies()[0].clone();
		// Act
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(outside, step(false), &Retained(captured.clone()))
					.await
			},
		))
		.await
		.unwrap();
		// Assert
		let replayed = upstream.bodies().pop().unwrap();
		assert!(replayed.to_string().contains("extract facts"));
		assert_eq!(replayed["messages"][0], captured["messages"][0]);
		assert_eq!(
			access
				.0
				.lock()
				.unwrap()
				.iter()
				.map(|(_, breakpoints)| *breakpoints)
				.collect::<Vec<_>>(),
			[marked, marked]
		);
	}

	/// The Run and Closing Extraction may use two definitions of one slug. Only
	/// a prefix that caches as the extraction model declares is replayed; any
	/// other is rebuilt, so the Run's markers never cause a write the
	/// extraction model turned off (#2149, ADR 0019, ADR 0115).
	#[rstest::rstest]
	#[case::same_mode("anthropic/claude-fixture", Some("explicit"), Some("explicit"), true)]
	#[case::turned_off("anthropic/claude-fixture", Some("explicit"), Some("none"), false)]
	#[case::undeclared("anthropic/claude-fixture", Some("explicit"), None, false)]
	#[case::automatic("anthropic/claude-fixture", Some("explicit"), Some("automatic"), false)]
	#[case::unmarked_run("anthropic/claude-fixture", None, Some("none"), true)]
	#[case::explicit_only("openai/gpt-6.1-terra", Some("explicit"), Some("explicit"), true)]
	#[case::explicit_only_off("openai/gpt-6.1-terra", Some("explicit"), Some("none"), false)]
	#[case::implicit_run("openai/gpt-6.1-terra", None, Some("none"), false)]
	#[case::implicit_extraction("openai/gpt-6.1-terra", Some("none"), None, false)]
	fn a_closing_replay_caches_only_as_the_extraction_model_declares(
		#[case] model_id: &str,
		#[case] run_mode: Option<&str>,
		#[case] extraction_mode: Option<&str>,
		#[case] replayed: bool,
		#[values(
			aidash_domain::model::WireApi::Chat,
			aidash_domain::model::WireApi::Responses
		)]
		wire: aidash_domain::model::WireApi,
	) {
		use aidash_domain::{
			memory::closing::{ReplayRequest, WireRequest},
			model::WireApi,
			provider::progress::InferenceProgress,
		};

		struct Closing {
			retained: WireRequest,
			rebuilt: Value,
		}
		impl InferenceProgressSink for Closing {
			fn offer(&self, _: InferenceProgress) {}
			fn replay_request(
				&self,
				wire: WireApi,
				provider: &str,
				model: &str,
			) -> aidash_application::Result<Option<ReplayRequest>> {
				Ok(self
					.retained
					.append_user(wire, provider, model, "extract facts")?
					.map(|body| ReplayRequest {
						body,
						session: self.retained.session.clone(),
					}))
			}
			fn rebuilt_request(
				&self,
				_: WireApi,
				_: &str,
				_: &str,
			) -> aidash_application::Result<Option<ReplayRequest>> {
				Ok(Some(ReplayRequest {
					body: self.rebuilt.clone(),
					session: None,
				}))
			}
		}

		// Arrange
		let config = |cache_mode: Option<&str>| -> ModelConfig {
			serde_json::from_value(json!({
				"provider": "openrouter",
				"model_id": model_id,
				"endpoint": "https://openrouter.ai/api/v1",
				"context_window": 100_000,
				"provider_max_output_tokens": 1024,
				"modalities": ["text"],
				"cost": {},
				"cache_mode": cache_mode,
				"wire_api": wire,
			}))
			.unwrap()
		};
		let body = |config: &ModelConfig, cache_breakpoints| {
			let request = ModelRequest {
				cache_breakpoints,
				max_output_tokens: None,
				..native(scope("tenant-a", 1))
			};
			match wire {
				WireApi::Chat => {
					request_body(config, &request, vec![], None, None, Default::default())
				}
				WireApi::Responses => responses::openrouter_request_body(
					config,
					&request,
					None,
					None,
					vec![],
					Default::default(),
				)
				.unwrap(),
			}
		};
		let marked = |body: &Value| match wire {
			WireApi::Chat => aidash_domain::provider::has_breakpoints(body),
			WireApi::Responses => aidash_domain::provider::responses::has_breakpoints(body),
		};
		let run = config(run_mode);
		let sent = body(&run, run.accepts_cache_breakpoints());
		assert_eq!(marked(&sent), run_mode == Some("explicit"), "{sent}");
		let extraction = config(extraction_mode);
		let plain = body(&extraction, false);

		// Act
		let (actual, session) = closing_replay(
			&extraction,
			wire,
			plain.clone(),
			None,
			&Closing {
				retained: WireRequest {
					provider: "openrouter".into(),
					wire,
					body: sent.to_string(),
					session: Some("run-session".into()),
				},
				rebuilt: plain.clone(),
			},
		)
		.unwrap();

		// Assert
		assert_eq!(session.is_some(), replayed, "{actual}");
		assert_eq!(actual.to_string().contains("extract facts"), replayed);
		assert_eq!(marked(&actual), replayed && marked(&sent), "{actual}");
		assert_eq!(
			actual.get("prompt_cache_options"),
			plain.get("prompt_cache_options")
		);
	}

	#[rstest::rstest]
	#[case::anthropic("anthropic/claude-fixture", true)]
	#[case::openai_gpt6("openai/gpt-6.1-terra", false)]
	fn a_closing_replay_admits_1h_ttl_only_when_route_supports_extended_ttl(
		#[case] model_id: &str,
		#[case] expected_replay: bool,
		#[values(
			aidash_domain::model::WireApi::Chat,
			aidash_domain::model::WireApi::Responses
		)]
		wire: aidash_domain::model::WireApi,
	) {
		let config: ModelConfig = serde_json::from_value(json!({
			"provider": "openrouter",
			"model_id": model_id,
			"endpoint": "https://openrouter.ai/api/v1",
			"context_window": 100_000,
			"provider_max_output_tokens": 1024,
			"modalities": ["text"],
			"cost": {},
			"cache_mode": "explicit",
			"wire_api": wire,
		}))
		.unwrap();
		let stored = match wire {
			aidash_domain::model::WireApi::Chat => json!({
				"messages": [{"role":"system","content":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]
			}),
			aidash_domain::model::WireApi::Responses => json!({
				"input": [{"role":"developer","content":[{"type":"input_text","text":"sys","prompt_cache_breakpoint":{"mode":"explicit","ttl":"1h"}}]}]
			}),
		};
		assert_eq!(caches_as_declared(&config, wire, &stored), expected_replay);
	}

	#[rstest::rstest]
	#[case::undeclared("anthropic/claude-fixture", None)]
	#[case::automatic("anthropic/claude-fixture", Some("automatic"))]
	#[case::outside_the_allowlist("openai/gpt-fixture", Some("explicit"))]
	#[tokio::test]
	async fn other_routes_never_receive_breakpoints(
		#[case] model_id: &str,
		#[case] cache_mode: Option<&str>,
	) {
		// Arrange
		let mut upstream = Upstream::start().await;
		let marked = ModelRequest {
			cache_breakpoints: true,
			tool_choice_none: false,
			in_history_exposure: false,
			..native(scope("tenant-a", 1))
		};
		// Act
		let error =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					upstream
						.route(Some(keys()), model_id, cache_mode)
						.infer(outside, marked, &aidash_application::ports::NoProgress)
						.await
				},
			))
			.await
			.unwrap_err();
		// Assert
		assert!(
			matches!(&error, Error::Invalid(message) if message.contains("does not accept cache breakpoints")),
			"{error:?}"
		);
		assert!(upstream.bodies().is_empty());
	}

	#[rstest::rstest]
	fn debug_output_never_reveals_the_secret_or_the_salt() {
		let keys = keys();
		let line = keys.line(&scope("tenant-a", 2)).unwrap();
		let digest = line.trim_end().rsplit(':').next().unwrap().to_owned();
		let request = native(scope("tenant-a", 2));
		let rendered = [
			format!("{keys:?}"),
			format!(
				"{:?}",
				CacheSaltKey {
					version: 2,
					secret: SECRET_TWO.into()
				}
			),
			format!("{request:?}"),
			format!("{:?}", keys.line(&scope("tenant-a", 9)).unwrap_err()),
		];
		for text in rendered {
			for hidden in [SECRET_ONE, SECRET_TWO, digest.as_str()] {
				assert!(!text.contains(hidden), "{text}");
			}
		}
	}

	#[rstest::rstest]
	#[case::empty_secret(&[(1, "  ")], 1)]
	#[case::current_not_configured(&[(1, SECRET_ONE)], 2)]
	#[case::duplicate_version(&[(1, SECRET_ONE), (1, SECRET_TWO)], 1)]
	fn invalid_key_settings_are_rejected(#[case] keys: &[(u32, &str)], #[case] current: u32) {
		let keys: Vec<CacheSaltKey> = keys
			.iter()
			.map(|(version, secret)| CacheSaltKey {
				version: *version,
				secret: (*secret).into(),
			})
			.collect();
		let error = CacheSaltKeys::new(&keys, current).unwrap_err();
		assert!(!format!("{error:?}").contains(SECRET_ONE));
	}

	/// Explicit mode reads only the breakpoints in the request itself, so a GPT
	/// route marks the previous step's position as well (ADR 0115).
	#[tokio::test]
	async fn gpt_routes_use_explicit_mode_and_mark_the_previous_step() {
		// Arrange
		let mut upstream = Upstream::start().await;
		let provider = upstream.route(Some(keys()), "openai/gpt-6.1-terra", Some("explicit"));
		let marked = ModelRequest {
			cache_breakpoints: true,
			tool_choice_none: false,
			in_history_exposure: false,
			..native(scope("tenant-a", 1))
		};
		// Act
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(outside, marked, &aidash_application::ports::NoProgress)
					.await
			},
		))
		.await
		.unwrap();
		// Assert: system, the attachment the previous step ended on, the last result.
		let bodies = upstream.bodies();
		let body = &bodies[0];
		let ephemeral = json!({"type":"ephemeral"});
		assert_eq!(body["prompt_cache_options"], json!({"mode":"explicit"}));
		let messages = body["messages"].as_array().unwrap();
		let roles: Vec<&str> = messages
			.iter()
			.map(|m| m["role"].as_str().unwrap())
			.collect();
		// Since #942 no step state trails the history when nothing changed:
		// an empty thread is evidence and appends nothing.
		assert_eq!(roles, ["system", "user", "assistant", "tool"]);
		assert_eq!(messages[0]["content"][0]["cache_control"], ephemeral);
		let attachment = messages[1]["content"].as_array().unwrap();
		assert_eq!(attachment.last().unwrap()["cache_control"], ephemeral);
		assert_eq!(messages[3]["content"][0]["cache_control"], ephemeral);
		assert_eq!(body.to_string().matches("cache_control").count(), 3);
	}

	#[rstest::rstest]
	#[case::unmarked_step_on_an_explicit_route("openai/gpt-6.1-terra", Some("explicit"), true)]
	#[case::caching_declared_off("openai/gpt-5.6-sol", Some("none"), true)]
	#[case::stored_model_without_a_mode("openai/gpt-6.1-terra", None, false)]
	#[case::older_gpt("openai/gpt-5.5", Some("none"), false)]
	#[case::claude("anthropic/claude-fixture", Some("explicit"), false)]
	#[case::gemini("google/gemini-3.8-flash", Some("automatic"), false)]
	#[tokio::test]
	async fn explicit_mode_is_sent_only_where_it_turns_implicit_writes_off(
		#[case] model: &str,
		#[case] cache_mode: Option<&str>,
		#[case] explicit_mode: bool,
	) {
		// Arrange
		let mut upstream = Upstream::start().await;
		let provider = upstream.route(Some(keys()), model, cache_mode);
		// Act: no request here asks for breakpoints.
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(
						outside,
						native(scope("tenant-a", 1)),
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
		// Assert
		let bodies = upstream.bodies();
		assert_eq!(
			bodies[0].get("prompt_cache_options"),
			explicit_mode.then(|| json!({"mode":"explicit"})).as_ref()
		);
		assert!(!bodies[0].to_string().contains("cache_control"));
	}

	#[rstest::rstest]
	#[case::wait(false)]
	#[case::interrupted_response(true)]
	#[tokio::test]
	async fn cache_retry_after_worker_takeover_uses_pinned_keys_without_warming(
		#[case] disconnect: bool,
	) {
		use aidash_application::ports::cache::CacheProbe;
		use aidash_domain::provider::cache::{Baseline, Cause, Previous};
		let mut upstream = Upstream::with_disconnect(disconnect).await;
		let tenant = scope("tenant-a", 1);
		let request = ModelRequest {
			routing_run: Some(uuid::Uuid::from_u128(17)),
			..native(tenant.clone())
		};
		let first = CacheProbe::new(tenant.clone(), Previous::First);
		let prior_keys = CacheSaltKeys::new(
			&[CacheSaltKey {
				version: 1,
				secret: SECRET_ONE.into(),
			}],
			1,
		)
		.unwrap();
		let initial =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					upstream
						.route(Some(prior_keys), "vendor/model", None)
						.infer(outside, request.clone(), &first)
						.await
				},
			))
			.await;
		assert_eq!(initial.is_err(), disconnect);
		let earlier = first.take().unwrap();
		let attempt = uuid::Uuid::new_v4();
		let resumed = CacheProbe::new(
			tenant,
			Previous::Known(Box::new(Baseline {
				attempt,
				elapsed_ms: 8 * 60 * 60 * 1000,
				snapshot: earlier.snapshot.clone(),
				input: None,
				output: None,
			})),
		);
		// Recreate the provider as a different worker would, with the same
		// retained key and a newer current key.
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				upstream
					.route(Some(keys()), "vendor/model", None)
					.infer(outside, request, &resumed)
					.await
			},
		))
		.await
		.unwrap();
		let next = resumed.take().unwrap();
		assert!(next.evidence.identical_input);
		assert_eq!(next.snapshot, earlier.snapshot);
		assert_eq!(next.evidence.previous, Some(attempt));
		assert_eq!(next.evidence.cause, Cause::NewInput);
		assert_eq!(next.evidence.elapsed_ms, Some(28_800_000));
		let bodies = upstream.bodies();
		assert_eq!(bodies.len(), 2);
		assert_eq!(bodies[0], bodies[1]);
	}

	#[tokio::test]
	async fn a_run_keeps_one_opaque_session_id_that_names_neither_tenant_nor_run() {
		// Arrange
		let mut upstream = Upstream::start().await;
		let provider = upstream.route(Some(keys()), "vendor/model", None);
		let run = uuid::Uuid::from_u128(7);
		let request = |tenant: &str, run: uuid::Uuid| ModelRequest {
			routing_run: Some(run),
			..native(scope(tenant, 1))
		};
		// Act
		for request in [
			request("tenant-a", run),
			request("tenant-a", run),
			request("tenant-a", uuid::Uuid::from_u128(8)),
			request("tenant-b", run),
		] {
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, request, &aidash_application::ports::NoProgress)
						.await
				},
			))
			.await
			.unwrap();
		}
		// Assert
		let bodies = upstream.bodies();
		let ids: Vec<&str> = bodies
			.iter()
			.map(|body| body["session_id"].as_str().unwrap())
			.collect();
		assert_eq!(ids[0], ids[1], "the same Run stays on one key");
		assert_ne!(ids[0], ids[2], "another Run has its own key");
		assert_ne!(ids[0], ids[3], "another Tenant has its own key");
		let hex = ids[0]
			.strip_prefix(aidash_domain::projection::SESSION_ID_PREFIX)
			.unwrap();
		assert_eq!(hex.len(), 32);
		assert!(
			hex.bytes()
				.all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
		);
		assert!(!ids[0].contains("tenant-a") && !ids[0].contains(&run.simple().to_string()));
	}

	#[rstest::rstest]
	#[case::legacy_has_no_scope(standalone(), Some(uuid::Uuid::from_u128(7)))]
	#[case::outside_a_run(native(scope("tenant-a", 1)), None)]
	#[tokio::test]
	async fn requests_without_a_scope_or_a_run_send_no_session_id(
		#[case] request: ModelRequest,
		#[case] run: Option<uuid::Uuid>,
	) {
		// Arrange
		let mut upstream = Upstream::start().await;
		let provider = upstream.route(Some(keys()), "vendor/model", None);
		// Act
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(
						outside,
						ModelRequest {
							routing_run: run,
							..request
						},
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
		// Assert
		assert!(upstream.bodies()[0].get("session_id").is_none());
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn native_requests_keep_the_salt_breakpoints_and_zdr() {
		// Arrange
		let mut upstream = Upstream::start().await;
		let provider = upstream.route(Some(keys()), "anthropic/claude-fixture", Some("explicit"));
		let marked = ModelRequest {
			cache_breakpoints: true,
			tool_choice_none: false,
			in_history_exposure: false,
			..native(scope("tenant-a", 1))
		};
		let expected_line = keys().line(&scope("tenant-a", 1)).unwrap();
		// Act
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(
						outside,
						marked.clone(),
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap();
		// Assert
		let bodies = upstream.bodies();
		let body = &bodies[0];
		let ephemeral = json!({"type":"ephemeral"});
		assert_eq!(
			body["messages"][0]["content"],
			json!([{"type":"text","text":format!("{expected_line}Shared instructions"),"cache_control":ephemeral}])
		);
		let messages = body["messages"].as_array().unwrap();
		let roles: Vec<&str> = messages
			.iter()
			.map(|m| m["role"].as_str().unwrap())
			.collect();
		// Since #942 no step state trails the history when nothing changed.
		assert_eq!(roles, ["system", "user", "assistant", "tool"]);
		assert_eq!(messages[2]["tool_calls"][0]["id"], "call-1");
		assert_eq!(messages[3]["tool_call_id"], "call-1");
		assert_eq!(messages[3]["content"][0]["cache_control"], ephemeral);
		assert_eq!(body.to_string().matches("cache_control").count(), 2);
		assert_eq!(
			messages[1..],
			marked.input_body()["messages"].as_array().unwrap()[1..]
		);
		assert_eq!(body["provider"]["zdr"], true);
	}
}

#[test]
fn provider_tools_activity_survives_acceptance_and_model_authored_history() {
	let response = parse_openai(br#"{"choices":[{"finish_reason":"stop","message":{"content":"Reported source","annotations":[{"type":"url_citation","url_citation":{"url":"https://example.com","title":"Reported","reasoning_details":"private-annotation-reasoning"}}]}}],"usage":{"prompt_tokens":20,"completion_tokens":10,"server_tool_use":{"web_search_requests":2},"cost":0.012}}"#).unwrap();
	assert!(
		!serde_json::to_string(&response.provider_activity)
			.unwrap()
			.contains("private-annotation-reasoning")
	);
	assert_eq!(response.reported.server_tool_use["web_search_requests"], 2);
	assert_eq!(response.reported.cost.unwrap().nanocredits, 12_000_000);
	let accepted: ModelResponse =
		serde_json::from_value(serde_json::to_value(&response).unwrap()).unwrap();
	assert_eq!(accepted.provider_activity.len(), 1);
	let mut context = aidash_domain::context::Context::default();
	context.push(aidash_domain::context::ContextEvent::Assistant {
		epoch: 1,
		text: accepted.text,
		calls: vec![],
		provider_activity: accepted.provider_activity,
		reasoning: None,
	});
	context.push(aidash_domain::context::ContextEvent::Assistant {
		epoch: 2,
		text: String::new(),
		calls: vec!["not-executed".into()],
		provider_activity: vec![
			json!({"type":"datetime_call","result":{"datetime":"2026-10-27T00:00:00Z"}}),
		],
		reasoning: None,
	});
	let restored = serde_json::from_value(serde_json::to_value(&context).unwrap()).unwrap();
	let native = aidash_domain::projection::native::native_context(&restored, &json!({}));
	let request = ModelRequest {
		context: aidash_domain::provider::ModelContext::Native(native),
		..Default::default()
	};
	let messages = request.input_body()["messages"].as_array().unwrap().clone();
	assert_eq!(
		messages
			.iter()
			.filter(|message| message["role"] == "assistant")
			.count(),
		2
	);
	let assistant = messages
		.iter()
		.find(|message| message["role"] == "assistant")
		.unwrap();
	assert!(
		assistant["content"]
			.as_str()
			.unwrap()
			.contains("https://example.com")
	);
	assert!(
		assistant["content"]
			.as_str()
			.unwrap()
			.contains("not Research evidence")
	);
}

#[tokio::test]
async fn provider_tools_transport_sends_only_pinned_entries_and_signs_the_same_configuration() {
	use aidash_application::provider_access::Access;
	use axum::{Json, Router, routing::post};
	struct ToolAccess {
		endpoint: String,
		contexts: std::sync::Mutex<Vec<Inference>>,
	}
	#[async_trait::async_trait]
	impl ProviderAccess for ToolAccess {
		async fn provider_container(
			&self,
			_: &mut aidash_application::OutsideTx,
			context: &Context,
			_: &Value,
		) -> Result<String> {
			Ok(format!("aidash_{}", context.run.unwrap().simple()))
		}
		async fn resolve(
			&self,
			_: &mut aidash_application::OutsideTx,
			context: &Context,
			_: &str,
			source: &Source,
		) -> Result<Access> {
			assert!(matches!(source,Source::Tenant { provider } if provider == "openrouter"));
			self.contexts
				.lock()
				.unwrap()
				.push(context.inference.clone().unwrap());
			Ok(Access {
				endpoint: self.endpoint.clone(),
				bearer: "test".to_owned().into(),
				keyless: None,
			})
		}
		async fn check(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &Context,
			_: &str,
			_: &Source,
		) -> Result<()> {
			Ok(())
		}
	}
	struct Server(tokio::task::JoinHandle<()>);
	impl Drop for Server {
		fn drop(&mut self) {
			self.0.abort();
		}
	}
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
	let (seen, mut bodies) = tokio::sync::mpsc::unbounded_channel();
	let handler = move |uri: axum::http::Uri, Json(body): Json<Value>| {
		let seen = seen.clone();
		async move {
			seen.send(body).unwrap();
			Json(if uri.path().ends_with("responses") {
				json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}],"usage":{"input_tokens":1,"output_tokens":1}})
			} else {
				json!({"choices":[{"finish_reason":"stop","message":{"content":"done"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})
			})
		}
	};
	let app = Router::new()
		.route("/v1/chat/completions", post(handler.clone()))
		.route("/v1/responses", post(handler));
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap();
	}));
	let access = Arc::new(ToolAccess {
		endpoint,
		contexts: Default::default(),
	});
	for (kind, wire_api) in [
		("openrouter:web_search", None),
		(
			"openrouter:web_search",
			Some(aidash_domain::model::WireApi::Responses),
		),
		(
			"openrouter:advisor",
			Some(aidash_domain::model::WireApi::Responses),
		),
		(
			"openrouter:subagent",
			Some(aidash_domain::model::WireApi::Responses),
		),
		(
			"openrouter:experimental__search_models",
			Some(aidash_domain::model::WireApi::Responses),
		),
		(
			"openrouter:tool_search",
			Some(aidash_domain::model::WireApi::Responses),
		),
		(
			"openrouter:shell",
			Some(aidash_domain::model::WireApi::Responses),
		),
	] {
		let declaration = aidash_domain::tool::provider_tools::declaration(kind).unwrap();
		let mut pinned = aidash_domain::tool::provider_tools::PinnedTool {
			tool_type: kind.into(),
			binding: declaration.defaults(),
		};
		if matches!(kind, "openrouter:advisor" | "openrouter:subagent") {
			pinned.binding.parameters["model"] = json!("vendor/fixed-child");
		}
		let mut config: ModelConfig = serde_json::from_value(json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"openai/gpt-4.1","endpoint":"https://openrouter.ai/api/v1","context_window":100000,"provider_max_output_tokens":1000,"modalities":["text"],"cost":{},"streaming":false})).unwrap();
		config.wire_api = wire_api;
		let provider = provider(
			test_clients(),
			config,
			access.clone(),
			Context {
				tenant: "tenant".into(),
				run: Some(uuid::Uuid::new_v4()),
				// Provider tools run only at No Restriction (#962).
				data_protection: aidash_domain::data_protection::DataProtection {
					level: aidash_domain::data_protection::Level::NoRestriction,
					..Default::default()
				},
				..Default::default()
			},
		)
		.unwrap();
		let request = ModelRequest {
			instructions: "Test".into(),
			context: json!({}).into(),
			provider_tools: vec![pinned.clone()],
			max_output_tokens: Some(100),
			..Default::default()
		};
		assert_eq!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider
					.infer(
						outside,
						request.clone(),
						&aidash_application::ports::NoProgress
					)
					.await
			))
			.await
			.unwrap()
			.text,
			"done"
		);
		let body = bodies.recv().await.unwrap();
		if kind == "openrouter:shell" {
			let id = body["tools"][0]["parameters"]["environment"]["container_id"]
				.as_str()
				.unwrap();
			assert!(id.starts_with("aidash_"));
			pinned.binding.parameters["environment"]["container_id"] = json!(id);
		}
		assert_eq!(body["tools"], json!([pinned.entry()]));
		assert_eq!(body["max_tool_calls"], 3);
		let signed = access
			.contexts
			.lock()
			.unwrap()
			.last()
			.unwrap()
			.provider_tools
			.clone();
		assert_eq!(signed, vec![pinned.clone()]);
		let mut invalid = request;
		invalid.provider_tools[0].binding.max_tool_calls = 9;
		assert!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider
					.infer(outside, invalid, &aidash_application::ports::NoProgress)
					.await
			))
			.await
			.is_err()
		);
	}
	assert_eq!(access.contexts.lock().unwrap().len(), 7);
	assert!(bodies.try_recv().is_err());
}

/// A non-streamed completion keeps its `reasoning_details` exactly, Gemini
/// signature and encrypted entries included, and the next Native request sends
/// them back unchanged on the assistant message (#942).
#[test]
fn chat_reasoning_details_are_captured_and_sent_back_unchanged() {
	use aidash_domain::{
		context::{Context, ContextEvent},
		provider::{ModelContext, reasoning::Reasoning},
	};
	let details = json!([
		{"type":"reasoning.text","text":"Need the weather.","signature":null,"format":"google-gemini-v1","index":0},
		{"type":"reasoning.encrypted","data":"gemini-thought-signature","id":"call_1","format":"google-gemini-v1","index":1},
		{"type":"reasoning.encrypted","data":"enc-blob","id":"rs_1","format":"openai-responses-v1","index":2}
	]);
	let body = json!({"choices":[{"finish_reason":"tool_calls","message":{
		"content":null,"reasoning":"Need the weather.","reasoning_details":details,
		"tool_calls":[{"id":"call_1","type":"function","function":{"name":"weather","arguments":"{}"}}]
	}}],"usage":{"prompt_tokens":3,"completion_tokens":5}});
	let response = parse_openai(body.to_string().as_bytes()).unwrap();
	let Some(Reasoning::ChatDetails { details: kept }) = &response.reasoning else {
		panic!("reasoning_details were not captured");
	};
	assert_eq!(json!(kept), details);

	let mut context = Context::default();
	context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: 1,
		text: response.text.clone(),
		calls: vec!["call_1".into()],
		reasoning: response.reasoning.clone(),
	});
	context.push(ContextEvent::tool(
		response.tool_calls[0].clone(),
		json!({"sunny": true}),
	));
	let request = ModelRequest {
		context: ModelContext::Native(aidash_domain::projection::native::native_context(
			&context,
			&Value::Null,
		)),
		..Default::default()
	};
	let config: ModelConfig = serde_json::from_value(json!({"provider":"openrouter","model_id":"fixture","endpoint":"https://openrouter.ai/api/v1","context_window":62000,"provider_max_output_tokens": 1024,"modalities":["text"],"cost":{}})).unwrap();
	let sent = request_body(&config, &request, vec![], None, None, Default::default());
	let assistant = sent["messages"]
		.as_array()
		.unwrap()
		.iter()
		.find(|message| message["role"] == "assistant")
		.unwrap();
	assert_eq!(assistant["reasoning_details"], details);
	assert!(assistant.get("reasoning").is_none());
	assert!(!sent.to_string().contains("_reasoning_items"));
}
#[rstest::rstest]
fn a_size_refusal_from_a_stream_or_a_plan_is_named_at_the_provider() {
	// #1168 decision 12: the model is added where the provider knows it.
	let body = json!({"error":{"message":"Request too large for this model"}});
	assert!(unnamed_input_too_large(502, Some(&body), false).is_none());
	let unnamed = unnamed_input_too_large(502, Some(&body), true).unwrap();
	let named = name_input_too_large(unnamed, &rejecting_model(false));
	assert!(
		matches!(&named, Error::ProviderInputTooLarge { status: 502, reason }
			if reason == "provider_input_too_large: openrouter refused the input to vendor/model as too large: Request too large for this model"),
		"{named:?}"
	);
	let plan =
		responses::plan_rejection(413, Some(&json!({"error":{"message":"payload too large"}})));
	assert!(plan.disposition.is_none());
	assert!(matches!(
		name_input_too_large(plan.error, &rejecting_model(false)),
		Error::ProviderInputTooLarge { status: 413, reason } if reason.starts_with("provider_input_too_large: openrouter")
	));
	let other = Error::ProviderRejected {
		status: 400,
		reason: "upstream rejected the request".into(),
	};
	assert!(matches!(
		name_input_too_large(other, &rejecting_model(false)),
		Error::ProviderRejected { reason, .. } if reason == "upstream rejected the request"
	));
}

/// #1205 decision 3: when the retained prefix is gone, the Journal rebuild
/// carries the system prompt, tool definitions, messages and the one appended
/// instruction, and it is sent without a cache hit.
#[test]
fn journal_rebuild_carries_the_prefix_without_a_cache_hit() {
	use aidash_domain::{
		memory::closing::ReplayRequest,
		model::{CacheMode, WireApi},
	};

	struct Rebuilt(ReplayRequest);

	impl InferenceProgressSink for Rebuilt {
		fn offer(&self, _: aidash_domain::provider::progress::InferenceProgress) {}

		fn rebuilt_request(
			&self,
			_: WireApi,
			_: &str,
			_: &str,
		) -> aidash_application::Result<Option<ReplayRequest>> {
			Ok(Some(self.0.clone()))
		}
	}

	let config: ModelConfig = serde_json::from_value(json!({
		"provider": "openrouter",
		"model_id": "fixture",
		"endpoint": "https://openrouter.ai/api/v1",
		"context_window": 62000,
		"provider_max_output_tokens": 1024,
		"modalities": ["text"],
		"cost": {},
		"reasoning_effort": "low"
	}))
	.unwrap();
	let request = ModelRequest {
		instructions: "the original system prompt".into(),
		context: aidash_domain::provider::ModelContext::native_data(&json!({"task":"journal"})),
		tools: vec![aidash_domain::provider::ToolSpec {
			name: "file_read".into(),
			description: "Read a file".into(),
			parameters: json!({"type":"object"}),
		}],
		response_format: Some(aidash_domain::memory::closing::Answer::response_format()),
		..Default::default()
	};
	for wire in [WireApi::Chat, WireApi::Responses] {
		let mut config = config.clone();
		if wire == WireApi::Responses {
			config.wire_api = Some(WireApi::Responses);
		}
		let body = rebuilt_closing_body(&config, &request, "extract facts").unwrap();
		assert_eq!(body["model"], "fixture", "{wire:?}");
		assert!(body.get("prompt_cache_key").is_none(), "{wire:?}");
		let messages = body["messages"]
			.as_array()
			.or_else(|| body["input"].as_array())
			.expect("messages");
		let carries = |needle: &str| {
			messages.iter().any(|message| {
				message["content"]
					.as_str()
					.is_some_and(|content| content.contains(needle))
					|| message["content"].as_array().is_some_and(|blocks| {
						blocks.iter().any(|block| {
							block["text"]
								.as_str()
								.is_some_and(|text| text.contains(needle))
						})
					})
			})
		};
		assert!(carries("the original system prompt"), "{wire:?} {body}");
		let tool_names = body["tools"]
			.as_array()
			.expect("tools")
			.iter()
			.flat_map(|tool| match tool["tools"].as_array() {
				Some(inner) => inner
					.iter()
					.filter_map(|inner| inner["name"].as_str())
					.collect::<Vec<_>>(),
				None => vec![
					tool["function"]["name"]
						.as_str()
						.or_else(|| tool["name"].as_str())
						.unwrap_or_default(),
				],
			})
			.collect::<Vec<_>>();
		assert!(tool_names.contains(&"file_read"), "{wire:?} {body}");
		if wire == WireApi::Responses {
			// OpenRouter's framing, not the ChatGPT plan's (#2149).
			assert_eq!(body["tools"][0]["type"], "function");
			assert_eq!(body["tools"][0]["name"], "file_read");
			for field in ["store", "include"] {
				assert!(body.get(field).is_none(), "{field} {body}");
			}
		}
		assert!(body["response_format"].is_object() || body["text"]["format"].is_object());
		assert!(carries("extract facts"), "{wire:?} {body}");
		let fallback = json!({"model":"fixture","reasoning_effort":"low"});
		let actual = closing_replay(
			&config,
			wire,
			fallback.clone(),
			Some("run-session".into()),
			&Rebuilt(ReplayRequest {
				body: body.clone(),
				session: None,
			}),
		)
		.unwrap();
		assert_eq!(actual.1, None, "{wire:?}");
		assert_eq!(actual.0["reasoning_effort"], "low", "{wire:?}");
		assert!(actual.0.get("prompt_cache_key").is_none(), "{wire:?}");
		assert!(actual.0.get("prompt_cache_options").is_none(), "{wire:?}");

		// A rebuild has no marker, so an explicit-only route must still be told
		// not to write a cache entry of its own (ADR 0115).
		for mode in [CacheMode::Explicit, CacheMode::None] {
			let mut config = config.clone();
			config.model_id = "openai/gpt-6.1-terra".into();
			config.cache_mode = Some(mode);
			let body = rebuilt_closing_body(&config, &request, "extract facts").unwrap();
			let fallback = json!({"model": config.model_id});
			let (sent, _) = closing_replay(
				&config,
				wire,
				fallback,
				None,
				&Rebuilt(ReplayRequest {
					body,
					session: None,
				}),
			)
			.unwrap();
			assert_eq!(
				sent["prompt_cache_options"],
				json!({"mode":"explicit"}),
				"{wire:?} {mode:?}"
			);
			for marker in ["cache_control", "prompt_cache_breakpoint"] {
				assert!(!sent.to_string().contains(marker), "{sent}");
			}
		}
	}
}

#[rstest::rstest]
#[case::claude("model_context_window_exceeded", None)]
#[case::openrouter("length", Some("model_context_window_exceeded"))]
fn generation_window_exhaustion_is_billed_without_accepting_incomplete_calls(
	#[case] finish: &str,
	#[case] native: Option<&str>,
) {
	let error = parse(json!({
        "choices":[{"finish_reason":finish,"native_finish_reason":native,"message":{
            "content":"partial","tool_calls":[{"id":"unfinished","function":{"name":"write","arguments":"{"}}]
        }}],
        "usage":{"prompt_tokens":1200,"completion_tokens":256}
    })).unwrap_err();
	let partial = error.terminal_usage().unwrap();
	assert_eq!(partial.text, "partial");
	assert_eq!(partial.reported.input_tokens, Some(1200));
	assert_eq!(partial.reported.output_tokens, Some(256));
	assert!(partial.tool_calls.is_empty());
	assert!(matches!(
		error.settled(),
		Error::Context(Failure::ModelContextWindowExceeded)
	));
}

#[test]
fn chat_output_limits_are_explicit_only() {
	for provider in ["openai_compatible", "openrouter"] {
		let ordinary = body_for(provider, "medium");
		for key in ["max_tokens", "max_output_tokens", "max_completion_tokens"] {
			assert!(ordinary.get(key).is_none());
		}
		if provider == "openai_compatible" {
			assert!(ordinary.get("plugins").is_none());
		}
	}
}

#[test]
fn broker_codes_distinguish_context_payload_body_and_uncertain_failures() {
	let config = rejecting_model(true);
	let refusal = |status, code: &str| {
		let error = rejection(
			status,
			Some(&json!({"error":{"code":code, "message":"private prompt"}})),
			&config,
		);
		assert!(!error.to_string().contains("private prompt"));
		error
	};
	assert!(matches!(
		refusal(400, "provider_context_overflow"),
		Error::ContextOverflow
	));
	assert!(matches!(
		refusal(413, "provider_payload_too_large"),
		Error::ProviderInputTooLarge { status: 413, .. }
	));
	assert!(matches!(
		refusal(413, "broker_request_body_too_large"),
		Error::BrokerRequestBodyTooLarge
	));
	let violation =
		json!({"error":{"class":"capability_violation","code":"capability_claim_violation"}});
	assert!(matches!(
		rejection(403, Some(&violation), &config),
		Error::Invalid(_)
	));
	let uncertain = json!({"error":{"class":"uncertain_failure","message":"private prompt"}});
	assert!(matches!(
		rejection(502, Some(&uncertain), &config),
		Error::Upstream(_)
	));
	// A non-Broker endpoint cannot attribute a local limit to a Credential Broker.
	let local = json!({"error":{"code":"broker_request_body_too_large"}});
	assert!(matches!(
		rejection(413, Some(&local), &rejecting_model(false)),
		Error::ProviderInputTooLarge { .. }
	));
}
