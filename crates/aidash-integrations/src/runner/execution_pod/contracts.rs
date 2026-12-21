//! Record the JSON arriving at the Runner after placement and TLS transport.
use super::*;
use crate::runner::{BoundTaskPod, fixture};
use aidash_application::ports::capabilities::runner::{external_job, legacy_purge};
use aidash_application::{
	ports::{blob_store::memory::MemoryBlobStore, capabilities::runner::RunnerTransport},
	scratch::space_base::TaskPlacement,
};
use aidash_runner_protocol::canonical::canonical_json;
use axum::{Json, Router, extract::OriginalUri, routing::post};
use std::{
	path::PathBuf,
	sync::{Arc, Mutex},
};
use uuid::Uuid;

fn fixtures() -> PathBuf {
	PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../runner/fixtures")
}

#[tokio::test]
async fn server_requests() {
	let captured = Arc::new(Mutex::new(Vec::new()));
	let sink = captured.clone();
	let responses = Arc::new(load("runner-responses.json"));
	let app = Router::new().route(
		"/{*path}",
		post(
			move |OriginalUri(uri): OriginalUri, Json(mut body): Json<Value>| {
				let sink = sink.clone();
				let responses = responses.clone();
				async move {
					let path = uri.path();
					if path.starts_with("/v3/tasks/") {
						let deadline = body["lease_expires_at"].as_i64().unwrap();
						assert!((0..=31).contains(&(deadline - chrono::Utc::now().timestamp())));
						body["lease_expires_at"] = json!(1800000030);
					}
					let mut request = json!({"path":path,"body":body});
					request.sort_all_objects();
					sink.lock().unwrap().push(request);
					let reply = responses
						.as_array()
						.unwrap()
						.iter()
						.find(|r| r["path"] == path)
						.unwrap();
					Json(serde_json::from_str::<Value>(reply["wire"].as_str().unwrap()).unwrap())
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
	client.ensure(&settings).await.unwrap();
	let mut cmd: CommandRequest = serde_json::from_value(
		json!({"scratch_space_id":s,"run_id":r,"operation_id":op,"code":"echo ok","timeout_seconds":5}),
	)
	.unwrap();
	client.execute(&cmd).await.unwrap();
	client.result(&op).await.unwrap();
	cmd.proxy_credential = Some(EgressCredential("fixture".into()));
	client.execute(&cmd).await.unwrap();
	macro_rules! send {
		($method:ident, $body:expr) => {{
			let request = serde_json::from_value($body).unwrap();
			client.$method(&request).await.unwrap()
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
	client.preview_stop(&id(8).to_string()).await.unwrap();
	send!(
		python_start,
		json!({
			"scratch_space_id":s,
			"run_id":r,
			"proxy_credential":"fixture"
		})
	);
	cmd.operation_id = id(9).to_string();
	cmd.code = "print(1)".into();
	client.python_cell(&cmd).await.unwrap();
	client.python_stop(&s, &r).await.unwrap();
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
	client.mcp_stop(&id(10).to_string()).await.unwrap();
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
	client.browser_state(&r).await.unwrap();
	client.browser_stop(&r).await.unwrap();
	client
		.checkpoint(&binding, id(12), id(13), None)
		.await
		.unwrap();
	client.layer_manifest(&binding, id(12), 0).await.unwrap();
	client.release_checkpoint(&binding, id(12)).await.unwrap();
	client.prune_layer(&binding, &json!({})).await.unwrap();
	client.delete(&s).await.unwrap();
	client
		.request(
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
			"request": {"operation": "prompt", "text": "Read README"}
		}
	});
	client
		.request(
			"POST",
			aidash_domain::external_agent::JOBS_PATH,
			Some(&external_job(id(14), &input)),
		)
		.await
		.unwrap();
	use aidash_application::capabilities::journal_query::runner::{Cell, create, submit};
	let instance = id(16).to_string();
	let session = create(&client, id(2), &instance).await.unwrap();
	assert_eq!(session, id(31));
	submit(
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
	let reply = client
		.request("POST", "/v2/document-jobs", Some(&json!(job)))
		.await
		.unwrap();
	assert_eq!(
		serde_json::from_value::<IsolatedReceipt>(reply)
			.unwrap()
			.operation_id,
		id(33)
	);
	server.abort();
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
}

fn load(name: &str) -> Value {
	serde_json::from_slice(&std::fs::read(fixtures().join(name)).unwrap()).unwrap()
}

#[test]
fn wire_parity() {
	use hmac::{Hmac, Mac};
	use sha2::{Digest, Sha256};
	let vectors = load("wire-parity-golden.json");
	let identities = vectors["identities"].as_array().unwrap();
	assert_eq!(identities.len(), 4);
	for case in identities {
		let mut request = case["request"].clone();
		request.as_object_mut().unwrap().remove("proxy_credential");
		let wire = canonical_json(&request, true);
		assert_eq!(wire, case["wire"]);
		assert_eq!(format!("{:x}", Sha256::digest(wire)), case["sha256"]);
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
		let mut mac =
			Hmac::<Sha256>::new_from_slice(case["key"].as_str().unwrap().as_bytes()).unwrap();
		mac.update(wire.as_bytes());
		assert_eq!(format!("{:x}", mac.finalize().into_bytes()), case["auth"]);
	}
	let allocation = &vectors["allocation"];
	let wire = canonical_json(&allocation["receipt"], false);
	assert_eq!(wire, allocation["wire"]);
	assert_eq!(format!("{:x}", Sha256::digest(wire)), allocation["sha256"]);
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
	for case in cases.as_array().unwrap() {
		let path = case["path"].as_str().unwrap();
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
			"/v2/health" | "/v3/health" => {
				assert_eq!(value["protocol"], "aidash-runner/3");
				assert_eq!(value["verified"], true);
			}
			"/v1/activity" => {
				assert_eq!(value["counts"]["runner"], 0);
				assert_eq!(value["busy"], false);
			}
			"/v1/allocations/receipts" => {
				let receipt: AllocationReceipt =
					serde_json::from_value(value["receipts"][0].clone()).unwrap();
				assert_eq!(
					receipt.digest,
					load("wire-parity-golden.json")["allocation"]["sha256"]
				);
			}
			"/v3/task-pods/leases" => assert_eq!(value["pods"][0]["ready"], true),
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
			"layer/checkpoint" => assert_eq!(value["local"], false),
			"layer/manifest" => assert_eq!(value["entries"][0]["path"], "a"),
			"layer/release" => assert_eq!(value["released"], true),
			"layer/prune-chunk" | "layer/prune" => assert_eq!(value, true),
			"pods/delete" | "/v3/legacy-spaces/purge" => assert_eq!(value["deleted"], true),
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
	assert_eq!(
		errors,
		[
			ExecutionPodErrorCode::InvalidRequest,
			ExecutionPodErrorCode::Unknown("future_runner_error".into())
		]
	);
}
