use super::{canonical::*, control::*, job::*, script::*, task::*, version::*, *};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::collections::BTreeMap;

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
	} else if path.starts_with("/v1/allocations/") && path.ends_with("/ack") {
		"/v1/allocations/{id}/ack"
	} else {
		path
	}
}

/// The cases of a fixture by their unique scenario ID.
fn by_scenario(cases: &Value) -> BTreeMap<&str, &Value> {
	let mut found = BTreeMap::new();
	for case in cases.as_array().unwrap() {
		let scenario = case["scenario"].as_str().unwrap();
		assert!(found.insert(scenario, case).is_none(), "{scenario} twice");
	}
	found
}

fn round_trip<T: Serialize + DeserializeOwned>(value: &Value) -> Value {
	let decoded: T = serde_json::from_value(value.clone()).unwrap();
	serde_json::to_value(decoded).unwrap()
}

#[test]
fn server_requests() {
	let cases = fixture!("server-requests");
	let requests = by_scenario(&cases);
	let replies = fixture!("runner-responses");
	let replies = by_scenario(&replies);
	assert!(!requests.is_empty());
	for (scenario, case) in requests {
		// The reply of the same scenario answers this request.
		assert_eq!(replies[scenario]["path"], case["path"], "{scenario}");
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
			"layer/quiesce" => round_trip::<TaskRequest<Quiesce>>,
			"layer/checkpoint" => round_trip::<TaskRequest<SnapshotRequest>>,
			"layer/release" => round_trip::<TaskRequest<LayerRelease>>,
			"layer/prune-chunk" => round_trip::<TaskRequest<PruneChunk>>,
			"layer/prune" => round_trip::<TaskRequest<Prune>>,
			"pods/suspend" => round_trip::<TaskRequest<SuspendPod>>,
			"pods/renew" => round_trip::<TaskRequest<RenewPod>>,
			"pods/stop" | "pods/delete" => round_trip::<TaskRequest<PodLifecycle>>,
			"pods/retire" => round_trip::<TaskRequest<RetirePods>>,
			"/v3/task-pods/expand" => round_trip::<ExpandRequest>,
			"/v3/task-pool/reconcile" => round_trip::<PoolRequest>,
			"/v1/allocations/{id}/ack" => round_trip::<AllocationAck>,
			"/v3/legacy-spaces/purge" => round_trip::<SpaceRequest>,
			"/v3/external-agent-jobs" => round_trip::<JobRequest>,
			"/v2/journal-eval/sessions" => round_trip::<CreateJournalSession>,
			path if path.ends_with("/query") => round_trip::<JournalQuery>,
			"scripts/run" => round_trip::<TaskRequest<ScriptRun>>,
			"scripts/stop" => round_trip::<TaskRequest<ScriptStop>>,
			"/v2/script-tests" => round_trip::<ScriptTest>,
			"/v2/document-jobs" => round_trip::<DocumentJob>,
			path => panic!("unhandled request {path}"),
		};
		assert_eq!(encode(body), *body, "{}", route(case));
	}
}

