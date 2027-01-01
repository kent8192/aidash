//! The Chat Completions transport against a loopback provider: what a caller receives for a
//! streamed or whole answer, for each way an answer can break, and for a refusal.
use super::*;
use crate::inference::streaming_body;
use aidash_application::{OutsideTx, ports::NoProgress, provider_access::Access};
use aidash_domain::{
	model::ProviderRouteEvidence,
	provider::wire::{WireBody, WireSegment},
};
use axum::{
	Json, Router,
	body::Body,
	http::{StatusCode, Uri, header},
	response::{IntoResponse, Response},
	routing::post,
};
use futures_util::StreamExt;
use std::{io, sync::Mutex, time::Duration};

/// Ends a test whose provider call hangs instead of failing.
const HANG: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Recorder(Mutex<Vec<InferenceProgress>>);
impl InferenceProgressSink for Recorder {
	fn offer(&self, progress: InferenceProgress) {
		self.0.lock().unwrap().push(progress);
	}
}
impl Recorder {
	/// The offered text pieces; any other progress fails the test.
	fn texts(self) -> Vec<String> {
		self.0
			.into_inner()
			.unwrap()
			.into_iter()
			.map(|progress| match progress {
				InferenceProgress::Text { text } => text,
				other => panic!("unexpected progress {other:?}"),
			})
			.collect()
	}
}

/// A loopback provider that keeps every completion body it received.
struct Upstream {
	endpoint: String,
	bodies: Arc<Mutex<Vec<Value>>>,
	server: tokio::task::JoinHandle<()>,
}
impl Drop for Upstream {
	fn drop(&mut self) {
		self.server.abort();
	}
}
impl Upstream {
	async fn answering(answer: impl Fn() -> Response + Clone + Send + Sync + 'static) -> Self {
		Self::with_discovery(answer, || StatusCode::NOT_FOUND.into_response()).await
	}

	/// `discovery` answers every request that is not a completion.
	async fn with_discovery(
		answer: impl Fn() -> Response + Clone + Send + Sync + 'static,
		discovery: impl Fn() -> Response + Clone + Send + Sync + 'static,
	) -> Self {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
		let bodies = Arc::new(Mutex::new(Vec::new()));
		let seen = bodies.clone();
		let app = Router::new()
			.route(
				"/v1/chat/completions",
				post(move |Json(body): Json<Value>| {
					seen.lock().unwrap().push(body);
					let response = answer();
					async move { response }
				}),
			)
			.fallback(move |_: Uri| {
				let response = discovery();
				async move { response }
			});
		let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		Self {
			endpoint,
			bodies,
			server,
		}
	}

	/// An OpenRouter model at this endpoint, with `overrides` on top.
	fn config(&self, overrides: Value) -> ModelConfig {
		let mut config = json!({
			"provider": "openrouter",
			"model_id": "vendor/model",
			"endpoint": self.endpoint,
			"context_window": 8192,
			"provider_max_output_tokens": 1024,
			"modalities": ["text"],
			"cost": {},
		});
		config
			.as_object_mut()
			.unwrap()
			.extend(overrides.as_object().unwrap().clone());
		serde_json::from_value(config).unwrap()
	}

	async fn infer(
		&self,
		config: ModelConfig,
		context: Context,
		progress: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		let provider = provider(
			test_clients(),
			config,
			Arc::new(permitting(&self.endpoint)),
			context,
		)?;
		tokio::time::timeout(
			HANG,
			OutsideTx::test_root(async |outside| {
				provider.infer(outside, request(), progress).await
			}),
		)
		.await
		.expect("the provider call hung")
	}

	fn received(&self) -> Vec<Value> {
		self.bodies.lock().unwrap().clone()
	}
}

fn request() -> ModelRequest {
	ModelRequest {
		instructions: "Be brief".into(),
		context: json!({"task":"greet"}).into(),
		max_output_tokens: Some(64),
		..Default::default()
	}
}

