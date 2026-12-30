use super::*;
use aidash_application::ports::capabilities::execution_pod::{
	CommandRequest, ExecutionPodError, ExecutionPodErrorCode, ExecutionPodRuntime, McpCallRequest,
	RunStopReason, RunnerTimeout,
};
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
/// A route of the Task Pod that `fixture::task_pod` names.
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
        .route("/v1/health",get(||async{Json(json!({"route":"/v1/health"}))}))
 .route("/v1/activity",get(||async{Json(json!({"route":"/v1/activity"}))}))
 .route("/v1/allocations/receipts",get(||async{Json(json!({"route":"/v1/allocations/receipts"}))}))
 .route("/v1/allocations/{id}/ack",post(|Json(body):Json<Value>|async move{Json(body)}))
        .route(&task_route("commands/submit"), post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert!(!headers.contains_key("authorization"));
            assert_eq!(body["scratch_space_id"], json!(SPACE));
            assert_eq!(body["run_id"], "run-a");
            assert_eq!(body["background"], true);
            Json(json!({"operation_id":body["operation_id"],"scratch_space_id":SPACE,"run_id":"run-a","status":"queued","background":true}))
        }))
        .route(&task_route("pods/stop"), post(|| async { (StatusCode::CONFLICT, Json(json!({"code":"termination_unconfirmed","message":"guard unavailable"}))) }))
        .route(&task_route("pods/delete"), post(|Json(body): Json<Value>| async move {
            let valid = asked(body) == json!({"scratch_space_id":SPACE,"pod_generation":1});
            Json(json!({"gone":valid}))
        }))
        .route(&task_route("runs/cancel"), post(|Json(body): Json<Value>| async move {
            assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":"run-a"}));
            Json(json!({"cancelled_waiting":true}))
        }))
		.route(
			"/reply",
			post(|headers: HeaderMap, Json(body): Json<Value>| async move {
				Json(
					json!({"authorization":headers.contains_key("authorization"),"body":body}),
				)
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
		directory: None,
		placement: Some(fixture::task_pod(SPACE)),
		endpoint: keys.endpoint.clone(),
		tls: keys.tls(),
	};
	(server, client, keys)
}
#[tokio::test(start_paused = true)]
async fn pod_timeout_remains_a_transport_error_with_route_and_deadline() {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}", listener.local_addr().unwrap());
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
			&task_route("mcp/call"),
			post(|| async {
				Response::new(Body::from_stream(futures_util::stream::pending::<
					std::result::Result<axum::body::Bytes, std::io::Error>,
				>()))
			}),
		);
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap()
	}));
	let secure = fixture::Fixture::new(&endpoint).await;
	let client = RunnerHttp {
		directory: None,
		placement: Some(fixture::task_pod(SPACE)),
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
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
	let ExecutionPodError::Transport(Error::Port(source)) = error else {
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
					.request(outside, "POST", "/reply", Some(&json!({"revision":1})))
					.await
					.unwrap();
				keys.renew();
				let second = client
					.request(outside, "POST", "/reply", Some(&json!({"revision":2})))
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
mod legacy_reference;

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
					.request(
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
					error.runner_code().map(|code| code.as_str()),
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
					error.runner_code(),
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
				matches!(&reply, Err(Error::Runner(_) | Error::Upstream(_))),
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
				matches!(client.request(outside,"GET",&format!("/error/{status}"),None).await,Err(Error::Upstream(message)) if message.to_string()==format!("runner {status}: the reply has no refusal code"))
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
				matches!(client.request(outside,"GET","/redirect",None).await,Err(Error::Upstream(message)) if message.to_string()=="runner 307: the reply has no refusal code")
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
				client.request(outside, "GET", "/oversize", None).await,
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
		directory: None,
		placement: None,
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
		directory: None,
		placement: None,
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
	let request = CommandRequest {
		operation_id: "op".into(),
		scratch_space_id: SPACE.to_string(),
		run_id: "run-a".into(),
		code: aidash_application::ports::capabilities::execution_pod::CommandCode::Script(
			"sleep 10".into(),
		),
		expected_session_id: None,
		duty_thread_id: None,
		cwd: None,
		timeout_seconds: None,
		background: true,
		notify_on_exit: false,
		proxy_credential: None,
	};
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let accepted = client.execute(outside, &request).await.unwrap();
			assert_eq!(accepted.status, "queued");
			assert_eq!(accepted.run_id.as_deref(), Some("run-a"));
			client
				.cancel_waiting(outside, &SPACE.to_string(), "run-a")
				.await
				.unwrap();
			assert!(
				matches!(client.stop(outside, &SPACE.to_string()).await, Err(ExecutionPodError::Remote { code, message, .. }) if code == ExecutionPodErrorCode::TerminationUnconfirmed && message == "guard unavailable")
			);
			client.delete(outside, &SPACE.to_string()).await.unwrap();
		},
	))
	.await;
}

