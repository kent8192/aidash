use super::{Cluster, Server, assert_clean, requests};
use serde_json::json;
use tokio::time::{Duration, timeout};
use uuid::Uuid;
const JOBS: &str = "/v3/external-agent-jobs";
#[tokio::test]
async fn authenticated_staging_replays_and_retirement() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let mut req = requests()[29]["body"].clone();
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
	assert_eq!(
		server
			.exchange(&input, Some(&json!({"data":"YWJk"})))
			.await
			.0,
		409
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

#[tokio::test]
async fn cancellation_fences_delayed_jobs() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let req = requests()[29]["body"].clone();
	let path = format!("{JOBS}/{}/cancel", req["operation_id"].as_str().unwrap());
	assert_eq!(
		server.call(&path, Some(&json!({}))).await["status"],
		"cancelled"
	);
	assert_eq!(server.call(JOBS, Some(&req)).await["status"], "cancelled");
}

#[tokio::test]
async fn interactive_acp_permission_relay_delivers_answer_and_settles_completed() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	cluster
		.interactive_permission
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;
	let mut req = requests()[29]["body"].clone();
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

	let valid = requests()[29]["body"].clone();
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
