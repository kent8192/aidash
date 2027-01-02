//! Auth jobs are short-lived and isolated from Execution Pod turns.
use super::{Cluster, Server, assert_clean, request};
use aidash_runner::kube_transport::KubeTransport;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use tokio::time::{Duration, timeout};
use uuid::Uuid;

const JOBS: &str = "/v3/external-agent-jobs";

fn job(operation: &str) -> (Value, String) {
	let id = Uuid::new_v4().to_string();
	let mut body = request("external_agent_job")["body"].clone();
	body["operation_id"] = json!(id);
	body["tenant"] = json!("acme");
	body["job"] =
		json!({"harness":"claude_code","timeout_seconds":60,"request":{"operation":operation}});
	body["control"] = json!({
		"url": format!("http://192.0.2.30:8080/internal/acp/v1/auth-jobs/{id}"),
		"token": "test-control-token",
	});
	(body, id)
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
async fn renewal_uses_an_isolated_pod_and_delivers_the_token_over_stdin() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster.hold_acp.store(true, Ordering::SeqCst);
	let server = Server::start_with(
		&cluster,
		root.path(),
		json!({"external_agent_jobs":{
        "image":request("pod_ensure")["body"]["image"],"proxy_ip":"192.0.2.20","proxy_port":3128,
        "gateway_ip":"192.0.2.60","gateway_port":8950}}),
	)
	.await;
	let (mut req, id) = job("renew");
	let path = format!("{JOBS}/{id}");
	let control_secret = "aidash-acp-op-v1.never-persist-control-token";
	req["control"] = json!({
		"url": format!("https://aidash-backend.aidash.svc:8443/internal/acp/v1/auth-jobs/{id}"),
		"token": control_secret,
		"egress_ip": "192.0.2.40",
		"egress_port": 8443,
	});

	let accepted = server.call(JOBS, Some(&req)).await;
	assert_eq!(accepted["status"], "accepted");
	until(|| !cluster.acp_inputs.lock().unwrap().is_empty()).await;
	assert_eq!(
		*cluster.acp_inputs.lock().unwrap(),
		[format!("{control_secret}\n")]
	);
	cluster.finish_acp(&format!("acp-job-{id}"), 0);
	let done = settled(&server, &id).await;
	assert_eq!(done["status"], "completed");
	assert_eq!(done["exit_code"], 0);

	assert_clean(root.path(), control_secret);
	assert!(cluster.claim_names().is_empty());
	assert!(!format!("{:?}", cluster.commands.lock().unwrap()).contains(control_secret));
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
		pod["metadata"]["labels"]["aidash-external-agent-job"],
		"sign-in"
	);
	assert!(!pod.to_string().contains(control_secret));
	assert!(
		container["env"]
			.to_string()
			.contains("AIDASH_ACP_HTTPS_PROXY")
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
	assert_eq!(
		policies.last().unwrap()["spec"]["podSelector"]["matchLabels"]["aidash-external-agent-job"],
		"sign-in"
	);
	let egress = policies.last().unwrap()["spec"]["egress"]
		.as_array()
		.unwrap();
	assert_eq!(egress.len(), 2);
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
async fn auth_jobs_refuse_turns_and_serialize_updates_of_one_account() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster.hold_acp.store(true, Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;
	for call in [
		json!({"operation":"prompt","text":"Work","model":null}),
		json!({"operation":"recover_history","session":"prior"}),
	] {
		let mut req = job("authenticate").0;
		req["job"]["request"] = call;
		let (status, response) = server.exchange(JOBS, Some(&req)).await;
		assert_eq!(status, 400);
		assert_eq!(response["code"], "invalid_request");
	}
	let (first, id) = job("authenticate");
	let (next, second) = job("renew");
	assert_eq!(server.call(JOBS, Some(&first)).await["status"], "accepted");
	until(|| cluster.acp_inputs.lock().unwrap().len() == 1).await;
	assert_eq!(server.call(JOBS, Some(&next)).await["status"], "accepted");
	assert!(cluster.pod(&format!("acp-job-{second}")).is_none());
	cluster.finish_acp(&format!("acp-job-{id}"), 0);
	assert_eq!(settled(&server, &id).await["status"], "completed");
	until(|| cluster.acp_inputs.lock().unwrap().len() == 2).await;
	cluster.finish_acp(&format!("acp-job-{second}"), 0);
	assert_eq!(settled(&server, &second).await["status"], "completed");
}

#[tokio::test]
async fn a_job_outside_the_contract_is_refused() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let job = job("authenticate").0;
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
}

#[tokio::test]
async fn cancellation_fences_delayed_jobs_and_force_stops_running_pod() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster.hold_acp.store(true, Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;

	// Unknown cancel fences a delayed submission.
	let req = job("renew").0;
	let path = format!("{JOBS}/{}/cancel", req["operation_id"].as_str().unwrap());
	let answer = server.call(&path, Some(&json!({}))).await;
	assert_eq!(answer["status"], "cancelled");
	assert_eq!(answer["unknown"], true);
	assert_eq!(server.call(JOBS, Some(&req)).await["status"], "cancelled");

	// Cancelling a running ACP Pod force-stops and retires it.
	let (running_req, id) = job("authenticate");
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
	let mut job = job("inspect_authentication").0;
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
async fn capabilities_advertise_direct_control() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let health = server.call(JOBS, None).await;
	assert_eq!(
		health["capabilities"],
		json!({"structured_failures":true,"direct_control":true})
	);
}

#[tokio::test]
async fn failed_acp_pod_reports_uncertain_and_exit_code() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	*cluster.acp_exit_code.lock().unwrap() = Some(137);
	let server = Server::start(&cluster, root.path()).await;
	let (body, id) = job("authenticate");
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
			json!({"aidash-external-agent-job": "sign-in"}),
			json!({"aidash/operation": "00000000-0000-0000-0000-000000000099"}),
		),
		(
			"acp-unnamed",
			json!({"aidash-external-agent-job": "sign-in"}),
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
