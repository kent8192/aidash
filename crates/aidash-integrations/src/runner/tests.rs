use super::*;
use aidash_application::ports::tools::SessionScope;
use aidash_domain::{ExecutionGeneration, RunAuthority};
use aidash_runner_protocol::{CommandCode, CommandRequest, McpCallRequest, RunStopReason};
use std::num::NonZeroU64;
use uuid::Uuid;

fn lease() -> PodLease {
	PodLease {
		scope: SessionScope::Run(RunAuthority {
			workspace_id: Uuid::from_u128(3).into(),
			run_id: SPACE.into(),
			task_id: Uuid::from_u128(4).into(),
			generation: ExecutionGeneration::FIRST.next().unwrap(),
		}),
		pod_id: Uuid::from_u128(5),
		pod_generation: NonZeroU64::MIN,
		capacity: Default::default(),
		expires_at: chrono::Utc::now() + chrono::Duration::seconds(30),
	}
}
use axum::{
	Json, Router,
	body::Body,
	extract::Path,
	http::{HeaderMap, StatusCode},
	response::{IntoResponse, Response},
	routing::{get, post},
};
use rstest::rstest;
const SPACE: uuid::Uuid = uuid::Uuid::from_u128(1);
/// A wire route for the Run in the test lease.
fn task_route(call: &str) -> String {
	format!("/v3/tasks/00000000-0000-0000-0000-000000000004/{call}")
}
/// What a call asks for, without the placement and the lease each one carries.
fn asked(mut body: Value) -> Value {
	let fields = body.as_object_mut().unwrap();
	assert!(fields.remove("lease_expires_at").unwrap().is_i64());
	assert_eq!(
		fields.remove("placement").unwrap()["scratch_space_id"],
		json!(SPACE)
	);
	body
}
struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
	fn drop(&mut self) {
		self.0.abort();
	}
}
async fn fixture() -> (Server, RunnerHttp, fixture::Fixture) {
	let app = Router::new()
		.route(
			"/v1/health",
			get(|| async { Json(json!({"route":"/v1/health"})) }),
		)
		.route(
			"/v1/activity",
			get(|| async { Json(json!({"route":"/v1/activity"})) }),
		)
		.route(
			"/v1/allocations/receipts",
			get(|| async { Json(json!({"route":"/v1/allocations/receipts"})) }),
		)
		.route(
			"/v1/allocations/{id}/ack",
			post(|Json(body): Json<Value>| async move { Json(body) }),
		)
		.route(
			&task_route("commands/submit"),
			post(|headers: HeaderMap, Json(body): Json<Value>| async move {
				assert!(!headers.contains_key("authorization"));
				assert_eq!(body["scratch_space_id"], json!(SPACE));
				assert_eq!(body["run_id"], json!(SPACE));
				assert_eq!(body["background"], true);
				Json(json!({
					"operation_id": body["operation_id"],
					"scratch_space_id": SPACE,
					"run_id": SPACE,
					"status": "queued",
					"background": true,
				}))
			}),
		)
		.route(
			&task_route("pods/stop"),
			post(|| async {
				let reply = json!({"code":"termination_unconfirmed","message":"guard unavailable"});
				(StatusCode::CONFLICT, Json(reply))
			}),
		)
		.route(
			&task_route("pods/delete"),
			post(|Json(body): Json<Value>| async move {
				let valid = asked(body)
					== json!({"scratch_space_id":SPACE,"pod_generation":1,"reason":"deleted"});
				Json(json!({"gone":valid}))
			}),
		)
		.route(
			&task_route("pods/retire"),
			post(|Json(body): Json<Value>| async move {
				assert_eq!(
					asked(body),
					json!({"scratch_space_id":SPACE,"through_generation":1,"reason":"replaced"})
				);
				Json(json!({"stopped":[1]}))
			}),
		)
		.route(
			&task_route("runs/cancel"),
			post(|Json(body): Json<Value>| async move {
				assert_eq!(
					asked(body),
					json!({"scratch_space_id":SPACE,"run_id":SPACE})
				);
				Json(json!({"cancelled_waiting":true}))
			}),
		)
		.route(
			"/reply",
			post(|headers: HeaderMap, Json(body): Json<Value>| async move {
				Json(json!({"authorization":headers.contains_key("authorization"),"body":body}))
			}),
		)
		.route(
			"/error/{status}",
			get(|Path(status): Path<u16>| async move {
				(
					StatusCode::from_u16(status).unwrap(),
					Json(json!({"error":"fixture error"})),
				)
			}),
		)
		.route(
			"/redirect",
			get(|| async {
				(
					StatusCode::TEMPORARY_REDIRECT,
					[("location", "/v2/document-jobs/one")],
					Json(json!({"error":"redirect rejected"})),
				)
					.into_response()
			}),
		)
		.route(
			"/v2/document-jobs/invalid-json",
			get(|| async { (StatusCode::NOT_FOUND, "not-json") }),
		)
		.route(
			"/oversize",
			get(|| async { Response::new(Body::from(vec![b' '; MAX_RUNNER_RESPONSE_BYTES + 1])) }),
		);
	serve(app).await
}
async fn serve(app: Router) -> (Server, RunnerHttp, fixture::Fixture) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/", listener.local_addr().unwrap());
	let server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap()
	}));
	let keys = fixture::Fixture::new(&endpoint).await;
	let client = RunnerHttp {
		endpoint: keys.endpoint.clone(),
		tls: keys.tls(),
	};
	(server, client, keys)
}
#[tokio::test(start_paused = true)]
async fn pod_timeout_remains_a_transport_error_with_route_and_deadline() {
	let app = Router::new().route(
		&task_route("mcp/call"),
		post(|| async {
			Response::new(Body::from_stream(futures_util::stream::pending::<
				std::result::Result<axum::body::Bytes, std::io::Error>,
			>()))
		}),
	);
	let (_server, client, _keys) = serve(app).await;
	let lease = lease();
	let client = client.pod(&lease);
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				client
					.mcp_call(
						outside,
						&McpCallRequest {
							operation_id: "fixture".into(),
							message: json!({"jsonrpc":"2.0","id":1,"method":"tools/call"}),
							timeout_seconds: 1,
						},
					)
					.await
			},
		))
		.await
		.unwrap_err();
	let Error::Port(source) = error else {
		panic!("the call may already have reached the server: {error:?}");
	};
	let timeout = source.downcast_ref::<RunnerTimeout>().unwrap();
	assert_eq!(timeout.route, task_route("mcp/call"));
	assert_eq!(timeout.seconds, 16);
}

#[rstest]
#[tokio::test]
async fn payload_bearer_header_and_per_request_credential_rotation_are_preserved() {
	let (_server, client, keys) = fixture().await;
	let (first, second) =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				let first = client
					.transport(outside, "POST", "/reply", Some(&json!({"revision":1})))
					.await
					.unwrap();
				keys.renew();
				let second = client
					.transport(outside, "POST", "/reply", Some(&json!({"revision":2})))
					.await
					.unwrap();
				(first, second)
			},
		))
		.await;
	assert_eq!(first, json!({"authorization":false,"body":{"revision":1}}));
	assert_eq!(second, json!({"authorization":false,"body":{"revision":2}}));
	let peers = keys.peers();
	assert_eq!(peers.len(), 2);
	assert_ne!(peers[0], peers[1]);
}

