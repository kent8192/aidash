//! Script tools (#1657): calls in a Task Pod and isolated example tests.
use super::*;
use aidash_runner_protocol::script::{ScriptReceipt, ScriptStatus};
use base64::{Engine, engine::general_purpose::STANDARD};
use cluster::{Example, RUNNER_IMAGE, TASK_IMAGE};

const SECRET: &str = "never-stored-script-credential";
const TESTS: &str = "/v2/script-tests";

fn golden() -> Value {
	serde_json::from_str(include_str!("../../../../fixtures/script-launch.json")).unwrap()
}
pub(super) fn frame(index: usize) -> String {
	golden()["frames"][index]["stdout"].as_str().unwrap().into()
}
fn expected_payload(name: &str, operation: &str) -> Value {
	let mut payload: Value =
		serde_json::from_str(golden()[format!("{name}_payload")].as_str().unwrap()).unwrap();
	payload["operation_id"] = json!(operation);
	payload
}
fn sent(name: &str) -> (String, Value) {
	let case = request(name);
	(case["path"].as_str().unwrap().into(), case["body"].clone())
}
/// The recorded call with an operation ID of its own.
fn call() -> (String, Value, String) {
	let (path, mut body) = sent("script_run");
	let operation = Uuid::new_v4().to_string();
	body["operation_id"] = json!(operation);
	body["proxy_credential"] = json!(SECRET);
	(path, body, operation)
}
fn example() -> (Value, String) {
	let (_, mut body) = sent("script_test");
	let operation = Uuid::new_v4().to_string();
	body["operation_id"] = json!(operation);
	(body, operation)
}
/// The helper's result of a command that exited.
fn exited(code: i64, stdout: &str) -> Value {
	json!({"status":"completed","exit_code":code,"stdout":STANDARD.encode(stdout),"stderr":"","truncated":false})
}
fn supervised(cluster: &Cluster, operation: &str) -> Vec<Vec<String>> {
	let commands = cluster.commands.lock().unwrap();
	commands
		.iter()
		.filter(|c| c.iter().any(|s| s == "supervise") && c.iter().any(|s| s == operation))
		.cloned()
		.collect()
}

struct Rig {
	cluster: Cluster,
	root: tempfile::TempDir,
	server: Server,
}
impl Rig {
	/// A Runner with the recorded Task Pod. It holds a request for one second.
	async fn new() -> Self {
		let cluster = Cluster::default();
		let root = tempfile::tempdir().unwrap();
		let server =
			Server::start_with(&cluster, root.path(), json!({"script_answer_seconds":1})).await;
		let (path, body) = sent("pod_ensure");
		server.call(&path, Some(&body)).await;
		Self {
			cluster,
			root,
			server,
		}
	}
	fn end(&self, operation: &str, end: Value) {
		self.cluster
			.ends
			.lock()
			.unwrap()
			.insert(operation.into(), end);
	}
	async fn receipt(&self, path: &str, body: &Value) -> ScriptReceipt {
		let receipt: ScriptReceipt =
			serde_json::from_value(self.server.call(path, Some(body)).await).unwrap();
		let operation = body["operation_id"].as_str().unwrap().parse().unwrap();
		assert_eq!(receipt.check(operation), Ok(()), "{receipt:?}");
		receipt
	}
	/// Asks again, as the server does, until the script has ended.
	async fn ended(&self, path: &str, body: &Value) -> ScriptReceipt {
		for _ in 0..20 {
			let receipt = self.receipt(path, body).await;
			if receipt.status != ScriptStatus::Running {
				return receipt;
			}
		}
		panic!("the script did not end")
	}
	/// A lost example may still be retiring when the Runner's answer hold ends.
	async fn example_unavailable(&self, body: &Value) {
		let operation = body["operation_id"].as_str().unwrap().parse().unwrap();
		timeout(Duration::from_secs(20), async {
			loop {
				let (status, answer) = self.server.exchange(TESTS, Some(body)).await;
				if status == 200 {
					let receipt: ScriptReceipt = serde_json::from_value(answer).unwrap();
					assert_eq!(receipt.check(operation), Ok(()), "{receipt:?}");
					assert_pending_example(&receipt);
				} else {
					assert_eq!(
						(status, answer["code"].as_str()),
						(503, Some("pod_unavailable")),
						"{answer}"
					);
					return;
				}
			}
		})
		.await
		.expect("the lost example never reported its refusal");
	}
	async fn refused(&self, path: &str, body: &Value, status: u16, code: &str) {
		let (seen, refusal) = self.server.exchange(path, Some(body)).await;
		assert_eq!(
			(seen, refusal["code"].as_str()),
			(status, Some(code)),
			"{refusal}"
		);
	}
}

