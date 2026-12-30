use super::*;
use crate::federation::tests::{Server, TestKey, route, serve, transport, verified};
use aidash_application::upstream::Service;
use axum::{
	Router,
	body::{Body, Bytes},
	extract::{Path, State},
	http::{HeaderMap, Method, StatusCode},
	response::{IntoResponse, Response},
	routing::any,
};
use rstest::rstest;
use serde_json::{Value, json};
use std::{
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

type Calls = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

async fn receive(
	Path(mode): Path<String>,
	State(calls): State<Calls>,
	method: Method,
	headers: HeaderMap,
	body: Bytes,
) -> Response {
	let input = if body.is_empty() {
		Value::Null
	} else {
		serde_json::from_slice(&body).unwrap()
	};
	calls
		.lock()
		.unwrap()
		.push((method.to_string(), headers, input));
	if let Some(status) = mode.strip_prefix("status-") {
		let (status, pending) = status.split_once('_').unwrap();
		// Error bodies are intentionally not protocol JSON and are not decoded.
		let mut response = (
			StatusCode::from_u16(status.parse().unwrap()).unwrap(),
			"untrusted error body",
		)
			.into_response();
		if pending != "none" {
			response
				.headers_mut()
				.insert("x-aidash-transaction-pending", pending.parse().unwrap());
		}
		return response;
	}
	match mode.as_str() {
		"malformed" => "invalid JSON".into_response(),
		"exact" => format!("{{}}{}", " ".repeat(4_194_302)).into_response(),
		"oversize" => format!("{{}}{}", " ".repeat(4_194_303)).into_response(),
		"chunks" => Response::new(Body::from_stream(futures_util::stream::iter([
			Ok::<_, std::io::Error>(vec![b' '; 2_097_152]),
			Ok(vec![b' '; 2_097_153]),
		]))),
		"late-headers" => {
			tokio::time::sleep(Duration::from_millis(250)).await;
			"{}".into_response()
		}
		"late-body" => Response::new(Body::from_stream(futures_util::stream::once(async {
			tokio::time::sleep(Duration::from_millis(250)).await;
			Ok::<_, std::io::Error>("{}")
		}))),
		"late-after-lookup" => {
			Response::new(Body::from_stream(futures_util::stream::once(async {
				tokio::time::sleep(Duration::from_millis(100)).await;
				Ok::<_, std::io::Error>("{}")
			})))
		}
		_ => "{\"revision\":42}".into_response(),
	}
}

async fn fixture(mode: &str) -> (Server, HttpTransport, Route, Arc<TestKey>, Calls) {
	let calls = Arc::new(Mutex::new(vec![]));
	let app = Router::new()
		.route("/scenario/{mode}/federation/v0.1/rpc", any(receive))
		.with_state(calls.clone());
	let (server, origin) = serve(app).await;
	let key = TestKey::new();
	let transport = transport(&key, &origin);
	let peer = route(&format!("{origin}/scenario/{mode}/"), None);
	(server, transport, peer, key, calls)
}

#[rstest]
#[tokio::test]
async fn transaction_rpc_signs_each_call_for_its_method_and_body() {
	let (_server, transport, peer, key, calls) = fixture("ok").await;
	let first: Value = transport
		.transaction(
			async { Ok(peer.clone()) },
			"POST",
			"/rpc",
			Some(&json!({"manifest":"first"})),
		)
		.await
		.unwrap();
	let second: Value = transport
		.transaction(async { Ok(peer) }, "GET", "/rpc", None::<&()>)
		.await
		.unwrap();
	assert_eq!(first, json!({"revision":42}));
	assert_eq!(second, first);
	let calls = calls.lock().unwrap();
	assert_eq!(calls.len(), 2);
	assert_eq!(calls[0].0, "POST");
	assert_eq!(calls[0].2, json!({"manifest":"first"}));
	assert_eq!(calls[1].0, "GET");
	assert_eq!(calls[1].2, Value::Null);
	for (method, headers, body) in calls.iter() {
		assert_eq!(headers["x-aidash-protocol"], "0.6");
		let bytes = if body.is_null() {
			vec![]
		} else {
			serde_json::to_vec(body).unwrap()
		};
		let claims = verified(&key, headers, method, "/rpc", &bytes);
		assert_eq!(claims.subject, "");
	}
}

#[rstest]
#[case::bad_request(400, "none", "invalid")]
#[case::unprocessable(422, "none", "invalid")]
#[case::not_found(404, "none", "invalid")]
#[case::method(405, "none", "invalid")]
#[case::unauthorized(401, "none", "unauthorized")]
#[case::forbidden(403, "none", "forbidden")]
#[case::conflict(409, "none", "conflict")]
#[case::pending(503, "1", "pending")]
#[case::unavailable(503, "none", "external")]
#[case::wrong_header(503, "2", "external")]
#[case::wrong_status(500, "1", "external")]
#[case::limited(429, "none", "external")]
#[tokio::test]
async fn participant_status_keeps_its_error_identity_without_reading_the_error_body(
	#[case] status: u16,
	#[case] pending: &str,
	#[case] category: &str,
) {
	let (_server, transport, peer, _key, calls) =
		fixture(&format!("status-{status}_{pending}")).await;
	let error = transport
		.transaction::<Value>(async { Ok(peer) }, "POST", "/rpc", Some(&json!({})))
		.await
		.unwrap_err();
	let status = StatusCode::from_u16(status).unwrap();
	match (category, error) {
		("invalid", Error::Invalid(message)) => assert_eq!(
			message,
			format!("transaction participant rejected request: {status}")
		),
		("unauthorized", Error::Unauthorized)
		| ("forbidden", Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))
		| ("pending", Error::TransactionPending) => {}
		("conflict", Error::Conflict(message)) => assert_eq!(
			message,
			"transaction participant rejected its state precondition"
		),
		("external", Error::Upstream(failure)) => {
			assert_eq!(failure.service, Service::Federation);
			assert_eq!(
				failure.to_string(),
				format!("transaction participant returned {status}")
			)
		}
		(_, error) => panic!("wrong transaction error category: {error:?}"),
	}
	assert_eq!(calls.lock().unwrap().len(), 1);
}