/// The refusals the Runner's own tests reproduce, in `runner/fixtures/`.
pub(super) fn shared_refusals() -> Vec<Value> {
	serde_json::from_str(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../../runner/fixtures/runner-refusals.json"
	)))
	.unwrap()
}

#[tokio::test]
async fn every_shared_refusal_is_read_by_its_code() {
	let cases = shared_refusals();
	// The job is gone, and the caller decides what that means for its work.
	let observed = [
		"document_job_unknown",
		"document_job_cancel_unknown",
		"external_agent_job_unknown",
	];
	assert!(
		observed
			.iter()
			.all(|name| cases.iter().any(|case| case["scenario"] == *name))
	);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			for case in cases {
				let scenario = case["scenario"].as_str().unwrap();
				let status = StatusCode::from_u16(case["status"].as_u64().unwrap() as u16).unwrap();
				let body = case["body"].clone();
				let app = Router::new().fallback(move || async move { (status, Json(body)) });
				let (_server, client, _keys) = serve(app).await;
				let method = case["method"].as_str().unwrap();
				let sent = (method == "POST").then(|| json!({}));
				let reply = client
					.transport(
						outside,
						method,
						case["path"].as_str().unwrap(),
						sent.as_ref(),
					)
					.await;
				if observed.contains(&scenario) {
					assert_eq!(reply.unwrap(), json!({"status":"absent"}), "{scenario}");
					continue;
				}
				let error = reply.unwrap_err();
				assert_eq!(
					RunnerRefusal::of(&error).map(|r| r.code.as_str()),
					case["body"]["code"].as_str(),
					"{scenario}: {error:?}"
				);
				assert!(
					error
						.to_string()
						.contains(case["body"]["message"].as_str().unwrap()),
					"{scenario}: {error}"
				);
			}
		},
	))
	.await;
}
/// A cutover collision on any Document endpoint returns HTTP 503 `pod_unavailable`,
/// which the transport must classify as `PodUnavailable` and never as absent (#2222).
#[tokio::test]
async fn a_503_pod_unavailable_on_document_endpoints_is_not_classified_as_absent() {
	let app = Router::new().fallback(|| async {
		(
			StatusCode::SERVICE_UNAVAILABLE,
			Json(json!({"code":"pod_unavailable","message":"pod unavailable"})),
		)
	});
	let (_server, client, _keys) = serve(app).await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			for (method, path, body) in [
				("GET", "/v2/document-jobs/one", None),
				("POST", "/v2/document-jobs/one/cancel", Some(json!({}))),
				("POST", "/v2/document-jobs", Some(json!({}))),
				(
					"POST",
					"/v2/document-jobs/one/ack",
					Some(json!({"result_digest":"proof"})),
				),
				(
					"GET",
					"/v2/document-jobs/one/files/extracted.txt?offset=0",
					None,
				),
			] {
				let error = client
					.request(outside, method, path, body.as_ref())
					.await
					.unwrap_err();
				assert_eq!(
					RunnerRefusal::of(&error).map(|r| &r.code),
					Some(&ExecutionPodErrorCode::PodUnavailable),
					"{method} {path}: {error:?}"
				);
			}
		},
	))
	.await;
}

/// An External Agent job is cancelled like a Document job.
#[tokio::test]
async fn a_cancel_of_an_unknown_external_agent_job_observes_its_absence() {
	let app = Router::new().fallback(|| async {
		(
			StatusCode::NOT_FOUND,
			Json(json!({"code":"operation_not_found","message":"unknown External Agent job"})),
		)
	});
	let (_server, client, _keys) = serve(app).await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let reply = client
				.request(outside, "POST", "/v3/external-agent-jobs/one/cancel", None)
				.await;
			assert_eq!(reply.unwrap(), json!({"status":"absent"}));
		},
	))
	.await;
}
/// Another Runner version or a proxy answers so. Neither proves lost work.
#[rstest]
#[case::missing_route(json!({"code":"route_not_found","message":"no such route"}))]
#[case::earlier_text(json!({"code":"request_rejected","message":"operation unavailable"}))]
#[case::no_code(json!({"message":"operation unavailable"}))]
#[case::earlier_shape(json!({"error":"operation unavailable"}))]
#[tokio::test]
async fn a_404_without_the_code_of_a_missing_operation_is_an_error(#[case] body: Value) {
	let app = Router::new().fallback(move || async move { (StatusCode::NOT_FOUND, Json(body)) });
	let (_server, client, _keys) = serve(app).await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let reply = client
				.request(outside, "GET", "/v2/document-jobs/one", None)
				.await;
			assert!(
				matches!(&reply, Err(Error::Port(_) | Error::Upstream(_))),
				"{reply:?}"
			);
		},
	))
	.await;
}
#[rstest]
#[case::bad_request(400)]
#[case::server_failure(500)]
#[tokio::test]
async fn a_reply_without_a_code_keeps_its_status(#[case] status: u16) {
	let (_server, client, _keys) = fixture().await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(
				matches!(client.transport(outside,"GET",&format!("/error/{status}"),None).await,Err(Error::Upstream(message)) if message.to_string()==format!("runner {status}: the reply has no refusal code"))
			);
		},
	))
	.await;
}
#[rstest]
#[tokio::test]
async fn redirects_are_rejected_without_forwarding_credentials_to_another_endpoint() {
	let (_server, client, _keys) = fixture().await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(
				matches!(client.transport(outside,"GET","/redirect",None).await,Err(Error::Upstream(message)) if message.to_string()=="runner 307: the reply has no refusal code")
			);
		},
	))
	.await;
}
#[rstest]
#[tokio::test]
async fn invalid_json_does_not_masquerade_as_an_absent_operation() {
	let (_server, client, _keys) = fixture().await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(matches!(
				client
					.request(outside, "GET", "/v2/document-jobs/invalid-json", None)
					.await,
				Err(Error::Upstream(_))
			));
		},
	))
	.await;
}
#[rstest]
#[tokio::test]
async fn oversized_runner_response_is_rejected_before_json_decoding() {
	let (_server, client, _keys) = fixture().await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(matches!(
				client.transport(outside, "GET", "/oversize", None).await,
				Err(Error::Upstream(message)) if message.to_string().contains("response exceeds 33554432 bytes")
			));
		},
	))
	.await;
}
#[rstest]
#[tokio::test]
async fn missing_credentials_keep_the_existing_runtime_unavailable_error() {
	let (_server, client, keys) = fixture().await;
	std::fs::remove_file(keys.tls().directory.join("tls.key")).unwrap();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(
				matches!(client.request(outside,"GET","/v1/health",None).await,Err(Error::Conflict(message)) if message=="RUNTIME_UNAVAILABLE: Workload certificate unavailable")
			);
		},
	))
	.await;
}
#[rstest]
#[case::remote_http("http://192.0.2.1")]
#[case::hostname_http("http://localhost")]
#[case::ftp("ftp://127.0.0.1")]
#[tokio::test]
async fn non_tls_non_loopback_endpoints_are_rejected_before_any_request(#[case] endpoint: &str) {
	let client = RunnerHttp {
		endpoint: endpoint.into(),
		tls: Default::default(),
	};
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(
				matches!(client.request(outside,"GET","/v1/health",None).await,Err(Error::Invalid(message)) if message=="Runner requires its Cell's HTTPS Workload endpoint")
			);
		},
	))
	.await;
}