fn event_stream(events: &[Value], done: bool) -> Response {
	let mut body: String = events
		.iter()
		.map(|event| format!("data: {event}\n\n"))
		.collect();
	if done {
		body.push_str("data: [DONE]\n\n");
	}
	([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn delta(content: &str) -> Value {
	json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":null}]})
}

fn whole_completion() -> Response {
	Json(json!({
		"choices":[{"finish_reason":"stop","message":{"content":"done"}}],
		"usage":{"prompt_tokens":1,"completion_tokens":1}
	}))
	.into_response()
}

/// A streamed answer reaches the caller whole and its progress in order. A delta longer than one
/// progress item is split between characters, never inside one.
#[tokio::test]
async fn a_streamed_answer_yields_ordered_progress_text_and_usage() {
	const PIECE: usize = MAX_PROGRESS_ITEM_BYTES / 2;
	let long = format!("a{}", "世".repeat(PIECE));
	assert!(!long.is_char_boundary(PIECE));
	let answer = long.clone();
	let upstream = Upstream::answering(move || {
		event_stream(
			&[
				delta("Hello, "),
				delta(&answer),
				json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
				json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":7}}),
			],
			true,
		)
	})
	.await;
	let recorder = Recorder::default();

	let response = upstream
		.infer(upstream.config(json!({})), Default::default(), &recorder)
		.await
		.unwrap();

	assert_eq!(response.text, format!("Hello, {long}"));
	assert!(response.usage_complete);
	assert_eq!((response.input_tokens, response.output_tokens), (12, 7));
	let pieces = recorder.texts();
	assert_eq!(pieces[0], "Hello, ");
	assert!(pieces.iter().all(|piece| piece.len() <= PIECE));
	assert_eq!(pieces.concat(), response.text);
	let sent = upstream.received();
	assert_eq!(sent.len(), 1);
	assert_eq!(sent[0]["stream"], true);
	assert_eq!(sent[0]["stream_options"], json!({"include_usage": true}));
}

/// Some endpoints ignore `stream` and answer with one JSON completion.
#[tokio::test]
async fn a_whole_completion_answers_a_streamed_request_without_progress() {
	let upstream = Upstream::answering(whole_completion).await;
	let recorder = Recorder::default();
	let response = upstream
		.infer(upstream.config(json!({})), Default::default(), &recorder)
		.await
		.unwrap();
	assert_eq!(response.text, "done");
	assert_eq!(upstream.received()[0]["stream"], true);
	assert!(recorder.texts().is_empty());
}

fn html() -> Response {
	([(header::CONTENT_TYPE, "text/html")], "<html></html>").into_response()
}

fn cut_stream() -> Response {
	event_stream(&[delta("Hel")], false)
}

fn unknown_tool_call() -> Response {
	Json(
		json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[
			{"id":"call-1","type":"vendor_magic","vendor_magic":{}}
		]}}]}),
	)
	.into_response()
}

/// An answer outside the contract is a provider failure, sent once and never accepted in part.
#[rstest::rstest]
#[case::unsupported_type(true, html as fn() -> Response, "unsupported content type")]
#[case::ended_without_done(true, cut_stream as fn() -> Response, "ended before completion")]
#[case::not_json(false, html as fn() -> Response, "invalid response JSON")]
#[case::unknown_tool(false, unknown_tool_call as fn() -> Response, "unknown provider tool call")]
#[tokio::test]
async fn a_broken_answer_is_a_provider_failure(
	#[case] streaming: bool,
	#[case] answer: fn() -> Response,
	#[case] expected: &str,
) {
	let upstream = Upstream::answering(answer).await;
	let error = upstream
		.infer(
			upstream.config(json!({"streaming": streaming})),
			Default::default(),
			&NoProgress,
		)
		.await
		.unwrap_err();
	assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	assert!(error.to_string().contains(expected), "{error}");
	assert_eq!(upstream.received().len(), 1);
}

/// A provider that stops talking, before or after its headers, ends the call at the stall limit
/// rather than at the much longer request deadline.
#[rstest::rstest]
#[case::before_the_headers(false)]
#[case::after_the_first_delta(true)]
#[tokio::test]
async fn a_silent_provider_stalls_the_call(#[case] starts: bool) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
	let app = Router::new().route(
		"/v1/chat/completions",
		post(move || async move {
			if !starts {
				std::future::pending::<()>().await;
			}
			let first = Ok::<_, io::Error>(format!("data: {}\n\n", delta("Hel")));
			let body = futures_util::stream::iter([first]).chain(futures_util::stream::pending());
			(
				[(header::CONTENT_TYPE, "text/event-stream")],
				Body::from_stream(body),
			)
		}),
	);
	let upstream = Upstream {
		endpoint,
		bodies: Default::default(),
		server: tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
	};
	let recorder = Recorder::default();
	let result = upstream
		.infer(
			upstream.config(json!({"stream_stall_timeout_secs": 1})),
			Default::default(),
			&recorder,
		)
		.await;
	assert!(matches!(result, Err(Error::InferenceStalled)), "{result:?}");
	assert_eq!(recorder.texts().concat(), if starts { "Hel" } else { "" });
}

