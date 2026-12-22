use super::{Cluster, Server, assert_clean, request};
use serde_json::json;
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
		(
			409,
			json!({"code":"request_rejected","message":"FILE_CHANGED"})
		)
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
	let (status, gap) = stage(&file, 3, "ZGVm").await;
	assert_eq!((status, &gap["code"]), (409, &json!("request_rejected")));
	assert_ne!(gap["message"], "FILE_CHANGED");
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
	assert_eq!(stage(&other, 0, "YQ==").await.0, 404);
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
	assert_eq!(server.exchange(JOBS, Some(&large)).await.0, 413);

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