#[test]
fn runner_responses() {
	let cases = fixture!("runner-responses");
	let mut streams = 0;
	for (scenario, case) in by_scenario(&cases) {
		if let Some(stream) = case.get("stream") {
			// A snapshot is a tar archive, not JSON (#1731).
			assert_eq!(
				(route(case), &case["status"]),
				("layer/checkpoint", &json!(200))
			);
			assert!(stream.as_str().is_some_and(|data| !data.is_empty()));
			streams += 1;
			continue;
		}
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
		assert_eq!(case["status"], 200, "{scenario}");
		let encode: fn(&Value) -> Value = match route(case) {
			"/v1/health" => round_trip::<RunnerHealth>,
			"/v1/activity" => round_trip::<Activity>,
			"/v3/health" => round_trip::<PodHealth>,
			"/v1/allocations/receipts" => round_trip::<ReceiptPage>,
			"/v1/allocations/{id}/ack" => round_trip::<AllocationAcknowledgement>,
			"/v3/task-pods/observations" => round_trip::<ObservationPoll>,
			"/v3/task-pods/expand" => round_trip::<ExpandResponse>,
			"/v3/task-pool/reconcile" => round_trip::<PoolResponse>,
			"/v3/external-agent-jobs" => round_trip::<JobResponse>,
			"pods/ensure" => round_trip::<PodReceipt>,
			"commands/submit" | "commands/result" | "python/cell" => round_trip::<CommandResult>,
			"files/write" => round_trip::<FileWriteResult>,
			"files/read" => round_trip::<FileChunk>,
			"files/patch" => round_trip::<FilePatchResult>,
			"files/manifest" => round_trip::<FileManifestResult>,
			"files/search" => round_trip::<FileSearchResult>,
			"previews/start" => round_trip::<PreviewTarget>,
			"previews/stop" | "mcp/stop" => round_trip::<CommandResult>,
			"python/start" => round_trip::<PythonSession>,
			"python/stop" => round_trip::<Stopped>,
			"mcp/start" => round_trip::<McpSession>,
			"mcp/call" => round_trip::<McpReply>,
			"browser/start" => round_trip::<BrowserStarted>,
			"browser/call" => round_trip::<BrowserCallResult>,
			"browser/state" => round_trip::<BrowserState>,
			"browser/stop" => round_trip::<BrowserStopped>,
			"layer/quiesce" => round_trip::<Quiescent>,
			"layer/release" => round_trip::<Released>,
			"layer/prune-chunk" | "layer/prune" => round_trip::<bool>,
			"pods/suspend" => round_trip::<PodSuspended>,
			"pods/renew" => round_trip::<PodRenewed>,
			"pods/stop" | "pods/delete" => round_trip::<PodEnded>,
			"pods/retire" => round_trip::<PodsRetired>,
			"/v3/legacy-spaces/purge" => round_trip::<Deleted>,
			"/v2/journal-eval/sessions" => round_trip::<JournalSession>,
			path if path.ends_with("/query") || path == "/v2/document-jobs" => {
				round_trip::<IsolatedReceipt>
			}
			"scripts/run" | "scripts/stop" | "/v2/script-tests" => round_trip::<ScriptReceipt>,
			path => panic!("unhandled response {path}"),
		};
		let mut encoded = encode(&body);
		// Legacy readers materialize defaults for omitted response fields.
		if let Some(map) = encoded.as_object_mut() {
			map.retain(|k, _| body.get(k).is_some());
		}
		assert_eq!(encoded, body, "{}", route(case));
	}
	assert_eq!(streams, 2);
}

#[test]
fn golden_bytes_and_proofs() {
	let vectors = fixture!("wire-parity-golden");
	for case in vectors["identities"].as_array().unwrap() {
		assert_eq!(request_wire(&case["request"]), case["wire"]);
	}
	// Digests and HMAC proofs over these bytes are checked where they are
	// computed, in aidash-runner-proof (ADR 0236 limits this crate's dependencies).
	for case in vectors["proofs"].as_array().unwrap() {
		assert_eq!(receipt_wire(&case["result"]), case["wire"]);
	}
	let allocation = &vectors["allocation"];
	assert_eq!(allocation_wire(&allocation["receipt"]), allocation["wire"]);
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
			serde_json::to_value(result.protocol_version).unwrap(),
			case["version"]
		);
		assert!(result.protocol_version.is_supported());
		let mut peer = HelperManifest {
			protocol_version: result.protocol_version,
			capabilities: ["stop".to_owned(), "future".to_owned()].into(),
		};
		assert!(local.accepts(&peer, &["stop"]));
		assert!(!local.accepts(&peer, &["future"]));
		peer.capabilities.clear();
		assert!(!local.accepts(&peer, &["stop"]));
	}
	for v in ["1.0.0", "3.0.0"] {
		let mut peer = local.clone();
		peer.protocol_version = serde_json::from_value(json!(v)).unwrap();
		assert!(!local.accepts(&peer, &[]));
		assert!(!peer.protocol_version.is_supported());
	}
	let unversioned = json!({"status":"completed","exit_code":7});
	assert!(serde_json::from_value::<HelperReceipt>(unversioned).is_err());
	for invalid in ["2", "2.0", "02.0.0", "2.0.0.1", "2.0.x"] {
		assert!(serde_json::from_value::<SemVer>(json!(invalid)).is_err());
	}
}

