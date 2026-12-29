//! Record the JSON arriving at the Runner after placement and TLS transport.
use super::*;
use crate::runner::{BoundTaskPod, fixture};
use aidash_application::ports::capabilities::runner::{
	allocation_ack, allocation_acknowledged, ensure_pod, expand_volume, external_job,
	layer_release, layer_snapshot, legacy_purge, pod_lifecycle, retire_warm_pod, stint_snapshot,
	warm_pod,
};
use aidash_application::{
	OutsideTx,
	ports::{blob_store::memory::MemoryBlobStore, capabilities::runner::RunnerTransport},
	scratch::space_base::TaskPlacement,
};
use aidash_domain::scratch::lifecycle::CheckpointKey;
use aidash_runner_protocol::canonical::canonical_json;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, extract::OriginalUri, routing::post};
use std::num::NonZeroU64;
use std::{
	collections::VecDeque,
	path::PathBuf,
	sync::{Arc, Mutex},
};
use uuid::Uuid;

fn fixtures() -> PathBuf {
	PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../runner/fixtures")
}

#[tokio::test]
async fn server_requests() {
	OutsideTx::with_owner(OutsideTx::with_root(|_| {}, async |outside| {
	let captured = Arc::new(Mutex::new(Vec::new()));
	let sink = captured.clone();
	let responses = Arc::new(load("runner-responses.json"));
	// Scenario IDs of the requests the next client calls send, in order.
	let expected = Arc::new(Mutex::new(VecDeque::new()));
	let expect = |scenarios: &[&'static str]| expected.lock().unwrap().extend(scenarios);
	let scenarios = expected.clone();
	let app = Router::new().route(
		"/{*path}",
		post(
			move |OriginalUri(uri): OriginalUri, Json(mut body): Json<Value>| {
				let sink = sink.clone();
				let responses = responses.clone();
				let scenarios = scenarios.clone();
				async move {
					let path = uri.path();
					if path.starts_with("/v3/tasks/") {
						let deadline = body["lease_expires_at"].as_i64().unwrap();
						assert!((0..=31).contains(&(deadline - chrono::Utc::now().timestamp())));
						body["lease_expires_at"] = json!(1800000030);
					}
					let scenario: &str = scenarios
						.lock()
						.unwrap()
						.pop_front()
						.unwrap_or_else(|| panic!("no scenario names the request to {path}"));
					let mut request = json!({"scenario":scenario,"path":path,"body":body});
					request.sort_all_objects();
					sink.lock().unwrap().push(request);
					let reply = case(&responses, scenario);
					assert_eq!(reply["path"], path, "{scenario}");
					reply_with(reply)
				}
			},
		),
	);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}", listener.local_addr().unwrap());
	let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let secure = fixture::Fixture::new(&endpoint).await;
	let id = Uuid::from_u128;
	let s = id(1).to_string();
	let r = id(2).to_string();
	let op = id(3).to_string();
	let binding: TaskPlacement = serde_json::from_value(json!({
		"scratch_space_id":s,"task_id":id(4),"pod_id":id(5),"layer_id":id(6),
		"task_generation":1,"pod_generation":1,"manifest_bytes":2,
		"base_manifest":"44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
		"capacity":{"cpu_millis":1000,"memory_bytes":2147483648_u64,"storage_bytes":10737418240_u64}
	}))
	.unwrap();
	let client = RunnerHttp {
		directory: None,
		placement: Some(BoundTaskPod {
			placement: binding.clone(),
			tenant: "fixture".into(),
			blobs: Arc::new(MemoryBlobStore::default()),
		}),
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
	let mut settings: ExecutionPodSettings = serde_json::from_value(json!({
		"scratch_space_id":s, "image":format!("test/image@sha256:{}","a".repeat(64)),
		"command_slots":2, "cpu":1, "memory_bytes":2147483648_u64,
		"capacity_bytes":10737418240_u64, "docker_enabled":false
	}))
	.unwrap();
	settings.use_task_placement(&binding);
	// The empty Space Base exercises real staging without uploading blobs.
	expect(&["pod_ensure"]);
	client.ensure(outside, &settings).await.unwrap();
	let mut cmd: CommandRequest = serde_json::from_value(
		json!({"scratch_space_id":s,"run_id":r,"operation_id":op,"code":"echo ok","timeout_seconds":5}),
	)
	.unwrap();
	expect(&["command_submit", "command_result"]);
	client.execute(outside, &cmd).await.unwrap();
	client.result(outside, &op).await.unwrap();
	cmd.proxy_credential = Some(EgressCredential("fixture".into()));
	expect(&["command_submit_rotated_credential"]);
	client.execute(outside, &cmd).await.unwrap();
	macro_rules! send {
		($method:ident, $body:expr) => {{
			let request = serde_json::from_value($body).unwrap();
			expect(&[stringify!($method)]);
			client.$method(outside, &request).await.unwrap()
		}};
	}
	send!(
		file_write,
		json!({
			"scratch_space_id":s,
			"run_id":r,
			"path":"bin",
			"data":"AP8=",
			"offset":0,
			"final":true
		})
	);
	send!(
		file_read,
		json!({
			"scratch_space_id":s,
			"path":"bin",
			"offset":0,
			"limit":4
		})
	);
	send!(
		file_patch,
		json!({
			"scratch_space_id":s,
			"run_id":r,
			"claim_id":id(7),
			"apply":true,
			"claim_uid":id(21),
			"patch":"*** Begin Patch\n*** Add File: a\n+needle\n*** End Patch"
		})
	);
	send!(
		file_manifest,
		json!({
			"scratch_space_id":s,
			"root":".",
			"ignore_files":[],
			"exclude":[],
			"include":[],
			"max_files":4
		})
	);
	send!(
		file_search,
		json!({
			"scratch_space_id":s,
			"pattern":"needle",
			"regex":false,
			"seconds":5,
			"max_results":5
		})
	);
	send!(
		preview_start,
		json!({
			"scratch_space_id":s,
			"operation_id":id(8),
			"run_id":r,
			"code":"serve",
			"port":8080,
			"proxy_credential":"fixture"
		})
	);
	expect(&["preview_stop"]);
	client.preview_stop(outside, &id(8).to_string()).await.unwrap();
	send!(
		python_start,
		json!({
			"scratch_space_id":s,
			"run_id":r,
			"proxy_credential":"fixture"
		})
	);
	cmd.operation_id = id(9).to_string();
	cmd.code = aidash_runner_protocol::CommandCode::Script("print(1)".into());
	expect(&["python_cell"]);
	client.python_cell(outside, &cmd).await.unwrap();
	expect(&["python_stop"]);
	client.python_stop(outside, &s, &r).await.unwrap();
	send!(
		mcp_start,
		json!({
			"operation_id":id(10),
			"scratch_space_id":s,
			"run_id":r,
			"install":"",
			"command":["server"],
			"env":{},
			"plugin_data":"data",
			"proxy_credential":"fixture"
		})
	);
	send!(
		mcp_call,
		json!({
			"operation_id":id(10),
			"message":{"jsonrpc":"2.0", "id":1, "method":"tools/list"},
			"timeout_seconds":3
		})
	);
	expect(&["mcp_stop"]);
	client.mcp_stop(outside, &id(10).to_string()).await.unwrap();
	send!(
		browser_start,
		json!({
			"operation_id":id(11),
			"scratch_space_id":s,
			"run_id":r,
			"proxy_credential":"fixture"
		})
	);
	send!(
		browser_call,
		json!({
			"run_id":r,
			"tool":"browser_snapshot",
			"arguments":{}
		})
	);
	expect(&["browser_state"]);
	client.browser_state(outside, &r).await.unwrap();
	expect(&["browser_stop"]);
	client.browser_stop(outside, &r).await.unwrap();
	// The payload tests of the Runner and its launcher read the same requests.
	let scripts = load("script-launch.json");
	let run: script::ScriptRun = serde_json::from_value(scripts["run"].clone()).unwrap();
	expect(&["script_run"]);
	let ended = client.script_run(outside, &run).await.unwrap();
	assert_eq!(ended.check(run.operation_id), Ok(()));
	expect(&["script_stop"]);
	let stopped = client
		.script_stop(outside, &script::ScriptStop {
			operation_id: run.operation_id,
			scratch_space_id: run.scratch_space_id,
			run_id: run.run_id,
		})
		.await
		.unwrap();
	assert_eq!(stopped.status, script::ScriptStatus::Cancelled);
	// The server outbox's Task Layer lifecycle commands (#1731).
	let one = NonZeroU64::MIN;
	let claim = id(21).to_string();
	expect(&["layer_quiesce"]);
	assert!(client.quiesce_layer(outside, &binding).await.unwrap());
	let mut archive = Vec::new();
	expect(&["layer_checkpoint_final", "layer_checkpoint_stint"]);
	for body in [
		layer_snapshot(
			&CheckpointKey::Final(one),
			Some(claim.as_str()),
			one,
			None::<Uuid>,
			None::<Uuid>,
		),
		stint_snapshot(id(12), Some(claim.as_str())),
	] {
		let mut reader = client.snapshot_stream(outside, &body, &binding).await.unwrap();
		archive.clear();
		tokio::io::copy(&mut reader, &mut archive).await.unwrap();
		assert_eq!(archive.len(), 10240, "an empty tar archive");
	}
	expect(&[
		"layer_prune_chunk",
		"layer_prune_chunk_complete",
		"layer_prune",
	]);
	client.prune_layer(outside, &binding, &json!({})).await.unwrap();
	expect(&["pod_stop", "pod_delete"]);
	for (path, key) in [("/v2/pods/stop", "stopped"), ("/v2/pods/delete", "gone")] {
		let reply = client
			.lifecycle_call(outside, path, &pod_lifecycle(id(1), one), &binding)
			.await
			.unwrap();
		assert_eq!(reply[key], true);
	}
	expect(&["layer_release"]);
	client
		.lifecycle_call(outside,
			"/v2/layer/release",
			&layer_release(id(1), Some(claim.as_str()), one),
			&binding,
		)
		.await
		.unwrap();
	// EnsurePod last: its Pod would make the stops above wait for the node guard.
	// A stopped generation never starts again, so the outbox asks for the next.
	let two = one.saturating_add(1);
	let mut next: Value = serde_json::to_value(&binding).unwrap();
	next["pod_generation"] = json!(two);
	let restarted = RunnerHttp {
		directory: None,
		placement: Some(BoundTaskPod {
			placement: serde_json::from_value(next).unwrap(),
			tenant: "fixture".into(),
			blobs: Arc::new(MemoryBlobStore::default()),
		}),
		endpoint: secure.endpoint.clone(),
		tls: secure.tls(),
	};
	expect(&["pod_ensure_next_generation"]);
	restarted
		.ensure_at_placement(outside,
			&ensure_pod(
				serde_json::to_value(&settings).unwrap(),
				two,
				one,
				Some(claim.as_str()),
				None,
				true,
			)
			.unwrap(),
		)
		.await
		.unwrap();
	// The pool the Runner derives from the fixture's bound volume.
	let pool = "::cluster:8cd4c2cb6c6237fb";
	expect(&["volume_expand"]);
	client
		.request(outside,
			"POST",
			"/v3/task-pods/expand",
			Some(&expand_volume(id(5), two, id(6), &claim, pool, 20 << 30)),
		)
		.await
		.unwrap();
	expect(&["warm_pod_ensure", "warm_pod_retire"]);
	for body in [
		warm_pod(id(22), 1, id(1), &settings),
		retire_warm_pod(id(22), 1, id(1)),
	] {
		client
			.request(outside, "POST", "/v3/task-pool/reconcile", Some(&body))
			.await
			.unwrap();
	}
	// The permanent allocation acknowledgement (ADR 0237) retires the listed receipt.
	let listed = load("runner-responses.json");
	let receipt: aidash_application::ports::capabilities::pod_usage::AllocationReceipt =
		serde_json::from_value(
			serde_json::from_str::<Value>(
				case(&listed, "allocation_receipts")["wire"]
					.as_str()
					.unwrap(),
			)
			.unwrap()["receipts"][0]
				.clone(),
		)
		.unwrap();
	expect(&["allocation_ack"]);
	let ack = client
		.request(outside,
			"POST",
			&format!("/v1/allocations/{}/ack", receipt.allocation_id),
			Some(&allocation_ack(&receipt)),
		)
		.await
		.unwrap();
	assert!(allocation_acknowledged(&receipt, &ack));
	expect(&["legacy_space_purge"]);
	client
		.request(outside,
			"POST",
			"/v3/legacy-spaces/purge",
			Some(&legacy_purge(id(1))),
		)
		.await
		.unwrap();
	let input = json!({
		"profile_id": "b".repeat(64),
		"job": {
			"harness": aidash_domain::external_agent::Harness::Codex,
			"timeout_seconds": 5,
			"request": {"operation": "prompt", "text": "Read README", "model": null}
		}
	});
	expect(&["external_agent_job"]);
	client
		.request(outside,
			"POST",
			aidash_domain::external_agent::JOBS_PATH,
			Some(&external_job(id(14), &input)),
		)
		.await
		.unwrap();
	use aidash_application::capabilities::journal_query::runner::{Cell, create, submit};
	let instance = id(16).to_string();
	expect(&["journal_session"]);
	let session = create(outside, &client, id(2), &instance).await.unwrap();
	assert_eq!(session, id(31));
	expect(&["journal_query"]);
	submit(
		outside,
		&client,
		&Cell {
			operation: id(32),
			area: id(2),
			session,
			runner_instance: &instance,
			epoch: 1,
			tenant: "fixture",
			code: "journal()",
			seconds: 10,
			export: b"a",
		}
		.prepare(),
	)
	.await
	.unwrap();
	use aidash_runner_protocol::isolated::*;
	let job = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: id(33),
		usage_tenant: "fixture".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: 1,
			digest: "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb".into(),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: "YQ==".into(),
		}),
		seconds: 10.try_into().unwrap(),
		output_bytes: 1024.try_into().unwrap(),
		disk_bytes: 4096.try_into().unwrap(),
		release_on_ack: false,
	};
	expect(&["document_job"]);
	let reply = client
		.request(outside, "POST", "/v2/document-jobs", Some(&json!(job)))
		.await
		.unwrap();
	assert_eq!(
		serde_json::from_value::<IsolatedReceipt>(reply)
			.unwrap()
			.operation_id,
		id(33)
	);
	let test: script::ScriptTest = serde_json::from_value(scripts["test"].clone()).unwrap();
	expect(&["script_test"]);
	let tested = aidash_application::script_tools::run_test(outside, &client, &test)
		.await
		.unwrap();
	assert_eq!(tested.output, Some(Value::Null));
	server.abort();
	assert!(
		expected.lock().unwrap().is_empty(),
		"a scenario sent no request"
	);
	let path = fixtures().join("server-requests.json");
	let bytes = serde_json::to_string_pretty(&*captured.lock().unwrap()).unwrap() + "\n";
	if std::env::var("UPDATE_RUNNER_FIXTURES").as_deref() == Ok("1") {
		std::fs::write(&path, &bytes).unwrap();
	}
	assert_eq!(
		std::fs::read_to_string(path).unwrap(),
		bytes,
		"regenerate with UPDATE_RUNNER_FIXTURES=1 cargo test -p aidash-integrations --lib runner::execution_pod::contracts::server_requests"
	);
	})).await;
}