/// A provider that accepts the connection but never reads the body fails at the upload stall
/// limit, long before the limit for its response headers.
#[tokio::test]
async fn an_upload_the_provider_never_reads_stalls() {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/", listener.local_addr().unwrap());
	// More than both socket buffers hold, in segments that each count as progress.
	let wire = WireBody {
		segments: vec![WireSegment::Bytes(vec![b' '; 1024 * 1024]); 64],
	};
	let length = wire.content_length(&[]).unwrap();
	let result = tokio::time::timeout(
		HANG,
		OutsideTx::test_root(async |outside| {
			let media = streaming_body::prepare_media(outside, &wire, &[], None)
				.await
				.unwrap();
			let stall = Duration::from_millis(500);
			let (body, progress) =
				streaming_body::build_streaming_body(wire, length, media, None, stall);
			let call = streaming_body::apply_streaming_body(
				reqwest::Client::new().post(url),
				length,
				body,
			);
			streaming_body::send_with_timeouts(call, progress, true, stall, HANG * 2).await
		}),
	)
	.await
	.expect("the upload hung");
	assert!(matches!(result, Err(Error::InferenceStalled)), "{result:?}");
	drop(listener);
}

/// Refusals keep what the caller decides on: the size refusal names its model, an audio limit is
/// told apart, and an overflow asks for a Summary. No other provider text is passed on.
#[rstest::rstest]
#[case::too_large(
	StatusCode::PAYLOAD_TOO_LARGE,
	"Send less",
	"provider_input_too_large: openrouter refused the input to vendor/model as too large: Send less"
)]
#[case::audio(
	StatusCode::BAD_REQUEST,
	"Audio is too long, canary",
	"the model provider returned 400: Audio exceeds the provider limit"
)]
#[case::overflow(
	StatusCode::BAD_REQUEST,
	"This endpoint's maximum context length is 10 tokens",
	"the provider reported that the request exceeded its context window"
)]
#[case::other(
	StatusCode::UNPROCESSABLE_ENTITY,
	"canary",
	"the model provider returned 422: upstream rejected the request"
)]
#[tokio::test]
async fn a_refused_call_reports_its_kind(
	#[case] status: StatusCode,
	#[case] message: &'static str,
	#[case] expected: &str,
) {
	let upstream = Upstream::answering(move || {
		(status, Json(json!({"error":{"message":message}}))).into_response()
	})
	.await;
	let error = upstream
		.infer(upstream.config(json!({})), Default::default(), &NoProgress)
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), expected);
	assert_eq!(upstream.received().len(), 1);
}

#[tokio::test]
async fn a_throttled_call_keeps_the_providers_retry_advice() {
	let upstream = Upstream::answering(|| {
		(
			StatusCode::TOO_MANY_REQUESTS,
			[(header::RETRY_AFTER, "7")],
			Json(json!({"error":{"message":"slow down"}})),
		)
			.into_response()
	})
	.await;
	let error = upstream
		.infer(upstream.config(json!({})), Default::default(), &NoProgress)
		.await
		.unwrap_err();
	let throttle = error.provider_throttle().expect("a Throttle");
	assert_eq!(throttle.status, 429);
	assert_eq!(throttle.retry_after, Some(Duration::from_secs(7)));
}

