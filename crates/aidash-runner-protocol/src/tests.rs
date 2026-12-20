use super::{canonical::*, control::*, job::*, task::*, version::*, *};
use serde::de::DeserializeOwned;
use serde_json::json;

macro_rules! fixture {
	($name:literal) => {
		serde_json::from_str::<Value>(include_str!(concat!(
			"../../../runner/fixtures/",
			$name,
			".json"
		)))
		.unwrap()
	};
}

fn route(case: &Value) -> &str {
	let path = case["path"].as_str().unwrap();
	if let Some(rest) = path.strip_prefix("/v3/tasks/") {
		let (id, route) = rest.split_once('/').unwrap();
		if let Some(body) = case.get("body") {
			assert_eq!(body["placement"]["task_id"], id)
		}
		route
	} else {
		path
	}
}

fn round_trip<T: Serialize + DeserializeOwned>(value: &Value) -> Value {
	let decoded: T = serde_json::from_value(value.clone()).unwrap();
	serde_json::to_value(decoded).unwrap()
}

#[test]
fn server_requests() {
	let cases = fixture!("server-requests");
	let requests = cases.as_array().unwrap();
	assert_eq!(requests.len(), 33);
	for case in requests {
		let body = &case["body"];
		let encode: fn(&Value) -> Value = match route(case) {
			"pods/ensure" => round_trip::<TaskRequest<EnsurePod>>,
			"commands/submit" | "python/cell" => round_trip::<TaskRequest<CommandRequest>>,
			"commands/result" | "mcp/stop" | "previews/stop" => {
				round_trip::<TaskRequest<OperationRequest>>
			}
			"files/write" => round_trip::<TaskRequest<FileWriteRequest>>,
			"files/read" => round_trip::<TaskRequest<FileReadRequest>>,
			"files/patch" => round_trip::<TaskRequest<FilePatchRequest>>,
			"files/manifest" => round_trip::<TaskRequest<FileManifestRequest>>,
			"files/search" => round_trip::<TaskRequest<FileSearchRequest>>,
			"previews/start" => round_trip::<TaskRequest<PreviewStartRequest>>,
			"python/start" => round_trip::<TaskRequest<PythonStartRequest>>,
			"python/stop" => round_trip::<TaskRequest<RunRequest>>,
			"mcp/start" => round_trip::<TaskRequest<McpStartRequest>>,
			"mcp/call" => round_trip::<TaskRequest<McpCallRequest>>,
			"browser/start" => round_trip::<TaskRequest<BrowserStartRequest>>,
			"browser/call" => round_trip::<TaskRequest<BrowserCallRequest>>,
			"browser/state" | "browser/stop" => round_trip::<TaskRequest<BrowserRequest>>,
			"layer/checkpoint" => round_trip::<TaskRequest<CheckpointRequest>>,
			"layer/manifest" => round_trip::<TaskRequest<LayerManifestRequest>>,
			"layer/release" => round_trip::<TaskRequest<LayerRelease>>,
			"layer/prune-chunk" => round_trip::<TaskRequest<PruneChunk>>,
			"layer/prune" => round_trip::<TaskRequest<Prune>>,
			"pods/delete" => round_trip::<TaskRequest<SpaceRequest>>,
			"/v3/legacy-spaces/purge" => round_trip::<SpaceRequest>,
			"/v3/external-agent-jobs" => round_trip::<JobRequest>,
			"/v2/journal-eval/sessions" => round_trip::<CreateJournalSession>,
			path if path.ends_with("/query") => round_trip::<JournalQuery>,
			"/v2/document-jobs" => round_trip::<DocumentJob>,
			path => panic!("unhandled request {path}"),
		};
		assert_eq!(encode(body), *body, "{}", route(case));
	}
}