/// The one fixture case a scenario ID names.
fn case<'a>(cases: &'a Value, scenario: &str) -> &'a Value {
	let mut found = cases
		.as_array()
		.unwrap()
		.iter()
		.filter(|case| case["scenario"] == scenario);
	let case = found
		.next()
		.unwrap_or_else(|| panic!("no fixture for {scenario}"));
	assert!(found.next().is_none(), "{scenario} is not unique");
	case
}

/// A JSON body, or the bytes of a streamed Task Layer archive.
fn reply_with(reply: &Value) -> Response {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	match reply["stream"].as_str() {
		Some(data) => (
			[(axum::http::header::CONTENT_TYPE, "application/x-tar")],
			STANDARD.decode(data).unwrap(),
		)
			.into_response(),
		None => Json(serde_json::from_str::<Value>(reply["wire"].as_str().unwrap()).unwrap())
			.into_response(),
	}
}

fn load(name: &str) -> Value {
	serde_json::from_slice(&std::fs::read(fixtures().join(name)).unwrap()).unwrap()
}

#[test]
fn wire_parity() {
	use aidash_runner_proof::{allocation_digest, request_identity, sign_receipt};
	let vectors = load("wire-parity-golden.json");
	let identities = vectors["identities"].as_array().unwrap();
	assert_eq!(identities.len(), 4);
	for case in identities {
		let mut request = case["request"].clone();
		request.as_object_mut().unwrap().remove("proxy_credential");
		let wire = canonical_json(&request, true);
		assert_eq!(wire, case["wire"]);
		assert_eq!(request_identity(&case["request"]), case["sha256"]);
	}
	let proofs = vectors["proofs"].as_array().unwrap();
	assert_eq!(
		proofs.len(),
		load("helper-protocol-receipts.json")
			.as_array()
			.unwrap()
			.len()
	);
	for case in proofs {
		let wire = canonical_json(&case["result"], true);
		assert_eq!(wire, case["wire"]);
		let key = case["key"].as_str().unwrap().as_bytes();
		assert_eq!(sign_receipt(&case["result"], key), case["auth"]);
	}
	let allocation = &vectors["allocation"];
	let wire = canonical_json(&allocation["receipt"], false);
	assert_eq!(wire, allocation["wire"]);
	assert_eq!(
		allocation_digest(&allocation["receipt"]),
		allocation["sha256"]
	);
	let journal = &vectors["journal"];
	let saved = canonical_json(&journal["record"], true);
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("record.json");
	std::fs::write(&path, &saved).unwrap();
	assert_eq!(saved, journal["wire"]);
	assert_eq!(
		serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap(),
		journal["record"]
	);
}