#[tokio::test]
async fn the_configured_cluster_runner_requires_a_credential_before_connecting() {
	let client = RunnerHttp {
		endpoint: "https://runner.default.workload.aidash.internal:8949".into(),
		tls: Default::default(),
	};
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(
				matches!(client.request(outside, "GET", "/v1/health", None).await,
				Err(Error::Conflict(message)) if message.starts_with("RUNTIME_UNAVAILABLE:"))
			);
		},
	))
	.await;
}

#[tokio::test]
async fn execution_pod_requests_preserve_identity_and_remote_failure_codes() {
	let (_server, client, _keys) = fixture().await;
	let lease = lease();
	let client = client.pod(&lease);
	let request = CommandRequest {
		operation_id: "op".into(),
		scratch_space_id: SPACE.to_string(),
		run_id: SPACE.to_string(),
		code: CommandCode::Script("sleep 10".into()),
		expected_session_id: None,
		duty_thread_id: None,
		cwd: None,
		timeout_seconds: None,
		background: true,
		notify_on_exit: false,
		proxy_credential: None,
		inspect_downloads: false,
	};
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let accepted = client.execute(outside, &request).await.unwrap();
			assert_eq!(accepted.status, "queued");
			assert_eq!(accepted.run_id.as_deref(), Some(SPACE.to_string().as_str()));
			client
				.cancel_waiting(outside, &SPACE.to_string(), &SPACE.to_string())
				.await
				.unwrap();
			assert!(
				matches!(client.stop(outside, &SPACE.to_string()).await, Err(error) if RunnerRefusal::of(&error).is_some_and(|r|r.code == ExecutionPodErrorCode::TerminationUnconfirmed && r.message == "guard unavailable"))
			);
			client.delete(outside, &SPACE.to_string()).await.unwrap();
			client.retire(outside, NonZeroU64::MIN).await.unwrap();
		},
	))
	.await;
}

#[tokio::test]
async fn task_pod_calls_carry_process_credentials_and_file_bytes() {
	use aidash_runner_protocol::{EgressCredential, FileWriteRequest, PythonStartRequest};
	let app = Router::new().route(&task_route("python/start"), post(|Json(body): Json<Value>| async move {
			assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":SPACE,"proxy_credential":"secret"}));
			Json(json!({"operation_id":"p","scratch_space_id":SPACE,"run_id":SPACE,"socket_path":"/tmp/p"}))
		}))
		.route(&task_route("files/write"), post(|Json(body): Json<Value>| async move {
			assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":SPACE,"path":"x","data":"AP8=","offset":0,"final":true,"mode":null}));
			Json(json!({"size":2}))
		}))
		.route(&task_route("runs/stop"), post(|Json(body): Json<Value>| async move {
			assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":SPACE,"reason":"run_authority_revoked"}));
			Json(json!({"stopped":["p","left"]}))
		}));
	let (_server, client, _keys) = serve(app).await;
	let lease = lease();
	let client = client.pod(&lease);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let session = client
				.python_start(
					outside,
					&PythonStartRequest {
						scratch_space_id: SPACE.to_string(),
						run_id: SPACE.to_string(),
						proxy_credential: Some(EgressCredential("secret".into())),
					},
				)
				.await
				.unwrap();
			assert_eq!(session.operation_id, "p");
			let written = client
				.file_write(
					outside,
					&FileWriteRequest {
						scratch_space_id: SPACE.to_string(),
						run_id: SPACE.to_string(),
						path: "x".into(),
						data: "AP8=".into(),
						offset: 0,
						final_chunk: true,
						mode: None,
					},
				)
				.await
				.unwrap();
			assert_eq!(written.size, 2);
			assert_eq!(
				client
					.stop_run(
						outside,
						&SPACE.to_string(),
						&SPACE.to_string(),
						RunStopReason::RunAuthorityRevoked
					)
					.await
					.unwrap(),
				vec!["p", "left"]
			);
		},
	))
	.await;
}

#[tokio::test]
async fn task_pod_routes_exchange_their_wire_contracts() {
	use aidash_runner_protocol::*;
	let app = Router::new().route(&task_route("{*call}"), post(|Path(call): Path<String>, Json(body): Json<Value>| async move {
		let response = match call.as_str() {
			"commands/refuse" => { assert_eq!(asked(body), json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":SPACE})); json!({"refused":false,"status":"running"}) },
			"background/log" => { assert_eq!(asked(body), json!({"operation_id":"op","stream":"stderr","offset":null,"limit":4})); json!({"data":"AP8=","next_offset":2,"eof":true,"size":2}) },
			"files/read" => { assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"path":"a","offset":1,"limit":4})); json!({"data":"/w==","size":2,"next_offset":2,"eof":true}) },
			"files/search" => { assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"pattern":"needle","path":null,"glob":null,"regex":false,"max_results":5,"after":{"path":"a","line":1},"seconds":5})); json!({"matches":[{"path":"a","line":2,"text":"needle"}],"truncated":true,"next":{"path":"a","line":2}}) },
			"files/patch" => { assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":SPACE,"patch":"patch","claim_id":uuid::Uuid::nil(),"apply":true,"claim_uid":"volume-1"})); json!({"changed":["a"]}) },
			"files/manifest" => { assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"root":".","ignore_files":[".gitignore"],"exclude":[],"include":[],"max_files":4})); json!({"files":[{"path":"a","size":2,"sha256":"digest"}],"skipped_symlinks":["b"],"truncated":false}) },
			"previews/start" => { assert_eq!(asked(body), json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":SPACE,"code":"serve","port":8080,"proxy_credential":"secret"})); json!({"operation_id":"op","address":"10.0.0.1:8080"}) },
			// A stop answers as soon as it signals; the end shows in the result.
			"previews/stop" | "mcp/stop" => { assert_eq!(asked(body), json!({"operation_id":"op"})); json!({"operation_id":"op","status":"stopping"}) },
			"commands/result" => { assert_eq!(asked(body), json!({"operation_id":"op"})); json!({"operation_id":"op","status":"stopped"}) },
			"mcp/start" => { assert_eq!(asked(body), json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":SPACE,"install":"","command":["server"],"env":{"MODE":"test"},"plugin_data":"data","proxy_credential":"secret"})); json!({"operation_id":"op"}) },
			"mcp/call" => { assert_eq!(asked(body), json!({"operation_id":"op","message":{"jsonrpc":"2.0","id":1},"timeout_seconds":3})); json!({"message":{"jsonrpc":"2.0","id":1,"result":{}}}) },
			other => panic!("unexpected call {other}"),
		}; Json(response)
	}));
	let (_server, client, _keys) = serve(app).await;
	let lease = lease();
	let client = client.pod(&lease);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let log: LogRequest = serde_json::from_value(
				json!({"operation_id":"op","stream":"stderr","offset":null,"limit":4}),
			)
			.unwrap();
			assert_eq!(client.background_log(outside, &log).await.unwrap().data, "AP8=");
			assert_eq!(
				client.refuse_command(outside, "op", &SPACE.to_string(), &SPACE.to_string()).await.unwrap(),
				CommandRefusal {
					refused: false,
					status: Some("running".into()),
				}
			);
			let read: FileReadRequest = serde_json::from_value(
				json!({"scratch_space_id":SPACE,"path":"a","offset":1,"limit":4}),
			)
			.unwrap();
			assert_eq!(client.file_read(outside, &read).await.unwrap().data, "/w==");
			// A search slice continues after a position and says where the next one starts (#1168).
			let search: FileSearchRequest = serde_json::from_value(json!({"scratch_space_id":SPACE,"pattern":"needle","path":null,"glob":null,"regex":false,"max_results":5,"after":{"path":"a","line":1},"seconds":5})).unwrap();
			let found = client.file_search(outside, &search).await.unwrap();
			assert_eq!(found.matches[0].line, 2);
			assert_eq!(found.next.unwrap().line, 2);
			let patch: FilePatchRequest = serde_json::from_value(json!({"scratch_space_id":SPACE,"run_id":SPACE,"patch":"patch","claim_id":uuid::Uuid::nil(),"apply":true,"claim_uid":"volume-1"})).unwrap();
			assert_eq!(
				client.file_patch(outside, &patch).await.unwrap().changed,
				vec!["a"]
			);
			let manifest: FileManifestRequest = serde_json::from_value(json!({"scratch_space_id":SPACE,"root":".","ignore_files":[".gitignore"],"exclude":[],"include":[],"max_files":4})).unwrap();
			assert_eq!(
				client
					.file_manifest(outside, &manifest)
					.await
					.unwrap()
					.skipped_symlinks,
				vec!["b"]
			);
			let preview: PreviewStartRequest = serde_json::from_value(json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":SPACE,"code":"serve","cwd":null,"port":8080,"proxy_credential":"secret"})).unwrap();
			assert_eq!(
				client.preview_start(outside, &preview).await.unwrap().address,
				"10.0.0.1:8080"
			);
			client.preview_stop(outside, "op").await.unwrap();
			let mcp: McpStartRequest = serde_json::from_value(json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":SPACE,"install":"","command":["server"],"env":{"MODE":"test"},"plugin_data":"data","proxy_credential":"secret"})).unwrap();
			assert_eq!(
				client.mcp_start(outside, &mcp).await.unwrap().operation_id,
				"op"
			);
			let call: McpCallRequest = serde_json::from_value(
				json!({"operation_id":"op","message":{"jsonrpc":"2.0","id":1},"timeout_seconds":3}),
			)
			.unwrap();
			assert_eq!(client.mcp_call(outside, &call).await.unwrap().message["id"], 1);
			client.mcp_stop(outside, "op").await.unwrap();
		},
	))
	.await;
}