#[rstest]
#[case::exact("exact", None)]
#[case::oversize("oversize", Some("response exceeds 4194304 bytes"))]
#[case::chunks("chunks", Some("response exceeds 4194304 bytes"))]
#[case::malformed("malformed", Some("invalid response JSON:"))]
#[tokio::test]
async fn complete_body_enforces_the_existing_four_mib_json_bound(
	#[case] mode: &str,
	#[case] message: Option<&str>,
) {
	let (_server, transport, peer, _key, calls) = fixture(mode).await;
	let result = transport
		.transaction::<Value>(async { Ok(peer) }, "GET", "/rpc", None::<&()>)
		.await;
	match message {
		None => assert_eq!(result.unwrap(), json!({})),
		Some(message) => {
			assert!(
				matches!(result, Err(Error::Upstream(error)) if error.to_string().starts_with(message))
			)
		}
	}
	assert_eq!(calls.lock().unwrap().len(), 1);
}

#[rstest]
#[case::headers("late-headers", 0)]
#[case::body("late-body", 0)]
#[case::lookup_then_body("late-after-lookup", 90)]
#[tokio::test]
async fn lookup_headers_and_body_share_one_ten_second_deadline(
	#[case] mode: &str,
	#[case] lookup_ms: u64,
) {
	let (_server, transport, peer, _key, calls) = fixture(mode).await;
	let started = std::time::Instant::now();
	let result = crate::federation::LEAF_TIMEOUT_OVERRIDE
		.scope(
			Duration::from_millis(150),
			transport.transaction::<Value>(
				async {
					tokio::time::sleep(Duration::from_millis(lookup_ms)).await;
					Ok(peer)
				},
				"GET",
				"/rpc",
				None::<&()>,
			),
		)
		.await;
	// The inherited request timer can win the outer deadline for headers or body.
	// Both retained timeout outcomes remain external failures, never definitive rejection.
	assert!(
		matches!(&result, Err(Error::Upstream(message)) if message.to_string() == "transaction participant response timed out; outcome retained for recovery"
			|| (mode == "late-headers" && message.to_string() == "error sending request")
			|| (mode == "late-body" && message.to_string() == "error decoding response body")),
		"unexpected timeout result: {result:?}"
	);
	assert!(started.elapsed() >= Duration::from_millis(120));
	assert!(started.elapsed() < Duration::from_secs(2));
	assert_eq!(calls.lock().unwrap().len(), 1);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn slow_peer_lookup_expires_before_sending() {
	let (_server, transport, peer, _key, calls) = fixture("ok").await;
	let started = tokio::time::Instant::now();
	let result = transport
		.transaction::<Value>(
			async {
				tokio::time::sleep(Duration::from_secs(11)).await;
				Ok(peer)
			},
			"GET",
			"/rpc",
			None::<&()>,
		)
		.await;
	assert!(
		matches!(result, Err(Error::Upstream(message)) if message.to_string() == "transaction participant response timed out; outcome retained for recovery")
	);
	assert_eq!(started.elapsed(), Duration::from_secs(10));
	assert!(calls.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn route_lookup_and_a_disabled_deployment_fail_without_contacting_the_peer() {
	let (_server, mut transport, peer, _key, calls) = fixture("ok").await;
	let result = transport
		.transaction::<Value>(
			async { Err(Error::NotFound("peer disabled".into())) },
			"GET",
			"/rpc",
			None::<&()>,
		)
		.await;
	assert!(matches!(result, Err(Error::NotFound(message)) if message == "peer disabled"));
	transport.egress.enabled = false;
	let result = transport
		.transaction::<Value>(async { Ok(peer) }, "GET", "/rpc", None::<&()>)
		.await;
	assert!(matches!(result, Err(Error::FederationDisabled)));
	assert!(calls.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn serialization_still_precedes_lookup_and_the_response_deadline() {
	struct Unserializable;
	impl Serialize for Unserializable {
		fn serialize<S: serde::Serializer>(
			&self,
			_serializer: S,
		) -> std::result::Result<S::Ok, S::Error> {
			Err(serde::ser::Error::custom("fixture serialization failure"))
		}
	}
	let (_server, transport, peer, _key, calls) = fixture("ok").await;
	let looked_up = AtomicBool::new(false);
	let result = transport
		.transaction::<Value>(
			async {
				looked_up.store(true, Ordering::SeqCst);
				Ok(peer)
			},
			"POST",
			"/rpc",
			Some(&Unserializable),
		)
		.await;
	assert!(
		matches!(result, Err(Error::Json(error)) if error.to_string() == "fixture serialization failure")
	);
	assert!(!looked_up.load(Ordering::SeqCst));
	assert!(calls.lock().unwrap().is_empty());
}
