//! Trusted ACP Pod lifecycle tests under ADR 0279:
//! - five bounded Pod-local `emptyDir` volumes (`/profile`, `/session`, `/work`, `/context`,
//!   `/tmp`), zero PVCs
//! - gVisor `runsc`, `automountServiceAccountToken: false`, restricted `NetworkPolicy`
//! - direct `aidash-acp control` entrypoint with zero `kubectl exec` driving
//! - `aidash.dev/allocation-receipt` finalizer and durable billing receipt delivery
//! - concurrent `EphemeralSnapshot` execution for Gateway and verified `snapshot_harnesses`,
//!   and `MasterSerialized` execution for unverified harnesses and sign-in jobs.

use super::{Cluster, Server, assert_clean, refusal, request};
use aidash_runner::kube_transport::KubeTransport;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use tokio::time::{Duration, timeout};
use uuid::Uuid;

const JOBS: &str = "/v3/external-agent-jobs";

fn acp_config(harnesses: &[&str]) -> Value {
	json!({"external_agent_jobs": {
		"image": request("pod_ensure")["body"]["image"],
		"proxy_ip": "192.0.2.20",
		"proxy_port": 3128,
		"control_endpoint": "http://192.0.2.30:8080",
		"snapshot_harnesses": harnesses,
	}})
}

fn job(call: Value, mode: Option<&str>) -> (Value, String) {
	let id = Uuid::new_v4().to_string();
	let mut body = request("external_agent_job")["body"].clone();
	body["operation_id"] = json!(id);
	body["tenant"] = json!("acme");
	body["job"]["request"] = call;
	body["control"] = json!({
		"url": format!("http://192.0.2.30:8080/internal/acp/v1/jobs/{id}"),
		"token": "test-control-token",
	});
	if let Some(mode) = mode {
		body["profile_mode"] = json!(mode);
	}
	(body, id)
}

fn prompt(mode: Option<&str>) -> (Value, String) {
	job(json!({"operation": "prompt", "text": "Work"}), mode)
}

