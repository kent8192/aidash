use super::*;
use axum::{Json, Router, http::HeaderMap, routing::post};
use rstest::rstest;

#[rstest]
#[case(404, json!({"error":{"code":"model_not_found"}}), true)]
#[case(400, json!({"error":{"code":"model_not_found"}}), true)]
#[case(404, json!({"error":{"message":"Model does not exist"}}), true)]
#[case(404, json!({"error":{"message":"Endpoint not found"}}), false)]
#[case(500, json!({"error":{"code":"model_not_found"}}), false)]
fn missing_model_classification_is_distinct_from_outages_and_missing_endpoints(
	#[case] status: u16,
	#[case] body: Value,
	#[case] expected: bool,
) {
	assert_eq!(embedding_model_missing(status, Some(&body), None), expected);
	assert!(embedding_model_missing(404, None, Some(b"model not found")));
	assert!(!embedding_model_missing(
		404,
		None,
		Some(b"endpoint not found")
	));
}

/// A Tenant Provider Credential stand-in: the bearer comes from provider access.
struct FixtureAccess;
#[async_trait::async_trait]
impl aidash_application::provider_access::ProviderAccess for FixtureAccess {
	async fn resolve(
		&self,
		_: &mut OutsideTx,
		_: &Context,
		endpoint: &str,
		_: &aidash_application::provider_access::Source,
	) -> Result<aidash_application::provider_access::Access> {
		Ok(aidash_application::provider_access::Access {
			endpoint: endpoint.into(),
			bearer: "fixture-key".to_owned().into(),
			keyless: None,
		})
	}
	async fn check(
		&self,
		_: &mut OutsideTx,
		_: &Context,
		_: &str,
		_: &aidash_application::provider_access::Source,
	) -> Result<()> {
		unreachable!("embedding never preflights a credential")
	}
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

struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
	fn drop(&mut self) {
		self.0.abort();
	}
}

fn configuration(endpoint: String) -> EmbeddingConfig {
	EmbeddingConfig {
		provider: "openrouter".into(),
		endpoint,
		provider_credential: None,
		model: "google/gemini-embedding-2".into(),
		model_version: "1.0.0".into(),
		dimensions: 3072,
		inputs: [aidash_domain::semantic::EmbeddingInputKind::Text]
			.into_iter()
			.collect(),
	}
}

#[rstest]
#[case::canonical(3072, "google/gemini-embedding-2")]
#[case::reduced_dimensions(1536, "google/gemini-embedding-2")]
#[case::upstream_model_name(3072, "gemini-embedding-2")]
#[tokio::test]
async fn openrouter_gemini_sends_approved_dimensions_and_bearer_credentials(
	#[case] dimensions: usize,
	#[case] response_model: &'static str,
) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
	let input_text = "日本語の知見 / Multilingual findings";
	let app = Router::new().route(
		"/api/v1/embeddings",
		post(
			move |headers: HeaderMap, Json(body): Json<Value>| async move {
				assert_eq!(headers["authorization"], "Bearer fixture-key");
				assert_eq!(
					body,
					json!({
						"model":"google/gemini-embedding-2", "input":input_text,
						"dimensions":dimensions, "encoding_format":"float",
						"provider":{"zdr":true}
					})
				);
				let mut vector = vec![0.0; dimensions];
				vector[0] = 1.0;
				Json(
					json!({"model":response_model,"data":[{"index":0,"embedding":vector}],
				"usage":{"prompt_tokens":12,"total_tokens":12}}),
				)
			},
		),
	);
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap();
	}));
	let mut config = configuration(endpoint);
	config.dimensions = dimensions;
	let ctx = Context::default();
	let cl = clients().unwrap();
	let result = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| embed(outside, &FixtureAccess, &ctx, &cl, &config, input_text).await,
	))
	.await
	.unwrap();
	assert_eq!(result.vector.len(), dimensions);
	assert_eq!(result.vector[0], 1.0);
	assert_eq!(result.tokens, Some(12));
}

/// A Keyless embedding endpoint receives only the OpenAI embeddings fields:
/// no OpenRouter `provider` preferences (#1169).
#[tokio::test]
async fn keyless_embedding_sends_no_openrouter_fields() {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
	let app = Router::new().route(
		"/v1/embeddings",
		post(|Json(body): Json<Value>| async move {
			assert_eq!(
				body,
				json!({"model":"local-embed","input":"text","encoding_format":"float"})
			);
			Json(json!({"model":"local-embed","data":[{"index":0,"embedding":[1.0,0.0,0.0]}]}))
		}),
	);
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap();
	}));
	let mut config = configuration(endpoint.clone());
	config.provider = "openai_compatible".into();
	config.model = "local-embed".into();
	config.dimensions = 3;
	let access = permitting(&endpoint);
	let ctx = Context::default();
	let cl = clients().unwrap();
	let result = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| embed(outside, &access, &ctx, &cl, &config, "text").await,
	))
	.await
	.unwrap();
	assert_eq!(result.vector, vec![1.0, 0.0, 0.0]);
}