/// The effort travels in the field the endpoint understands: OpenRouter turns reasoning off with
/// its own object, a Keyless endpoint reads the standard field.
#[rstest::rstest]
#[case::openrouter("openrouter", "reasoning", json!({"enabled": false}), "reasoning_effort")]
#[case::keyless("openai_compatible", "reasoning_effort", json!("none"), "reasoning")]
#[tokio::test]
async fn no_reasoning_is_asked_for_in_the_endpoints_own_field(
	#[case] provider: &str,
	#[case] field: &str,
	#[case] value: Value,
	#[case] absent: &str,
) {
	let upstream = Upstream::answering(whole_completion).await;
	let config = upstream.config(json!({"provider": provider, "reasoning_effort": "none"}));
	upstream
		.infer(config, Default::default(), &NoProgress)
		.await
		.unwrap();
	let sent = upstream.received();
	assert_eq!(sent[0][field], value);
	assert!(sent[0].get(absent).is_none());
}

fn unauthorized() -> Response {
	(
		StatusCode::UNAUTHORIZED,
		Json(json!({"error":{"message":"canary"}})),
	)
		.into_response()
}

fn empty_catalog() -> Response {
	Json(json!({"data":{}})).into_response()
}

/// A pinned route that cannot be confirmed sends no content to the provider.
#[rstest::rstest]
#[case::refused_catalog(
	"vendor/model",
	unauthorized as fn() -> Response,
	"the model provider returned 401: upstream rejected the request"
)]
#[case::catalog_without_endpoints(
	"vendor/model",
	empty_catalog as fn() -> Response,
	"OpenRouter endpoint list unavailable"
)]
#[case::path_in_the_model_id(
	"vendor/../model",
	empty_catalog as fn() -> Response,
	"invalid OpenRouter model ID"
)]
#[tokio::test]
async fn an_unconfirmed_pinned_route_sends_nothing(
	#[case] model: &str,
	#[case] discovery: fn() -> Response,
	#[case] expected: &str,
) {
	let upstream = Upstream::with_discovery(whole_completion, discovery).await;
	let mut config = upstream.config(json!({"model_id": model}));
	let now = chrono::Utc::now();
	config.provider_route = Some(ProviderRouteEvidence {
		tag: "vendor/route".into(),
		source: "administrator approval".into(),
		verified_at: now - chrono::Duration::minutes(1),
		expires_at: now + chrono::Duration::hours(1),
	});
	let mut context = Context::default();
	context.data_protection.level = aidash_domain::data_protection::Level::NoRestriction;
	let error = upstream
		.infer(config, context, &NoProgress)
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), expected);
	assert!(upstream.received().is_empty());
}

/// Access that never answers, as a Secret Store that hangs.
struct SilentAccess;
#[async_trait]
impl ProviderAccess for SilentAccess {
	async fn resolve(&self, _: &mut OutsideTx, _: &Context, _: &str, _: &Source) -> Result<Access> {
		std::future::pending().await
	}
	async fn check(&self, _: &mut OutsideTx, _: &Context, _: &str, _: &Source) -> Result<()> {
		unreachable!("inference never preflights a credential")
	}
}

/// The request deadline covers the whole call, not only the HTTP exchange.
#[tokio::test(start_paused = true)]
async fn the_request_deadline_ends_a_call_that_never_reaches_the_provider() {
	let config: ModelConfig = serde_json::from_value(json!({
		"provider":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1",
		"context_window":8192,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{},
		"request_timeout_secs":5
	}))
	.unwrap();
	let provider = provider(
		test_clients(),
		config,
		Arc::new(SilentAccess),
		Default::default(),
	)
	.unwrap();
	let started = tokio::time::Instant::now();
	let error =
		OutsideTx::test_root(async |outside| provider.infer(outside, request(), &NoProgress).await)
			.await
			.unwrap_err();
	assert_eq!(started.elapsed().as_secs(), 5);
	// No request was sent, so the call can be repeated without paying twice.
	assert!(error.provider_dispatch_blocked(), "{error:?}");
	assert_eq!(error.to_string(), "model inference timed out");
}

#[test]
fn a_model_of_an_unknown_provider_is_refused_when_it_is_wired() {
	let config: ModelConfig = serde_json::from_value(json!({
		"provider":"unheard-of","model_id":"vendor/model","endpoint":"https://models.example/v1",
		"context_window":8192,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}
	}))
	.unwrap();
	let refused = provider(
		test_clients(),
		config,
		Arc::new(SilentAccess),
		Default::default(),
	);
	assert!(
		matches!(&refused, Err(Error::Invalid(message)) if message == "unsupported model provider")
	);
}
