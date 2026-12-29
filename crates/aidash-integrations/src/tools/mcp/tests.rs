use super::*;
use crate::tools::tests::WORKSPACE;
use aidash_application::{mcp_listing::MAX_LISTED_SCHEMA_BYTES, ports::tools::ListFailure};
use axum::{Router, body::Body, routing::post};
use serde_json::json;

#[rstest::rstest]
#[tokio::test]
async fn oversized_json_and_unterminated_sse_are_rejected_before_decoding() {
	for content_type in ["application/json", "text/event-stream"] {
		let app = Router::new().route(
			"/mcp",
			post(move || async move {
				// Listing pages have a schema budget and a separate wire framing allowance.
				let description = "x".repeat(MAX_LISTED_SCHEMA_BYTES + LIMIT + 1);
				let response = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": [
					{"name": "search", "description": description, "inputSchema": {"type": "object"}}
				]}});
				let body = if content_type == "application/json" {
					Body::from(response.to_string())
				} else {
					let event = bytes::Bytes::from(format!("data: {response}"));
					let stream = futures_util::stream::iter([Ok::<_, std::io::Error>(event)])
						.chain(futures_util::stream::pending());
					Body::from_stream(stream)
				};
				([("content-type", content_type)], body)
			}),
		);
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let uri: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
		let server = tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap();
		});
		let client = BoundedClient::direct(reqwest::Client::new());
		let message = serde_json::from_value(
			json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
		)
		.unwrap();
		let result = client
			.post_message(uri, message, None, None, HashMap::new())
			.await;
		let error = if content_type == "application/json" {
			let Err(Failure::Client(McpError::App(error))) = result else {
				panic!("expected a typed listing failure");
			};
			error
		} else {
			let StreamableHttpPostResponse::Sse(mut stream, _) = result.unwrap() else {
				panic!("expected SSE")
			};
			let event = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
				.await
				.expect("reject the open SSE stream without waiting for a terminator")
				.expect("surface the oversized listing to the pending request")
				.expect("the SSE adapter emits a synthetic JSON-RPC failure");
			let message: rmcp::model::ServerJsonRpcMessage =
				serde_json::from_str(event.data.as_deref().unwrap()).unwrap();
			let rmcp::model::ServerJsonRpcMessage::Error(reply) = message else {
				panic!("expected a JSON-RPC error");
			};
			assert_eq!(reply.id, rmcp::model::RequestId::Number(1));
			listing_error(&ServiceError::McpError(reply.error))
		};
		assert!(matches!(error, Error::Port(source)
			if source.downcast_ref::<ListFailure>() == Some(&ListFailure::ListingTooLarge)));
		server.abort();
	}
}

async fn refused_error() -> reqwest::Error {
	crate::tools::ToolClients::new()
		.unwrap()
		.public
		.get("http://localhost:9/")
		.send()
		.await
		.unwrap_err()
}

fn wrapped(error: reqwest::Error) -> DynamicTransportError {
	DynamicTransportError {
		transport_name: "test".into(),
		transport_type_id: std::any::TypeId::of::<Failure>(),
		error: Box::new(Failure::Client(McpError::Http(error))),
	}
}

#[tokio::test]
async fn a_refused_destination_is_an_authority_failure_in_every_rmcp_wrapper() {
	let initialization = ClientInitializeError::TransportError {
		error: wrapped(refused_error().await),
		context: "send initialize request".into(),
	};
	assert!(matches!(
		initialization_error(&initialization),
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted)
	));
	let call = ServiceError::TransportSend(wrapped(refused_error().await));
	assert!(matches!(
		call_error(&call),
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted)
	));
}

#[tokio::test]
async fn connection_failure_is_not_delivered_and_closed_transport_is_uncertain() {
	let unreachable = || async {
		reqwest::Client::new()
			.get("http://127.0.0.1:9/")
			.timeout(std::time::Duration::from_secs(2))
			.send()
			.await
			.unwrap_err()
	};
	let initialization = ClientInitializeError::TransportError {
		error: wrapped(unreachable().await),
		context: "send initialize request".into(),
	};
	assert!(matches!(
		initialization_error(&initialization),
		Error::ToolNotDelivered { .. }
	));
	assert!(matches!(
		call_error(&ServiceError::TransportSend(wrapped(unreachable().await))),
		Error::ToolNotDelivered { .. }
	));
	assert!(matches!(
		call_error(&ServiceError::TransportClosed),
		Error::Upstream(_)
	));
}