#[test]
fn runner_responses() {
	let cases = fixture!("runner-responses");
	let replies = cases.as_array().unwrap();
	assert_eq!(replies.len(), 45);
	for case in replies {
		let body: Value = serde_json::from_str(case["wire"].as_str().unwrap()).unwrap();
		if case["status"] == 409 {
			let refusal: Refusal = serde_json::from_value(body.clone()).unwrap();
			assert_eq!(
				matches!(refusal.code, ExecutionPodErrorCode::Unknown(_)),
				body["code"] == "future_runner_error"
			);
			assert_eq!(serde_json::to_value(refusal).unwrap(), body);
			continue;
		}
		assert_eq!(case["status"], 200);
		let encode: fn(&Value) -> Value = match route(case) {
			"/v1/health" => round_trip::<RunnerHealth>,
			"/v1/activity" => round_trip::<Activity>,
			"/v2/health" | "/v3/health" => round_trip::<PodHealth>,
			"/v1/allocations/receipts" => round_trip::<ReceiptPage>,
			"/v3/task-pods/leases" => round_trip::<LeaseReport>,
			"/v3/external-agent-jobs" => round_trip::<JobResponse>,
			"pods/ensure" => round_trip::<PodReceipt>,
			"commands/submit" | "commands/result" | "python/cell" => round_trip::<CommandResult>,
			"files/write" => round_trip::<FileWriteResult>,
			"files/read" => round_trip::<FileChunk>,
			"files/patch" => round_trip::<FilePatchResult>,
			"files/manifest" => round_trip::<FileManifestResult>,
			"files/search" => round_trip::<FileSearchResult>,
			"previews/start" => round_trip::<PreviewTarget>,
			"previews/stop" | "mcp/stop" => round_trip::<OperationStatus>,
			"python/start" => round_trip::<PythonSession>,
			"python/stop" => round_trip::<Stopped>,
			"mcp/start" => round_trip::<McpSession>,
			"mcp/call" => round_trip::<McpReply>,
			"browser/start" => round_trip::<BrowserStarted>,
			"browser/call" => round_trip::<BrowserCallResult>,
			"browser/state" => round_trip::<BrowserState>,
			"browser/stop" => round_trip::<BrowserStopped>,
			"layer/checkpoint" => round_trip::<CheckpointObservation>,
			"layer/manifest" => round_trip::<LayerManifest>,
			"layer/release" => round_trip::<Released>,
			"layer/prune-chunk" | "layer/prune" => round_trip::<bool>,
			"pods/delete" | "/v3/legacy-spaces/purge" => round_trip::<Deleted>,
			"/v2/journal-eval/sessions" => round_trip::<JournalSession>,
			path if path.ends_with("/query") || path == "/v2/document-jobs" => {
				round_trip::<IsolatedReceipt>
			}
			path => panic!("unhandled response {path}"),
		};
		let mut encoded = encode(&body);
		// Legacy readers materialize defaults for omitted response fields.
		if let Some(map) = encoded.as_object_mut() {
			map.retain(|k, _| body.get(k).is_some());
		}
		assert_eq!(encoded, body, "{}", route(case));
	}
}

#[test]
fn golden_bytes_and_proofs() {
	let vectors = fixture!("wire-parity-golden");
	for case in vectors["identities"].as_array().unwrap() {
		assert_eq!(request_wire(&case["request"]), case["wire"]);
		assert_eq!(request_identity(&case["request"]), case["sha256"]);
	}
	for case in vectors["proofs"].as_array().unwrap() {
		let key = case["key"].as_str().unwrap().as_bytes();
		let mut result = case["result"].clone();
		assert_eq!(receipt_wire(&result), case["wire"]);
		assert_eq!(sign_receipt(&result, key), case["auth"]);
		result["auth"] = case["auth"].clone();
		assert!(verify_receipt(&result, key));
		result["exit_code"] = json!(0);
		assert!(!verify_receipt(&result, key));
	}
	let allocation = &vectors["allocation"];
	assert_eq!(allocation_wire(&allocation["receipt"]), allocation["wire"]);
	assert_eq!(
		allocation_digest(&allocation["receipt"]),
		allocation["sha256"]
	);
	let journal = &vectors["journal"];
	assert_eq!(canonical_json(&journal["record"], true), journal["wire"]);
	assert_eq!(
		canonical_json(&json!([1e-5, 1e16, 1e-4]), true),
		"[1e-05,1e+16,0.0001]"
	);
}