#[tokio::test]
async fn task_pod_calls_carry_process_credentials_and_file_bytes() {
	use aidash_application::ports::capabilities::execution_pod::{
		EgressCredential, FileWriteRequest, PythonStartRequest,
	};
	let app = Router::new()
		.route("/v1/health",get(||async{Json(json!({"route":"/v1/health"}))}))
 .route("/v1/activity",get(||async{Json(json!({"route":"/v1/activity"}))}))
 .route("/v1/allocations/receipts",get(||async{Json(json!({"route":"/v1/allocations/receipts"}))}))
 .route("/v1/allocations/{id}/ack",post(|Json(body):Json<Value>|async move{Json(body)}))
		.route(&task_route("python/start"), post(|Json(body): Json<Value>| async move {
			assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":"r","proxy_credential":"secret"}));
			Json(json!({"operation_id":"p","scratch_space_id":SPACE,"run_id":"r","socket_path":"/tmp/p"}))
		}))
		.route(&task_route("files/write"), post(|Json(body): Json<Value>| async move {
			assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":"r","path":"x","data":"AP8=","offset":0,"final":true,"mode":null}));
			Json(json!({"size":2}))
		}))
		.route(&task_route("runs/stop"), post(|Json(body): Json<Value>| async move {
			assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":"r","reason":"run_authority_revoked"}));
			Json(json!({"stopped":["p","left"]}))
		}));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/", listener.local_addr().unwrap());
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap()
	}));
	let secure = fixture::Fixture::new(&endpoint).await;
	let client = RunnerHttp {
		directory: None,
		placement: Some(fixture::task_pod(SPACE)),
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let session = client
				.python_start(
					outside,
					&PythonStartRequest {
						scratch_space_id: SPACE.to_string(),
						run_id: "r".into(),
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
						run_id: "r".into(),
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
						"r",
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
	use aidash_application::ports::capabilities::execution_pod::*;
	let app = Router::new()
 .route("/v1/health",get(||async{Json(json!({"route":"/v1/health"}))}))
 .route("/v1/activity",get(||async{Json(json!({"route":"/v1/activity"}))}))
 .route("/v1/allocations/receipts",get(||async{Json(json!({"route":"/v1/allocations/receipts"}))}))
 .route("/v1/allocations/{id}/ack",post(|Json(body):Json<Value>|async move{Json(body)})).route(&task_route("{*call}"), post(|Path(call): Path<String>, Json(body): Json<Value>| async move {
		let response = match call.as_str() {
			"commands/refuse" => { assert_eq!(asked(body), json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":"r"})); json!({"refused":false,"status":"running"}) },
			"background/log" => { assert_eq!(asked(body), json!({"operation_id":"op","stream":"stderr","offset":null,"limit":4})); json!({"data":"AP8=","next_offset":2,"eof":true,"size":2}) },
			"files/read" => { assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"path":"a","offset":1,"limit":4})); json!({"data":"/w==","size":2,"next_offset":2,"eof":true}) },
			"files/search" => { assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"pattern":"needle","path":null,"glob":null,"regex":false,"max_results":5,"after":{"path":"a","line":1},"seconds":5})); json!({"matches":[{"path":"a","line":2,"text":"needle"}],"truncated":true,"next":{"path":"a","line":2}}) },
			"files/patch" => { assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"run_id":"r","patch":"patch","claim_id":uuid::Uuid::nil(),"apply":true,"claim_uid":"volume-1"})); json!({"changed":["a"]}) },
			"files/manifest" => { assert_eq!(asked(body), json!({"scratch_space_id":SPACE,"root":".","ignore_files":[".gitignore"],"exclude":[],"include":[],"max_files":4})); json!({"files":[{"path":"a","size":2,"sha256":"digest"}],"skipped_symlinks":["b"],"truncated":false}) },
			"previews/start" => { assert_eq!(asked(body), json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":"r","code":"serve","port":8080,"proxy_credential":"secret"})); json!({"operation_id":"op","address":"10.0.0.1:8080"}) },
			// A stop answers as soon as it signals; the end shows in the result.
			"previews/stop" | "mcp/stop" => { assert_eq!(asked(body), json!({"operation_id":"op"})); json!({"operation_id":"op","status":"stopping"}) },
			"commands/result" => { assert_eq!(asked(body), json!({"operation_id":"op"})); json!({"operation_id":"op","status":"stopped"}) },
			"mcp/start" => { assert_eq!(asked(body), json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":"r","install":"","command":["server"],"env":{"MODE":"test"},"plugin_data":"data","proxy_credential":"secret"})); json!({"operation_id":"op"}) },
			"mcp/call" => { assert_eq!(asked(body), json!({"operation_id":"op","message":{"jsonrpc":"2.0","id":1},"timeout_seconds":3})); json!({"message":{"jsonrpc":"2.0","id":1,"result":{}}}) },
			other => panic!("unexpected call {other}"),
		}; Json(response)
	}));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/", listener.local_addr().unwrap());
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap()
	}));
	let secure = fixture::Fixture::new(&endpoint).await;
	let client = RunnerHttp {
		directory: None,
		placement: Some(fixture::task_pod(SPACE)),
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let log: LogRequest = serde_json::from_value(
				json!({"operation_id":"op","stream":"stderr","offset":null,"limit":4}),
			)
			.unwrap();
			assert_eq!(client.background_log(outside, &log).await.unwrap().data, "AP8=");
			assert_eq!(
				client.refuse_command(outside, "op", &SPACE.to_string(), "r").await.unwrap(),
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
			let patch: FilePatchRequest = serde_json::from_value(json!({"scratch_space_id":SPACE,"run_id":"r","patch":"patch","claim_id":uuid::Uuid::nil(),"apply":true,"claim_uid":"volume-1"})).unwrap();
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
			let preview: PreviewStartRequest = serde_json::from_value(json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":"r","code":"serve","cwd":null,"port":8080,"proxy_credential":"secret"})).unwrap();
			assert_eq!(
				client.preview_start(outside, &preview).await.unwrap().address,
				"10.0.0.1:8080"
			);
			client.preview_stop(outside, "op").await.unwrap();
			let mcp: McpStartRequest = serde_json::from_value(json!({"operation_id":"op","scratch_space_id":SPACE,"run_id":"r","install":"","command":["server"],"env":{"MODE":"test"},"plugin_data":"data","proxy_credential":"secret"})).unwrap();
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
async fn a_task_pod_call_without_a_task_pod_is_not_sent() {
	let (_server, mut client, keys) = fixture().await;
	client.placement = None;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(matches!(
				client.result(outside, "op").await,
				Err(ExecutionPodError::Transport(Error::Invalid(_)))
			));
		},
	))
	.await;
	assert!(keys.peers().is_empty());
}