#[rstest]
#[case::wrong_model(json!({"model":"other/model","data":[{"index":0,"embedding":[1.0]}]}))]
#[case::wrong_namespace(json!({"model":"other/gemini-embedding-2","data":[{"index":0,"embedding":[1.0]}]}))]
#[case::wrong_dimensions(json!({"model":"google/gemini-embedding-2","data":[{"index":0,"embedding":[1.0,0.0]}]}))]
#[case::wrong_index(json!({"model":"google/gemini-embedding-2","data":[{"index":1,"embedding":[1.0]}]}))]
#[case::zero_vector(json!({"model":"google/gemini-embedding-2","data":[{"index":0,"embedding":[0.0]}]}))]
#[case::provider_error(json!({"error":{"message":"private upstream details"}}))]
#[tokio::test]
async fn openrouter_withholds_output_that_violates_the_approved_contract(#[case] body: Value) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
	let app = Router::new().route(
		"/api/v1/embeddings",
		post(move || {
			let body = body.clone();
			async move { Json(body) }
		}),
	);
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap();
	}));
	let mut config = configuration(endpoint);
	config.dimensions = 1;
	let access = permitting(&config.endpoint);
	let ctx = Context::default();
	let cl = clients().unwrap();
	assert!(matches!(
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| { embed(outside, &access, &ctx, &cl, &config, "query").await }
		))
		.await,
		Err(Error::RemoteSemantic(
			aidash_domain::semantic::Failure::ProviderContract
		))
	));
}

/// How an embedding reply's body arrives.
#[derive(Clone, Copy)]
enum Body {
	/// Breaks off mid-transfer.
	Interrupted,
	/// Completes, but is not the declared JSON.
	Malformed,
	/// Completes, but streams past the 1 MiB response bound.
	Oversized,
	/// Declares a `Content-Length` past the 1 MiB response bound.
	DeclaredOversized,
}

/// A reply whose body breaks off mid-transfer is a transport outage that a Run
/// retries, not the non-retried contract violation of a malformed or
/// oversized body.
#[rstest]
#[case::interrupted_body(Body::Interrupted)]
#[case::malformed_body(Body::Malformed)]
#[case::oversized_body(Body::Oversized)]
#[case::declared_oversized_body(Body::DeclaredOversized)]
#[tokio::test]
async fn interrupted_response_body_is_an_outage_and_malformed_json_a_contract_violation(
	#[case] body: Body,
) {
	// Arrange
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
	let app = Router::new().route(
		"/api/v1/embeddings",
		post(move || async move {
			let chunks: Vec<std::result::Result<String, std::io::Error>> = match body {
				Body::Interrupted => vec![
					Ok(r#"{"model":"#.into()),
					Err(std::io::Error::other("connection reset")),
				],
				Body::Malformed => vec![Ok(r#"{"model":"#.into())],
				// Chunked, so only the streamed length crosses the bound.
				Body::Oversized => vec![Ok(" ".repeat(1_048_576)), Ok("{}".into())],
				// A full body, so its length is declared before any chunk.
				Body::DeclaredOversized => {
					return axum::body::Body::from(" ".repeat(1_048_577));
				}
			};
			axum::body::Body::from_stream(futures_util::stream::iter(chunks))
		}),
	);
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap();
	}));
	// Act
	let access = permitting(&endpoint);
	let ctx = Context::default();
	let cl = clients().unwrap();
	let config = configuration(endpoint);
	let result = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| embed(outside, &access, &ctx, &cl, &config, "query").await,
	))
	.await;
	// Assert
	if matches!(body, Body::Interrupted) {
		assert!(matches!(result, Err(Error::Upstream(_))), "{result:?}");
	} else {
		assert!(
			matches!(
				result,
				Err(Error::RemoteSemantic(
					aidash_domain::semantic::Failure::ProviderContract
				))
			),
			"{result:?}"
		);
	}
}