#[tokio::test]
async fn auth_refusal_mid_stream_after_a_tool_request_was_accepted_stays_a_normal_failure() {
	use axum::{body::Body, http::StatusCode, response::Response};
	let app = Router::new().route(
		"/mcp",
		post(|| async {
			let stream = futures_util::stream::once(async {
				Ok::<_, std::io::Error>(bytes::Bytes::from_static(b": accepted\n\n"))
			})
			.chain(futures_util::stream::pending());
			Response::builder()
				.header("content-type", "text/event-stream")
				.body(Body::from_stream(stream))
				.unwrap()
		})
		.get(|| async {
			(
				StatusCode::UNAUTHORIZED,
				[("www-authenticate", "Bearer")],
				"refused",
			)
		}),
	);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let uri: Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
	let server = tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap();
	});
	let client = BoundedClient::direct(reqwest::Client::new());
	let message = serde_json::from_value(
		json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"effect","arguments":{}}}),
	)
	.unwrap();
	let accepted = client
		.post_message(uri.clone(), message, None, None, HashMap::new())
		.await
		.unwrap();
	assert!(matches!(accepted, StreamableHttpPostResponse::Sse(..)));
	let failure = match client
		.get_stream(uri, "session".into(), None, None, HashMap::new())
		.await
	{
		Err(error) => error,
		Ok(_) => panic!("the follow-up stream must refuse authentication"),
	};
	let error = call_error(&ServiceError::TransportSend(DynamicTransportError {
		transport_name: "stream-auth".into(),
		transport_type_id: std::any::TypeId::of::<Failure>(),
		error: Box::new(failure),
	}));
	assert!(
		matches!(error, Error::Upstream(_)),
		"cannot reconnect and replay an accepted operation: {error:?}"
	);
	server.abort();
	let _ = server.await;
}

struct UnusedRouteSource;
#[async_trait::async_trait]
impl SecretRouteSource for UnusedRouteSource {
	fn workspace_id(&self) -> aidash_domain::WorkspaceId {
		WORKSPACE
	}
	async fn route(&self) -> aidash_application::Result<SecretRoute> {
		Err(Error::upstream(
			aidash_application::upstream::Service::Mcp,
			"refresh credentials",
			"unexpected refresh",
		))
	}
}

#[tokio::test]
async fn brokered_mcp_refusal_preserves_the_reason_and_correlation() {
	let app = Router::new().route(
		"/forward/tool",
		post(|headers: axum::http::HeaderMap| async move {
			assert_eq!(
				headers
					.get("x-aidash-secret-call")
					.map(|v| v.to_str().unwrap()),
				Some("capability")
			);
			assert!(headers.get("authorization").is_none());
			(
				axum::http::StatusCode::FORBIDDEN,
				[
					("x-aidash-broker-error", "secret_destination_refused"),
					("x-aidash-correlation", "trace-1"),
				],
				"private broker body",
			)
		}),
	);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let base = format!("http://{}/forward", listener.local_addr().unwrap());
	let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let client = BoundedClient::brokered(
		reqwest::Client::new(),
		Arc::new(UnusedRouteSource),
		"tool".into(),
		SecretRoute {
			workspace_id: WORKSPACE,
			base: base.parse().unwrap(),
			token: "capability".into(),
		},
	);
	let message =
		serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
			.unwrap();
	let result = client
		.post_message(
			"http://unused.invalid".into(),
			message,
			None,
			Some("should-not-forward".into()),
			HashMap::new(),
		)
		.await;
	match result {
		Err(Failure::Client(McpError::Broker(failure))) => {
			assert_eq!(failure.code_str(), "secret_destination_refused");
			assert_eq!(failure.correlation.as_deref(), Some("trace-1"));
			assert!(
				matches!(failure.into_error(), Error::Invalid(code) if code == "secret_destination_refused")
			);
		}
		other => panic!("unexpected response: {other:?}"),
	}
	server.abort();
}