#[tokio::test]
async fn a_stale_lease_or_another_runs_scratch_space_cannot_send() {
	let (_server, client, keys) = fixture().await;
	let mut lease = lease();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let error = client
				.pod(&lease)
				.scratch_bytes(outside, Uuid::new_v4())
				.await
				.unwrap_err();
			assert!(matches!(
				error,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope)
			));
			lease.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
			let error = client
				.pod(&lease)
				.scratch_bytes(outside, SPACE)
				.await
				.unwrap_err();
			assert!(matches!(
				error,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
			));
		},
	))
	.await;
	assert!(keys.peers().is_empty());
}

#[tokio::test]
async fn snapshot_stream_holds_outside_tx_across_delayed_consumption() {
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};
	use tokio::io::AsyncReadExt as _;

	let (tx, rx) =
		tokio::sync::mpsc::channel::<std::result::Result<axum::body::Bytes, std::io::Error>>(4);
	let rx = Arc::new(tokio::sync::Mutex::new(Some(rx)));
	let route_rx = rx.clone();
	let app = Router::new().route(
		&task_route("layer/checkpoint"),
		post(move || {
			let route_rx = route_rx.clone();
			async move {
				let rx = route_rx.lock().await.take().expect("single stream request");
				let stream = futures_util::stream::unfold(rx, |mut rx| async move {
					rx.recv().await.map(|item| (item, rx))
				});
				Response::new(Body::from_stream(stream))
			}
		}),
	);
	let (_server, client, _keys) = serve(app).await;
	let lease = lease();
	let client = client.pod(&lease);

	static CHECKS: AtomicUsize = AtomicUsize::new(0);
	static SIMULATED_OPEN_TX: AtomicUsize = AtomicUsize::new(0);
	fn check_no_tx(_: &'static str) {
		CHECKS.fetch_add(1, Ordering::SeqCst);
		assert_eq!(SIMULATED_OPEN_TX.load(Ordering::SeqCst), 0);
	}
	CHECKS.store(0, Ordering::SeqCst);
	SIMULATED_OPEN_TX.store(0, Ordering::SeqCst);

	// Send the first chunk immediately, then delay the second chunk while the
	// stream keeps the exclusive `&mut OutsideTx` borrow alive.
	tx.send(Ok(axum::body::Bytes::from_static(b"first-")))
		.await
		.unwrap();
	let producer = tokio::spawn(async move {
		tokio::time::sleep(Duration::from_millis(80)).await;
		tx.send(Ok(axum::body::Bytes::from_static(b"second")))
			.await
			.unwrap();
	});

	let collected = aidash_application::OutsideTx::with_owner(
		aidash_application::OutsideTx::with_root(check_no_tx, async |outside| {
			let mut stream = client.snapshot_stream(outside, "claim").await.unwrap();
			let mut buf = [0u8; 6];
			stream.read_exact(&mut buf).await.unwrap();
			assert_eq!(&buf, b"first-");
			// Stream is still alive across an await boundary; `outside`
			// remains exclusively borrowed and cannot be re-entered to
			// open a transaction until EOF or drop.
			tokio::task::yield_now().await;
			let mut tail = Vec::new();
			stream.read_to_end(&mut tail).await.unwrap();
			drop(stream);
			// After drop, `outside` is usable again for a subsequent exclusive call.
			outside.exclusive(async || {}).await;
			let mut all = buf.to_vec();
			all.extend_from_slice(&tail);
			all
		}),
	)
	.await;
	producer.await.unwrap();
	assert_eq!(collected, b"first-second");
	assert!(CHECKS.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn snapshot_stream_releases_outside_tx_on_early_drop_and_cancels_response() {
	use std::sync::Arc;
	use tokio::io::AsyncReadExt as _;

	struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);
	impl Drop for DropSignal {
		fn drop(&mut self) {
			if let Some(tx) = self.0.take() {
				let _ = tx.send(());
			}
		}
	}

	let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
	let dropped = Arc::new(tokio::sync::Mutex::new(Some(dropped_tx)));
	let app = Router::new().route(
		&task_route("layer/checkpoint"),
		post(move || {
			let dropped = dropped.clone();
			async move {
				let signal = DropSignal(dropped.lock().await.take());
				let stream =
					futures_util::stream::unfold((true, signal), |(first, signal)| async move {
						if first {
							Some((
								Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"head")),
								(false, signal),
							))
						} else {
							std::future::pending().await
						}
					});
				Response::new(Body::from_stream(stream))
			}
		}),
	);
	let (_server, client, _keys) = serve(app).await;
	let lease = lease();
	let client = client.pod(&lease);

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut stream = client.snapshot_stream(outside, "claim").await.unwrap();
			let mut head = [0u8; 4];
			stream.read_exact(&mut head).await.unwrap();
			assert_eq!(&head, b"head");
			// Drop before EOF: must cancel the HTTP stream and release `outside`.
			drop(stream);
			outside.exclusive(async || {}).await;
		},
	))
	.await;
	tokio::time::timeout(Duration::from_secs(5), dropped_rx)
		.await
		.expect("server stream was dropped after early client drop")
		.unwrap();
}