#[test]
fn runner_responses() {
	use aidash_application::ports::capabilities::pod_usage::AllocationReceipt;
	use aidash_domain::capabilities::operations::runner::HealthProfile;
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let cases = load("runner-responses.json");
	let mut terminal = Vec::new();
	let mut errors = Vec::new();
	let mut receipts = Vec::new();
	let mut acknowledged = 0;
	let mut snapshots = 0;
	let mut polls = Vec::new();
	for case in cases.as_array().unwrap() {
		let path = case["path"].as_str().unwrap();
		if let Some(archive) = case["stream"].as_str() {
			// A streamed snapshot of a volume that never bound: the empty archive.
			assert!(path.ends_with("/layer/checkpoint"), "{path}");
			assert_eq!(STANDARD.decode(archive).unwrap(), [0; 10240]);
			snapshots += 1;
			continue;
		}
		let wire = case["wire"].as_str().unwrap();
		let value: Value = serde_json::from_str(wire).unwrap();
		if case["status"] == 409 {
			assert_eq!(value["message"], "example");
			errors.push(ExecutionPodErrorCode::from(value["code"].as_str().unwrap()));
			continue;
		}
		assert_eq!(case["status"], 200);
		// Session and file DTOs also pass through RunnerHttp in server_requests.
		let route = if path.starts_with("/v3/tasks/") {
			path.splitn(5, '/').last().unwrap()
		} else {
			path
		};
		match route {
			"/v2/journal-eval/sessions" => assert_eq!(
				serde_json::from_str::<aidash_runner_protocol::JournalSession>(wire)
					.unwrap()
					.session_id,
				Uuid::from_u128(31)
			),
			path if path.ends_with("/query") || path == "/v2/document-jobs" => assert_eq!(
				serde_json::from_str::<aidash_runner_protocol::IsolatedReceipt>(wire)
					.unwrap()
					.status,
				"accepted"
			),
			"/v1/health" => assert!(
				HealthProfile {
					image: "runner".into(),
					runtime_class: "runsc".into(),
					cpu: 2,
					memory_bytes: 2 << 30,
					processes: 128,
					working_bytes: 4096,
					temporary_bytes: 4096
				}
				.matches(&value, true)
			),
			"/v3/health" => {
				assert_eq!(value["protocol"], "aidash-runner/3");
				assert_eq!(value["verified"], true);
			}
			"/v1/activity" => {
				assert_eq!(value["counts"]["runner"], 0);
				assert_eq!(value["busy"], false);
			}
			"/v1/allocations/receipts" => {
				let page: Vec<AllocationReceipt> =
					serde_json::from_value(value["receipts"].clone()).unwrap();
				match (receipts.as_slice(), page.as_slice()) {
					([], [receipt]) => assert_eq!(
						receipt.digest,
						load("wire-parity-golden.json")["allocation"]["sha256"]
					),
					// Listed again after the acknowledgement: the receipt is retired.
					([_], []) => assert_eq!(acknowledged, 1),
					other => panic!("unexpected receipt pages {other:?}"),
				}
				receipts.extend(page);
			}
			ack if ack.starts_with("/v1/allocations/") && ack.ends_with("/ack") => {
				let receipt = receipts.first().unwrap();
				assert!(allocation_acknowledged(receipt, &value));
				let mut stale = value.clone();
				stale["digest"] = json!("0".repeat(64));
				assert!(!allocation_acknowledged(receipt, &stale));
				acknowledged += 1;
			}
			"/v3/task-pods/observations" => polls.push(value),
			"/v3/task-pods/expand" => {
				assert_eq!(value["generation"], 2);
				assert_eq!(value["requested_bytes"], 20_u64 << 30);
			}
			"/v3/task-pool/reconcile" => {
				assert!(value["accepted"] == true || value["retired"] == true)
			}
			"/v3/external-agent-jobs" => assert_eq!(value["status"], "accepted"),
			"pods/ensure" => assert_eq!(
				serde_json::from_str::<PodReceipt>(wire).unwrap().protocol,
				"aidash-runner/3"
			),
			"commands/result" | "commands/submit" | "python/cell" | "previews/stop"
			| "mcp/stop" => {
				let result: CommandResult = serde_json::from_str(wire).unwrap();
				if route == "commands/result" {
					match result.status.as_str() {
						"completed" => {
							assert_eq!(STANDARD.decode(result.stdout.unwrap()).unwrap(), [0, 255])
						}
						"interrupted" => assert_eq!(result.outcome.as_deref(), Some("unknown")),
						"failed" => {
							assert_eq!(result.error_code.as_deref(), Some("startup_failed"))
						}
						"timed_out" => assert_eq!(result.stop_reason.as_deref(), Some("timeout")),
						"running" => continue,
						other => panic!("unexpected result {other}"),
					}
					terminal.push(result.status);
				}
			}
			"scripts/run" | "scripts/stop" | "/v2/script-tests" => {
				let receipt: script::ScriptReceipt = serde_json::from_str(wire).unwrap();
				assert_eq!(receipt.check(receipt.operation_id), Ok(()));
				assert_eq!(receipt.ok, route != "scripts/stop");
			}
			"layer/quiesce" => assert_eq!(value["quiescent"], true),
			"layer/release" => assert_eq!(value["released"], true),
			"layer/prune-chunk" | "layer/prune" => assert_eq!(value, true),
			// Under ADR 0278, non-destructive quiesce leaves the Pod alive until
			// `pods/stop` ends it (`stopped: true`), after which `pods/delete`
			// observes it already absent (`gone: true`).
			"pods/stop" => assert!(value["stopped"] == true || value["gone"] == true),
			"pods/delete" => assert!(value["deleted"] == true || value["gone"] == true),
			"/v3/legacy-spaces/purge" => assert_eq!(value["deleted"], true),
			"python/stop" => assert_eq!(value["stopped"], json!([])),
			"files/write" => assert_eq!(
				serde_json::from_str::<FileWriteResult>(wire).unwrap().size,
				2
			),
			"files/read" => assert_eq!(
				serde_json::from_str::<FileChunk>(wire).unwrap().data,
				"AP8="
			),
			"files/patch" => assert_eq!(
				serde_json::from_str::<FilePatchResult>(wire)
					.unwrap()
					.changed,
				["a"]
			),
			"files/manifest" => assert_eq!(
				serde_json::from_str::<FileManifestResult>(wire)
					.unwrap()
					.files
					.len(),
				2
			),
			"files/search" => assert_eq!(
				serde_json::from_str::<FileSearchResult>(wire)
					.unwrap()
					.matches[0]
					.text,
				"needle"
			),
			"python/start" => assert_eq!(
				serde_json::from_str::<PythonSession>(wire)
					.unwrap()
					.socket_path,
				"/tmp/p"
			),
			"previews/start" => assert_eq!(
				serde_json::from_str::<PreviewTarget>(wire).unwrap().address,
				"10.0.0.1:8080"
			),
			"mcp/start" => assert_eq!(
				serde_json::from_str::<McpSession>(wire)
					.unwrap()
					.operation_id,
				Uuid::from_u128(10).to_string()
			),
			"mcp/call" => assert_eq!(
				serde_json::from_str::<McpCallResult>(wire).unwrap().message["id"],
				1
			),
			"browser/start" => assert_eq!(
				serde_json::from_str::<BrowserStarted>(wire)
					.unwrap()
					.handover_port,
				8080
			),
			"browser/call" => assert!(
				!serde_json::from_str::<BrowserCallResult>(wire)
					.unwrap()
					.is_error
			),
			"browser/state" => assert_eq!(
				serde_json::from_str::<BrowserState>(wire)
					.unwrap()
					.storage_state["cookies"],
				json!([])
			),
			"browser/stop" => assert!(
				serde_json::from_str::<BrowserStopped>(wire)
					.unwrap()
					.storage_state
					.is_some()
			),
			other => panic!("uncovered response {other}"),
		}
	}
	assert_eq!(
		terminal,
		["completed", "failed", "timed_out", "interrupted"]
	);
	assert_eq!((snapshots, acknowledged, receipts.len()), (2, 1, 1));
	// The server's observation polls: one boot, a cursor that only moves past
	// new events, and a final poll with nothing new.
	let [first, second, third] = polls.as_slice() else {
		panic!("expected three observation polls, got {}", polls.len())
	};
	assert!(first["boot"] == second["boot"] && second["boot"] == third["boot"]);
	assert!(first["next"].as_u64() < second["next"].as_u64());
	assert_eq!(second["next"], third["next"]);
	assert_eq!(third["observations"], json!([]));
	assert_eq!(
		errors,
		[
			ExecutionPodErrorCode::InvalidRequest,
			ExecutionPodErrorCode::Unknown("future_runner_error".into())
		]
	);
}