#[tokio::test]
async fn image_embedding_sends_validated_image_as_openrouter_content() {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
	let app = Router::new().route("/api/v1/embeddings", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["input"], json!([{"content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}]}]));
        Json(json!({"model":"google/gemini-embedding-2","data":[{"index":0,"embedding":[1.0]}]}))
    }));
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap();
	}));
	let mut config = configuration(endpoint);
	config.dimensions = 1;
	config
		.inputs
		.insert(aidash_domain::semantic::EmbeddingInputKind::Image);
	let input = aidash_domain::semantic::EmbeddingInput::Image {
		media_type: "image/png",
		bytes: b"\x89PNG\r\n\x1a\n",
	};
	let ctx = Context::default();
	let cl = clients().unwrap();
	let result = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| embed_input(outside, &FixtureAccess, &ctx, &cl, &config, input).await,
	))
	.await
	.unwrap();
	assert_eq!(result.vector, vec![1.0]);
	let invalid = aidash_domain::semantic::EmbeddingInput::Image {
		media_type: "image/jpeg",
		bytes: b"\x89PNG\r\n\x1a\n",
	};
	assert!(
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| {
				embed_input(outside, &FixtureAccess, &ctx, &cl, &config, invalid).await
			}
		))
		.await
		.is_err()
	);
	config
		.inputs
		.remove(&aidash_domain::semantic::EmbeddingInputKind::Image);
	assert!(
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| {
				embed_input(outside, &FixtureAccess, &ctx, &cl, &config, input).await
			}
		))
		.await
		.is_err()
	);
}

#[tokio::test]
async fn described_image_sends_its_description_and_image_as_one_content() {
	// Arrange
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
	let app = Router::new().route("/api/v1/embeddings", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["input"], json!([{"content":[{"type":"text","text":"A bar chart of sales"},{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}]}]));
        Json(json!({"model":"google/gemini-embedding-2","data":[{"index":0,"embedding":[1.0]}]}))
    }));
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap();
	}));
	let mut config = configuration(endpoint);
	config.dimensions = 1;
	config
		.inputs
		.insert(aidash_domain::semantic::EmbeddingInputKind::Image);
	let input = aidash_domain::semantic::EmbeddingInput::DescribedImage {
		text: "A bar chart of sales",
		media_type: "image/png",
		bytes: b"\x89PNG\r\n\x1a\n",
	};

	// Act
	let ctx = Context::default();
	let cl = clients().unwrap();
	let result = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| embed_input(outside, &FixtureAccess, &ctx, &cl, &config, input).await,
	))
	.await;

	// Assert
	assert_eq!(result.unwrap().vector, vec![1.0]);
	let blank = aidash_domain::semantic::EmbeddingInput::DescribedImage {
		text: " ",
		media_type: "image/png",
		bytes: b"\x89PNG\r\n\x1a\n",
	};
	assert!(
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| {
				embed_input(outside, &FixtureAccess, &ctx, &cl, &config, blank).await
			}
		))
		.await
		.is_err()
	);
}

/// Records what an attempt did. Its first record outlasts the caller's deadline.
#[derive(Default)]
struct SlowRecord(std::sync::Mutex<Vec<&'static str>>);
#[async_trait::async_trait]
impl EmbeddingDispatch for SlowRecord {
	async fn begin(&self, outside: Option<&mut OutsideTx>) -> Result<()> {
		outside
			.expect("the send has a capability")
			.exclusive_disposing("dispatch record", async || {
				tokio::time::sleep(std::time::Duration::from_millis(60)).await;
				self.0.lock().unwrap().push("begin");
				(Ok(()), true)
			})
			.await
	}
	async fn withdraw(&self, _: Option<&mut OutsideTx>) -> Result<()> {
		self.0.lock().unwrap().push("withdraw");
		Ok(())
	}
	async fn received(&self, _: Option<&mut OutsideTx>, _: &[f32]) -> Result<()> {
		self.0.lock().unwrap().push("received");
		Ok(())
	}
}

/// A dispatch record that waited past the deadline must not be followed by the
/// paid request, and the attempt counts as never used (#2015).
#[tokio::test]
async fn an_expired_deadline_sends_nothing_and_takes_the_attempt_back() {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
	let mut config = configuration(endpoint.clone());
	config.provider = "openai_compatible".into();
	config.model = "local-embed".into();
	config.dimensions = 3;
	let record = SlowRecord::default();
	let access = permitting(&endpoint);
	let context = Context::default();
	let clients = clients().unwrap();
	let ended = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let prepared = prepare_embed_input(
				outside,
				&access,
				&context,
				&clients,
				&config,
				aidash_domain::semantic::EmbeddingInput::Text("text"),
			)
			.await
			.unwrap();
			let ended = outside
				.deadline(std::time::Duration::from_millis(20))
				.run(prepared.send(outside, Some(&record)))
				.await;
			assert!(outside.is_usable());
			ended
		},
	))
	.await;
	assert!(ended.is_err());
	assert_eq!(*record.0.lock().unwrap(), ["begin", "withdraw"]);
	// Nobody connected, so no request was even started.
	assert!(
		tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
			.await
			.is_err()
	);
}