#[tokio::test]
async fn legacy_dispatch_and_staging_are_blocked_before_transport() {
	let (_server, client, keys) = fixture().await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			for method in ["GET", "POST"] {
				for path in [
					"/v1/operations",
					"/v1/operations/id/start",
					"/v1/operations/id/inputs/file?offset=0",
					"/v1/sessions",
					"/v1/sessions/id/query",
					"/v1/sessions/id/stop",
					"/v1/operations/id/ack",
					"/v1/operations/id/cancel",
					"/v1/operations/id",
					"/v3/tasks/task/scripts/run",
					"/v3/tasks/task/files/write",
					"/v2/commands/submit",
				] {
					assert!(matches!(
						client.request(outside, method, path, None).await,
						Err(Error::Internal(_))
					));
				}
			}
		},
	))
	.await;
	assert!(keys.peers().is_empty());
}

#[tokio::test]
async fn permanent_control_routes_remain_available() {
	let (_server, client, keys) = fixture().await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			for route in ["/v1/health", "/v1/activity", "/v1/allocations/receipts"] {
				let value = client.request(outside, "GET", route, None).await.unwrap();
				assert_eq!(value["route"], route);
			}
			let path = "/v1/allocations/00000000-0000-0000-0000-00000000000f/ack";
			let proof =
				json!({"instance":"00000000-0000-0000-0000-000000000010","digest":"a".repeat(64)});
			assert_eq!(
				client
					.request(outside, "POST", path, Some(&proof))
					.await
					.unwrap(),
				proof
			);
		},
	))
	.await;
	assert_eq!(keys.peers().len(), 4);
}

#[test]
fn runner_request_timeouts_match_route_budgets() {
	let upload = json!({"seconds": 600, "chunk": {"offset": 0, "data": "YQ=="}});
	{
		let path = "/v2/document-jobs";
		assert_eq!(
			request_timeout(path, Some(&upload)),
			Duration::from_secs(840)
		);
		assert_eq!(
			request_timeout(path, Some(&json!({"seconds": 600}))),
			Duration::from_secs(30)
		);
	}
	assert_eq!(
		request_timeout("/v2/document-jobs/one/cancel", Some(&upload)),
		Duration::from_secs(30)
	);
	for (path, seconds) in [
		("/v2/pods/health", 1900),
		("/v2/allocations", 30),
		("/v3/task-pool/reconcile", 60),
		("/v3/task-pods/expand", 60),
		(
			"/v3/task-pods/observations?boot=00000000-0000-0000-0000-000000000000&after=0",
			10,
		),
		("/v3/health", 10),
		("/v1/health", 10),
	] {
		assert_eq!(
			request_timeout(path, None),
			Duration::from_secs(seconds),
			"{path}"
		);
	}
}

#[tokio::test]
async fn a_layer_release_requires_a_positive_receipt() {
	for (reply, confirmed) in [
		(json!({"gone":true}), true),
		(json!({"released":true}), true),
		(json!({"released":false}), false),
		(json!({"deleted":true}), false),
		(json!({"gone":true,"released":true}), false),
	] {
		let app = Router::new().route(
			&task_route("layer/release"),
			post({
				let reply = reply.clone();
				move |Json(request): Json<Value>| async move {
					assert_eq!(
						asked(request),
						json!({"scratch_space_id":SPACE,"task_generation":1,"claim_uid":"claim-a"})
					);
					Json(reply)
				}
			}),
		);
		let (_server, client, _keys) = serve(app).await;
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					client
						.pod(&lease())
						.release(outside, Some("claim-a".into()))
						.await
				},
			))
			.await;
		assert_eq!(result.is_ok(), confirmed, "{reply}: {result:?}");
	}
}