fn assert_pending_example(receipt: &ScriptReceipt) {
	assert_eq!(receipt.status, ScriptStatus::Running);
	assert!(!receipt.termination_confirmed);
	assert!(receipt.error.is_none());
	assert!(receipt.image_digest.is_none());
}

#[tokio::test]
async fn a_script_starts_once_and_its_credential_is_never_kept() {
	let logs = Logs::default();
	let captured = logs.clone();
	let _subscriber = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_writer(move || captured.clone())
			.finish(),
	);
	let rig = Rig::new().await;
	let (path, body, operation) = call();
	let started = std::time::Instant::now();
	assert_eq!(
		rig.receipt(&path, &body).await.status,
		ScriptStatus::Running
	);
	assert!(started.elapsed() < Duration::from_secs(5));

	// The launcher gets the payload it is tested with, and its digest.
	let folder = format!("/tmp/aidash-script-{operation}");
	let staged = rig.cluster.staged.lock().unwrap()[&folder].clone();
	assert_eq!(
		serde_json::from_slice::<Value>(&staged).unwrap(),
		expected_payload("run", &operation)
	);
	let commands = supervised(&rig.cluster, &operation);
	assert_eq!(commands.len(), 1);
	assert!(commands[0].iter().any(|s| s == "proxy-stdin"));
	let code = {
		use sha2::{Digest, Sha256};
		format!(
			"exec python3 -I -B /opt/aidash/script_launch.py {folder} {} file",
			hex::encode(Sha256::digest(&staged))
		)
	};
	assert!(commands[0].contains(&code), "{:?}", commands[0]);

	// A repeat carries a new credential and joins the same script.
	let mut again = body.clone();
	again["proxy_credential"] = json!("rotated-script-credential");
	assert_eq!(
		rig.receipt(&path, &again).await.status,
		ScriptStatus::Running
	);
	let mut other = body.clone();
	other["input"]["rows"] = json!([1]);
	rig.refused(&path, &other, 409, "command_conflict").await;

	rig.end(&operation, exited(0, &frame(0)));
	let ended = rig.ended(&path, &again).await;
	assert_eq!(ended.status, ScriptStatus::Completed);
	assert_eq!(ended.output, Some(golden()["frames"][0]["output"].clone()));
	assert_eq!(ended.image_digest.as_deref(), Some(TASK_IMAGE));
	assert_eq!(rig.receipt(&path, &body).await, ended);
	rig.refused(&path, &other, 409, "command_conflict").await;
	assert_eq!(supervised(&rig.cluster, &operation).len(), 1);

	for secret in [SECRET, "rotated-script-credential"] {
		assert_clean(rig.root.path(), secret);
		assert!(!String::from_utf8_lossy(&staged).contains(secret));
		assert!(!String::from_utf8_lossy(&logs.0.lock().unwrap()).contains(secret));
		let commands = rig.cluster.commands.lock().unwrap();
		assert!(!commands.iter().flatten().any(|s| s.contains(secret)));
	}
}

#[tokio::test]
async fn a_script_without_effects_gets_no_credential() {
	let rig = Rig::new().await;
	let (path, mut body, operation) = call();
	body["program"]["effects"] = json!([]);
	rig.end(&operation, exited(0, &frame(1)));
	let receipt = rig.ended(&path, &body).await;
	assert_eq!(receipt.output, Some(Value::Null));
	let commands = supervised(&rig.cluster, &operation);
	assert_eq!(commands.len(), 1);
	assert!(!commands[0].iter().any(|s| s == "proxy-stdin"));
	assert!(!commands[0].iter().any(|s| s == "private-files"));
}

#[tokio::test]
async fn a_script_with_private_files_sees_only_its_own_folder() {
	let rig = Rig::new().await;
	let (path, mut body, operation) = call();
	body["private_files"] = json!(true);
	rig.end(&operation, exited(0, &frame(1)));
	rig.ended(&path, &body).await;
	let commands = supervised(&rig.cluster, &operation);
	let folder = format!("/tmp/aidash-script-{operation}");
	assert!(commands[0].ends_with(&["private-files".to_owned(), folder]));
}

