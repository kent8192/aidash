//! Execution Pod turns, using the real task listener and journal.
use super::{
	task_layers::Rig,
	task_pods::{accepted, refused, send},
	*,
};

fn turn(action: &str, id: Uuid) -> Value {
	let mut case = request("command_result");
	case["path"] = json!(
		case["path"]
			.as_str()
			.unwrap()
			.replace("commands/result", &format!("acp/{action}"))
	);
	let body = &mut case["body"];
	body["operation_id"] = json!(id);
	if action == "start" {
		body["scratch_space_id"] = body["placement"]["scratch_space_id"].clone();
		body["run_id"] = body["placement"]["pod_id"].clone();
		body["harness"] = json!("claude_code");
		body["timeout_seconds"] = json!(60);
		body["gateway"] = json!({"base_url":"http://192.0.2.60:8950/v3/external-agent-gateway/anthropic",
            "headers":{"x-aidash-external-agent-gateway":"gateway-canary"}});
		body["control"] = json!({"url":format!("http://192.0.2.30:8080/internal/acp/v1/jobs/{id}"),
            "token":"control-canary","egress_ip":"192.0.2.30","egress_port":8080});
		body["proxy_credential"] = json!("proxy-canary");
	}
	case
}

#[tokio::test]
async fn turns_are_fenced_supervised_and_cancelled_independently() {
	let rig = Rig::new().await;
	let server = &rig.server;
	let (pod, _) = rig.running().await;
	let [id, other, unknown] = std::array::from_fn(|_| Uuid::new_v4());
	let start = turn("start", id);
	assert_eq!(
		accepted(server, &turn("status", id)).await,
		json!({"operation_id":id,"status":"absent"})
	);
	let mut wrong = start.clone();
	wrong["body"].as_object_mut().unwrap().remove("gateway");
	let (status, denial) = send(server, &wrong).await;
	assert_eq!(status, 400);
	assert_eq!(denial["code"], "invalid_request");
	let running = accepted(server, &start).await;
	assert_eq!(running, json!({"operation_id":id,"status":"running"}));
	assert_eq!(accepted(server, &start).await, running);
	let mut changed = start.clone();
	changed["body"]["harness"] = json!("codex");
	refused(server, &changed, "operation_conflict").await;
	assert_eq!(accepted(server, &turn("status", id)).await, running);
	// A second concurrent ACP turn for the same Run is refused until the active turn terminates (H3).
	refused(server, &turn("start", other), "queue_full").await;
	timeout(Duration::from_secs(5), async {
		while rig.cluster.acp_inputs.lock().unwrap().is_empty() {
			tokio::task::yield_now().await;
		}
	})
	.await
	.unwrap();
	let cancelled = accepted(server, &turn("cancel", id)).await;
	assert_eq!(cancelled["status"], "cancelled");
	assert_eq!(accepted(server, &turn("status", id)).await, cancelled);
	// Once `id` reaches terminal state, a new turn for the same Run is admitted.
	accepted(server, &turn("start", other)).await;
	timeout(Duration::from_secs(5), async {
		while rig.cluster.acp_inputs.lock().unwrap().len() < 2 {
			tokio::task::yield_now().await;
		}
	})
	.await
	.unwrap();
	{
		let inputs = rig.cluster.acp_inputs.lock().unwrap();
		assert_eq!(inputs.len(), 2);
		assert!(inputs.iter().all(|data| {
			data.ends_with("http://aidash:proxy-canary@192.0.2.20:3128\ncontrol-canary\n")
		}));
	}
	assert_eq!(
		accepted(server, &turn("cancel", unknown)).await["unknown"],
		true
	);
	assert_eq!(
		accepted(server, &turn("start", unknown)).await["status"],
		"cancelled"
	);
	assert_eq!(
		accepted(server, &turn("status", other)).await["status"],
		"running"
	);
	assert!(rig.cluster.pod(&pod).is_some());
	let command = accepted(server, &request("command_submit")).await;
	let command_id = serde_json::from_value(command["operation_id"].clone()).unwrap();
	refused(server, &turn("cancel", command_id), "operation_conflict").await;
	let mut suspend = request("pod_stop");
	suspend["path"] = json!(
		suspend["path"]
			.as_str()
			.unwrap()
			.replace("/stop", "/suspend")
	);
	suspend["body"]["run_id"] = suspend["body"]["placement"]["pod_id"].clone();
	assert_eq!(accepted(server, &suspend).await["outcome"], "suspended");
	let suspended = accepted(server, &turn("status", other)).await;
	assert_eq!(suspended["status"], "interrupted");
	assert_eq!(suspended["stop_reason"], "lease_ended");
	refused(server, &turn("start", Uuid::new_v4()), "pod_suspended").await;
	for canary in ["control-canary", "gateway-canary", "proxy-canary"] {
		assert_clean(rig.root.path(), canary);
		assert!(!format!("{:?}", rig.cluster.commands.lock().unwrap()).contains(canary));
		assert!(!format!("{:?}", rig.cluster.created.lock().unwrap()).contains(canary));
	}
}