#[test]
fn helper_versions_and_capabilities() {
	let local: HelperManifest =
		serde_json::from_value(json!({"protocol_version":"2.0.0","capabilities":["stop"]}))
			.unwrap();
	for case in fixture!("helper-protocol-receipts").as_array().unwrap() {
		let result: HelperReceipt = serde_json::from_value(case["result"].clone()).unwrap();
		assert_eq!(result.exit_code, Some(7));
		assert_eq!(result.status, "completed");
		assert_eq!(
			serde_json::to_value(result.version()).unwrap(),
			case["version"]
		);
		let mut peer = HelperManifest {
			protocol_version: result.version(),
			capabilities: ["stop".to_owned(), "future".to_owned()].into(),
		};
		assert!(local.accepts(&peer, &["stop"]));
		assert!(!local.accepts(&peer, &["future"]));
		peer.capabilities.clear();
		assert!(!local.accepts(&peer, &["stop"]));
	}
	for v in ["0.9.0", "3.0.0"] {
		let mut peer = local.clone();
		peer.protocol_version = serde_json::from_value(json!(v)).unwrap();
		assert!(!local.accepts(&peer, &[]));
	}
	for invalid in ["2", "2.0", "02.0.0", "2.0.0.1", "2.0.x"] {
		assert!(serde_json::from_value::<SemVer>(json!(invalid)).is_err());
	}
}

#[test]
fn job_files_are_bounded_and_disjoint() {
	let entry = json!({"id":uuid::Uuid::nil(),"path":"dir/a","size":3,"digest":"0".repeat(64)});
	let manifest = json!([entry]);
	assert_eq!(round_trip::<job::Manifest>(&manifest), manifest);
	let mut other = entry.clone();
	other["id"] = json!("00000000-0000-0000-0000-000000000001");
	for path in [
		"dir",
		"dir/a",
		"dir/a/b",
		"../escape",
		"/root",
		"a\\b",
		"a//b",
	] {
		other["path"] = json!(path);
		assert!(serde_json::from_value::<job::Manifest>(json!([entry, other])).is_err());
	}
	for (key, bad) in [
		("size", json!(WORK_BYTES + 1)),
		("digest", json!("A".repeat(64))),
		("id", json!("0".repeat(32))),
	] {
		let mut invalid = entry.clone();
		invalid[key] = bad;
		assert!(serde_json::from_value::<job::Manifest>(json!([invalid])).is_err());
	}
	let file: File = serde_json::from_value(entry).unwrap();
	let mut chunk = Chunk {
		data: "YQ==".into(),
		offset: 2,
		size: 3,
		digest: file.digest.clone(),
	};
	assert!(chunk.matches(&file, 1));
	chunk.offset = u64::MAX;
	assert!(!chunk.matches(&file, 1));
}

#[test]
fn acknowledgement_binds_the_journal_and_digest() {
	let replies = fixture!("runner-responses");
	let page = replies
		.as_array()
		.unwrap()
		.iter()
		.find(|r| r["path"] == "/v1/allocations/receipts")
		.unwrap();
	let page: ReceiptPage = serde_json::from_str(page["wire"].as_str().unwrap()).unwrap();
	let receipt = &page.receipts[0];
	let digest = allocation_digest(&serde_json::to_value(receipt).unwrap());
	assert_eq!(digest, receipt.digest);
	let ack = AllocationAck {
		instance: page.instance,
		digest,
	};
	assert_eq!(
		serde_json::to_value(ack).unwrap(),
		json!({"instance":receipt.runner_instance,"digest":receipt.digest})
	);
	let reply = json!({"instance":page.instance,"digest":receipt.digest,"allocation_id":receipt.allocation_id,"acknowledged":true});
	assert_eq!(round_trip::<AllocationAcknowledgement>(&reply), reply);
}

#[test]
fn command_credentials_are_redacted_and_excluded_only_at_top_level() {
	let credential = EgressCredential("never-log".into());
	assert!(!format!("{credential:?}").contains("never-log"));
	let request = json!({"proxy_credential":credential,"extra":{"proxy_credential":"nested"}});
	assert_eq!(request["proxy_credential"], "never-log");
	assert_eq!(
		request_wire(&request),
		r#"{"extra":{"proxy_credential":"nested"}}"#
	);
}