#[tokio::test]
async fn a_receipt_says_how_the_script_ended() {
	let rig = Rig::new().await;
	let stopped = json!({"status":"timed_out","exit_code":143,"stdout":"","stderr":""});
	for (end, status, error) in [
		(
			exited(0, &frame(2)),
			ScriptStatus::Failed,
			"no such invoice",
		),
		(exited(124, &frame(5)), ScriptStatus::TimedOut, "time limit"),
		(stopped, ScriptStatus::TimedOut, "time limit"),
		(exited(2, ""), ScriptStatus::Failed, "could not be run"),
		(exited(0, "{}"), ScriptStatus::Failed, "could not be run"),
	] {
		let (path, body, operation) = call();
		rig.end(&operation, end);
		let receipt = rig.ended(&path, &body).await;
		assert_eq!(receipt.status, status);
		assert!(
			receipt.error.as_ref().unwrap().contains(error),
			"{receipt:?}"
		);
	}
}

#[tokio::test]
async fn a_script_has_ended_only_when_nothing_of_it_is_left() {
	let rig = Rig::new().await;
	let (path, body, operation) = call();
	let left = format!("{operation}.left");
	let mut end = exited(0, &frame(0));
	end["left_running"] = json!(left);
	rig.end(&operation, end);
	assert_eq!(
		rig.ended(&path, &body).await.status,
		ScriptStatus::Completed
	);
	let commands = rig.cluster.commands.lock().unwrap();
	assert!(
		commands
			.iter()
			.any(|c| c.get(1).is_some_and(|s| s == "stop") && c.contains(&left))
	);
}

#[tokio::test]
async fn a_script_that_cannot_be_trusted_does_not_start() {
	let rig = Rig::new().await;
	let artifact = |b: &mut Value, key: &str, value: Value| {
		b["program"]["artifacts"][0][key] = value;
	};
	let (path, body, operation) = call();
	for (key, value) in [
		("digest", json!("0".repeat(64))),
		("data", json!("AAAA")),
		("size", json!(1)),
		("ecosystem", json!("npm")),
	] {
		let mut bad = body.clone();
		artifact(&mut bad, key, value);
		rig.refused(&path, &bad, 400, "invalid_request").await;
	}
	let mut bundled = body.clone();
	bundled["program"]["bundled_app"] = json!(true);
	rig.refused(&path, &bundled, 400, "invalid_request").await;
	let mut other_image = body.clone();
	other_image["program"]["image"] = json!(format!("test/image@sha256:{}", "d".repeat(64)));
	rig.refused(&path, &other_image, 409, "settings_mismatch")
		.await;
	assert!(supervised(&rig.cluster, &operation).is_empty());
	assert!(rig.cluster.staged.lock().unwrap().is_empty());

	// Nothing started, so the ID is still free. The Pod runs this image.
	let mut same_image = body;
	same_image["program"]["image"] = sent("pod_ensure").1["image"].clone();
	rig.end(&operation, exited(0, &frame(0)));
	assert!(rig.ended(&path, &same_image).await.ok);
}