#[tokio::test]
async fn script_wire_uses_workspace_and_resuming_never_resubmits_an_operation() {
	use crate::sandbox::{ScriptAccess, ScriptAction, ScriptSandbox};
	use aidash_application::script_tools::{
		ScriptCall, ScriptCaller, ScriptRun, ScriptRunner, ScriptStatus, ScriptVersion,
	};
	use aidash_domain::registry::bindings::QualifiedRef;
	use aidash_runner_protocol::EgressCredential;
	use std::{
		num::NonZeroU32,
		sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		},
	};

	struct Access;
	#[async_trait::async_trait]
	impl ScriptAccess for Access {
		async fn admit(
			&self,
			_: &mut OutsideTx,
			_: &ScriptRun<'_>,
			_: ScriptAction,
		) -> Result<(PodLease, Option<EgressCredential>)> {
			Ok((lease(), None))
		}
	}
	let SessionScope::Run(auth) = lease().scope else {
		unreachable!()
	};
	let operation = Uuid::new_v4();
	let calls = Arc::new(AtomicUsize::new(0));
	let seen = calls.clone();
	let app = Router::new().route(
		&task_route("{*route}"),
		post(move |Path(route): Path<String>, Json(body): Json<Value>| {
			let seen = seen.clone();
			async move {
				assert_eq!(body["placement"]["task_generation"], 1);
				assert_eq!(body["placement"]["task_id"], json!(auth.task_id));
				assert_eq!(body["placement"]["layer_id"], json!(SPACE));
				assert_eq!(body["placement"]["scratch_space_id"], json!(SPACE));
				let value = match (seen.fetch_add(1, Ordering::SeqCst), route.as_str()) {
					(0, "pods/ensure") => {
						assert_eq!(body["tenant_id"], "tenant-1");
						assert_eq!(body["docker_enabled"], false);
						assert_eq!(
							body["cpu_millis"],
							body["placement"]["capacity"]["cpu_millis"]
						);
						assert_eq!(
							body["capacity_bytes"],
							body["placement"]["capacity"]["storage_bytes"]
						);
						json!({
							"protocol": "aidash-runner/3",
							"pod": "pod",
							"claim": "claim",
							"pod_uid": "uid-1",
							"node": "node-1",
							"reused": false
						})
					}
					(1, "scripts/run") => {
						assert_eq!(body["operation_id"], json!(operation));
						assert_eq!(body["node"], auth.workspace_id.to_string());
						assert_eq!(body["run_id"], json!(SPACE));
						assert_eq!(body["scratch_space_id"], json!(SPACE));
						assert!(body.get("proxy_credential").is_none());
						assert_eq!(body["private_files"], true);
						json!({
							"operation_id":operation, "ok":false,
							"status":"running", "termination_confirmed":false
						})
					}
					(2, "commands/result") => {
						assert_eq!(asked(body), json!({"operation_id":operation}));
						json!({
							"operation_id":operation, "status":"completed",
							"scratch_space_id":SPACE, "run_id":SPACE
						})
					}
					(3, "scripts/stop") => {
						assert_eq!(
							asked(body),
							json!({
								"operation_id":operation, "scratch_space_id":SPACE, "run_id":SPACE
							})
						);
						json!({
							"operation_id": operation, "ok": true, "status": "completed", "output": 1,
							"image_digest": format!("sha256:{}", "a".repeat(64)),
							"termination_confirmed": true,
						})
					}
					other => panic!("unexpected call {other:?}"),
				};
				Json(value)
			}
		}),
	);
	let (_server, client, _keys) = serve(app).await;
	let sandbox = ScriptSandbox {
		runner: Arc::new(client),
		access: Arc::new(Access),
		example_seconds: NonZeroU32::MIN,
	};
	let version = ScriptVersion {
		tenant_id: Uuid::new_v4().into(),
		description: "Returns one".into(),
		id: Uuid::new_v4(),
		reference: QualifiedRef {
			id: "example".into(),
			version: "1.0.0".into(),
		},
		config: serde_json::from_value(json!({
			"language":"python","source":"print(1)","replay":"read_only",
			"input_schema":{"type":"object"},"output_schema":{"type":"integer"},
			"examples":[{"name":"one","input":{},"expected_output":1}]
		}))
		.unwrap(),
		artifacts: Vec::new(),
	};
	let call = ScriptCall {
		workspace_id: auth.workspace_id,
		caller: ScriptCaller::Run(auth),
		script_tool_id: version.id,
		idempotency_key: "script-call".into(),
		input: json!({}),
	};
	let mut request = ScriptRun {
		operation_id: operation,
		call: &call,
		version: &version,
		seconds: NonZeroU32::MIN,
		resumed: false,
	};
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			sandbox
				.runner
				.pod(&lease())
				.ensure(outside, "image", 1, None, "tenant-1")
				.await
				.unwrap();
			assert_eq!(
				sandbox
					.start_or_poll(outside, &request)
					.await
					.unwrap()
					.status,
				ScriptStatus::Running
			);
			request.resumed = true;
			let receipt = sandbox.start_or_poll(outside, &request).await.unwrap();
			receipt.check(operation).unwrap();
			assert_eq!(receipt.output, Some(json!(1)));
		},
	))
	.await;
	assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn stdio_trial_uploads_the_pinned_package_calls_once_and_fences_late_starts() {
	use aidash_application::{
		plugin_stdio::StdioSessions,
		ports::tools::{PluginServer, StdioPluginHost, StdioPluginSessions},
	};
	use aidash_domain::agent_plugin::{self, MCP_SCHEMA, McpServer, PLUGIN_SCHEMA, PluginFile};
	use aidash_runner_protocol::EgressCredential;
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use std::sync::{
		Arc,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	};

	struct Trial {
		scope: SessionScope,
		generation: AtomicU64,
	}
	#[async_trait::async_trait]
	impl PluginAccess for Trial {
		async fn admit(
			&self,
			_: &mut OutsideTx,
			scope: SessionScope,
			_: &PluginServer,
			action: PluginAction<'_>,
		) -> Result<(PodLease, Option<EgressCredential>)> {
			assert_eq!(scope, self.scope);
			if let PluginAction::Invoke(call) = action {
				assert_eq!(call.tool, "read");
				assert_eq!(call.operation_key, "trial-call");
				assert_eq!(call.arguments, &json!({"file":"a"}));
			}
			let pod_generation = NonZeroU64::new(self.generation.load(Ordering::SeqCst)).unwrap();
			Ok((
				PodLease {
					scope,
					pod_generation,
					..lease()
				},
				None,
			))
		}
	}

	let files = vec![
		PluginFile {
			path: "plugin.json".into(),
			bytes: serde_json::to_vec(&json!({"$schema":PLUGIN_SCHEMA,"name":"example"})).unwrap(),
		},
		PluginFile {
			path: "mcp.json".into(),
			bytes: serde_json::to_vec(&json!({
				"$schema": MCP_SCHEMA,
				"mcpServers": {"local": {"type":"stdio","command":"node","args":["server.js"]}}
			}))
			.unwrap(),
		},
		PluginFile {
			path: "server.js".into(),
			bytes: b"// local fixture".to_vec(),
		},
	];
	let plugin = agent_plugin::load(&files).unwrap();
	let (name, McpServer::Stdio(config)) = plugin.servers.into_iter().next().unwrap() else {
		panic!("expected stdio server")
	};
	let server = PluginServer {
		plugin: plugin.manifest.name,
		digest: plugin.digest,
		server: name,
	};
	let scope = SessionScope::Trial {
		place: lease().scope.place(),
		id: SPACE,
	};
	let calls = Arc::new(AtomicUsize::new(0));
	let seen = calls.clone();
	let app = Router::new().route(
		"/v3/tasks/{trial}/{*route}",
		post(
			move |Path((trial, route)): Path<(Uuid, String)>, Json(body): Json<Value>| {
				let seen = seen.clone();
				async move {
					assert_eq!(trial, SPACE);
					assert_eq!(body["placement"]["scratch_space_id"], json!(SPACE));
					let value = match (seen.fetch_add(1, Ordering::SeqCst), route.as_str()) {
						(0..=2, "files/write") => {
							let data = STANDARD.decode(body["data"].as_str().unwrap()).unwrap();
							assert!(
								body["path"]
									.as_str()
									.unwrap()
									.starts_with(&format!(".aidash/plugins/{SPACE}/"))
							);
							json!({"size":data.len()})
						}
						(3, "mcp/start") => {
							assert_eq!(body["run_id"], json!(SPACE));
							assert_eq!(
								body["plugin_data"],
								format!("/scratch/.aidash/plugin-data/{SPACE}/example")
							);
							assert_eq!(body["install"], "");
							json!({"operation_id": body["operation_id"]})
						}
						(n @ 4..=7, "mcp/call") => {
							let message = &body["message"];
							let result = match (n, message["method"].as_str().unwrap()) {
								(4, "initialize") | (5, "notifications/initialized") => json!({}),
								(6, "tools/list") => {
									json!({"tools":[{"name":"read","inputSchema":{"type":"object"}}]})
								}
								(7, "tools/call") => {
									assert_eq!(
										message["params"],
										json!({"name":"read","arguments":{"file":"a"}})
									);
									json!({"content":[]})
								}
								other => panic!("unexpected exchange {other:?}"),
							};
							json!({"ready":true,"message":{"jsonrpc":"2.0","id":message["id"],"result":result}})
						}
						(8, "commands/refuse") => json!({"refused":false,"status":"running"}),
						(9, "mcp/stop") => {
							json!({"operation_id":body["operation_id"],"status":"stopped"})
						}
						other => panic!("unexpected call {other:?}"),
					};
					Json(value)
				}
			},
		),
	);
	let (_server, client, _keys) = serve(app).await;
	let trial = Arc::new(Trial {
		scope,
		generation: AtomicU64::new(1),
	});
	let host = Arc::new(StdioHost::new(scope, files, Arc::new(client), trial.clone()).unwrap());
	let sessions = StdioSessions::bind(scope, host.clone());
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(
				host.admit(outside, lease().scope, &server, None)
					.await
					.is_err()
			);
			let mut other = server.clone();
			other.digest.push('a');
			assert!(host.admit(outside, scope, &other, None).await.is_err());
			let tools = sessions
				.list(outside, SPACE, &server, &config)
				.await
				.unwrap();
			trial.generation.store(2, Ordering::SeqCst);
			assert!(host.admit(outside, scope, &server, None).await.is_err());
			trial.generation.store(1, Ordering::SeqCst);
			let digest = agent_plugin::schema_digest(&tools[0].input_schema);
			sessions
				.call(
					outside,
					SPACE,
					&server,
					&config,
					"read",
					&digest,
					false,
					json!({"file":"a"}),
					"trial-call",
				)
				.await
				.unwrap();
			sessions.close(outside).await.unwrap();
			sessions.close(outside).await.unwrap();
		},
	))
	.await;
	assert_eq!(calls.load(Ordering::SeqCst), 10);
}

