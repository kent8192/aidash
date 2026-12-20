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