#[tokio::test]
async fn a_stop_ends_the_script_and_keeps_a_late_one_from_starting() {
	let rig = Rig::new().await;
	let (path, body, operation) = call();
	let (stop_path, mut stop) = sent("script_stop");
	stop["operation_id"] = json!(operation);
	assert_eq!(
		rig.receipt(&path, &body).await.status,
		ScriptStatus::Running
	);
	let mut foreign = stop.clone();
	foreign["run_id"] = json!(Uuid::new_v4());
	rig.refused(&stop_path, &foreign, 409, "command_conflict")
		.await;
	let stopped = rig.receipt(&stop_path, &stop).await;
	assert_eq!(stopped.status, ScriptStatus::Cancelled);
	assert_eq!(stopped.image_digest.as_deref(), Some(TASK_IMAGE));
	assert_eq!(rig.receipt(&stop_path, &stop).await, stopped);
	assert_eq!(rig.receipt(&path, &body).await, stopped);
	assert_eq!(supervised(&rig.cluster, &operation).len(), 1);
	assert!(rig.cluster.staged.lock().unwrap().is_empty());
	assert!(rig.cluster.commands.lock().unwrap().iter().any(|cmd| {
		cmd.get(1).is_some_and(|s| s == "fenced-exec")
			&& cmd.iter().any(|s| s == r#"rm -rf -- "$1""#)
			&& serde_json::from_str::<Value>(&cmd[2]).unwrap() == body["placement"]
	}));

	let (_, late, operation) = call();
	stop["operation_id"] = json!(operation);
	assert_eq!(
		rig.receipt(&stop_path, &stop).await.status,
		ScriptStatus::Cancelled
	);
	rig.refused(&path, &late, 409, "command_refused").await;
	assert!(supervised(&rig.cluster, &operation).is_empty());
}

#[tokio::test]
async fn stopping_the_run_stops_its_scripts() {
	let rig = Rig::new().await;
	let (path, body, operation) = call();
	assert_eq!(
		rig.receipt(&path, &body).await.status,
		ScriptStatus::Running
	);
	let (stop_path, mut stop) = sent("script_stop");
	stop.as_object_mut().unwrap().remove("operation_id");
	stop["reason"] = json!("run_cancelled");
	let stop_path = stop_path.replace("scripts/stop", "runs/stop");

	// An end nobody confirmed is not reported as one.
	*rig.cluster.fail_stop_for.lock().unwrap() = Some(operation.clone());
	rig.refused(&stop_path, &stop, 409, "stop_failed").await;
	assert_eq!(
		rig.receipt(&path, &body).await.status,
		ScriptStatus::Running
	);
	*rig.cluster.fail_stop_for.lock().unwrap() = None;

	let stopped = rig.server.call(&stop_path, Some(&stop)).await;
	// The Runner's own supervision may have settled it in between.
	assert!(stopped["stopped"] == json!([operation]) || stopped["stopped"] == json!([]));
	assert_eq!(
		rig.receipt(&path, &body).await.status,
		ScriptStatus::Cancelled
	);
	let (_, next, operation) = call();
	rig.refused(&path, &next, 409, "command_refused").await;
	assert!(supervised(&rig.cluster, &operation).is_empty());
}

#[tokio::test]
async fn a_started_script_whose_record_is_lost_is_not_started_again() {
	let rig = Rig::new().await;
	let (path, body, operation) = call();
	assert_eq!(
		rig.receipt(&path, &body).await.status,
		ScriptStatus::Running
	);
	let pod = body["placement"]["pod_id"].as_str().unwrap();
	fs::remove_file(rig.root.path().join(format!(
		"task-pods/{pod}/task-{pod}-1/execution-v2/{operation}.json"
	)))
	.unwrap();
	rig.refused(&path, &body, 409, "command_interrupted").await;
	assert_eq!(supervised(&rig.cluster, &operation).len(), 1);
}

#[tokio::test]
async fn an_example_test_runs_once_in_an_isolated_pod() {
	let rig = Rig::new().await;
	let (body, operation) = example();
	*rig.cluster.example.lock().unwrap() = Example::Exit(0, frame(1).into());
	let receipt = rig.ended(TESTS, &body).await;
	assert_eq!(receipt.status, ScriptStatus::Completed);
	assert_eq!(receipt.output, Some(Value::Null));
	assert_eq!(receipt.image_digest.as_deref(), Some(RUNNER_IMAGE));
	assert_eq!(rig.receipt(TESTS, &body).await, receipt);
	let mut other = body.clone();
	other["input"] = json!({"n": 1});
	rig.refused(TESTS, &other, 409, "command_conflict").await;

	let launched = rig.cluster.examples.lock().unwrap().clone();
	let [(pod, payload)] = launched.as_slice() else {
		panic!("{} example tests ran", launched.len())
	};
	assert_eq!(
		serde_json::from_slice::<Value>(payload).unwrap(),
		expected_payload("test", &operation)
	);
	// The deny-all NetworkPolicy selects this label.
	let pod = serde_json::to_value(pod).unwrap();
	assert_eq!(pod["metadata"]["labels"]["aidash-isolated"], "true");
	assert_eq!(pod["spec"]["automountServiceAccountToken"], false);
	assert!(!pod.to_string().contains("PROXY"));
	{
		let ended = rig.cluster.guard_requests.lock().unwrap();
		assert!(
			ended
				.iter()
				.any(|r| r["action"] == "terminate" && r["area_id"] == json!(operation))
		);
	}

	// Terminal execution and a complete allocation receipt retire the Pod.
	assert!(rig.cluster.pod(&format!("operation-{operation}")).is_none());
	let page = rig.server.call("/v1/allocations/receipts", None).await;
	assert_eq!(page["pending_evidence"], 0, "{page}");
	let receipts = page["receipts"].as_array().unwrap();
	assert_eq!(receipts.len(), 1, "{page}");
	assert_eq!(receipts[0]["operation_id"], operation);
	assert_eq!(receipts[0]["tenant"], body["usage_tenant"]);
	assert_eq!(
		receipts[0]["evidence"]["containers"],
		json!([{"name":"execution","finished_at":"2026-12-01T00:00:07Z"}])
	);
}

#[tokio::test]
async fn an_example_test_ends_at_its_time_limit() {
	let rig = Rig::new().await;
	let (mut body, _) = example();
	body["seconds"] = json!(2);
	assert_eq!(
		rig.receipt(TESTS, &body).await.status,
		ScriptStatus::Running
	);
	assert_eq!(rig.ended(TESTS, &body).await.status, ScriptStatus::TimedOut);
	assert_eq!(rig.cluster.examples.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_example_test_that_got_lost_has_no_receipt_and_may_run_again() {
	let rig = Rig::new().await;
	let (mut body, operation) = example();
	// The operator's image, named through a registry of the Tenant's choice.
	let image = sent("pod_ensure").1["image"].as_str().unwrap().to_owned();
	let (_, digest) = image.split_once('@').unwrap();
	body["program"]["image"] = json!(format!("registry.example/base@{digest}"));
	*rig.cluster.example.lock().unwrap() = Example::Lost;
	let hold = Cluster::arm(&rig.cluster.example_launch);
	let ((), receipt) = tokio::join!(hold.entered(), rig.receipt(TESTS, &body));
	assert_pending_example(&receipt);
	assert_pending_example(&rig.receipt(TESTS, &body).await);
	assert_eq!(rig.cluster.examples.lock().unwrap().len(), 1);
	hold.release();
	rig.example_unavailable(&body).await;
	assert_eq!(rig.cluster.examples.lock().unwrap().len(), 1);
	let record = rig
		.root
		.path()
		.join(format!("isolated/script-{operation}.json"));
	assert!(!record.exists());

	// A Pod that may still be there keeps its record, and the Runner busy.
	rig.cluster
		.fail_isolated_retire
		.store(true, Ordering::SeqCst);
	rig.example_unavailable(&body).await;
	assert_eq!(rig.cluster.examples.lock().unwrap().len(), 2);
	assert!(record.exists());
	assert_eq!(rig.server.call("/v1/activity", None).await["busy"], true);
	rig.cluster
		.fail_isolated_retire
		.store(false, Ordering::SeqCst);

	*rig.cluster.example.lock().unwrap() = Example::Exit(0, frame(2).into());
	let receipt = rig.ended(TESTS, &body).await;
	assert_eq!(receipt.status, ScriptStatus::Failed);
	let launched = rig.cluster.examples.lock().unwrap();
	assert_eq!(launched.len(), 3);
	assert!(
		launched
			.iter()
			.all(|(pod, _)| pod.spec.as_ref().unwrap().containers[0].image == Some(image.clone()))
	);
}

#[tokio::test]
async fn an_example_test_is_checked_before_it_gets_a_pod() {
	let rig = Rig::new().await;
	let (body, _) = example();
	let mut unpinned = body.clone();
	unpinned["program"]["image"] = json!("tools/base:latest");
	rig.refused(TESTS, &unpinned, 400, "invalid_request").await;
	let mut foreign = body;
	foreign["program"]["image"] = json!(format!("tools/base@sha256:{}", "e".repeat(64)));
	rig.refused(TESTS, &foreign, 409, "settings_mismatch").await;
	// 24 MiB arrive, and are refused for what they hold rather than their size.
	let (mut large, _) = example();
	large["program"]["artifacts"] = json!([{"ecosystem":"pypi","name":"big","version":"1",
		"filename":"big.whl","size":1,"digest":"0".repeat(64),"data":"A".repeat(24 << 20)}]);
	let mut answer = (200, Value::Null);
	while answer.0 == 200 {
		// Reading it may take a debug build longer than one request waits.
		answer = rig.server.exchange(TESTS, Some(&large)).await;
	}
	assert_eq!(answer.0, 400, "{}", answer.1);
	assert!(rig.cluster.examples.lock().unwrap().is_empty());
}
