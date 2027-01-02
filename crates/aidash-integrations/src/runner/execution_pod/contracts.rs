//! Read the protocol fixtures shared by the Runner and the integration client.
use super::*;
use aidash_runner_protocol::canonical::canonical_json;
use std::path::PathBuf;

fn fixtures() -> PathBuf {
	PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../runner/fixtures")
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
	use aidash_domain::capabilities::operations::runner::HealthProfile;
	use aidash_runner_protocol::control::AllocationReceipt;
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
				let ack: aidash_runner_protocol::control::AllocationAcknowledgement =
					serde_json::from_value(value).unwrap();
				assert!(ack.acknowledged);
				assert_eq!(ack.digest, receipt.digest);
				assert_eq!(ack.allocation_id, receipt.allocation_id);
				assert_eq!(ack.instance, receipt.runner_instance);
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
			"pods/ensure" => {
				let receipt = serde_json::from_str::<PodReceipt>(wire).unwrap();
				assert_eq!(receipt.protocol, "aidash-runner/3");
				assert!(!receipt.pod_uid.is_empty());
				assert!(!receipt.node.is_empty());
			}
			"pods/renew" => {
				let renewed = serde_json::from_str::<task::PodRenewed>(wire).unwrap();
				assert!(renewed.lease_expires_at > 0);
			}
			"pods/suspend" => {
				let suspended = serde_json::from_str::<task::PodSuspended>(wire).unwrap();
				assert_eq!(suspended.outcome, task::SuspendOutcome::Suspended);
			}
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
			// Nothing was left of the generation that these two had ended.
			"pods/retire" => assert_eq!(value["stopped"], json!([])),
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
