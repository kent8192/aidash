use super::{Cluster, Server, assert_clean, refusal, request};
use aidash_runner::kube_transport::KubeTransport;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use tokio::time::{Duration, timeout};
use uuid::Uuid;
const JOBS: &str = "/v3/external-agent-jobs";
#[tokio::test]
async fn authenticated_staging_replays_and_retirement() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let mut req = request("external_agent_job")["body"].clone();
	let id = req["operation_id"].as_str().unwrap().to_owned();
	let file = Uuid::new_v4();
	let path = format!("{JOBS}/{id}");
	req["job"]["harness"] = json!("claude_code");
	req["job"]["gateway"] = json!({"base_url":"https://gateway.example.test/api","headers":{"Authorization":"private-test-token"}});
	req["files"] = json!([{"id":file,"size":3,"path":"sample","digest":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}]);
	assert_eq!(
		server.call(JOBS, Some(&req)).await["status"],
		"awaiting_files"
	);
	assert_clean(root.path(), "private-test-token");
	assert_eq!(server.call("/v1/activity", None).await["busy"], true);
	assert_eq!(
		server
			.exchange(&format!("{path}/start"), Some(&json!({})))
			.await
			.0,
		409
	);
	let input = format!("{path}/inputs/{file}?offset=0");
	for _ in 0..2 {
		assert_eq!(
			server.call(&input, Some(&json!({"data":"YWJj"}))).await["received"],
			3
		);
	}
	// The server ends the job on this code and message.
	assert_eq!(
		server.exchange(&input, Some(&json!({"data":"YWJk"}))).await,
		(409, refusal("external_agent_input_changed"))
	);
	assert_eq!(
		server
			.call(&format!("{path}/start"), Some(&json!({})))
			.await["status"],
		"accepted"
	);
	timeout(Duration::from_secs(5), async {
		loop {
			let job = server.call(&path, None).await;
			if job["status"] == "completed" {
				assert_eq!(job["reply"]["status"], "stopped");
				break;
			}
			assert!(
				matches!(
					job["status"].as_str(),
					Some("starting" | "accepted" | "dispatching" | "retiring")
				),
				"{job}"
			);
			tokio::task::yield_now().await;
		}
	})
	.await
	.unwrap();
	assert_eq!(
		server.call(&format!("{path}/ack"), Some(&json!({}))).await["acknowledged"],
		true
	);
	assert!(server.call(&path, None).await.get("reply").is_none());
	assert_eq!(server.call(JOBS, Some(&req)).await["status"], "completed");
	assert_clean(root.path(), "private-test-token");
	let commands = cluster.commands.lock().unwrap();
	assert_eq!(
		commands
			.iter()
			.filter(|cmd| cmd[0] == "/usr/local/bin/aidash-acp"
				&& cmd.get(1).is_some_and(|a| a.starts_with("/opt/")))
			.count(),
		1
	);
	assert!(!format!("{commands:?}").contains("private-test-token"));
}

/// A chunk goes on where the staged bytes end, also after a write broke off.
#[tokio::test]
async fn staged_chunks_leave_no_gap() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let mut req = request("external_agent_job")["body"].clone();
	let (file, other) = (Uuid::new_v4(), Uuid::new_v4());
	req["files"] = json!([{"id":file,"size":6,"path":"sample","digest":"a".repeat(64)}]);
	server.call(JOBS, Some(&req)).await;
	let path = format!("{JOBS}/{}/inputs", req["operation_id"].as_str().unwrap());
	let stage = async |file: &Uuid, offset: u64, data: &str| {
		let path = format!("{path}/{file}?offset={offset}");
		server.exchange(&path, Some(&json!({"data":data}))).await
	};
	assert_eq!(
		stage(&file, 3, "ZGVm").await,
		(409, refusal("external_agent_input_gap"))
	);
	for (offset, data) in [(0, "YQ=="), (0, "YWJj"), (3, "ZGVm"), (0, "YWJj")] {
		assert_eq!(stage(&file, offset, data).await.0, 200, "{offset} {data}");
	}
	let job = req["operation_id"].as_str().unwrap();
	let staged = root
		.path()
		.join(format!("external-agent-jobs/{job}.inputs/{file}"));
	assert_eq!(std::fs::read(staged).unwrap(), b"abcdef");
	assert_eq!(stage(&file, 6, "eA==").await.0, 400);
	assert_eq!(stage(&file, 7, "").await.0, 400);
	assert_eq!(stage(&other, 0, "YQ==").await.0, 409);
}

