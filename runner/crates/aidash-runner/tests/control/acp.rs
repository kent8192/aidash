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