async fn settled(server: &Server, id: &str) -> Value {
	timeout(Duration::from_secs(10), async {
		loop {
			let job = server.call(&format!("{JOBS}/{id}"), None).await;
			if matches!(
				job["status"].as_str(),
				Some("completed" | "failed" | "cancelled" | "uncertain")
			) {
				return job;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap()
}

async fn until(condition: impl Fn() -> bool) {
	timeout(Duration::from_secs(5), async {
		while !condition() {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
}

fn named<'a>(created: &'a [Value], name: &str) -> &'a Value {
	created
		.iter()
		.find(|o| o["metadata"]["name"] == name)
		.unwrap_or_else(|| panic!("{name} was not created"))
}

#[tokio::test]
async fn trusted_acp_pod_uses_five_empty_dirs_direct_control_and_zero_pvcs_or_exec() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let mut req = request("external_agent_job")["body"].clone();
	let id = req["operation_id"].as_str().unwrap().to_owned();
	let path = format!("{JOBS}/{id}");
	let control_secret = "aidash-acp-op-v1.never-persist-control-token";
	let gateway_secret = "private-gateway-test-token";
	req["tenant"] = json!("acme");
	req["job"]["harness"] = json!("claude_code");
	req["job"]["gateway"] = json!({
		"base_url": "https://gateway.example.test/api",
		"headers": {"Authorization": gateway_secret},
	});
	req["control"] = json!({
		"url": format!("https://aidash-backend.aidash.svc:8443/internal/acp/v1/jobs/{id}"),
		"token": control_secret,
		"egress_ip": "192.0.2.40",
		"egress_port": 8443,
	});

	let accepted = server.call(JOBS, Some(&req)).await;
	assert_eq!(accepted["status"], "accepted");
	assert_eq!(accepted["effective_profile_mode"], "ephemeral_snapshot");

	let done = settled(&server, &id).await;
	assert_eq!(done["status"], "completed");
	assert_eq!(done["exit_code"], 0);

	// Neither transient secret may ever reach the Runner journal on disk.
	assert_clean(root.path(), control_secret);
	assert_clean(root.path(), gateway_secret);

	// Zero PersistentVolumeClaims created, zero snapshotter Pods, zero kubectl exec calls.
	assert!(cluster.claim_names().is_empty());
	let commands = cluster.commands.lock().unwrap().clone();
	assert!(
		!commands
			.iter()
			.any(|cmd| cmd[0] == "/usr/local/bin/aidash-acp"),
		"Runner must not drive aidash-acp over kubectl exec: {commands:?}"
	);

	// Verify the created ACP Pod spec matches ADR 0279 Decisions 1, 2, 3.
	let created = cluster.created.lock().unwrap().clone();
	let pod = named(&created, &format!("acp-job-{id}"));
	let spec = &pod["spec"];
	assert_eq!(spec["runtimeClassName"], "runsc");
	assert_eq!(spec["automountServiceAccountToken"], false);
	assert_eq!(
		pod["metadata"]["finalizers"],
		json!(["aidash.dev/allocation-receipt"])
	);
	let container = &spec["containers"][0];
	assert_eq!(
		container["command"],
		json!(["/usr/local/bin/aidash-acp", "control"])
	);
	assert_eq!(container["securityContext"]["runAsNonRoot"], true);
	assert_eq!(container["securityContext"]["readOnlyRootFilesystem"], true);

	let volumes = spec["volumes"].as_array().unwrap();
	assert_eq!(volumes.len(), 5);
	let mut sizes: Vec<(&str, &str)> = volumes
		.iter()
		.map(|v| {
			assert!(v.get("persistentVolumeClaim").is_none());
			(
				v["name"].as_str().unwrap(),
				v["emptyDir"]["sizeLimit"].as_str().unwrap(),
			)
		})
		.collect();
	sizes.sort();
	assert_eq!(
		sizes,
		[
			("context", "640Mi"),
			("profile", "512Mi"),
			("session", "512Mi"),
			("temp", "256Mi"),
			("work", "1Gi"),
		]
	);
	assert_eq!(
		container["resources"]["limits"]["ephemeral-storage"],
		"2944Mi"
	);
	let mounts = container["volumeMounts"].as_array().unwrap();
	let mut paths: Vec<&str> = mounts
		.iter()
		.map(|mount| mount["mountPath"].as_str().unwrap())
		.collect();
	paths.sort();
	assert_eq!(paths, ["/context", "/profile", "/session", "/tmp", "/work"]);
	// `aidash-acp control` ends the turn and saves it after SIGTERM.
	assert_eq!(spec["terminationGracePeriodSeconds"], 60);

	// NetworkPolicy allows vendor proxy + internal ACP control endpoint.
	let policies = cluster.policies.lock().unwrap().clone();
	let egress = policies.last().unwrap()["spec"]["egress"]
		.as_array()
		.unwrap();
	assert!(
		egress
			.iter()
			.any(|r| r["to"][0]["ipBlock"]["cidr"] == "192.0.2.20/32")
	);
	assert!(
		egress
			.iter()
			.any(|r| r["to"][0]["ipBlock"]["cidr"] == "192.0.2.40/32"
				&& r["ports"][0]["port"] == 8443)
	);

	// Billing allocation receipt was recorded for the ACP Pod before deletion.
	assert!(cluster.pod(&format!("acp-job-{id}")).is_none());
	let receipts = server.call("/v1/allocations/receipts", None).await;
	assert!(
		receipts["receipts"]
			.as_array()
			.unwrap()
			.iter()
			.any(|r| r["operation_id"] == id),
		"missing billing allocation receipt for ACP Pod: {receipts}"
	);

	// Acknowledge and verify idempotent replay.
	assert_eq!(
		server.call(&format!("{path}/ack"), Some(&json!({}))).await["acknowledged"],
		true
	);
	assert_eq!(server.call(JOBS, Some(&req)).await["status"], "completed");
}

#[tokio::test]
async fn every_harness_runs_through_the_gateway_without_waiting_for_its_profile() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster.hold_acp.store(true, Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;
	for harness in ["claude_code", "codex", "antigravity"] {
		let jobs = [prompt(None), prompt(None)];
		for (mut job, _) in jobs.clone() {
			job["job"]["harness"] = json!(harness);
			job["job"]["gateway"] = json!({
				"base_url": "http://egress.aidash.svc:8950/v3/external-agent-gateway",
				"headers": {"x-aidash-external-agent-gateway": "gateway-token"},
			});
			let accepted = server.call(JOBS, Some(&job)).await;
			assert_eq!(accepted["status"], "accepted", "{harness}: {accepted}");
			assert_eq!(accepted["effective_profile_mode"], "ephemeral_snapshot");
		}
		let pods = jobs.each_ref().map(|(_, id)| format!("acp-job-{id}"));
		until(|| pods.iter().all(|pod| cluster.pod(pod).is_some())).await;
		for pod in &pods {
			cluster.finish_acp(pod, 0);
		}
		for (_, id) in &jobs {
			assert_eq!(settled(&server, id).await["status"], "completed");
		}
	}
	assert_clean(root.path(), "gateway-token");
}

#[tokio::test]
async fn a_job_outside_the_contract_is_refused() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let job = request("external_agent_job")["body"].clone();
	let file = json!([{"id":Uuid::new_v4(),"size":1,"path":"a","digest":"a".repeat(64)}]);
	let gateway = json!({"base_url":"https://gateway.example.test/api","headers":{"a":"b"}});
	for (path, field, value) in [
		("", "profile_id", json!("A".repeat(64))),
		("/job", "harness", json!("other")),
		("/job", "timeout_seconds", json!(0)),
		("/job", "timeout_seconds", json!(3601)),
		("/job", "permission_wait_seconds", json!(0)),
		(
			"/job",
			"gateway",
			json!({"base_url":"ftp://gateway.example.test/api","headers":{"a":"b"}}),
		),
		(
			"/job",
			"gateway",
			json!({"base_url":"https://gateway.example.test/api","headers":{}}),
		),
		("/job", "future", json!(true)),
		(
			"",
			"control",
			json!({"url": "ftp://bad.test", "token": "t"}),
		),
		(
			"",
			"control",
			json!({"url": "https://ok.test/acp", "token": ""}),
		),
	] {
		let mut wrong = job.clone();
		wrong.pointer_mut(path).unwrap()[field] = value;
		let (status, refusal) = server.exchange(JOBS, Some(&wrong)).await;
		assert_eq!(status, 400, "{path}/{field}: {refusal}");
	}
	let mut silent = job.clone();
	silent["job"]["request"] = json!({"operation":"authenticate"});
	for (field, value) in [
		("files", file),
		("permission_wait_seconds", json!(5)),
		("gateway", gateway),
	] {
		let mut wrong = silent.clone();
		let part = if field == "files" { "" } else { "/job" };
		wrong.pointer_mut(part).unwrap()[field] = value;
		assert_eq!(server.exchange(JOBS, Some(&wrong)).await.0, 400, "{field}");
	}
	let mut large = job.clone();
	large["job"]["request"]["text"] = json!("x".repeat(1 << 20));
	assert_eq!(
		server.exchange(JOBS, Some(&large)).await,
		(413, refusal("external_agent_job_too_large"))
	);

	// The server names no model with a null.
	let mut unnamed = job;
	unnamed["job"]["request"]["model"] = json!(null);
	assert_eq!(
		server.call(JOBS, Some(&unnamed)).await["status"],
		"accepted"
	);
}

#[tokio::test]
async fn cancellation_fences_delayed_jobs_and_force_stops_running_pod() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster.hold_acp.store(true, Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;

	// Unknown cancel fences a delayed submission.
	let req = request("external_agent_job")["body"].clone();
	let path = format!("{JOBS}/{}/cancel", req["operation_id"].as_str().unwrap());
	let answer = server.call(&path, Some(&json!({}))).await;
	assert_eq!(answer["status"], "cancelled");
	assert_eq!(answer["unknown"], true);
	assert_eq!(server.call(JOBS, Some(&req)).await["status"], "cancelled");

	// Cancelling a running ACP Pod force-stops and retires it.
	let (running_req, id) = prompt(None);
	server.call(JOBS, Some(&running_req)).await;
	let pod_name = format!("acp-job-{id}");
	until(|| cluster.pod(&pod_name).is_some()).await;
	server
		.call(&format!("{JOBS}/{id}/cancel"), Some(&json!({})))
		.await;
	let done = settled(&server, &id).await;
	assert_eq!(done["status"], "cancelled");
	assert!(cluster.pod(&pod_name).is_none());
}

#[tokio::test]
async fn a_job_sent_to_another_runner_instance_is_refused() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let mut job = request("external_agent_job")["body"].clone();
	job["instance"] = json!(Uuid::from_u128(77));
	let (status, refused) = server.exchange(JOBS, Some(&job)).await;
	assert_eq!(
		(status, &refused["code"]),
		(409, &json!("operation_conflict"))
	);
	job["instance"] = server.call("/v1/health", None).await["instance"].clone();
	assert_eq!(server.call(JOBS, Some(&job)).await["status"], "accepted");
}

#[tokio::test]
async fn capabilities_advertise_external_storage_and_direct_control() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let health = server.call(JOBS, None).await;
	assert_eq!(
		health["capabilities"],
		json!({
			"profile_modes": ["master_serialized", "ephemeral_snapshot"],
			"snapshot_strategy": "external_storage",
			"structured_failures": true,
			"credential_generation": true,
			"gateway_ephemeral_profile": true,
			"direct_control": true,
		})
	);

	let valid = request("external_agent_job")["body"].clone();
	for (key, value) in [
		("profile_mode", json!(null)),
		("profile_mode", json!("shared")),
		("credential_generation", json!(null)),
		("credential_generation", json!(-1)),
		("credential_generation", json!(true)),
	] {
		let mut invalid = valid.clone();
		invalid[key] = value;
		assert_eq!(
			server.exchange(JOBS, Some(&invalid)).await.0,
			400,
			"{invalid}"
		);
	}
	let mut sign_in = valid.clone();
	sign_in["job"]["request"] = json!({"operation": "authenticate"});
	sign_in["profile_mode"] = json!("ephemeral_snapshot");
	assert_eq!(server.exchange(JOBS, Some(&sign_in)).await.0, 400);

	// Unverified harness serializes even if caller asks for ephemeral_snapshot.
	let mut job = valid;
	job["profile_mode"] = json!("ephemeral_snapshot");
	job["credential_generation"] = json!(7);
	let accepted = server.call(JOBS, Some(&job)).await;
	assert_eq!(accepted["effective_profile_mode"], "master_serialized");
	assert_eq!(accepted["credential_generation"], 7);
	// The generation is part of the job's identity.
	job["credential_generation"] = json!(8);
	assert_eq!(server.exchange(JOBS, Some(&job)).await.0, 409);
}

#[tokio::test]
async fn verified_snapshot_harnesses_run_concurrently_while_unverified_serialize() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster.hold_acp.store(true, Ordering::SeqCst);
	let server = Server::start_with(&cluster, root.path(), acp_config(&["codex"])).await;

	// Two jobs on verified `codex` (including a follow-up session turn!) launch concurrently.
	let (first, first_id) = prompt(Some("ephemeral_snapshot"));
	let (second, second_id) = job(
		json!({"operation": "prompt", "text": "Follow up", "session": "s-1"}),
		Some("ephemeral_snapshot"),
	);
	assert_eq!(
		server.call(JOBS, Some(&first)).await["effective_profile_mode"],
		"ephemeral_snapshot"
	);
	assert_eq!(
		server.call(JOBS, Some(&second)).await["effective_profile_mode"],
		"ephemeral_snapshot"
	);
	let first_pod = format!("acp-job-{first_id}");
	let second_pod = format!("acp-job-{second_id}");
	until(|| cluster.pod(&first_pod).is_some() && cluster.pod(&second_pod).is_some()).await;
	cluster.finish_acp(&first_pod, 0);
	cluster.finish_acp(&second_pod, 0);
	assert_eq!(settled(&server, &first_id).await["status"], "completed");
	assert_eq!(settled(&server, &second_id).await["status"], "completed");

	// Two jobs on unverified `antigravity` serialize on the profile queue.
	let (mut third, third_id) = prompt(Some("ephemeral_snapshot"));
	let (mut fourth, fourth_id) = prompt(Some("ephemeral_snapshot"));
	third["job"]["harness"] = json!("antigravity");
	fourth["job"]["harness"] = json!("antigravity");
	assert_eq!(
		server.call(JOBS, Some(&third)).await["effective_profile_mode"],
		"master_serialized"
	);
	assert_eq!(
		server.call(JOBS, Some(&fourth)).await["effective_profile_mode"],
		"master_serialized"
	);
	let third_pod = format!("acp-job-{third_id}");
	let fourth_pod = format!("acp-job-{fourth_id}");
	until(|| cluster.pod(&third_pod).is_some()).await;
	tokio::time::sleep(Duration::from_millis(150)).await;
	assert!(
		cluster.pod(&fourth_pod).is_none(),
		"unverified harness must not start a second concurrent Pod"
	);
	cluster.finish_acp(&third_pod, 0);
	assert_eq!(settled(&server, &third_id).await["status"], "completed");
	until(|| cluster.pod(&fourth_pod).is_some()).await;
	cluster.finish_acp(&fourth_pod, 0);
	assert_eq!(settled(&server, &fourth_id).await["status"], "completed");
}