#[tokio::test]
async fn completed_and_oom_turns_report_their_stop_reason() {
	let rig = Rig::new().await;
	let server = &rig.server;
	let (pod, _) = rig.running().await;
	let done = Uuid::new_v4();
	let finish = turn("start", done);
	rig.cluster.ends.lock().unwrap().insert(
		done.to_string(),
		json!({"status":"completed","exit_code":0,"stdout":"control-canary"}),
	);
	accepted(server, &finish).await;
	let expected = json!({"status":"completed","exit_code":0,"operation_id":done});
	timeout(Duration::from_secs(5), async {
		while accepted(server, &turn("status", done)).await["status"] == "running" {
			tokio::task::yield_now().await;
		}
	})
	.await
	.unwrap();
	assert_eq!(accepted(server, &finish).await, expected);
	assert_eq!(accepted(server, &turn("cancel", done)).await, expected);

	// When the Pod dies from OOM mid-turn, `acp/status` surfaces `stop_reason: "pod_oom"` (H6).
	let doomed = Uuid::new_v4();
	accepted(server, &turn("start", doomed)).await;
	rig.cluster.exhaust_memory(&pod);
	let mut suspend = request("pod_stop");
	suspend["path"] = json!(
		suspend["path"]
			.as_str()
			.unwrap()
			.replace("/stop", "/suspend")
	);
	suspend["body"]["run_id"] = suspend["body"]["placement"]["pod_id"].clone();
	assert_eq!(accepted(server, &suspend).await["outcome"], "discarded");
	let ended = accepted(server, &turn("status", doomed)).await;
	assert_eq!(ended["status"], "failed");
	assert_eq!(ended["exit_code"], 137);
	assert_eq!(ended["stop_reason"], "pod_oom");
}