/// The journal compares a job by its digest, so a part the Runner cannot read
/// is refused and not dropped.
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
		("/job", "gateway", gateway),
		("/job", "future", json!(true)),
	] {
		let mut wrong = job.clone();
		wrong.pointer_mut(path).unwrap()[field] = value;
		let (status, refusal) = server.exchange(JOBS, Some(&wrong)).await;
		assert_eq!(status, 400, "{path}/{field}: {refusal}");
	}
	let mut silent = job.clone();
	silent["job"]["request"] = json!({"operation":"authenticate"});
	for (field, value) in [("files", file), ("permission_wait_seconds", json!(5))] {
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
async fn cancellation_fences_delayed_jobs() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let req = request("external_agent_job")["body"].clone();
	let path = format!("{JOBS}/{}/cancel", req["operation_id"].as_str().unwrap());
	// The answer says that no record was found: the caller may know that the
	// Runner had one, and then the job's end is unproven (#2197).
	let answer = server.call(&path, Some(&json!({}))).await;
	assert_eq!(answer["status"], "cancelled");
	assert_eq!(answer["unknown"], true);
	assert_eq!(server.call(JOBS, Some(&req)).await["status"], "cancelled");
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
async fn interactive_acp_permission_relay_delivers_answer_and_settles_completed() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster
		.interactive_permission
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;
	let mut req = request("external_agent_job")["body"].clone();
	req["operation_id"] = json!(Uuid::new_v4());
	req["job"]["permission_wait_seconds"] = json!(30);
	let id = req["operation_id"].as_str().unwrap().to_owned();
	let path = format!("{JOBS}/{id}");
	assert_eq!(server.call(JOBS, Some(&req)).await["status"], "accepted");
	// Wait until pending permission request appears on GET /v3/external-agent-jobs/{id}.
	timeout(Duration::from_secs(5), async {
		loop {
			let job = server.call(&path, None).await;
			if job["permissions"].as_array().is_some_and(|arr| {
				arr.iter()
					.any(|p| p["id"] == "perm-1" && p["state"] == "pending")
			}) {
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	// Answer permission request.
	let answered = server
		.call(
			&format!("{path}/permissions/perm-1"),
			Some(&json!({"answer": "allow_once"})),
		)
		.await;
	assert!(answered.get("permissions").is_none());
	// Answering again conflicts.
	assert_eq!(
		server
			.exchange(
				&format!("{path}/permissions/perm-1"),
				Some(&json!({"answer": "allow_once"})),
			)
			.await
			.0,
		409
	);
	// Job settles cleanly as completed (not uncertain) with the final reply separated from permission frames.
	timeout(Duration::from_secs(5), async {
		loop {
			let job = server.call(&path, None).await;
			if job["status"] == "completed" {
				assert_eq!(job["reply"]["status"], "stopped");
				assert_eq!(job["reply"]["reason"], "end_turn");
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	let sent = cluster.received_permission_answers.lock().unwrap();
	assert_eq!(
		sent.as_slice(),
		&[r#"{"permission_answer":{"answer":"allow_once","id":"perm-1"}}"#]
	);
}

#[tokio::test]
async fn profile_modes_are_validated_and_reported() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let health = server.call(JOBS, None).await;
	assert_eq!(
		health["capabilities"],
		json!({
			"profile_modes": ["master_serialized"],
			"snapshot_strategy": "serialized",
			"structured_failures": true,
			"credential_generation": true,
			"gateway_ephemeral_profile": false,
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

/// A Runner that lets jobs use profile copies, which no deployment can enable.
async fn copying(cluster: &Cluster, root: &std::path::Path, settings: Value) -> Server {
	Server::start_as(cluster, root, settings, |controller| {
		controller.with_disposable_profiles()
	})
	.await
}
/// The Runner settings of `Server::start`, plus profile snapshots.
fn snapshots(strategy: &str, harnesses: &[&str]) -> Value {
	json!({"external_agent_jobs": {
		"image": request("pod_ensure")["body"]["image"], "storage_class": "csi",
		"proxy_ip": "192.0.2.20", "proxy_port": 3128,
		"snapshot_strategy": strategy, "snapshot_harnesses": harnesses, "snapshot_wait_seconds": 5,
	}})
}
/// A new job on the same profile and harness. Returns its body and ID.
fn job(call: Value, mode: &str) -> (Value, String) {
	let id = Uuid::new_v4().to_string();
	let mut body = request("external_agent_job")["body"].clone();
	body["operation_id"] = json!(id);
	body["job"]["request"] = call;
	body["profile_mode"] = json!(mode);
	(body, id)
}
fn prompt(mode: &str) -> (Value, String) {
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
fn holds(cluster: &Cluster, pod: &str) -> bool {
	cluster.pod(pod).is_some()
}
fn named<'a>(created: &'a [Value], name: &str) -> &'a Value {
	created
		.iter()
		.find(|o| o["metadata"]["name"] == name)
		.unwrap_or_else(|| panic!("{name} was not created"))
}

#[tokio::test]
async fn a_snapshotter_copies_the_profile_and_the_copy_ends_with_the_job() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = copying(
		&cluster,
		root.path(),
		snapshots("snapshotter_pod", &["codex"]),
	)
	.await;
	// The mechanism exists, but nothing stores a session across Pods yet.
	let capabilities = server.call(JOBS, None).await["capabilities"].clone();
	assert_eq!(capabilities["snapshot_strategy"], "snapshotter_pod");
	assert_eq!(capabilities["profile_modes"], json!(["master_serialized"]));
	assert_eq!(capabilities["gateway_ephemeral_profile"], false);

	let (body, id) = prompt("ephemeral_snapshot");
	let accepted = server.call(JOBS, Some(&body)).await;
	assert_eq!(accepted["effective_profile_mode"], "ephemeral_snapshot");
	assert_eq!(settled(&server, &id).await["status"], "completed");

	let created = cluster.created.lock().unwrap().clone();
	let claim = format!("acp-profile-job-{id}");
	let copier = named(&created, &format!("acp-snap-{id}"));
	let spec = &copier["spec"];
	assert_eq!(spec["securityContext"]["fsGroup"], 10000);
	assert_eq!(
		spec["containers"][0]["securityContext"]["runAsNonRoot"],
		true
	);
	assert_eq!(
		spec["volumes"][0]["persistentVolumeClaim"]["readOnly"],
		true
	);
	assert_eq!(
		spec["volumes"][1]["persistentVolumeClaim"]["claimName"],
		json!(claim)
	);
	// Copying `/source/.` would change the metadata of the volume's root.
	let command = spec["containers"][0]["command"].to_string();
	assert!(command.contains("-mindepth"), "{command}");
	assert!(!command.contains("/source/."), "{command}");
	assert!(
		named(&created, &claim)["spec"].get("dataSource").is_none(),
		"a copied claim starts empty"
	);
	assert_eq!(
		named(&created, &format!("acp-job-{id}"))["spec"]["volumes"][0]["persistentVolumeClaim"]["claimName"],
		json!(claim)
	);
	// The master profile stays. The copied credentials do not.
	assert!(!cluster.claim_names().contains(&claim));
	assert!(!holds(&cluster, &format!("acp-snap-{id}")));
	assert!(
		cluster
			.claim_names()
			.iter()
			.any(|name| name.starts_with("acp-profile-"))
	);
}

#[tokio::test]
async fn a_clone_binds_after_its_pod_exists_and_then_frees_the_master_profile() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster.hold_clones.store(true, Ordering::SeqCst);
	let server = copying(&cluster, root.path(), snapshots("csi_clone", &["codex"])).await;
	// A volume no Pod ever mounted cannot be cloned, so the first job makes it.
	let (first, first_id) = prompt("ephemeral_snapshot");
	let accepted = server.call(JOBS, Some(&first)).await;
	assert_eq!(accepted["effective_profile_mode"], "master_serialized");
	assert_eq!(settled(&server, &first_id).await["status"], "completed");
	let (clone, clone_id) = prompt("ephemeral_snapshot");
	let (master, master_id) = prompt("master_serialized");
	let accepted = server.call(JOBS, Some(&clone)).await;
	assert_eq!(accepted["effective_profile_mode"], "ephemeral_snapshot");
	// `WaitForFirstConsumer` never binds a claim that no Pod uses.
	until(|| holds(&cluster, &format!("acp-job-{clone_id}"))).await;
	server.call(JOBS, Some(&master)).await;
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert!(
		!holds(&cluster, &format!("acp-job-{master_id}")),
		"the master profile is still being cloned"
	);
	cluster.hold_clones.store(false, Ordering::SeqCst);
	assert_eq!(settled(&server, &clone_id).await["status"], "completed");
	assert_eq!(settled(&server, &master_id).await["status"], "completed");
	let created = cluster.created.lock().unwrap().clone();
	let claim = format!("acp-profile-job-{clone_id}");
	let source = &named(&created, &claim)["spec"]["dataSource"];
	assert_eq!(source["kind"], "PersistentVolumeClaim");
	assert_eq!(
		source["name"],
		named(&created, &format!("acp-job-{master_id}"))["spec"]["volumes"][0]["persistentVolumeClaim"]
			["claimName"]
	);
	assert!(!cluster.claim_names().contains(&claim));
}

#[tokio::test]
async fn jobs_that_cannot_use_a_copy_report_the_master_profile() {
	let ephemeral = "ephemeral_snapshot";
	let fresh = json!({"operation": "prompt", "text": "Work"});
	for (harnesses, retain, request) in [
		(vec![], false, fresh.clone()),
		(vec!["claude_code"], false, fresh.clone()),
		// A retained volume would keep the copied credentials.
		(vec!["codex"], true, fresh),
		(
			vec!["codex"],
			false,
			json!({"operation": "prompt", "text": "More", "session": "s-1"}),
		),
		(
			vec!["codex"],
			false,
			json!({"operation": "recover_history", "session": "s-1"}),
		),
	] {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		cluster.retain_volumes.store(retain, Ordering::SeqCst);
		let server = copying(&cluster, root.path(), snapshots("csi_clone", &harnesses)).await;
		let (body, id) = job(request, ephemeral);
		let accepted = server.call(JOBS, Some(&body)).await;
		assert_eq!(
			accepted["effective_profile_mode"], "master_serialized",
			"{body}"
		);
		assert_eq!(settled(&server, &id).await["status"], "completed");
		let created = cluster.created.lock().unwrap();
		assert!(
			!created
				.iter()
				.any(|o| o["metadata"]["name"] == json!(format!("acp-profile-job-{id}")))
		);
	}
}

/// Until sessions have their own storage, a caller that asks for a copy still gets
/// the master profile, so its session can be continued (ADR 0252).
#[tokio::test]
async fn a_deployment_serializes_an_explicit_snapshot_request() {
	for strategy in ["csi_clone", "snapshotter_pod"] {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let settings = snapshots(strategy, &["codex"]);
		let server = Server::start_with(&cluster, root.path(), settings).await;
		for _ in 0..2 {
			let (body, id) = prompt("ephemeral_snapshot");
			let accepted = server.call(JOBS, Some(&body)).await;
			assert_eq!(accepted["effective_profile_mode"], "master_serialized");
			assert_eq!(settled(&server, &id).await["status"], "completed");
			assert!(
				!cluster
					.created
					.lock()
					.unwrap()
					.iter()
					.any(|o| o["metadata"]["name"] == json!(format!("acp-profile-job-{id}")))
			);
		}
	}
}

/// What an ACP process printed before it died in the middle of a record.
fn interrupted() -> Vec<u8> {
	let record = |sequence: u64, source: &str, method: &str, payload: Value| {
		json!({"actor":"external_agent","source":source,"sequence":sequence,
			"observed_at_unix_ms":1,"session_id":"sess-1","method":method,"payload":payload})
	};
	let queued = record(1, "client", "session/prompt", json!({"phase":"queued"}));
	let update = record(
		2,
		"live",
		"session/update",
		json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Half"}}),
	);
	format!("{queued}\n{update}\n{{\"sequence\":3,\"sou").into_bytes()
}

#[tokio::test]
async fn an_interrupted_prompt_reports_its_history_exit_code_and_files() {
	let changed =
		json!([{"id":Uuid::new_v4(),"path":"draft.txt","size":3,"digest":"a".repeat(64)}]);
	for (files, state) in [
		(Some(json!([])), "absent"),
		(Some(changed), "not_collected"),
		(None, "not_collected"),
	] {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		*cluster.acp_dies_after.lock().unwrap() = Some(interrupted());
		*cluster.acp_files.lock().unwrap() = files;
		let server = Server::start(&cluster, root.path()).await;
		let (body, id) = prompt("master_serialized");
		server.call(JOBS, Some(&body)).await;
		let job = settled(&server, &id).await;
		assert_eq!(job["status"], "uncertain");
		assert_eq!(job["exit_code"], 137);
		assert_eq!(job["artifacts_state"], state);
		assert!(job.get("artifacts").is_none());
		let reply = &job["reply"];
		assert_eq!(reply["session"], "sess-1");
		assert_eq!(reply["prompt_queued"], true);
		assert_eq!(reply["history_truncated"], true);
		assert_eq!(reply["records"].as_array().unwrap().len(), 2);
		// Neither copy of the person's materials outlives the acknowledgement.
		let path = format!("{JOBS}/{id}");
		server.call(&format!("{path}/ack"), Some(&json!({}))).await;
		assert_clean(root.path(), "Half");
	}
}

#[tokio::test]
async fn a_restarted_runner_returns_the_history_without_sending_the_prompt_again() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	*cluster.acp_dies_after.lock().unwrap() = Some(interrupted());
	cluster.acp_hangs.store(true, Ordering::SeqCst);
	let (body, id) = prompt("master_serialized");
	let history = root
		.path()
		.join(format!("external-agent-jobs/{id}.history"));
	let copied = tempfile::tempdir().unwrap();
	{
		let server = Server::start(&cluster, root.path()).await;
		server.call(JOBS, Some(&body)).await;
		until(|| {
			std::fs::read(&history)
				.is_ok_and(|saved| saved.iter().filter(|b| **b == b'\n').count() == 2)
		})
		.await;
		// The stopped Runner's tasks live on in this process, so the new one
		// starts from a copy of its files.
		let jobs = copied.path().join("external-agent-jobs");
		std::fs::create_dir(&jobs).unwrap();
		for name in [format!("{id}.json"), format!("{id}.history")] {
			std::fs::copy(
				root.path().join("external-agent-jobs").join(&name),
				jobs.join(&name),
			)
			.unwrap();
		}
	}
	let server = Server::start(&cluster, copied.path()).await;
	let job = settled(&server, &id).await;
	assert_eq!(job["status"], "uncertain");
	assert_eq!(job["reply"]["session"], "sess-1");
	assert_eq!(job["reply"]["records"].as_array().unwrap().len(), 2);
	assert_eq!(server.call(JOBS, Some(&body)).await["status"], "uncertain");
	let prompts = cluster
		.commands
		.lock()
		.unwrap()
		.iter()
		.filter(|command| command.get(1).is_some_and(|arg| arg.starts_with("/opt/")))
		.count();
	assert_eq!(prompts, 1);
}

#[tokio::test]
async fn startup_deletes_copies_of_unknown_jobs_only() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	for (name, metadata) in [
		(
			"copy",
			json!({"labels": {"aidash-external-agent-job": "true"},
				"annotations": {"aidash/operation": Uuid::new_v4()}}),
		),
		(
			"unnamed",
			json!({"labels": {"aidash-external-agent-job": "true"}}),
		),
		(
			"master",
			json!({"annotations": {"aidash/operation": Uuid::new_v4()}}),
		),
	] {
		let mut claim = json!({"metadata": metadata, "spec": {}});
		claim["metadata"]["name"] = json!(name);
		cluster
			.create_claim(&serde_json::from_value(claim).unwrap())
			.await
			.unwrap();
	}
	let _server = Server::start(&cluster, root.path()).await;
	let mut left = cluster.claim_names();
	left.retain(|name| ["copy", "unnamed", "master"].contains(&name.as_str()));
	left.sort();
	assert_eq!(left, ["master", "unnamed"]);
}