#[tokio::test]
async fn prune_reports_a_missing_layer_volume_as_already_gone() {
	use aidash_application::scratch::space_base::TaskPlacement;
	use aidash_domain::scratch::execution_pod::ExecutionFence;
	use std::num::NonZeroU64;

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
			"/v3/tasks/00000000-0000-0000-0000-000000000000/layer/prune-chunk",
			post(|| async { Json(json!(true)) }),
		)
		.route(
			"/v3/tasks/00000000-0000-0000-0000-000000000000/layer/prune",
			post(|| async {
				(
					StatusCode::CONFLICT,
					Json(
						json!({"code":"layer_gone","message":"Task Layer volume no longer exists"}),
					),
				)
			}),
		);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}", listener.local_addr().unwrap());
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap()
	}));
	let secure = fixture::Fixture::new(&endpoint).await;
	let client = RunnerHttp {
		directory: None,
		placement: None,
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
	let placement = TaskPlacement {
		fence: ExecutionFence {
			pod_id: uuid::Uuid::nil(),
			pod_generation: NonZeroU64::new(1).unwrap(),
			task_id: uuid::Uuid::nil(),
			task_generation: NonZeroU64::new(1).unwrap(),
		},
		scratch_space_id: uuid::Uuid::nil(),
		layer_id: uuid::Uuid::nil(),
		reservation: None,
		base_manifest: "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e4c7a1c11a0a5f2a7a8f7c9".into(),
		patch: None,
		inherited: None,
		manifest_bytes: 2,
		capacity: aidash_domain::scratch::execution_pod::PodCapacity::default(),
	};
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(
				!client
					.prune_layer(outside, &placement, &json!({}))
					.await
					.unwrap()
			);
		},
	))
	.await;
}