/// A trial of a Registry package has no Workspace, Task or generation. Its own ID stands for
/// each of them, so the Runner cannot take it for the Pod of a Run.
#[tokio::test]
async fn a_tenant_trial_ensures_and_releases_a_pod_under_its_own_identity() {
	use aidash_application::ports::tools::TrialPlace;
	let app = Router::new().route(
		&format!("/v3/tasks/{SPACE}/{{*call}}"),
		post(
			|Path(call): Path<String>, Json(body): Json<Value>| async move {
				let placement = &body["placement"];
				assert_eq!(placement["task_id"], json!(SPACE));
				assert_eq!(placement["scratch_space_id"], json!(SPACE));
				assert_eq!(placement["task_generation"], 1);
				assert_eq!(body["task_generation"], 1);
				Json(match call.as_str() {
					"pods/ensure" => {
						assert_eq!(body["image"], "image");
						assert_eq!(body["fresh"], true);
						assert_eq!(body["tenant_id"], "tenant-9");
						json!({
							"protocol": "aidash-runner/3",
							"pod": "pod",
							"claim": "claim",
							"pod_uid": "uid-9",
							"node": "node-9",
							"reused": false,
							"claim_uid": "uid"
						})
					}
					"layer/release" => {
						assert_eq!(body["claim_uid"], "uid");
						json!({"released":true})
					}
					other => panic!("unexpected call {other}"),
				})
			},
		),
	);
	let (_server, client, _keys) = serve(app).await;
	let lease = PodLease {
		scope: SessionScope::Trial {
			place: TrialPlace::Tenant(Uuid::from_u128(9).into()),
			id: SPACE,
		},
		..lease()
	};
	let client = client.pod(&lease);
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let receipt = client
				.ensure(outside, "image", 1, None, "tenant-9")
				.await
				.unwrap();
			assert_eq!(receipt.claim_uid.as_deref(), Some("uid"));
			client.release(outside, receipt.claim_uid).await.unwrap();
		},
	))
	.await;
}

/// A success status alone proves nothing: the reply has to say what was done.
#[tokio::test]
async fn a_reply_that_does_not_confirm_the_request_is_an_error() {
	let app = Router::new().route(
		&task_route("{*call}"),
		post(|Path(call): Path<String>| async move {
			Json(match call.as_str() {
				"pods/ensure" => {
					json!({
						"protocol": "aidash-runner/2",
						"pod": "pod",
						"claim": "claim",
						"pod_uid": "uid-1",
						"node": "node-1",
						"reused": false
					})
				}
				"pods/stop" => json!({"stopped":false}),
				other => panic!("unexpected call {other}"),
			})
		}),
	);
	let (_server, client, _keys) = serve(app).await;
	let lease = lease();
	let client = client.pod(&lease);
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let ensured = client.ensure(outside, "image", 1, None, "tenant-1").await;
			assert!(
				matches!(&ensured, Err(Error::Upstream(failure)) if failure.to_string() == "unexpected Pod or protocol"),
				"{ensured:?}"
			);
			let stopped = client.stop(outside, &SPACE.to_string()).await;
			assert!(
				matches!(&stopped, Err(Error::Upstream(failure)) if failure.to_string() == "Runner did not confirm stopped"),
				"{stopped:?}"
			);
		},
	))
	.await;
}

/// The caller drops a preview's hold after this, so neither another command's end nor a process
/// that may still run counts as the end of this one.
#[tokio::test]
async fn a_preview_stop_fails_unless_its_own_process_is_shown_to_have_ended() {
	let app = Router::new()
		.route(
			&task_route("previews/stop"),
			post(|Json(body): Json<Value>| async move {
				Json(match body["operation_id"].as_str().unwrap() {
					"mixed" => json!({"operation_id":"other","status":"stopped"}),
					id => json!({"operation_id":id,"status":"stopping"}),
				})
			}),
		)
		.route(
			&task_route("commands/result"),
			post(|Json(body): Json<Value>| async move {
				assert_eq!(asked(body), json!({"operation_id":"stuck"}));
				// The wait for this process passes while the Runner answers.
				tokio::time::pause();
				tokio::time::advance(Duration::from_secs(16)).await;
				tokio::time::resume();
				Json(json!({"operation_id":"stuck","status":"failed","stop_pending":true}))
			}),
		);
	let (_server, client, _keys) = serve(app).await;
	let lease = lease();
	let client = client.pod(&lease);
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mixed = client.preview_stop(outside, "mixed").await;
			assert!(
				matches!(&mixed, Err(Error::Conflict(message)) if message == "Runner answered a different command"),
				"{mixed:?}"
			);
			let stuck = client.preview_stop(outside, "stuck").await;
			assert!(
				matches!(&stuck, Err(Error::Upstream(failure)) if failure.to_string() == "termination unconfirmed"),
				"{stuck:?}"
			);
		},
	))
	.await;
}

/// A Person or Duty Script runs on a disposable Trial Pod whose 30 s lease must be renewed on
/// observe polls while running, and must not renew once the deadline has passed (H7).
#[tokio::test]
async fn trial_script_observe_renews_pod_lease_while_running_and_stops_when_renew_denied() {
	use crate::sandbox::{ScriptAccess, ScriptAction, ScriptSandbox};
	use aidash_application::{
		ports::tools::TrialPlace,
		script_tools::{
			ScriptCall, ScriptCaller, ScriptRun, ScriptRunner, ScriptStatus, ScriptVersion,
		},
	};
	use aidash_domain::registry::bindings::QualifiedRef;
	use aidash_runner_protocol::EgressCredential;
	use std::{
		num::NonZeroU32,
		sync::{
			Arc,
			atomic::{AtomicBool, AtomicUsize, Ordering},
		},
	};

	let workspace_id = Uuid::from_u128(0x1234).into();
	let person_id = Uuid::from_u128(0x5678).into();
	let operation_id = Uuid::new_v4();
	let allow_renew = Arc::new(AtomicBool::new(true));
	let renew_count = Arc::new(AtomicUsize::new(0));

	struct TrialAccess {
		workspace_id: aidash_domain::WorkspaceId,
		operation_id: Uuid,
		allow_renew: Arc<AtomicBool>,
	}
	#[async_trait::async_trait]
	impl ScriptAccess for TrialAccess {
		async fn admit(
			&self,
			_: &mut OutsideTx,
			_: &ScriptRun<'_>,
			action: ScriptAction,
		) -> Result<(PodLease, Option<EgressCredential>)> {
			if action == ScriptAction::Renew && !self.allow_renew.load(Ordering::SeqCst) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			Ok((
				PodLease {
					scope: SessionScope::Trial {
						place: TrialPlace::Workspace(self.workspace_id),
						id: self.operation_id,
					},
					pod_id: self.operation_id,
					..lease()
				},
				None,
			))
		}
	}

	let renews = renew_count.clone();
	let app = Router::new().route(
		&format!("/v3/tasks/{operation_id}/{{*route}}"),
		post(move |Path(route): Path<String>| {
			let renews = renews.clone();
			async move {
				Json(match route.as_str() {
					"commands/result" => json!({
						"operation_id": operation_id,
						"status": "running",
						"scratch_space_id": operation_id,
						"run_id": operation_id,
					}),
					"pods/renew" => {
						renews.fetch_add(1, Ordering::SeqCst);
						json!({"lease_expires_at": chrono::Utc::now().timestamp() + 30})
					}
					other => panic!("unexpected trial route {other}"),
				})
			}
		}),
	);
	let (_server, client, _keys) = serve(app).await;
	let sandbox = ScriptSandbox {
		runner: Arc::new(client),
		access: Arc::new(TrialAccess {
			workspace_id,
			operation_id,
			allow_renew: allow_renew.clone(),
		}),
		example_seconds: NonZeroU32::new(60).unwrap(),
	};
	let version = ScriptVersion {
		tenant_id: Uuid::from_u128(1).into(),
		id: Uuid::new_v4(),
		reference: QualifiedRef {
			id: "long".into(),
			version: "1.0.0".into(),
		},
		description: String::new(),
		config: serde_json::from_value(json!({
			"language": "python",
			"source": "print('{}')",
			"replay": "read_only",
			"declared_effects": [],
			"input_schema": {},
			"output_schema": {},
			"examples": [{"name": "smoke", "input": {}, "expected_output": {}}],
		}))
		.unwrap(),
		artifacts: vec![],
	};
	let call = ScriptCall {
		workspace_id,
		caller: ScriptCaller::Person(person_id),
		script_tool_id: version.id,
		idempotency_key: "trial-renew".into(),
		input: json!({}),
	};
	let poll = ScriptRun {
		operation_id,
		call: &call,
		version: &version,
		seconds: NonZeroU32::new(600).unwrap(),
		resumed: true,
	};
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let r1 = sandbox.start_or_poll(outside, &poll).await.unwrap();
			assert_eq!(r1.status, ScriptStatus::Running);
			assert_eq!(renew_count.load(Ordering::SeqCst), 1);

			// Once deadline passes (Renew refused), observe does not renew further.
			allow_renew.store(false, Ordering::SeqCst);
			let r2 = sandbox.start_or_poll(outside, &poll).await.unwrap();
			assert_eq!(r2.status, ScriptStatus::Running);
			assert_eq!(renew_count.load(Ordering::SeqCst), 1);
		},
	))
	.await;
}