#[tokio::test]
async fn failed_acp_pod_reports_uncertain_and_exit_code() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	*cluster.acp_exit_code.lock().unwrap() = Some(137);
	let server = Server::start(&cluster, root.path()).await;
	let (body, id) = prompt(None);
	server.call(JOBS, Some(&body)).await;
	let done = settled(&server, &id).await;
	assert_eq!(done["status"], "uncertain");
	assert_eq!(done["exit_code"], 137);
}

#[tokio::test]
async fn startup_deletes_orphaned_acp_job_pods_only() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	for (name, labels, annotations) in [
		(
			"acp-job-00000000-0000-0000-0000-000000000099",
			json!({"aidash-external-agent-job": "true"}),
			json!({"aidash/operation": "00000000-0000-0000-0000-000000000099"}),
		),
		(
			"acp-unnamed",
			json!({"aidash-external-agent-job": "true"}),
			json!({}),
		),
		(
			"unrelated-pod",
			json!({}),
			json!({"aidash/operation": Uuid::new_v4()}),
		),
	] {
		let pod = json!({
			"metadata": {"name": name, "labels": labels, "annotations": annotations},
			"spec": {"containers": [{"name": "acp", "image": "runner"}]},
		});
		cluster
			.create(&serde_json::from_value(pod).unwrap())
			.await
			.unwrap();
	}
	let _server = Server::start(&cluster, root.path()).await;
	assert!(
		cluster
			.pod("acp-job-00000000-0000-0000-0000-000000000099")
			.is_none()
	);
	assert!(cluster.pod("acp-unnamed").is_some());
	assert!(cluster.pod("unrelated-pod").is_some());
}