fn test_placement() -> aidash_application::scratch::space_base::TaskPlacement {
	use aidash_application::scratch::space_base::TaskPlacement;
	use aidash_domain::scratch::execution_pod::ExecutionFence;
	use std::num::NonZeroU64;
	TaskPlacement {
		fence: ExecutionFence {
			pod_id: uuid::Uuid::nil(),
			pod_generation: NonZeroU64::new(1).unwrap(),
			task_id: uuid::Uuid::nil(),
			task_generation: NonZeroU64::new(1).unwrap(),
		},
		scratch_space_id: uuid::Uuid::nil(),
		layer_id: uuid::Uuid::nil(),
		reservation: None,
		base_manifest: "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e4c7a1c11a0a5f2a7a8f7c9".into(),
		patch: None,
		inherited: None,
		manifest_bytes: 2,
		capacity: aidash_domain::scratch::execution_pod::PodCapacity::default(),
	}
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
		"/v3/tasks/00000000-0000-0000-0000-000000000000/layer/checkpoint",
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
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/", listener.local_addr().unwrap());
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap()
	}));
	let secure = fixture::Fixture::new(&endpoint).await;
	let client = RunnerHttp {
		directory: None,
		placement: None,
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
	let placement = test_placement();
	static CHECKS: AtomicUsize = AtomicUsize::new(0);
	static SIMULATED_OPEN_TX: AtomicUsize = AtomicUsize::new(0);
	fn check_no_tx(_: &'static str) {
		CHECKS.fetch_add(1, Ordering::SeqCst);
		assert_eq!(SIMULATED_OPEN_TX.load(Ordering::SeqCst), 0);
	}
	CHECKS.store(0, Ordering::SeqCst);
	SIMULATED_OPEN_TX.store(0, Ordering::SeqCst);
	let body = json!({"stint_id": uuid::Uuid::nil()});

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
			let mut stream = client
				.snapshot_stream(outside, &body, &placement)
				.await
				.unwrap();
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
		"/v3/tasks/00000000-0000-0000-0000-000000000000/layer/checkpoint",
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
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/", listener.local_addr().unwrap());
	let _server = Server(tokio::spawn(async move {
		axum::serve(listener, app).await.unwrap()
	}));
	let secure = fixture::Fixture::new(&endpoint).await;
	let client = RunnerHttp {
		directory: None,
		placement: None,
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
	let placement = test_placement();
	let body = json!({"stint_id": uuid::Uuid::nil()});

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut stream = client
				.snapshot_stream(outside, &body, &placement)
				.await
				.unwrap();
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
	for path in ["/v2/document-jobs", "/v2/journal-eval/sessions/one/query"] {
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
	use aidash_application::ports::capabilities::runner::layer_release;
	let binding = fixture::task_pod(SPACE).placement;
	let body = layer_release(SPACE, Some("claim-a"), binding.fence.task_generation);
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
						.lifecycle_call(outside, "/v2/layer/release", &body, &binding)
						.await
				},
			))
			.await;
		assert_eq!(result.is_ok(), confirmed, "{reply}: {result:?}");
	}
}