#[tokio::test]
async fn execution_pod_s3_scratch_archive_fingerprint_packages_and_usage_round_trip() {
	use axum::http::HeaderMap;
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use std::sync::{Arc, Mutex};

	type ReceivedPut = Option<(Value, Vec<u8>)>;
	let received_put: Arc<Mutex<ReceivedPut>> = Arc::new(Mutex::new(None));
	let received_put_route = received_put.clone();
	let archive_bytes = b"\x1f\x8b\x08\x00fake-gzip-stream".to_vec();
	let archive_reply = archive_bytes.clone();
	let expected_facts = aidash_runner_protocol::task::ScratchArchiveFacts {
		sha256: "a".repeat(64),
		bytes: 42,
		fingerprint: "fp-123".into(),
		excluded: vec!["node_modules/".into()],
		excluded_more: 0,
	};
	let encoded_facts = STANDARD.encode(serde_json::to_vec(&expected_facts).unwrap());
	let fail_archive = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let fail_archive_route = fail_archive.clone();

	let app = Router::new()
		.route(
			&task_route("files/usage"),
			post(|| async { Json(json!({"bytes": 4096, "root_bytes": 16384})) }),
		)
		.route(
			&task_route("scratch/fingerprint"),
			post(|| async {
				Json(json!({
					"digest": "fp-123",
					"newest_change_unix": 1700000000,
					"bytes": 42,
					"open_writers": 0,
					"excluded": ["node_modules/"],
					"excluded_more": 0
				}))
			}),
		)
		.route(
			&task_route("packages"),
			post(|| async {
				Json(json!({
					"packages": [
						{"manager": "dpkg", "name": "curl", "version": "8.5.0", "source": "https://deb.debian.org/debian"}
					]
				}))
			}),
		)
		.route(
			&task_route("scratch/archive"),
			post(move || {
				let archive_reply = archive_reply.clone();
				let encoded_facts = encoded_facts.clone();
				let fail_archive_route = fail_archive_route.clone();
				async move {
					if fail_archive_route.load(std::sync::atomic::Ordering::SeqCst) {
						return (
							StatusCode::PAYLOAD_TOO_LARGE,
							Json(json!({
								"code": "scratch_archive_quota_exceeded",
								"message": "quota exceeded",
								"detail": {
									"kind": "quota_exceeded",
									"bytes": 2048,
									"limit": 1024,
									"largest": [["big.bin", 2048]]
								}
							})),
						)
							.into_response();
					}
					let mut response = Response::new(Body::from(archive_reply));
					response.headers_mut().insert(
						"x-aidash-archive-facts",
						encoded_facts.parse().unwrap(),
					);
					response
				}
			})
			.put(move |headers: HeaderMap, body: axum::body::Bytes| {
				let received_put_route = received_put_route.clone();
				async move {
					let raw = headers
						.get("x-aidash-task-request")
						.unwrap()
						.to_str()
						.unwrap();
					let envelope: Value =
						serde_json::from_slice(&STANDARD.decode(raw).unwrap()).unwrap();
					*received_put_route.lock().unwrap() = Some((envelope, body.to_vec()));
					Json(json!({"bytes": 42, "sha256": "b".repeat(64)}))
				}
			}),
		);
	let (_server, client, _keys) = serve(app).await;
	let lease = lease();
	let pod = client.pod(&lease);
	let dir = tempfile::tempdir().unwrap();
	let dest = dir.path().join("downloaded.tar.gz");

	OutsideTx::test_root(async |outside| {
		let usage = pod.scratch_usage(outside, SPACE).await.unwrap();
		assert_eq!(usage.bytes, 4096);
		assert_eq!(usage.root_bytes, 16384);

		let fp = pod.scratch_fingerprint(outside, 1 << 20).await.unwrap();
		assert_eq!(fp.digest, "fp-123");
		assert_eq!(fp.open_writers, Some(0));

		let pkgs = pod.packages(outside).await.unwrap();
		assert_eq!(pkgs.packages.len(), 1);
		assert_eq!(pkgs.packages[0].name, "curl");

		let downloaded = pod
			.scratch_archive_read(outside, 1 << 20, &dest)
			.await
			.unwrap();
		assert_eq!(downloaded.facts, expected_facts);
		assert_eq!(downloaded.compressed_bytes, archive_bytes.len() as u64);
		assert_eq!(std::fs::read(&dest).unwrap(), archive_bytes);

		let written = pod
			.scratch_archive_write(outside, 1 << 20, true, &dest)
			.await
			.unwrap();
		assert_eq!(written.bytes, 42);
		let (envelope, sent_bytes) = received_put.lock().unwrap().take().unwrap();
		assert_eq!(envelope["replace"], true);
		assert_eq!(sent_bytes, archive_bytes);

		// Typed scratch_archive_quota_exceeded refusal decodes into SaveFailureKind::QuotaExceeded.
		fail_archive.store(true, std::sync::atomic::Ordering::SeqCst);
		let refused = pod
			.scratch_archive_read(outside, 1024, &dir.path().join("refused.tar.gz"))
			.await
			.unwrap_err();
		let refusal = RunnerRefusal::of(&refused).unwrap();
		assert_eq!(
			refusal.scratch_save_failure(),
			Some(aidash_domain::SaveFailureKind::QuotaExceeded {
				bytes: 2048,
				limit: 1024,
				largest: vec![("big.bin".into(), 2048)],
			})
		);
	})
	.await;
}