#[test]
fn job_protocol_types_and_acp_start_round_trip() {
	let mut request = json!({
		"operation_id": uuid::Uuid::nil(),
		"profile_id": "b".repeat(64),
		"job": {"harness": "claude_code", "timeout_seconds": 5, "request": {"operation": "authenticate"}},
	});
	assert_eq!(round_trip::<JobRequest>(&request), request);
	request["job"]["request"] = json!({"operation": "renew"});
	request["control"] = json!({
		"url": "https://aidash-backend.aidash.svc:8443/internal/acp/v1/auth-jobs/00000000-0000-0000-0000-000000000000",
		"token": "aidash-acp-op-v1.secret-token",
		"egress_ip": "10.96.0.10",
		"egress_port": 8443,
	});
	assert_eq!(round_trip::<JobRequest>(&request), request);
	let parsed: JobRequest = serde_json::from_value(request.clone()).unwrap();
	assert!(!format!("{:?}", parsed.control.unwrap()).contains("secret-token"));
	// Retired profile snapshot fields are no longer accepted on JobRequest.
	for retired in ["profile_mode", "credential_generation"] {
		let mut old = request.clone();
		old[retired] = json!(1);
		assert!(
			serde_json::from_value::<JobRequest>(old).is_err(),
			"{retired}"
		);
	}

	let mut health =
		json!({"protocol": "aidash-external-agent-jobs/1", "verified": true, "sign_in": true});
	assert_eq!(round_trip::<JobHealth>(&health), health);
	health["capabilities"] = json!({
		"structured_failures": true,
		"direct_control": true,
	});
	assert_eq!(round_trip::<JobHealth>(&health), health);

	let acp_start = json!({
		"scratch_space_id": uuid::Uuid::nil().to_string(),
		"run_id": uuid::Uuid::from_u128(2).to_string(),
		"operation_id": uuid::Uuid::from_u128(3).to_string(),
		"harness": "claude_code",
		"timeout_seconds": 1800,
		"gateway": {
			"base_url": "https://egress.aidash.svc:8443/v3/external-agent-gateway/anthropic/op",
			"headers": {"x-aidash-external-agent-gateway": "secret-gw-token"},
		},
		"control": {
			"url": "https://aidash-backend.aidash.svc:8443/internal/acp/v1/jobs/op",
			"token": "secret-control-token",
		},
		"proxy_credential": "secret-proxy-token",
	});
	assert_eq!(round_trip::<AcpStart>(&acp_start), acp_start);
	let parsed_start: AcpStart = serde_json::from_value(acp_start).unwrap();
	let debug_start = format!("{parsed_start:?}");
	assert!(!debug_start.contains("secret-gw-token"));
	assert!(!debug_start.contains("secret-control-token"));
	assert!(!debug_start.contains("secret-proxy-token"));

	let upload = json!({
		"access_token": "sk-ant-oat01-secret-access",
		"refresh_token": "sk-ant-ort01-secret-refresh",
		"expires_at_ms": 1_800_000_000_000i64,
		"scopes": ["user:inference"],
		"account_label": "user@example.com",
	});
	assert_eq!(round_trip::<OAuthCredentialUpload>(&upload), upload);
	let parsed_upload: OAuthCredentialUpload = serde_json::from_value(upload).unwrap();
	let debug_upload = format!("{parsed_upload:?}");
	assert!(!debug_upload.contains("secret-access"));
	assert!(!debug_upload.contains("secret-refresh"));

	let grant = json!({
		"refresh_token": "sk-ant-ort01-single-use",
		"scopes": ["user:inference"],
	});
	assert_eq!(round_trip::<OAuthRefreshGrant>(&grant), grant);
	let parsed_grant: OAuthRefreshGrant = serde_json::from_value(grant).unwrap();
	assert!(!format!("{parsed_grant:?}").contains("single-use"));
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
	let replies = by_scenario(&replies);
	let wire =
		|case: &Value| -> Value { serde_json::from_str(case["wire"].as_str().unwrap()).unwrap() };
	let page: ReceiptPage = serde_json::from_value(wire(replies["allocation_receipts"])).unwrap();
	let receipt = &page.receipts[0];
	assert_eq!(receipt.runner_instance, page.instance);
	// The server sends the identity the Runner listed, at the receipt's path.
	let requests = fixture!("server-requests");
	let request = by_scenario(&requests)["allocation_ack"];
	assert_eq!(
		request["path"],
		format!("/v1/allocations/{}/ack", receipt.allocation_id)
	);
	let ack: AllocationAck = serde_json::from_value(request["body"].clone()).unwrap();
	assert_eq!(
		(ack.instance, &ack.digest),
		(page.instance, &receipt.digest)
	);
	// The Runner echoes that identity, and the receipt leaves the listing.
	let reply: AllocationAcknowledgement =
		serde_json::from_value(wire(replies["allocation_ack"])).unwrap();
	assert_eq!(
		(
			reply.allocation_id,
			reply.instance,
			&reply.digest,
			reply.acknowledged
		),
		(receipt.allocation_id, page.instance, &receipt.digest, true)
	);
	let after: ReceiptPage =
		serde_json::from_value(wire(replies["allocation_receipts_after_ack"])).unwrap();
	assert!(after.receipts.is_empty());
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

/// A dropped field must not turn a command that names a claim into a request
/// that may create one.
#[test]
fn an_incomplete_incarnation_is_no_request_without_one() {
	let named = by_scenario(&fixture!("server-requests"))["pod_ensure_next_generation"]["body"]
		.as_object()
		.unwrap()
		.clone();
	let read = |body| serde_json::from_value::<TaskRequest<EnsurePod>>(Value::Object(body));
	let keys = [
		"pod_generation",
		"task_generation",
		"claim_uid",
		"restore",
		"fresh",
	];
	for key in keys {
		let mut body = named.clone();
		body.remove(key);
		let nullable = matches!(key, "claim_uid" | "restore");
		assert_eq!(read(body).is_ok(), nullable, "{key}");
	}
	let mut worker = named.clone();
	worker.retain(|key, _| !keys.contains(&key.as_str()));
	assert!(read(worker).unwrap().request.incarnation.is_none());
	let named = read(named).unwrap().request.incarnation.unwrap();
	assert!(named.fresh && named.claim_uid.is_some());
}

/// The Runner compares a job by its digest, so it must not lose a part of one.
#[test]
fn a_job_with_an_unread_part_is_refused() {
	let job = by_scenario(&fixture!("server-requests"))["external_agent_job"]["body"].clone();
	let read = |job: &Value| serde_json::from_value::<JobRequest>(job.clone()).is_ok();
	assert!(read(&job));
	// The server names no model this way.
	let mut unnamed = job.clone();
	unnamed["job"]["request"]["model"] = Value::Null;
	assert!(read(&unnamed));
	for (path, field, value) in [
		("", "future", json!(1)),
		("", "files", Value::Null),
		("", "operation_id", json!("0".repeat(32))),
		("/job", "future", json!(1)),
		("/job", "permission_wait_seconds", Value::Null),
		("/job", "gateway", Value::Null),
		(
			"/job",
			"gateway",
			json!({"base_url":"https://a/","headers":{},"future":1}),
		),
		("/job/request", "future", json!(1)),
	] {
		let mut changed = job.clone();
		changed.pointer_mut(path).unwrap()[field] = value;
		assert!(!read(&changed), "{path}/{field}");
	}
	for operation in ["inspect_authentication", "authenticate", "renew"] {
		let mut other = job.clone();
		other["job"]["request"] = json!({"operation":operation});
		assert_eq!(round_trip::<JobRequest>(&other), other);
		other["job"]["request"]["text"] = json!("ignored");
		assert!(!read(&other), "{operation}");
	}
}

#[test]
fn a_thread_wipe_names_the_volume_it_was_probed_on() {
	let settings = by_scenario(&fixture!("server-requests"))["pod_ensure"]["body"].clone();
	let id = uuid::Uuid::nil();
	let ticket = json!({"ticket":"12","claim_uid":"claim","receipt":null});
	let clear = |ticket: Value| json!({"settings":settings,"thread_id":id,"wipe_ticket":ticket});
	let read = |body: Value| serde_json::from_value::<ClearThread>(body);
	let wipe = read(clear(ticket.clone())).unwrap().wipe_ticket.unwrap();
	assert_eq!(serde_json::to_value(wipe).unwrap(), ticket);
	// A bare ticket would clear whatever volume is there now.
	assert!(read(clear(json!("12"))).is_err());
	assert!(read(clear(json!({"ticket":"12"}))).is_err());
	for probe in [
		json!({"wiped":false,"volume":"absent"}),
		json!({"wiped":true,"volume":"present","precondition":{"claim_uid":"claim","receipt":"12"}}),
	] {
		assert_eq!(round_trip::<ThreadWipeProbe>(&probe), probe);
	}
}

/// The server decides what a refusal means by its code alone, and both sides also log and store
/// the code by name, so a known code must keep its name in every direction.
#[test]
fn every_known_refusal_code_keeps_its_wire_name() {
	for wire in [
		"termination_unconfirmed",
		"pod_unavailable",
		"pod_discarded",
		"pod_suspended",
		"runtime_unavailable",
		"accelerator_unavailable",
		"scratch_archive_invalid_rules",
		"scratch_archive_quota_exceeded",
		"scratch_archive_too_many_files",
		"scratch_archive_unsupported_file",
		"scratch_archive_unstable",
		"stale_generation",
		"layer_gone",
		"layer_present",
		"unconfirmed_layer_volume",
		"node_cache_full",
		"space_base_staging",
		"space_base_staging_stalled",
		"command_conflict",
		"invalid_request",
		"timeout",
		"interrupted",
		"queue_full",
		"admission_failed",
		"admission_unverified",
		"capacity_mismatch",
		"volume_unprovisionable",
		"change_log_unavailable",
		"command_not_found",
		"not_background",
		"pod_identity_missing",
		"pod_interrupted",
		"purge_unconfirmed",
		"purge_unsupported",
		"settings_mismatch",
		"startup_failed",
		"volume_attach_failed",
		"volume_mount_failed",
		"image_missing",
		"image_unauthorized",
		"image_pull",
		"crash_loop",
		"unschedulable",
		"node_lost",
		"startup_timeout",
		"stop_failed",
		"command_interrupted",
		"request_rejected",
		"runner_unavailable",
		"python_unavailable",
		"session_reset",
		"invalid_path",
		"preview_start_failed",
		"pod_process_limit",
		"runner_disk_full",
		"wheel_disk_full",
		"watcher_start_failed",
		"command_refused",
		"file_not_found",
		"invalid_file_request",
		"scratch_disk_full",
		"file_time_limit",
		"file_io_unavailable",
		"runner_protocol_mismatch",
		"file_protocol_mismatch",
		"file_helper_failed",
		"patch_receipt_unavailable",
		"patch_receipt_incomplete",
		"pod_updating",
		"browser_busy",
		"browser_call_failed",
		"browser_not_started",
		"browser_start_failed",
		"browser_starting",
		"browser_state_failed",
		"browser_unavailable",
		"image_status_unavailable",
		"log_unavailable",
		"mcp_busy",
		"mcp_call_failed",
		"mcp_start_failed",
		"mcp_unavailable",
		"purge_in_progress",
		"session_interrupted",
		"python_result_invalid",
		"runner_internal_error",
		"operation_not_found",
		"operation_conflict",
		"input_changed",
		"request_too_large",
		"route_not_found",
	] {
		let body = json!({"code":wire,"message":"example"});
		let refusal: Refusal = serde_json::from_value(body.clone()).unwrap();
		assert!(
			!matches!(refusal.code, ExecutionPodErrorCode::Unknown(_)),
			"{wire}"
		);
		assert_eq!(refusal.code.to_string(), wire);
		assert_eq!(serde_json::to_value(refusal).unwrap(), body);
	}
}

#[test]
fn pod_platform_wire_types_round_trip() {
	let suspend = json!({
		"scratch_space_id": uuid::Uuid::nil(),
		"pod_generation": 2,
		"run_id": uuid::Uuid::from_u128(2),
	});
	assert_eq!(round_trip::<SuspendPod>(&suspend), suspend);
	for reply in [
		json!({"outcome": "suspended", "terminated": 3}),
		json!({"outcome": "discarded", "terminated": 1, "reason": "termination_unconfirmed"}),
		json!({"outcome": "absent", "terminated": 0}),
	] {
		assert_eq!(round_trip::<PodSuspended>(&reply), reply);
	}
	let renew = json!({"scratch_space_id": uuid::Uuid::nil(), "pod_generation": 1});
	assert_eq!(round_trip::<RenewPod>(&renew), renew);
	let renewed = json!({"lease_expires_at": 1_800_000_030});
	assert_eq!(round_trip::<PodRenewed>(&renewed), renewed);

	let mut ensure = by_scenario(&fixture!("server-requests"))["pod_ensure"]["body"].clone();
	ensure["runtime"] = json!("micro_vm");
	ensure["accelerators"] = json!([{"resource": "nvidia.com/gpu", "count": 2}]);
	assert_eq!(round_trip::<TaskRequest<EnsurePod>>(&ensure), ensure);
	ensure["accelerators"] = json!([{"resource": "nvidia.com/gpu", "count": 0}]);
	assert!(serde_json::from_value::<TaskRequest<EnsurePod>>(ensure.clone()).is_err());
	ensure["accelerators"] = json!([{"resource": "nvidia.com/gpu", "count": 1, "extra": true}]);
	assert!(serde_json::from_value::<TaskRequest<EnsurePod>>(ensure).is_err());

	let receipt = json!({
		"protocol": "aidash-runner/3",
		"pod": "scratch-1",
		"claim": "scratch-1-scratch",
		"pod_uid": "pod-uid-1",
		"node": "node-1",
		"reused": true,
		"reset": false,
		"image_changed": false,
	});
	assert_eq!(round_trip::<PodReceipt>(&receipt), receipt);
	for required in ["pod_uid", "node", "reused"] {
		let mut missing = receipt.clone();
		missing.as_object_mut().unwrap().remove(required);
		assert!(
			serde_json::from_value::<PodReceipt>(missing).is_err(),
			"PodReceipt must require {required}"
		);
	}

	let lifecycle = json!({
		"scratch_space_id": uuid::Uuid::nil(),
		"pod_generation": 2,
		"reason": "idle_expired",
	});
	assert_eq!(round_trip::<PodLifecycle>(&lifecycle), lifecycle);
	let mut missing_reason = lifecycle.clone();
	missing_reason.as_object_mut().unwrap().remove("reason");
	assert!(serde_json::from_value::<PodLifecycle>(missing_reason).is_err());

	let retire = json!({
		"scratch_space_id": uuid::Uuid::nil(),
		"through_generation": 2,
		"reason": "run_ended",
	});
	assert_eq!(round_trip::<RetirePods>(&retire), retire);
	let mut missing_retire_reason = retire.clone();
	missing_retire_reason
		.as_object_mut()
		.unwrap()
		.remove("reason");
	assert!(serde_json::from_value::<RetirePods>(missing_retire_reason).is_err());
}