/// M-R2-02: Real Kubernetes Pod eviction settled by the Runner's monitor propagates
/// `stop_reason: "pod_evicted"` on `acp/status` without needing an explicit suspend call.
#[tokio::test]
async fn evicted_pod_propagates_pod_evicted_stop_reason_on_acp_status() {
	let rig = Rig::new().await;
	let server = &rig.server;
	let (pod, _) = rig.running().await;
	let doomed = Uuid::new_v4();
	accepted(server, &turn("start", doomed)).await;
	rig.cluster.mark_evicted(&pod);
	rig.server.monitor();
	let ended = timeout(Duration::from_secs(5), async {
		loop {
			let reply = accepted(server, &turn("status", doomed)).await;
			if reply["status"] != "running" {
				return reply;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.unwrap();
	assert_eq!(ended["status"], "interrupted");
	assert_eq!(ended["stop_reason"], "pod_evicted");
}

/// M-R2-01: Cancelling an absent operation persists a tombstone (`status: "cancelled",
/// unknown: true`) that durably blocks any delayed `acp/start` for the same operation ID.
#[tokio::test]
async fn cancel_tombstone_blocks_delayed_start_for_absent_operation() {
	let rig = Rig::new().await;
	let server = &rig.server;
	let _ = rig.running().await;
	let op = Uuid::new_v4();
	let cancelled = accepted(server, &turn("cancel", op)).await;
	assert_eq!(cancelled["status"], "cancelled");
	assert_eq!(cancelled["unknown"], true);
	let late = accepted(server, &turn("start", op)).await;
	assert_eq!(late["status"], "cancelled");
	assert_eq!(late["unknown"], true);
}

#[tokio::test]
async fn execution_pods_have_pinned_tools_private_state_and_no_vendor_proxy() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let image = format!("acp@sha256:{}", "b".repeat(64));
	let config = json!({"external_agent_jobs":{
        "image":image,"proxy_ip":"192.0.2.99","proxy_port":3128,"gateway_ip":"192.0.2.60","gateway_port":8950,
        "egress_ip":"192.0.2.30","egress_port":8080}});
	let server = Server::start_with(&cluster, root.path(), config).await;
	let pod = accepted(&server, &request("pod_ensure")).await;
	let spec = json!(cluster.pod(pod["pod"].as_str().unwrap()).unwrap().spec);
	let volume = |name: &str| {
		spec["volumes"]
			.as_array()
			.unwrap()
			.iter()
			.find(|v| v["name"] == name)
			.unwrap()
	};
	assert_eq!(volume("acp-tools")["image"]["reference"], image);
	assert_eq!(volume("acp-state")["emptyDir"]["medium"], "Memory");
	let mounts = spec["containers"][0]["volumeMounts"].as_array().unwrap();
	assert!(mounts.iter().any(|m| m["name"] == "acp-tools"
		&& m["mountPath"] == "/opt/aidash-acp"
		&& m["readOnly"] == true));
	assert!(
		mounts
			.iter()
			.any(|m| m["name"] == "acp-state" && m["mountPath"] == "/run/aidash-acp")
	);
	assert!(
		mounts
			.iter()
			.any(|m| m["name"] == "acp-context" && m["mountPath"] == "/context")
	);
	assert!(!spec.to_string().contains("AIDASH_ACP_HTTPS_PROXY"));
	let policies = cluster.policies.lock().unwrap();
	let egress = policies
		.iter()
		.find(|p| p["metadata"]["name"] == "aidash-v2-egress")
		.unwrap()["spec"]["egress"]
		.to_string();
	assert!(egress.contains("192.0.2.30/32") && egress.contains("192.0.2.60/32"));
	assert!(!egress.contains("192.0.2.99"));
}

fn delegated_turn(action: &str, id: Uuid) -> Value {
	let mut case = turn(action, id);
	if action == "start" {
		let body = case["body"].as_object_mut().unwrap();
		body.insert("delegated_auth".into(), json!(true));
		body.insert("harness".into(), json!("antigravity"));
		body.remove("gateway");
	}
	case
}

#[tokio::test]
async fn delegated_auth_pod_manifest_resources_mounts_network_policy_and_settings_hash() {
	// 1. Rejects delegated_auth Pod creation when external_agent_jobs.image is unconfigured.
	{
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let server =
			Server::start_with(&cluster, root.path(), json!({"external_agent_jobs":{}})).await;
		let mut ensure = request("pod_ensure");
		ensure["body"]["delegated_auth"] = json!(true);
		let (status, denial) = send(&server, &ensure).await;
		assert_eq!(status, 503, "{denial}");
		server.shutdown().await;
	}

	// 2. Creates 2-container Pod with outer resource accounting, mounts, policy, and settings hash.
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let image = format!("acp@sha256:{}", "b".repeat(64));
	let config = json!({"external_agent_jobs":{
		"image":image,
		"proxy_url":"http://192.0.2.99:3128",
		"gateway_ip":"192.0.2.60","gateway_port":8950,
		"egress_ip":"192.0.2.30","egress_port":8080
	}});
	let server = Server::start_with(&cluster, root.path(), config).await;
	let mut ensure = request("pod_ensure");
	ensure["body"]["delegated_auth"] = json!(true);
	let base_cpu = ensure["body"]["cpu_millis"]
		.as_u64()
		.unwrap_or_else(|| ensure["body"]["cpu"].as_u64().unwrap() * 1000);
	let base_mem = ensure["body"]["memory_bytes"].as_u64().unwrap();
	let receipt = accepted(&server, &ensure).await;
	let pod_name = receipt["pod"].as_str().unwrap();
	let pod = cluster.pod(pod_name).unwrap();
	let pod_json = json!(pod);
	let spec = &pod_json["spec"];

	assert_eq!(spec["shareProcessNamespace"], json!(false));
	assert_eq!(
		pod_json["metadata"]["labels"]["aidash.run/delegated-auth"],
		json!("true")
	);

	let containers = spec["containers"].as_array().unwrap();
	assert_eq!(containers.len(), 2);
	let exec_c = containers
		.iter()
		.find(|c| c["name"] == "execution")
		.unwrap();
	let auth_c = containers.iter().find(|c| c["name"] == "acp-auth").unwrap();

	// Q7 = B resource accounting: execution keeps 100% of ScratchSettings, acp-auth gets +500m / +1GiB.
	let extra_cpu = u64::from(aidash_runner_protocol::task::DELEGATED_AUTH_CPU_MILLIS);
	let extra_mem = aidash_runner_protocol::task::DELEGATED_AUTH_MEMORY_BYTES;
	assert_eq!(
		exec_c["resources"]["limits"]["cpu"],
		json!(format!("{base_cpu}m"))
	);
	assert_eq!(
		exec_c["resources"]["limits"]["memory"],
		json!(base_mem.to_string())
	);
	assert_eq!(auth_c["image"], json!(image));
	assert_eq!(
		auth_c["command"],
		json!(["/usr/local/bin/aidash-acp", "idle"])
	);
	assert_eq!(
		auth_c["resources"]["requests"]["cpu"],
		json!(format!("{extra_cpu}m"))
	);
	assert_eq!(
		auth_c["resources"]["requests"]["memory"],
		json!(extra_mem.to_string())
	);
	assert_eq!(
		auth_c["resources"]["limits"]["cpu"],
		json!(format!("{extra_cpu}m"))
	);
	assert_eq!(
		auth_c["resources"]["limits"]["memory"],
		json!(extra_mem.to_string())
	);
	assert_eq!(auth_c["securityContext"]["runAsUser"], json!(10000));
	assert_eq!(auth_c["securityContext"]["runAsGroup"], json!(10000));
	assert_eq!(
		auth_c["securityContext"]["allowPrivilegeEscalation"],
		json!(false)
	);
	assert_eq!(
		auth_c["securityContext"]["readOnlyRootFilesystem"],
		json!(true)
	);
	assert_eq!(
		auth_c["securityContext"]["capabilities"]["drop"],
		json!(["ALL"])
	);
	assert_eq!(
		auth_c["securityContext"]["seccompProfile"]["type"],
		json!("RuntimeDefault")
	);

	// Pod-level spec.resources & task-reservation annotation reflect outer addition.
	assert_eq!(
		spec["resources"]["limits"]["cpu"],
		json!(format!("{}m", base_cpu + extra_cpu))
	);
	assert_eq!(
		spec["resources"]["limits"]["memory"],
		json!((base_mem + extra_mem).to_string())
	);
	let reservation: Value = serde_json::from_str(
		pod_json["metadata"]["annotations"]["aidash.run/task-reservation"]
			.as_str()
			.unwrap(),
	)
	.unwrap();
	assert_eq!(
		reservation["start_cpu_millis"],
		json!(base_cpu.min(250) + extra_cpu)
	);
	assert_eq!(
		reservation["floor_cpu_millis"],
		json!(base_cpu.min(100) + extra_cpu)
	);
	assert_eq!(
		reservation["start_memory_bytes"],
		json!(base_mem.min(512 << 20) + extra_mem)
	);
	assert_eq!(
		reservation["floor_memory_bytes"],
		json!(base_mem.min(256 << 20) + extra_mem)
	);

	// Node-guard v2_limits received outer-added cpu_millis & memory_bytes.
	let guard_calls = cluster.guard_requests.lock().unwrap().clone();
	assert!(guard_calls.iter().any(|call| {
		call["action"] == "v2_limits"
			&& call["cpu_millis"] == json!(base_cpu + extra_cpu)
			&& call["memory_bytes"] == json!(base_mem + extra_mem)
	}));

	// Shared and private volumes/mounts isolation.
	let volumes = spec["volumes"].as_array().unwrap();
	let vol = |name: &str| volumes.iter().find(|v| v["name"] == name).unwrap();
	assert_eq!(vol("acp-context")["emptyDir"]["medium"], json!("Memory"));
	assert_eq!(vol("acp-context")["emptyDir"]["sizeLimit"], json!("512Mi"));
	assert_eq!(vol("acp-exec")["emptyDir"]["medium"], json!("Memory"));
	assert_eq!(vol("acp-exec")["emptyDir"]["sizeLimit"], json!("4Mi"));
	assert_eq!(
		vol("acp-auth-state")["emptyDir"]["sizeLimit"],
		json!("16Mi")
	);
	assert_eq!(
		vol("acp-auth-home")["emptyDir"]["sizeLimit"],
		json!("128Mi")
	);
	assert_eq!(vol("acp-auth-tmp")["emptyDir"]["sizeLimit"], json!("64Mi"));

	let exec_mounts = exec_c["volumeMounts"].as_array().unwrap();
	let auth_mounts = auth_c["volumeMounts"].as_array().unwrap();
	assert!(exec_mounts.iter().any(|m| m["name"] == "acp-context"
		&& m["mountPath"] == "/context"
		&& m["readOnly"] == true));
	assert!(
		exec_mounts
			.iter()
			.any(|m| m["name"] == "acp-exec" && m["mountPath"] == "/run/aidash-acp-exec")
	);
	assert!(exec_mounts.iter().any(|m| m["name"] == "scratch"
		&& m["mountPath"] == "/run/aidash-acp-stage"
		&& m["subPath"] == "acp-stage"));
	for private in ["acp-auth-state", "acp-auth-home", "acp-auth-tmp"] {
		assert!(
			!exec_mounts.iter().any(|m| m["name"] == private),
			"execution must never mount {private}"
		);
	}
	assert!(
		auth_mounts.iter().any(|m| m["name"] == "scratch"
			&& m["mountPath"] == "/work"
			&& m["subPath"] == "scratch")
	);
	assert!(auth_mounts.iter().any(|m| m["name"] == "scratch"
		&& m["mountPath"] == "/run/aidash-acp-stage"
		&& m["subPath"] == "acp-stage"));
	assert!(auth_mounts.iter().any(|m| m["name"] == "acp-context"
		&& m["mountPath"] == "/context"
		&& m["readOnly"] != true));
	assert!(
		auth_mounts
			.iter()
			.any(|m| m["name"] == "acp-exec" && m["mountPath"] == "/run/aidash-acp-exec")
	);
	assert!(
		auth_mounts
			.iter()
			.any(|m| m["name"] == "acp-auth-state" && m["mountPath"] == "/run/aidash-acp")
	);
	assert!(
		auth_mounts
			.iter()
			.any(|m| m["name"] == "acp-auth-home" && m["mountPath"] == "/var/lib/aidash-acp")
	);
	assert!(
		auth_mounts
			.iter()
			.any(|m| m["name"] == "acp-auth-tmp" && m["mountPath"] == "/tmp")
	);
	assert!(
		!auth_mounts
			.iter()
			.any(|m| m["mountPath"] == "/scratch-system"
				|| m["name"] == "operations"
				|| m["name"] == "helpers")
	);

	// Dedicated NetworkPolicy allows control + vendor proxy_url; 1-container policy does not.
	let policies = cluster.policies.lock().unwrap().clone();
	let base_egress = policies
		.iter()
		.find(|p| p["metadata"]["name"] == "aidash-v2-egress")
		.unwrap()["spec"]["egress"]
		.to_string();
	assert!(!base_egress.contains("192.0.2.99"));
	let delegated_policy = policies
		.iter()
		.find(|p| p["metadata"]["name"] == "aidash-v2-delegated-auth-egress")
		.unwrap();
	assert_eq!(
		delegated_policy["spec"]["podSelector"]["matchLabels"]["aidash.run/delegated-auth"],
		json!("true")
	);
	let delegated_egress = delegated_policy["spec"]["egress"].to_string();
	assert!(delegated_egress.contains("192.0.2.30/32"));
	assert!(delegated_egress.contains("192.0.2.99/32"));

	// Settings hash rejects reusing a 2-container Pod as a 1-container Pod.
	let single_ensure = request("pod_ensure");
	refused(&server, &single_ensure, "settings_mismatch").await;

	// Node memory admission rejects base_mem + 1 GiB > 16 GiB node allocatable.
	let mut too_big = ensure.clone();
	too_big["body"]["placement"]["pod_id"] = json!(Uuid::new_v4());
	too_big["body"]["placement"]["layer_id"] = json!(Uuid::new_v4());
	too_big["body"]["memory_bytes"] = json!(16_u64 << 30);
	refused(&server, &too_big, "admission_failed").await;
	server.shutdown().await;
}

#[tokio::test]
async fn delegated_auth_turn_rejects_single_container_pod_with_pod_discarded() {
	let rig = Rig::new().await;
	let _ = rig.running().await;
	let id = Uuid::new_v4();
	// Single-container Pod lacks `acp-auth` container -> 409 pod_discarded.
	refused(&rig.server, &delegated_turn("start", id), "pod_discarded").await;

	// Non-antigravity harness is rejected with 400 invalid_request.
	let mut wrong_harness = delegated_turn("start", Uuid::new_v4());
	wrong_harness["body"]["harness"] = json!("claude_code");
	let (status, denial) = send(&rig.server, &wrong_harness).await;
	assert_eq!(status, 400, "{denial}");
	assert_eq!(denial["code"], "invalid_request");
}

#[tokio::test]
async fn delegated_auth_turn_runs_cancels_and_suspends_both_containers_fail_closed() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let image = format!("acp@sha256:{}", "b".repeat(64));
	let config = json!({"external_agent_jobs":{
		"image":image,
		"proxy_url":"http://192.0.2.99:3128",
		"egress_ip":"192.0.2.30","egress_port":8080
	}});
	let server = Server::start_with(&cluster, root.path(), config).await;
	let mut ensure = request("pod_ensure");
	ensure["body"]["delegated_auth"] = json!(true);
	let receipt = accepted(&server, &ensure).await;
	let pod_name = receipt["pod"].as_str().unwrap().to_owned();

	// 1. Start a delegated Antigravity turn without gateway and verify full completion.
	let id = Uuid::new_v4();
	let start = delegated_turn("start", id);
	let running = accepted(&server, &start).await;
	assert_eq!(running, json!({"operation_id":id,"status":"running"}));

	timeout(Duration::from_secs(5), async {
		while accepted(&server, &delegated_turn("status", id)).await["status"] == "running" {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	let completed = accepted(&server, &delegated_turn("status", id)).await;
	assert_eq!(completed["status"], "completed");
	assert_eq!(completed["exit_code"], 0);

	// Verify `acp-auth` exec command, env vars, stdin token, and `terminate-all`.
	{
		let auth_execs = cluster.acp_auth_execs.lock().unwrap();
		let (cmd, stdin) = auth_execs
			.iter()
			.find(|(c, _)| c.ends_with(&["/usr/local/bin/aidash-acp".into(), "control".into()]))
			.expect("acp-auth control exec recorded");
		assert_eq!(stdin, "control-canary\n");
		for expected_env in [
			"AIDASH_ACP_HARNESS=antigravity",
			"AIDASH_ACP_CONTROL_TOKEN_STDIN=1",
			"AIDASH_ACP_DELEGATED_SANDBOX=1",
			&format!("AIDASH_ACP_OPERATION_ID={id}"),
			"AIDASH_ACP_EXEC_SOCKET=/run/aidash-acp-exec/exec.sock",
			"AIDASH_ACP_EXEC_TOKEN_FILE=/run/aidash-acp-exec/turn.token",
			"AIDASH_ACP_PROFILE_DIR=/var/lib/aidash-acp/home",
			"AIDASH_ACP_SESSION_DIR=/var/lib/aidash-acp/session",
			"AIDASH_ACP_WORK_DIR=/work",
			"AIDASH_ACP_CONTEXT_DIR=/context",
			"AIDASH_ACP_TEMP_DIR=/tmp",
			"AIDASH_ACP_STAGE_ROOT=/run/aidash-acp-stage",
			"AIDASH_ACP_STAGE_WORK_DIR=/work",
			&format!("AIDASH_ACP_STAGED_MANIFEST=/run/aidash-acp-stage/manifests/{id}.json"),
			"AIDASH_ACP_HTTPS_PROXY=http://192.0.2.99:3128",
		] {
			assert!(
				cmd.iter().any(|arg| arg == expected_env),
				"missing env {expected_env} in {cmd:?}"
			);
		}
		assert!(
			!cmd.iter().any(|arg| arg.contains("control-canary")),
			"control token must never appear in env/argv"
		);
		assert!(
			auth_execs
				.iter()
				.any(|(c, _)| c == &["/usr/local/bin/aidash-acp", "terminate-all"]),
			"acp-auth terminate-all must run on turn completion"
		);
	}
	// Verify `execution` ran `supervise normal acp-delegated` without control token in stdin/argv.
	assert!(cluster.commands.lock().unwrap().iter().any(|cmd| {
		cmd.windows(3)
			.any(|w| w == ["supervise", "normal", "acp-delegated"])
	}));

	// 2. Cancel fails closed when `acp-auth terminate-all` fails, then succeeds once confirmed.
	let hold = Cluster::arm(&cluster.acp_auth_hold);
	let cancel_id = Uuid::new_v4();
	accepted(&server, &delegated_turn("start", cancel_id)).await;
	hold.entered().await;
	cluster
		.fail_acp_auth_terminate
		.store(true, Ordering::SeqCst);
	refused(&server, &delegated_turn("cancel", cancel_id), "stop_failed").await;
	cluster
		.fail_acp_auth_terminate
		.store(false, Ordering::SeqCst);
	hold.release();
	let cancelled = accepted(&server, &delegated_turn("cancel", cancel_id)).await;
	assert_eq!(cancelled["status"], "cancelled");

	// 3. Suspend confirms both `execution` and `acp-auth` terminate-all.
	let mut suspend = request("pod_stop");
	suspend["path"] = json!(
		suspend["path"]
			.as_str()
			.unwrap()
			.replace("/stop", "/suspend")
	);
	suspend["body"]["run_id"] = suspend["body"]["placement"]["pod_id"].clone();
	let suspended = accepted(&server, &suspend).await;
	assert_eq!(suspended["outcome"], "suspended");
	// 2 from execution terminate-all (2 turn proofs) + 1 from acp-auth terminate-all.
	assert_eq!(suspended["terminated"], 3);
	assert!(cluster.pod(&pod_name).is_some());

	// 4. Rebind to G2, then fail `acp-auth terminate-all` on suspend -> fail-closed Discard!
	let mut gen2 = ensure.clone();
	gen2["body"]["placement"]["task_generation"] = json!(2);
	accepted(&server, &gen2).await;
	*cluster.acp_auth_termination.lock().unwrap() =
		Some(br#"{"confirmed":false,"terminated":2}"#.to_vec());
	let mut suspend2 = suspend.clone();
	suspend2["body"]["placement"]["task_generation"] = json!(2);
	let discarded_res = accepted(&server, &suspend2).await;
	assert_eq!(discarded_res["outcome"], "discarded");
	assert_eq!(discarded_res["reason"], "termination_unconfirmed");
	assert!(cluster.pod(&pod_name).is_none());
	server.shutdown().await;
}
