//! Exercise the public listener and the production controller with only Kubernetes replaced.
#[path = "control/kube.rs"]
mod cluster;
#[path = "control/external.rs"]
mod external;
use aidash_runner::{Auth, Controller, serve};
use aidash_runner_protocol::{CommandResult, control::Refusal};
use cluster::Cluster;
use serde_json::{Value, json};
use std::{
	fs,
	net::SocketAddr,
	path::Path,
	sync::{Arc, Mutex, atomic::Ordering},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	time::timeout,
};
use uuid::Uuid;

#[derive(Default, Clone)]
struct Logs(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Logs {
	fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
		self.0.lock().unwrap().extend_from_slice(b);
		Ok(b.len())
	}
	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}
fn requests() -> Vec<Value> {
	let mut cases: Vec<Value> =
		serde_json::from_str(include_str!("../../../fixtures/server-requests.json")).unwrap();
	// The Python generator freezes time at 1800000000.
	let lease = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap()
		.as_secs()
		+ 30;
	for case in &mut cases {
		if let Some(v) = case["body"].get_mut("lease_expires_at") {
			*v = json!(lease);
		}
	}
	cases
}
fn responses() -> Vec<Value> {
	serde_json::from_str(include_str!("../../../fixtures/runner-responses.json")).unwrap()
}
fn wire(case: &Value) -> Value {
	serde_json::from_str(case["wire"].as_str().unwrap()).unwrap()
}

struct Server(SocketAddr, tokio::task::JoinHandle<anyhow::Result<()>>);
impl Drop for Server {
	fn drop(&mut self) {
		self.1.abort();
	}
}
impl Server {
	async fn start(cluster: &Cluster, root: &Path) -> Self {
		Self::start_with(cluster, root, json!({})).await
	}
	async fn start_with(cluster: &Cluster, root: &Path, overrides: Value) -> Self {
		let image = requests()[0]["body"]["image"].clone();
		let mut cfg = json!({"runtime_class":"runsc","image":"runner","maximum_seconds":60,"node_guard":{"namespace":"guard","selector":"app=node-guard"},
        "cpu":2,"host_tasks":512,"processes":128,"memory_bytes":2147483648_u64,"working_bytes":4096,"temporary_bytes":4096,
        "namespace":"sandbox","preview_port":8080,"handover_port":8080,"proxy_endpoint":"http://192.0.2.20:3128","pod_image":image,"helper_image":image,
        "storage_class":"csi","proxy_namespace":"app","proxy_selector":{"app":"proxy"},"preview_namespace":"app","preview_selector":{"app":"preview"},"resolved_image_source":"imageVolume",
        "external_agent_jobs":{"image":image,"storage_class":"csi","proxy_ip":"192.0.2.20","proxy_port":3128}});
		if let Some(map) = overrides.as_object() {
			let target = cfg.as_object_mut().unwrap();
			for (k, v) in map {
				if v.is_null() {
					target.remove(k);
				} else {
					target.insert(k.clone(), v.clone());
				}
			}
		}
		let controller = Arc::new(Controller::new(Arc::new(cluster.clone()), root.into(), cfg));
		controller.initialize().await.unwrap();
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		Self(
			addr,
			tokio::spawn(serve(listener, Auth::Loopback, controller)),
		)
	}
	async fn exchange(&self, path: &str, body: Option<&Value>) -> (u16, Value) {
		let method = if body.is_some() { "POST" } else { "GET" };
		let data = body.map(Value::to_string).unwrap_or_default();
		let mut conn = TcpStream::connect(self.0).await.unwrap();
		let request = format!(
			"{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",
			data.len()
		);
		conn.write_all(request.as_bytes()).await.unwrap();
		let mut raw = String::new();
		timeout(Duration::from_secs(10), conn.read_to_string(&mut raw))
			.await
			.unwrap_or_else(|_| panic!("timeout on {path}"))
			.unwrap();
		let (head, body) = raw.split_once("\r\n\r\n").unwrap();
		let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
		(
			status,
			serde_json::from_str(body).unwrap_or_else(|_| json!(body)),
		)
	}
	async fn exchange_raw(&self, path: &str, body: Option<&Value>) -> (u16, String, Vec<u8>) {
		let method = if body.is_some() { "POST" } else { "GET" };
		let data = body.map(Value::to_string).unwrap_or_default();
		let mut conn = TcpStream::connect(self.0).await.unwrap();
		let request = format!(
			"{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",
			data.len()
		);
		conn.write_all(request.as_bytes()).await.unwrap();
		let mut raw = Vec::new();
		timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
			.await
			.unwrap_or_else(|_| panic!("timeout on {path}"))
			.unwrap();
		let split = raw
			.windows(4)
			.position(|w| w == b"\r\n\r\n")
			.expect("HTTP response separator");
		let head = String::from_utf8_lossy(&raw[..split]).into_owned();
		let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
		let content_type = head
			.lines()
			.find_map(|l| {
				let (k, v) = l.split_once(':')?;
				k.eq_ignore_ascii_case("content-type")
					.then(|| v.trim().to_owned())
			})
			.unwrap_or_default();
		let chunked = head.lines().any(|l| {
			l.split_once(':').is_some_and(|(k, v)| {
				k.eq_ignore_ascii_case("transfer-encoding")
					&& v.to_ascii_lowercase().contains("chunked")
			})
		});
		let body = if chunked {
			let mut out = Vec::new();
			let mut rest = &raw[split + 4..];
			loop {
				let line_end = rest
					.windows(2)
					.position(|w| w == b"\r\n")
					.expect("chunk size terminator");
				let size_str = std::str::from_utf8(&rest[..line_end])
					.unwrap()
					.split(';')
					.next()
					.unwrap()
					.trim();
				let size = usize::from_str_radix(size_str, 16).unwrap();
				rest = &rest[line_end + 2..];
				if size == 0 {
					break;
				}
				out.extend_from_slice(&rest[..size]);
				assert_eq!(&rest[size..size + 2], b"\r\n");
				rest = &rest[size + 2..];
			}
			out
		} else {
			raw[split + 4..].to_vec()
		};
		(status, content_type, body)
	}
	async fn call(&self, path: &str, body: Option<&Value>) -> Value {
		let (status, value) = self.exchange(path, body).await;
		assert_eq!(status, 200, "{path}: {value}");
		value
	}
}

fn assert_clean(root: &Path, secret: &str) {
	for file in fs::read_dir(root).unwrap() {
		let path = file.unwrap().path();
		if path.is_dir() {
			assert_clean(&path, secret)
		} else {
			assert!(
				!String::from_utf8_lossy(&fs::read(&path).unwrap()).contains(secret),
				"leak in {path:?}"
			)
		}
	}
}

#[tokio::test]
async fn server_requests_through_tcp() {
	let logs = Logs::default();
	let captured = logs.clone();
	let _subscriber = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_writer(move || captured.clone())
			.finish(),
	);
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	let expected = responses();
	assert_eq!(cases.len(), 30);
	assert_eq!(expected.len(), 42);
	let submit = cases[1]["path"].as_str().unwrap().to_owned();
	let secret = "do-not-persist-this-rotated-credential";
	let mut python_session = Value::Null;
	for (i, case) in cases.iter().enumerate() {
		let path = case["path"].as_str().unwrap();
		let reference = &expected[if i == 0 { 5 } else { i + 6 }];
		assert_eq!(reference["path"], path);
		let mut want = wire(reference);
		// Reproduce the independent checkpoint observations in the frozen response corpus.
		let pod = wire(&expected[5]);
		let name = pod["pod"].as_str().unwrap();
		if path.ends_with("/layer/checkpoint") {
			cluster.pending(pod["claim"].as_str().unwrap());
		}
		if path.ends_with("/layer/manifest") {
			let b = &case["body"];
			let dir = root
				.path()
				.join("task-pods")
				.join(b["placement"]["pod_id"].as_str().unwrap())
				.join("checkpoints");
			fs::create_dir_all(&dir).unwrap();
			fs::write(
				dir.join(format!("{}.tar", b["stint_id"].as_str().unwrap())),
				cluster::archive(),
			)
			.unwrap();
		}
		if path.ends_with("/layer/prune") {
			cluster.evict(name);
		}
		let mut actual = server.call(path, Some(&case["body"])).await;
		if path.ends_with("/python/start") {
			Uuid::parse_str(actual["operation_id"].as_str().unwrap()).unwrap();
			assert!(
				actual["socket_path"]
					.as_str()
					.is_some_and(|s| s.starts_with('/'))
			);
			python_session = actual["operation_id"].clone();
			want["operation_id"] = python_session.clone();
			want["socket_path"] = actual["socket_path"].clone();
		}
		if path.ends_with("/python/stop") {
			// Python's fixture mocks out session creation and therefore stops no process.
			assert_ne!(python_session, Value::Null);
			want["stopped"] = json!([python_session]);
		}
		if path.ends_with("/browser/start") {
			assert!(actual["handover_token"].as_str().unwrap().len() >= 32);
			want["handover_token"] = actual["handover_token"].clone();
		}
		// Current responses can add observations absent from the Python fixtures.
		if let Some(fields) = want.as_object() {
			for (name, v) in fields {
				assert_eq!(actual.get(name), Some(v), "{path}: {name} in {actual}");
			}
		} else {
			assert_eq!(actual, want, "{path}");
		}
		if i == 3 {
			let mut rotated = case["body"].clone();
			rotated["proxy_credential"] = json!(secret);
			actual = server.call(&submit, Some(&rotated)).await;
			assert_eq!(actual["status"], "running");
			assert_eq!(actual["operation_id"], rotated["operation_id"]);
			assert_clean(root.path(), secret);
			let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
			assert!(log.contains("runner_request"));
			assert!(!log.contains(secret));
			rotated["code"] = json!("echo changed");
			let (status, conflict) = server.exchange(&submit, Some(&rotated)).await;
			assert_eq!(status, 409);
			assert_eq!(conflict["code"], "command_conflict");
			let commands = cluster.commands.lock().unwrap();
			assert_eq!(
				commands
					.iter()
					.filter(|c| c.iter().any(|s| s == "supervise"))
					.count(),
				1
			);
			drop(commands);
			assert!(
				!cluster
					.commands
					.lock()
					.unwrap()
					.iter()
					.flatten()
					.any(|s| s.contains(secret))
			);
		}
	}
}

#[tokio::test]
async fn health_and_allocation_ack() {
	let root = tempfile::tempdir().unwrap();
	let expected = responses();
	let page = wire(&expected[4]);
	let receipt = &page["receipts"][0];
	let id = receipt["allocation_id"].as_str().unwrap();
	fs::create_dir(root.path().join("allocations")).unwrap();
	for file in ["instance", "allocation-journal", "allocations/instance"] {
		fs::write(root.path().join(file), page["instance"].to_string()).unwrap();
	}
	fs::write(root.path().join(format!("allocations/{id}.json")),json!({"allocation_id":id,"runner_instance":page["instance"],"receipt":receipt,"released":true}).to_string()).unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	assert_eq!(server.call("/v1/health", None).await, wire(&expected[0]));
	for case in &expected[1..=2] {
		let h = server.call(case["path"].as_str().unwrap(), None).await;
		for (key, value) in wire(case).as_object().unwrap() {
			assert_eq!(h[key], *value);
		}
		assert_eq!(h["verified"], true);
		assert_eq!(h["protocol"], "aidash-runner/3");
		for key in ["runner", "helper", "sandbox", "acp", "node_guard"] {
			assert!(h[key]["protocol_version"].is_string());
			assert!(h[key]["capabilities"].is_array());
		}
	}
	let activity = server.call("/v1/activity", None).await;
	let mut idle = wire(&expected[3]);
	assert!(activity["last_work_completed"].is_number());
	idle["last_work_completed"] = activity["last_work_completed"].clone();
	assert_eq!(activity, idle);
	let path = "/v1/allocations/receipts";
	assert_eq!(server.call(path, None).await, page);
	let ack = json!({"instance":page["instance"],"digest":receipt["digest"]});
	let result = server
		.call(&format!("/v1/allocations/{id}/ack"), Some(&ack))
		.await;
	assert_eq!(result["acknowledged"], true);
	assert_eq!(server.call(path, None).await["receipts"], json!([]));
}

#[tokio::test]
async fn admission_failure_keeps_accepted_commands_visible() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let mut cases = requests();
	let credential = "sensitive-original-bearer";
	cases[1]["body"]["proxy_credential"] = json!(credential);
	{
		let server = Server::start(&cluster, root.path()).await;
		for case in &cases[..2] {
			server
				.call(case["path"].as_str().unwrap(), Some(&case["body"]))
				.await;
		}
		assert_eq!(server.call("/v1/activity", None).await["busy"], true);
		assert_clean(root.path(), credential);
		let pod = cases[1]["body"]["placement"]["pod_id"].as_str().unwrap();
		let op = cases[1]["body"]["operation_id"].as_str().unwrap();
		let record = root.path().join(format!(
			"task-pods/{pod}/task-{pod}-1/execution-v2/{op}.json"
		));
		let saved: Value = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
		assert_eq!(saved["operation_id"], op);
		assert_eq!(saved["status"], "running");
		assert!(saved.get("proxy_credential").is_none());
		let commands = cluster.commands.lock().unwrap();
		assert!(commands.iter().flatten().any(|v| v == "proxy-stdin"));
		assert!(!commands.iter().flatten().any(|v| v.contains(credential)));
	}
	// Recover from a snapshot as the old process may still have supervisor tasks.
	let recovered = tempfile::tempdir().unwrap();
	fn snapshot(src: &Path, dst: &Path) {
		for entry in fs::read_dir(src).unwrap() {
			let entry = entry.unwrap();
			let dest = dst.join(entry.file_name());
			if entry.file_type().unwrap().is_dir() {
				fs::create_dir(&dest).unwrap();
				snapshot(&entry.path(), &dest);
			} else if entry.file_name() != "owner.lock" {
				fs::copy(entry.path(), dest).unwrap();
			}
		}
	}
	snapshot(root.path(), recovered.path());
	cluster.fail_probe.store(true, Ordering::SeqCst);
	let server = Server::start(&cluster, recovered.path()).await;
	assert_eq!(server.call("/v3/health", None).await["verified"], false);
	let mut new = cases[1]["body"].clone();
	new["operation_id"] = json!(Uuid::new_v4());
	let (status, refusal) = server
		.exchange(cases[1]["path"].as_str().unwrap(), Some(&new))
		.await;
	assert_eq!(status, 409);
	assert_eq!(refusal["code"], "admission_unverified");
	let result = &cases[2];
	let path = result["path"].as_str().unwrap();
	let result = server.call(path, Some(&result["body"])).await;
	assert_eq!(result["operation_id"], cases[1]["body"]["operation_id"]);
	assert_eq!(result["status"], "running");
	server
		.call(&path.replace("/result", "/stop"), Some(&cases[2]["body"]))
		.await;
	assert_eq!(
		server.call(path, Some(&cases[2]["body"])).await["status"],
		"stopped"
	);
}

#[tokio::test]
async fn isolated_profiles_and_external_jobs() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let server = Server::start_with(
		&Cluster::default(),
		root.path(),
		json!({"working_bytes": 32_u64 << 20, "output_bytes": 8_u64 << 20}),
	)
	.await;
	let run = Uuid::new_v4();
	let sessions = "/v2/journal-eval/sessions";
	let session = server
		.call(
			sessions,
			Some(&json!({"profile":"journal_eval","run_id":run})),
		)
		.await;
	let id = session["session_id"].as_str().unwrap();
	let instance = session["instance"].as_str().unwrap();
	let journal_bytes = b"{\"role\":\"user\"}\n";
	let journal_digest = hex::encode(Sha256::digest(journal_bytes));
	let qop = Uuid::new_v4();
	let query = json!({
		"profile": "journal_eval",
		"run_id": run,
		"instance": instance,
		"operation_id": qop,
		"usage_tenant": "tenant-a",
		"epoch": 1,
		"seconds": 10,
		"code": "print(len(journal()))",
		"input": {"path": "journal.jsonl", "size": journal_bytes.len(), "digest": journal_digest},
		"chunk": {"offset": 0, "data": STANDARD.encode(journal_bytes)},
	});
	let reply = server
		.call(&format!("{sessions}/{id}/query"), Some(&query))
		.await;
	assert_eq!(reply["writer_frozen"], true);
	assert_eq!(reply["termination_confirmed"], true);
	assert_eq!(reply["stdout"], "MQo=");
	let q_digest = reply["result_digest"].as_str().unwrap().to_owned();
	// Polling without chunk returns same receipt without re-executing.
	let mut poll = query.clone();
	poll.as_object_mut().unwrap().remove("chunk");
	assert_eq!(
		server
			.call(&format!("{sessions}/{id}/query"), Some(&poll))
			.await["result_digest"],
		q_digest
	);
	assert_eq!(
		server
			.call(
				&format!("{sessions}/{id}/ack"),
				Some(&json!({"operation_id": qop, "result_digest": q_digest})),
			)
			.await["acknowledged"],
		true
	);
	let stopped = server
		.call(
			&format!("{sessions}/{id}/stop"),
			Some(&json!({"run_id": run, "instance": instance})),
		)
		.await;
	assert_eq!(stopped["termination_confirmed"], true);

	// Document processing: multi-chunk > 16 MiB upload, file read-back, ACK.
	let docs = "/v2/document-jobs";
	let limits = server.call(&format!("{docs}/limits"), None).await;
	assert_eq!(limits["disk_bytes"], 32_u64 << 20);
	let doc_op = Uuid::new_v4();
	let total_bytes: usize = (16 << 20) + 1024;
	let payload = vec![b'x'; total_bytes];
	let doc_digest = hex::encode(Sha256::digest(&payload));
	let mut final_receipt = Value::Null;
	let chunk_size: usize = 1 << 20;
	let mut offset = 0usize;
	while offset < total_bytes {
		let end = (offset + chunk_size).min(total_bytes);
		let submission = json!({
			"profile": "document",
			"operation_id": doc_op,
			"usage_tenant": "tenant-a",
			"seconds": 60,
			"output_bytes": 1 << 20,
			"disk_bytes": 24 << 20,
			"operation": {"kind": "extract", "mode": "count"},
			"input": {"path": "original", "size": total_bytes, "digest": doc_digest},
			"chunk": {"offset": offset, "data": STANDARD.encode(&payload[offset..end])},
		});
		final_receipt = server.call(docs, Some(&submission)).await;
		if end < total_bytes {
			assert_eq!(final_receipt["status"], "awaiting_files");
		}
		offset = end;
	}
	assert_eq!(final_receipt["status"], "completed");
	assert_eq!(final_receipt["termination_confirmed"], true);
	let doc_result_digest = final_receipt["result_digest"].as_str().unwrap().to_owned();
	assert_eq!(
		server.call(&format!("{docs}/{doc_op}"), None).await["result_digest"],
		doc_result_digest
	);
	let file_chunk = server
		.call(
			&format!("{docs}/{doc_op}/files/extracted.txt?offset=0"),
			None,
		)
		.await;
	assert_eq!(file_chunk["data"], "MS4w");
	let ack = server
		.call(
			&format!("{docs}/{doc_op}/ack"),
			Some(&json!({"result_digest": doc_result_digest})),
		)
		.await;
	assert_eq!(ack["acknowledged"], true);
	let render_op = Uuid::new_v4();
	let render_digest = hex::encode(Sha256::digest(b"a"));
	let render = json!({
		"profile": "document",
		"operation_id": render_op,
		"usage_tenant": "tenant-a",
		"seconds": 60,
		"output_bytes": 1 << 20,
		"disk_bytes": 4 << 20,
		"operation": {"kind": "render", "page": 1, "options": {}},
		"input": {"path": "original", "size": 1, "digest": render_digest},
		"chunk": {"offset": 0, "data": "YQ=="},
	});
	let rendered = server.call(docs, Some(&render)).await;
	assert_eq!(rendered["status"], "completed");
	let rendered_stdout: Value = serde_json::from_slice(
		&STANDARD
			.decode(rendered["stdout"].as_str().unwrap())
			.unwrap(),
	)
	.unwrap();
	assert_eq!(rendered_stdout["state"], "unsupported");
	let jobs = "/v3/external-agent-jobs";
	assert_eq!(server.call(jobs, None).await["verified"], true);
	let submission = &requests()[29]["body"];
	let accepted = server.call(jobs, Some(submission)).await;
	assert_eq!(accepted["status"], "accepted");
	let id = accepted["operation_id"].as_str().unwrap();
	let job = server.call(&format!("{jobs}/{id}"), None).await;
	assert_eq!(job["operation_id"], id);
}

#[tokio::test]
async fn document_cancel_fences_in_flight_publication_and_survives_restart() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let gate = Arc::new(tokio::sync::Notify::new());
	*cluster.block_doc_exec.lock().unwrap() = Some(gate.clone());
	let server = Server::start_with(
		&cluster,
		root.path(),
		json!({"working_bytes": 16_u64 << 20, "output_bytes": 4_u64 << 20}),
	)
	.await;
	let doc_op = Uuid::new_v4();
	let data = b"document-content";
	let digest = hex::encode(Sha256::digest(data));
	let submission = json!({
		"profile": "document",
		"operation_id": doc_op,
		"usage_tenant": "tenant-a",
		"seconds": 60,
		"output_bytes": 1 << 20,
		"disk_bytes": 8 << 20,
		"operation": {"kind": "extract", "mode": "count"},
		"input": {"path": "original", "size": data.len(), "digest": digest},
		"chunk": {"offset": 0, "data": STANDARD.encode(data)},
	});
	let addr = server.0;
	let submit_task = tokio::spawn(async move {
		let mut conn = TcpStream::connect(addr).await.unwrap();
		let body = submission.to_string();
		let req = format!(
			"POST /v2/document-jobs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
			body.len()
		);
		conn.write_all(req.as_bytes()).await.unwrap();
		let mut raw = String::new();
		let _ = conn.read_to_string(&mut raw).await;
		raw
	});
	// Wait for the isolated pod to be created and running.
	timeout(Duration::from_secs(5), async {
		loop {
			if aidash_runner::kube_transport::KubeTransport::get(
				&cluster,
				&format!("operation-{doc_op}"),
			)
			.await
			.unwrap()
			.is_some()
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	let cancelled = server
		.call(
			&format!("/v2/document-jobs/{doc_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(cancelled["status"], "cancelled");
	assert_eq!(cancelled["termination_confirmed"], true);
	assert!(cancelled.get("result_digest").is_none());
	// Release the blocked worker; late completion must stay fenced as cancelled.
	gate.notify_waiters();
	let _ = timeout(Duration::from_secs(5), submit_task).await.unwrap();
	let after = server
		.call(&format!("/v2/document-jobs/{doc_op}"), None)
		.await;
	assert_eq!(after["status"], "cancelled");
	assert!(after.get("files").is_none());
	assert!(after.get("result_digest").is_none());
	// Repeat cancel idempotently after restart.
	drop(server);
	let restarted = Server::start_with(
		&cluster,
		root.path(),
		json!({"working_bytes": 16_u64 << 20, "output_bytes": 4_u64 << 20}),
	)
	.await;
	let again = restarted
		.call(
			&format!("/v2/document-jobs/{doc_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(again["status"], "cancelled");
	assert_eq!(again["termination_confirmed"], true);
}

#[tokio::test]
async fn document_unconfirmed_retirement_stays_pending_until_retire_succeeds() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let gate = Arc::new(tokio::sync::Notify::new());
	*cluster.block_doc_exec.lock().unwrap() = Some(gate.clone());
	let server = Server::start_with(
		&cluster,
		root.path(),
		json!({"working_bytes": 16_u64 << 20, "output_bytes": 4_u64 << 20}),
	)
	.await;
	let doc_op = Uuid::new_v4();
	let data = b"pending-retirement-doc";
	let digest = hex::encode(Sha256::digest(data));
	let submission = json!({
		"profile": "document",
		"operation_id": doc_op,
		"usage_tenant": "tenant-a",
		"seconds": 60,
		"output_bytes": 1 << 20,
		"disk_bytes": 8 << 20,
		"operation": {"kind": "extract", "mode": "count"},
		"input": {"path": "original", "size": data.len(), "digest": digest},
		"chunk": {"offset": 0, "data": STANDARD.encode(data)},
	});
	let addr = server.0;
	let submit_task = tokio::spawn(async move {
		let mut conn = TcpStream::connect(addr).await.unwrap();
		let body = submission.to_string();
		let req = format!(
			"POST /v2/document-jobs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
			body.len()
		);
		conn.write_all(req.as_bytes()).await.unwrap();
		let mut raw = String::new();
		let _ = conn.read_to_string(&mut raw).await;
		raw
	});
	timeout(Duration::from_secs(5), async {
		loop {
			if aidash_runner::kube_transport::KubeTransport::get(
				&cluster,
				&format!("operation-{doc_op}"),
			)
			.await
			.unwrap()
			.is_some()
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	cluster.fail_isolated_retire.store(true, Ordering::SeqCst);
	let (cancel_status, _) = server
		.exchange(
			&format!("/v2/document-jobs/{doc_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(cancel_status, 503);
	gate.notify_waiters();
	let _ = timeout(Duration::from_secs(5), submit_task).await.unwrap();
	let pending = server
		.call(&format!("/v2/document-jobs/{doc_op}"), None)
		.await;
	assert_eq!(pending["termination_confirmed"], false);
	assert!(pending.get("result_digest").is_none());
	assert!(
		root.path()
			.join(format!("isolated/{doc_op}.input"))
			.exists()
	);
	let (ack_status, _) = server
		.exchange(
			&format!("/v2/document-jobs/{doc_op}/ack"),
			Some(&json!({"result_digest": "a".repeat(64)})),
		)
		.await;
	assert_eq!(ack_status, 409);
	cluster.fail_isolated_retire.store(false, Ordering::SeqCst);
	let terminal = server
		.call(
			&format!("/v2/document-jobs/{doc_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(terminal["status"], "cancelled");
	assert_eq!(terminal["termination_confirmed"], true);
	assert!(
		!root
			.path()
			.join(format!("isolated/{doc_op}.input"))
			.exists()
	);
}

#[tokio::test]
async fn image_source_resolution_auto_and_node_cache() {
	let ensure_case = requests()[0].clone();
	// 1. Explicit nodeCache without resolved_image_source: sends source:"nodeCache" to pin and runs image.
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start_with(
		&cluster,
		root.path(),
		json!({"resolved_image_source": null, "image_source": "nodeCache"}),
	)
	.await;
	server
		.call(
			ensure_case["path"].as_str().unwrap(),
			Some(&ensure_case["body"]),
		)
		.await;
	let pin_req = cluster
		.guard_requests
		.lock()
		.unwrap()
		.iter()
		.find(|v| v.get("source").is_some())
		.cloned()
		.expect("missing node-cache pin request");
	assert_eq!(pin_req["source"], "nodeCache");
	assert!(
		cluster
			.commands
			.lock()
			.unwrap()
			.iter()
			.any(|c| c.ends_with(&["node-cache".into(), "image".into()]))
	);

	// 2. image_source=auto with failing image probe falls back to nodeCache.
	let root2 = tempfile::tempdir().unwrap();
	let cluster2 = Cluster::default();
	cluster2.fail_image_probe.store(true, Ordering::SeqCst);
	let server2 = Server::start_with(
		&cluster2,
		root2.path(),
		json!({"resolved_image_source": null, "image_source": "auto"}),
	)
	.await;
	server2
		.call(
			ensure_case["path"].as_str().unwrap(),
			Some(&ensure_case["body"]),
		)
		.await;
	let pin_req2 = cluster2
		.guard_requests
		.lock()
		.unwrap()
		.iter()
		.find(|v| v.get("source").is_some())
		.cloned()
		.expect("missing auto fallback pin request");
	assert_eq!(pin_req2["source"], "nodeCache");

	// 3. image_source=imageVolume with failing probe keeps admission closed.
	let root3 = tempfile::tempdir().unwrap();
	let cluster3 = Cluster::default();
	cluster3.fail_image_probe.store(true, Ordering::SeqCst);
	let server3 = Server::start_with(
		&cluster3,
		root3.path(),
		json!({"resolved_image_source": null, "image_source": "imageVolume"}),
	)
	.await;
	assert_eq!(server3.call("/v3/health", None).await["verified"], false);
}

#[tokio::test]
async fn storage_capacity_and_task_pod_expand_endpoints() {
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure_case = &requests()[0];
	let ensured = server
		.call(
			ensure_case["path"].as_str().unwrap(),
			Some(&ensure_case["body"]),
		)
		.await;
	let cap = server.call("/v2/storage-capacity", None).await;
	assert_eq!(cap["adaptive"], true);
	assert_eq!(cap["largest_free_bytes"], 10_u64 << 30);
	assert!(cap["layers"].is_array());

	let claim_name = ensured["claim"].as_str().unwrap();
	let claim = aidash_runner::kube_transport::KubeTransport::get_claim(&cluster, claim_name)
		.await
		.unwrap()
		.unwrap();
	let claim_uid = claim.metadata.uid.clone().unwrap();
	let placement = &ensure_case["body"]["placement"];
	let descriptor = json!({
		"attributes": {},
		"driver": "pd.csi.storage.gke.io",
		"storage_class": "csi",
		"topology": [],
	});
	let digest = &hex::encode(Sha256::digest(
		aidash_runner_protocol::canonical::canonical_json(&descriptor, true),
	))[..16];
	let pool_id = format!("csi:pd.csi.storage.gke.io:cluster:{digest}");
	let expand_body = json!({
		"pod_id": placement["pod_id"],
		"generation": placement["pod_generation"],
		"layer_id": placement["layer_id"],
		"claim_uid": claim_uid,
		"pool_id": pool_id,
		"target_bytes": 8_u64 << 30,
	});
	let expanded = server
		.call("/v3/task-pods/expand", Some(&expand_body))
		.await;
	assert_eq!(expanded["requested_bytes"], 8_u64 << 30);
	assert_eq!(expanded["provisioned_bytes"], 8_u64 << 30);
	// Idempotent replay succeeds.
	assert_eq!(
		server
			.call("/v3/task-pods/expand", Some(&expand_body))
			.await["requested_bytes"],
		8_u64 << 30
	);
	// Shrinking fails with stale_generation.
	let mut shrink = expand_body.clone();
	shrink["target_bytes"] = json!(2_u64 << 30);
	let (status, refusal) = server.exchange("/v3/task-pods/expand", Some(&shrink)).await;
	assert_eq!(status, 409);
	assert_eq!(refusal["code"], "stale_generation");
}

#[tokio::test]
async fn python_cell_stop_terminates_interpreter_and_falls_back_to_pod_stop() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	// Ensure pod (0), python/start (find index), python/cell (find index)
	server
		.call(cases[0]["path"].as_str().unwrap(), Some(&cases[0]["body"]))
		.await;
	let py_start = cases
		.iter()
		.find(|c| c["path"].as_str().unwrap().ends_with("/python/start"))
		.unwrap();
	let session = server
		.call(py_start["path"].as_str().unwrap(), Some(&py_start["body"]))
		.await;
	let session_id = session["operation_id"].as_str().unwrap().to_owned();
	let py_cell = cases
		.iter()
		.find(|c| c["path"].as_str().unwrap().ends_with("/python/cell"))
		.unwrap();
	let cell = server
		.call(py_cell["path"].as_str().unwrap(), Some(&py_cell["body"]))
		.await;
	let cell_id = cell["operation_id"].as_str().unwrap().to_owned();
	let stop_path = cases[2]["path"]
		.as_str()
		.unwrap()
		.replace("/result", "/stop");
	let mut stop_body = cases[2]["body"].clone();
	stop_body["operation_id"] = json!(cell_id);
	server.call(&stop_path, Some(&stop_body)).await;
	// Stopping the python_cell must also have issued `stop` for the persistent session interpreter!
	assert!(
		cluster
			.commands
			.lock()
			.unwrap()
			.iter()
			.any(|cmd| cmd.get(1).map(String::as_str) == Some("stop")
				&& cmd.get(2).map(String::as_str) == Some(session_id.as_str())),
		"expected interpreter stop for {session_id}"
	);

	// Second case: when interpreter termination cannot be confirmed, fall back to stopping the Pod.
	let root2 = tempfile::tempdir().unwrap();
	let cluster2 = Cluster::default();
	let server2 = Server::start(&cluster2, root2.path()).await;
	let ensured2 = server2
		.call(cases[0]["path"].as_str().unwrap(), Some(&cases[0]["body"]))
		.await;
	let pod_name = ensured2["pod"].as_str().unwrap().to_owned();
	let session2 = server2
		.call(py_start["path"].as_str().unwrap(), Some(&py_start["body"]))
		.await;
	let session2_id = session2["operation_id"].as_str().unwrap().to_owned();
	let cell2 = server2
		.call(py_cell["path"].as_str().unwrap(), Some(&py_cell["body"]))
		.await;
	let cell2_id = cell2["operation_id"].as_str().unwrap().to_owned();
	*cluster2.fail_stop_for.lock().unwrap() = Some(session2_id);
	let mut stop_body2 = cases[2]["body"].clone();
	stop_body2["operation_id"] = json!(cell2_id);
	let _ = server2.exchange(&stop_path, Some(&stop_body2)).await;
	assert!(
		aidash_runner::kube_transport::KubeTransport::get(&cluster2, &pod_name)
			.await
			.unwrap()
			.is_none(),
		"expected Pod {pod_name} to be stopped when interpreter termination is unconfirmed"
	);
}

#[tokio::test]
async fn incompatible_live_peer_refuses_new_work() {
	for peer in ["aidash-sandbox-tools", "aidash-node-guard"] {
		let root = tempfile::tempdir().unwrap();
		let mut cluster = Cluster::default();
		cluster.incompatible_peer = Some(peer);
		let server = Server::start(&cluster, root.path()).await;
		for version in ["v1", "v2", "v3"] {
			assert_eq!(
				server.call(&format!("/{version}/health"), None).await["verified"],
				false
			);
		}
		let status = server
			.exchange(
				"/v2/journal-eval/sessions",
				Some(&json!({"profile":"journal_eval","run_id":Uuid::new_v4()})),
			)
			.await
			.0;
		assert_eq!(status, 503);
		assert!(
			!cluster
				.commands
				.lock()
				.unwrap()
				.iter()
				.flatten()
				.any(|v| v.ends_with("probe.py"))
		);
	}
}

#[test]
fn terminal_response_fixtures_preserve_wire_fields() {
	let cases = responses();
	let results: Vec<_> = cases
		.iter()
		.filter(|case| case["path"].as_str().unwrap().ends_with("/commands/result"))
		.collect();
	assert!(!results.is_empty());
	for case in results {
		let original = wire(case);
		let encoded = match case["status"].as_u64().unwrap() {
			200 => json!(serde_json::from_value::<CommandResult>(original.clone()).unwrap()),
			409 => json!(serde_json::from_value::<Refusal>(original.clone()).unwrap()),
			status => panic!("unexpected command result status {status}"),
		};
		for (key, value) in original.as_object().unwrap() {
			assert_eq!(encoded.get(key), Some(value));
		}
	}
}

#[tokio::test]
async fn document_cancel_intent_before_submit_and_restart() {
	use aidash_runner_protocol::isolated::{
		CancelDocumentJob, DocumentAck, DocumentJob, DocumentOperation, DocumentPath,
		DocumentProfile, ExtractAction, ExtractMode, InputChunk, IsolatedInput,
	};
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};
	use std::num::NonZeroU32;

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let instance: Uuid = server
		.call("/v3/health", None)
		.await
		.get("instance")
		.and_then(Value::as_str)
		.and_then(|s| Uuid::parse_str(s).ok())
		.unwrap();

	let op = Uuid::new_v4();
	let payload = b"committed document bytes";
	let digest = hex::encode(Sha256::digest(payload));
	let committed_job = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: op,
		usage_tenant: String::new(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: payload.len() as u64,
			digest: digest.clone(),
		},
		chunk: None,
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack: false,
	};
	let cancel_path = format!("/v2/document-jobs/{op}/cancel");

	// Empty cancel on an absent job stays 404.
	assert_eq!(server.exchange(&cancel_path, Some(&json!({}))).await.0, 404);
	// Wrong Runner instance is rejected with 404 and records nothing.
	let wrong_instance = CancelDocumentJob {
		instance: Uuid::new_v4(),
		job: committed_job.clone(),
	};
	assert_eq!(
		server
			.exchange(
				&cancel_path,
				Some(&serde_json::to_value(&wrong_instance).unwrap())
			)
			.await
			.0,
		404
	);
	assert!(
		!root
			.path()
			.join("isolated")
			.join(format!("document-{op}.json"))
			.exists()
	);

	// Correct instance + exact intent persists a confirmed cancelled fence.
	let cancel_req = CancelDocumentJob {
		instance,
		job: committed_job.clone(),
	};
	let (status, receipt) = server
		.exchange(
			&cancel_path,
			Some(&serde_json::to_value(&cancel_req).unwrap()),
		)
		.await;
	assert_eq!(status, 200);
	assert_eq!(receipt["status"], "cancelled");
	assert_eq!(receipt["termination_confirmed"], true);
	let result_digest = receipt["result_digest"].as_str().unwrap().to_owned();

	// Wrong manifest on cancel is rejected with 409 without side effects.
	let mut wrong_manifest = cancel_req.clone();
	wrong_manifest.job.seconds = NonZeroU32::new(45).unwrap();
	assert_eq!(
		server
			.exchange(
				&cancel_path,
				Some(&serde_json::to_value(&wrong_manifest).unwrap())
			)
			.await
			.0,
		409
	);

	// Restart the Runner controller over the same journal root.
	drop(server);
	let restarted = Server::start(&cluster, root.path()).await;
	let mut delayed = committed_job.clone();
	delayed.usage_tenant = "tenant-a".into();
	delayed.chunk = Some(InputChunk {
		offset: 0,
		data: STANDARD.encode(payload),
	});
	// Delayed submission of the same intent after restart returns the cancelled receipt and never starts.
	let (delayed_status, delayed_receipt) = restarted
		.exchange(
			"/v2/document-jobs",
			Some(&serde_json::to_value(&delayed).unwrap()),
		)
		.await;
	assert_eq!(delayed_status, 200);
	assert_eq!(delayed_receipt, receipt);
	assert!(
		!cluster
			.commands
			.lock()
			.unwrap()
			.iter()
			.flatten()
			.any(|v| v.contains("extract.py"))
	);

	// Delayed submission with a different manifest conflicts (409).
	let mut bad_delayed = delayed.clone();
	bad_delayed.seconds = NonZeroU32::new(90).unwrap();
	assert_eq!(
		restarted
			.exchange(
				"/v2/document-jobs",
				Some(&serde_json::to_value(&bad_delayed).unwrap())
			)
			.await
			.0,
		409
	);

	// ACK succeeds idempotently on the refused Reference record.
	let ack = DocumentAck { result_digest };
	let ack_path = format!("/v2/document-jobs/{op}/ack");
	assert_eq!(
		restarted
			.call(&ack_path, Some(&serde_json::to_value(&ack).unwrap()))
			.await["acknowledged"],
		true
	);
	assert_eq!(
		restarted
			.call(&ack_path, Some(&serde_json::to_value(&ack).unwrap()))
			.await["acknowledged"],
		true
	);
}

#[tokio::test]
async fn document_release_on_ack_one_shot_vs_reference() {
	use aidash_runner_protocol::isolated::{
		DocumentAck, DocumentJob, DocumentOperation, DocumentPath, DocumentProfile, ExtractAction,
		ExtractMode, InputChunk, IsolatedInput,
	};
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};
	use std::num::NonZeroU32;

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let payload = b"sample-doc";
	let digest = hex::encode(Sha256::digest(payload));

	let make_job = |op: Uuid, release_on_ack: bool| DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: op,
		usage_tenant: "tenant-a".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: payload.len() as u64,
			digest: digest.clone(),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: STANDARD.encode(payload),
		}),
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack,
	};

	// One-shot job (`release_on_ack: true`) removes its record on ACK.
	let one_shot_op = Uuid::new_v4();
	let one_shot_receipt = server
		.call(
			"/v2/document-jobs",
			Some(&serde_json::to_value(make_job(one_shot_op, true)).unwrap()),
		)
		.await;
	assert_eq!(one_shot_receipt["status"], "completed");
	let one_shot_ack = DocumentAck {
		result_digest: one_shot_receipt["result_digest"].as_str().unwrap().into(),
	};
	assert_eq!(
		server
			.call(
				&format!("/v2/document-jobs/{one_shot_op}/ack"),
				Some(&serde_json::to_value(&one_shot_ack).unwrap()),
			)
			.await["acknowledged"],
		true
	);
	assert!(
		!root
			.path()
			.join("isolated")
			.join(format!("document-{one_shot_op}.json"))
			.exists()
	);

	// Reference job (`release_on_ack: false`) retains its record for retried ACKs.
	let ref_op = Uuid::new_v4();
	let ref_receipt = server
		.call(
			"/v2/document-jobs",
			Some(&serde_json::to_value(make_job(ref_op, false)).unwrap()),
		)
		.await;
	assert_eq!(ref_receipt["status"], "completed");
	let ref_ack = DocumentAck {
		result_digest: ref_receipt["result_digest"].as_str().unwrap().into(),
	};
	let ref_ack_path = format!("/v2/document-jobs/{ref_op}/ack");
	assert_eq!(
		server
			.call(
				&ref_ack_path,
				Some(&serde_json::to_value(&ref_ack).unwrap())
			)
			.await["acknowledged"],
		true
	);
	assert_eq!(
		server
			.call(
				&ref_ack_path,
				Some(&serde_json::to_value(&ref_ack).unwrap())
			)
			.await["acknowledged"],
		true
	);
	assert!(
		root.path()
			.join("isolated")
			.join(format!("document-{ref_op}.json"))
			.exists()
	);
}

#[tokio::test]
async fn document_staging_budget_allows_large_original_and_refuses_overflow_chunk() {
	use aidash_runner_protocol::isolated::{
		DocumentJob, DocumentOperation, DocumentPath, DocumentProfile, ExtractAction, ExtractMode,
		InputChunk, IsolatedInput,
	};
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};
	use std::num::NonZeroU32;

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	// Worker writable quota (`working_bytes`) is 4096, while staging budget is 10000.
	let server = Server::start_with(&cluster, root.path(), json!({"staging_bytes": 10000})).await;

	// Original larger than `disk_bytes` (6000 > 2048) succeeds when staging volume holds it.
	let large_payload = vec![b'A'; 6000];
	let large_op = Uuid::new_v4();
	let large_job = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: large_op,
		usage_tenant: "tenant-a".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: large_payload.len() as u64,
			digest: hex::encode(Sha256::digest(&large_payload)),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: STANDARD.encode(&large_payload),
		}),
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack: true,
	};
	let (status, receipt) = server
		.exchange(
			"/v2/document-jobs",
			Some(&serde_json::to_value(&large_job).unwrap()),
		)
		.await;
	assert_eq!(status, 200);
	assert_eq!(receipt["status"], "completed");

	// Two concurrent staged uploads: first stages 6000 bytes, second admits 6000 bytes total
	// in chunks of 3000; first chunk (3000) fits (9000 <= 10000), second chunk (3000) would hit
	// 12000 > 10000 and must be refused with 507 BEFORE writing to disk.
	let op_a = Uuid::new_v4();
	let payload_a = vec![b'B'; 7000];
	let job_a = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: op_a,
		usage_tenant: "tenant-a".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: payload_a.len() as u64,
			digest: hex::encode(Sha256::digest(&payload_a)),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: STANDARD.encode(&payload_a[..6000]),
		}),
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack: true,
	};
	assert_eq!(
		server
			.exchange(
				"/v2/document-jobs",
				Some(&serde_json::to_value(&job_a).unwrap()),
			)
			.await
			.0,
		200
	);

	let op_b = Uuid::new_v4();
	let payload_b = vec![b'C'; 4000];
	let mut job_b = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: op_b,
		usage_tenant: "tenant-a".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: payload_b.len() as u64,
			digest: hex::encode(Sha256::digest(&payload_b)),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: STANDARD.encode(&payload_b[..2000]),
		}),
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack: true,
	};
	assert_eq!(
		server
			.exchange(
				"/v2/document-jobs",
				Some(&serde_json::to_value(&job_b).unwrap()),
			)
			.await
			.0,
		200
	);
	// Now occupy another 1000 bytes in op_a so total staged = 9000; op_b's final 2000-byte chunk
	// must be rejected with 507 without growing op_b's input file past 2000 bytes.
	let mut job_a_part2 = job_a.clone();
	job_a_part2.chunk = Some(InputChunk {
		offset: 6000,
		data: STANDARD.encode(&payload_a[6000..6500]),
	});
	assert_eq!(
		server
			.exchange(
				"/v2/document-jobs",
				Some(&serde_json::to_value(&job_a_part2).unwrap()),
			)
			.await
			.0,
		200
	);
	job_b.chunk = Some(InputChunk {
		offset: 2000,
		data: STANDARD.encode(&payload_b[2000..]),
	});
	let (overflow_status, _) = server
		.exchange(
			"/v2/document-jobs",
			Some(&serde_json::to_value(&job_b).unwrap()),
		)
		.await;
	assert_eq!(overflow_status, 507);
	let staged_b_len = fs::metadata(root.path().join("isolated").join(format!("{op_b}.input")))
		.unwrap()
		.len();
	assert_eq!(staged_b_len, 2000);
}

#[tokio::test]
async fn journal_stop_interrupts_inflight_query_without_blocking() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let gate = Arc::new(tokio::sync::Notify::new());
	*cluster.block_journal_exec.lock().unwrap() = Some(Arc::clone(&gate));
	let server = Server::start(&cluster, root.path()).await;

	let run_id = Uuid::new_v4();
	let session = server
		.call(
			"/v2/journal-eval/sessions",
			Some(&json!({"profile": "journal_eval", "run_id": run_id})),
		)
		.await;
	let sid = session["session_id"].as_str().unwrap().to_owned();
	let instance = session["instance"].as_str().unwrap().to_owned();

	let op = Uuid::new_v4();
	let input = b"{}\n";
	let query_body = json!({
		"profile": "journal_eval",
		"run_id": run_id,
		"instance": instance,
		"operation_id": op,
		"usage_tenant": "tenant-a",
		"epoch": 1,
		"seconds": 300,
		"code": "print(len(journal()))",
		"input": {
			"path": "journal.jsonl",
			"size": input.len(),
			"digest": hex::encode(Sha256::digest(input)),
		},
		"chunk": {"offset": 0, "data": STANDARD.encode(input)},
	});

	let addr = server.0;
	let query_path = format!("/v2/journal-eval/sessions/{sid}/query");
	let query_task = tokio::spawn(async move {
		let mut stream = TcpStream::connect(addr).await.unwrap();
		let payload = serde_json::to_vec(&query_body).unwrap();
		let req = format!(
			"POST {query_path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
			payload.len()
		);
		stream.write_all(req.as_bytes()).await.unwrap();
		stream.write_all(&payload).await.unwrap();
		let mut raw = Vec::new();
		let _ = stream.read_to_end(&mut raw).await;
	});

	// Wait until the query record is running.
	let qpath = root
		.path()
		.join("isolated")
		.join(format!("query-{op}.json"));
	timeout(Duration::from_secs(5), async {
		loop {
			if let Ok(bytes) = fs::read(&qpath)
				&& serde_json::from_slice::<Value>(&bytes)
					.ok()
					.and_then(|v| v["status"].as_str().map(str::to_owned))
					.as_deref() == Some("running")
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();

	// `/stop` must complete promptly WITHOUT waiting for the blocked query execution!
	let stop_reply = timeout(
		Duration::from_secs(5),
		server.call(
			&format!("/v2/journal-eval/sessions/{sid}/stop"),
			Some(&json!({"run_id": run_id, "instance": instance})),
		),
	)
	.await
	.expect("journal /stop blocked behind in-flight /query");
	assert_eq!(stop_reply["termination_confirmed"], true);

	gate.notify_waiters();
	let _ = timeout(Duration::from_secs(5), query_task).await;
}

#[tokio::test]
async fn preview_stop_before_start_durably_refuses_delayed_start() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	server
		.call(cases[0]["path"].as_str().unwrap(), Some(&cases[0]["body"]))
		.await;
	let preview_start = cases
		.iter()
		.find(|c| c["path"].as_str().unwrap().ends_with("/previews/start"))
		.unwrap();
	let op = Uuid::new_v4().to_string();
	let stop_path = preview_start["path"]
		.as_str()
		.unwrap()
		.replace("/previews/start", "/previews/stop");
	let mut stop_body = preview_start["body"].clone();
	stop_body["operation_id"] = json!(op);
	// Stopping a preview before its start arrives must persist a durable refused record.
	let (stop_status, stop_reply) = server.exchange(&stop_path, Some(&stop_body)).await;
	assert_eq!(stop_status, 200);
	assert_eq!(stop_reply["status"], "cancelled");
	assert_eq!(stop_reply["outcome"], "not_started");

	// A delayed `/previews/start` for that same operation_id must be refused.
	let mut start_body = preview_start["body"].clone();
	start_body["operation_id"] = json!(op);
	let (start_status, start_reply) = server
		.exchange(preview_start["path"].as_str().unwrap(), Some(&start_body))
		.await;
	assert_eq!(start_status, 409);
	assert_eq!(start_reply["code"], "command_refused");
}

#[tokio::test]
async fn task_pod_observations_renews_leases_persists_base_deadline_and_reports_pod_gone() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure_case = &requests()[0];
	let ensured = server
		.call(
			ensure_case["path"].as_str().unwrap(),
			Some(&ensure_case["body"]),
		)
		.await;
	let pod_name = ensured["pod"].as_str().unwrap().to_owned();
	let pod_id = ensure_case["body"]["placement"]["pod_id"]
		.as_str()
		.unwrap()
		.to_owned();
	let pod_gen = ensure_case["body"]["placement"]["pod_generation"]
		.as_u64()
		.unwrap();

	// Poll /v3/task-pods/observations on initial boot.
	let poll1 = server
		.call(
			"/v3/task-pods/observations?boot=00000000-0000-0000-0000-000000000000&after=0",
			None,
		)
		.await;
	let boot = poll1["boot"].as_str().unwrap().to_owned();
	assert_eq!(poll1["complete"], true);
	let pods = poll1["snapshot"]["pods"].as_array().unwrap();
	assert_eq!(pods.len(), 1);
	assert_eq!(pods[0]["pod_id"], pod_id);
	assert_eq!(pods[0]["pod_generation"], pod_gen);
	assert_eq!(pods[0]["ready"], true);
	assert!(pods[0]["claim_uid"].as_str().is_some());
	assert!(poll1["observed_at"].as_i64().is_some());
	assert!(poll1["settled_at"].as_i64().is_some());

	// Switching configured helper_image triggers base update_pending with a persisted UID-bound deadline.
	drop(server);
	let new_helper = format!("base@sha256:{}", "f".repeat(64));
	let restarted1 = Server::start_with(
		&cluster,
		root.path(),
		json!({"helper_image": new_helper.clone()}),
	)
	.await;
	let poll2 = restarted1
		.call(
			&format!("/v3/task-pods/observations?boot={boot}&after=0"),
			None,
		)
		.await;
	let pod2 = &poll2["snapshot"]["pods"][0];
	assert_eq!(pod2["base"]["update_pending"], true);
	let first_detected = pod2["base"]["first_update_detected_at"].as_i64().unwrap();
	let deadline = pod2["base"]["update_deadline"].as_i64().unwrap();
	assert_eq!(deadline, first_detected + 86_400);

	// Persisted deadline survives another Runner restart for the same Pod UID.
	drop(restarted1);
	let restarted2 =
		Server::start_with(&cluster, root.path(), json!({"helper_image": new_helper})).await;
	let poll3 = restarted2
		.call(
			"/v3/task-pods/observations?boot=00000000-0000-0000-0000-000000000000&after=0",
			None,
		)
		.await;
	let boot3 = poll3["boot"].as_str().unwrap().to_owned();
	let next3 = poll3["next"].as_u64().unwrap();
	assert_eq!(
		poll3["snapshot"]["pods"][0]["base"]["update_deadline"],
		deadline
	);

	// Evicting the Pod causes the next observations poll to emit pod_gone.
	cluster.evict(&pod_name);
	let poll4 = restarted2
		.call(
			&format!("/v3/task-pods/observations?boot={boot3}&after={next3}"),
			None,
		)
		.await;
	assert!(poll4["snapshot"]["pods"].as_array().unwrap().is_empty());
	let events = poll4["observations"].as_array().unwrap();
	assert!(
		events
			.iter()
			.any(|e| e["kind"] == "pod_gone" && e["pod_id"] == pod_id),
		"expected pod_gone observation after eviction, got {events:?}"
	);
}

fn v3_task_state_path(root: &Path, body: &Value, pod_name: &str) -> std::path::PathBuf {
	let pod_id = body["placement"]["pod_id"].as_str().unwrap();
	let pod_gen = body["placement"]["pod_generation"].as_u64().unwrap();
	root.join("task-pods")
		.join(pod_id)
		.join(format!("task-{pod_id}-{pod_gen}"))
		.join("execution-v2-spaces")
		.join(format!("{pod_name}.json"))
}

#[tokio::test]
async fn concurrent_double_v3_ensure_returns_consistent_receipts_and_updates_slots() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap();
	let body = ensure_req["body"].clone();
	let manifest_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/files/manifest"))
		})
		.unwrap();

	// Two concurrent v3 ensure calls against a fresh Pod serialize and return
	// consistent admitted receipts without re-running guest probes.
	let (first, second) = tokio::join!(
		server.exchange(ensure_path, Some(&body)),
		server.exchange(ensure_path, Some(&body)),
	);
	assert_eq!(first.0, 200, "first ensure failed: {}", first.1);
	assert_eq!(second.0, 200, "second ensure failed: {}", second.1);
	assert_eq!(first.1["pod"], second.1["pod"]);
	assert_eq!(first.1["pod_uid"], second.1["pod_uid"]);
	assert_eq!(first.1["compatible"], true);
	assert_eq!(second.1["compatible"], true);
	let pod_name = first.1["pod"].as_str().unwrap().to_owned();

	let probe_calls = cluster
		.commands
		.lock()
		.unwrap()
		.iter()
		.filter(|cmd| cmd.get(1).is_some_and(|s| s == "probe"))
		.count();
	assert_eq!(
		probe_calls, 2,
		"expected exactly one user + one user-fork probe across double ensure"
	);

	// Subsequent file operations still observe the Pod as admitted.
	let (mf_status, mf_body) = server
		.exchange(
			manifest_req["path"].as_str().unwrap(),
			Some(&manifest_req["body"]),
		)
		.await;
	assert_eq!(mf_status, 200, "files/manifest failed: {mf_body}");

	// Repeated ensure with updated command_slots applies the slot update on the
	// fast path without re-running guest probes.
	let mut updated = body.clone();
	updated["command_slots"] = json!(7);
	let third = server.call(ensure_path, Some(&updated)).await;
	assert_eq!(third["pod_uid"], first.1["pod_uid"]);
	let probe_calls_after = cluster
		.commands
		.lock()
		.unwrap()
		.iter()
		.filter(|cmd| cmd.get(1).is_some_and(|s| s == "probe"))
		.count();
	assert_eq!(probe_calls_after, 2);

	let state_path = v3_task_state_path(root.path(), &body, &pod_name);
	let persisted: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
	assert_eq!(persisted["admitted"], true);
	assert_eq!(persisted["command_slots"], 7);
}

#[tokio::test]
async fn repeated_v3_ensure_rejects_deleting_pod_before_and_at_receipt_barrier() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap().to_owned();
	let body = ensure_req["body"].clone();

	let first = server.call(&ensure_path, Some(&body)).await;
	let pod_name = first["pod"].as_str().unwrap().to_owned();

	// Pause a repeated v3 ensure at image-status (after the initial admitted check
	// and before receipt publication), then mark the Running Pod as deleting.
	let arrived = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	*cluster.image_status_barrier.lock().unwrap() = Some((arrived.clone(), release.clone()));

	let server_bg = server.clone();
	let path_bg = ensure_path.clone();
	let body_bg = body.clone();
	let ensure_task =
		tokio::spawn(async move { server_bg.exchange(&path_bg, Some(&body_bg)).await });

	timeout(Duration::from_secs(5), arrived.notified())
		.await
		.expect("repeated ensure should reach image-status barrier");

	cluster.mark_deleting(&pod_name);
	release.notify_one();

	let (status, payload) = ensure_task.await.unwrap();
	assert_eq!(
		status, 409,
		"repeated ensure must not return a stale 200 receipt for deleting pod: {payload}"
	);
	assert_eq!(payload["code"], "termination_unconfirmed");

	// A subsequent ensure against the already-deleting Running Pod is also refused.
	let (status2, payload2) = server.exchange(&ensure_path, Some(&body)).await;
	assert_eq!(
		status2, 409,
		"expected refusal for deleting pod: {payload2}"
	);
	assert_eq!(payload2["code"], "termination_unconfirmed");
}

#[tokio::test]
async fn v3_ensure_and_stop_serialize_and_preserve_persisted_stop_state() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let stop_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/stop"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap().to_owned();
	let stop_path = stop_req["path"].as_str().unwrap().to_owned();
	let ensure_body = ensure_req["body"].clone();
	let stop_body = stop_req["body"].clone();

	let first = server.call(&ensure_path, Some(&ensure_body)).await;
	let pod_name = first["pod"].as_str().unwrap().to_owned();
	let state_path = v3_task_state_path(root.path(), &ensure_body, &pod_name);

	// Pause a repeated ensure at image-status and concurrently issue v3 stop on
	// the same task. dispatch_execution serializes both under execution_lock:
	// once the barrier releases, ensure finishes first and stop then commits
	// persisted stop state without any lost revocation.
	let arrived = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	*cluster.image_status_barrier.lock().unwrap() = Some((arrived.clone(), release.clone()));

	let server_ensure = server.clone();
	let path_ensure = ensure_path.clone();
	let body_ensure = ensure_body.clone();
	let ensure_task = tokio::spawn(async move {
		server_ensure
			.exchange(&path_ensure, Some(&body_ensure))
			.await
	});

	timeout(Duration::from_secs(5), arrived.notified())
		.await
		.expect("repeated ensure should reach image-status barrier");

	let server_stop = server.clone();
	let path_stop = stop_path.clone();
	let body_stop = stop_body.clone();
	let stop_task =
		tokio::spawn(async move { server_stop.exchange(&path_stop, Some(&body_stop)).await });

	// Yield so stop_task enters the server and queues on execution_lock.
	tokio::time::sleep(Duration::from_millis(50)).await;
	assert!(
		!stop_task.is_finished(),
		"stop must serialize behind in-flight ensure"
	);
	release.notify_one();

	let (ensure_status, ensure_payload) = ensure_task.await.unwrap();
	let (stop_status, stop_payload) = stop_task.await.unwrap();
	assert_eq!(ensure_status, 200, "ensure failed: {ensure_payload}");
	assert_eq!(stop_status, 200, "stop failed: {stop_payload}");
	assert_eq!(stop_payload["stopped"], true);

	let persisted: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
	assert_eq!(persisted["admitted"], false);
	assert_eq!(persisted["guard_terminated"], true);
	assert!(persisted["stopped_at"].is_number());

	// If stop intent leaves unconfirmed_stop=true on disk, a subsequent ensure
	// must refuse with termination_unconfirmed and preserve the stop state.
	let mut unconfirmed = persisted.clone();
	unconfirmed["unconfirmed_stop"] = json!(true);
	fs::write(&state_path, serde_json::to_vec(&unconfirmed).unwrap()).unwrap();
	let (after_status, after_payload) = server.exchange(&ensure_path, Some(&ensure_body)).await;
	assert_eq!(
		after_status, 409,
		"ensure must refuse when unconfirmed_stop is persisted: {after_payload}"
	);
	assert_eq!(after_payload["code"], "termination_unconfirmed");
	let persisted_after: Value =
		serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
	assert_eq!(persisted_after["unconfirmed_stop"], true);
	assert_eq!(persisted_after["admitted"], false);
}

#[tokio::test]
async fn v3_ensure_reuses_task_layer_pvc_across_generations_with_immutable_labels() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let stop_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/stop"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap();
	let stop_path = stop_req["path"].as_str().unwrap();
	let gen1_body = ensure_req["body"].clone();
	let layer_id = gen1_body["placement"]["layer_id"].as_str().unwrap();
	let space_id = gen1_body["placement"]["scratch_space_id"].as_str().unwrap();
	let claim_name = format!("task-layer-{layer_id}");

	let first = server.call(ensure_path, Some(&gen1_body)).await;
	assert_eq!(first["claim"], claim_name);

	// The Task Layer PVC carries only immutable layer/space identity labels,
	// never ephemeral pod/generation labels (#2172).
	use aidash_runner::kube_transport::KubeTransport as _;
	let claim = cluster.get_claim(&claim_name).await.unwrap().unwrap();
	let claim_labels = claim.metadata.labels.unwrap();
	assert_eq!(
		claim_labels
			.get("aidash.run/task-layer")
			.map(String::as_str),
		Some(layer_id)
	);
	assert_eq!(
		claim_labels
			.get("aidash.run/scratch-space")
			.map(String::as_str),
		Some(space_id)
	);
	assert!(!claim_labels.contains_key("aidash.run/pod-generation"));
	assert!(!claim_labels.contains_key("aidash.run/task-generation"));

	// Stop generation 1 and ensure generation 2 / task_generation 3 reusing the
	// exact same persistent Task Layer PVC without 409 unconfirmed_layer_volume.
	let stop_res = server.call(stop_path, Some(&stop_req["body"])).await;
	assert_eq!(stop_res["stopped"], true);

	let mut gen2_body = gen1_body.clone();
	gen2_body["placement"]["pod_generation"] = json!(2);
	gen2_body["placement"]["task_generation"] = json!(3);
	let second = server.call(ensure_path, Some(&gen2_body)).await;
	assert_eq!(second["claim"], claim_name);
	assert_eq!(second["generation"], 2);
	assert_eq!(second["compatible"], true);
}

#[tokio::test]
async fn delete_pod_waits_for_async_pvc_finalizer_and_refuses_stuck_pvc() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start_with(&cluster, root.path(), json!({"claim_purge_seconds": 2})).await;
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let delete_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/delete"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap();
	let delete_path = delete_req["path"].as_str().unwrap();

	let first = server.call(ensure_path, Some(&ensure_req["body"])).await;
	let claim_name = first["claim"].as_str().unwrap().to_owned();

	// Simulate Kubernetes pvc-protection finalizer keeping the PVC for 2 polls
	// after DELETE before disappearing: delete_pod must wait and succeed.
	cluster
		.delayed_claim_deletes
		.lock()
		.unwrap()
		.insert(claim_name.clone(), 2);
	let deleted = server.call(delete_path, Some(&delete_req["body"])).await;
	assert_eq!(deleted["deleted"], true);

	// Now recreate at generation 2 and simulate a PVC whose finalizer never
	// clears within claim_purge_seconds: delete_pod must return 409 purge_unconfirmed.
	let mut gen2_ensure = ensure_req["body"].clone();
	gen2_ensure["placement"]["pod_generation"] = json!(2);
	gen2_ensure["placement"]["task_generation"] = json!(2);
	server.call(ensure_path, Some(&gen2_ensure)).await;
	cluster
		.delayed_claim_deletes
		.lock()
		.unwrap()
		.insert(claim_name, usize::MAX);
	let mut gen2_delete = delete_req["body"].clone();
	gen2_delete["placement"]["pod_generation"] = json!(2);
	gen2_delete["placement"]["task_generation"] = json!(2);
	gen2_delete["pod_generation"] = json!(2);
	let (status, payload) = server.exchange(delete_path, Some(&gen2_delete)).await;
	assert_eq!(status, 409, "expected purge_unconfirmed: {payload}");
	assert_eq!(payload["code"], "purge_unconfirmed");
}

#[tokio::test]
async fn v3_streamed_layer_checkpoint_returns_tar_empty_when_unbound_and_layer_gone_when_missing() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	// Configure a tiny checkpoint_max_bytes below archive().len() to prove the
	// streamed endpoint bypasses the legacy capped exec buffer (#2173).
	let server =
		Server::start_with(&cluster, root.path(), json!({"checkpoint_max_bytes": 512})).await;
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let delete_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/delete"))
		})
		.unwrap();
	let checkpoint_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/layer/checkpoint"))
				&& c["body"].get("checkpoint").is_some()
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap();
	let delete_path = delete_req["path"].as_str().unwrap();
	let checkpoint_path = checkpoint_req["path"].as_str().unwrap();
	let checkpoint_body = checkpoint_req["body"].clone();

	let ensured = server.call(ensure_path, Some(&ensure_req["body"])).await;
	let claim_name = ensured["claim"].as_str().unwrap().to_owned();

	// 1. Bound PVC with final checkpoint returns application/x-tar archive bytes.
	let (status, content_type, body) = server
		.exchange_raw(checkpoint_path, Some(&checkpoint_body))
		.await;
	assert_eq!(status, 200, "streamed final checkpoint failed");
	assert_eq!(content_type, "application/x-tar");
	assert_eq!(body, cluster::archive());

	// 2. Stint checkpoint with canonical UUID also streams application/x-tar.
	let mut stint_body = checkpoint_body.clone();
	stint_body["checkpoint"] = json!({"of": "stint", "id": "00000000-0000-0000-0000-000000000009"});
	let (status, content_type, body) = server
		.exchange_raw(checkpoint_path, Some(&stint_body))
		.await;
	assert_eq!(status, 200, "streamed stint checkpoint failed");
	assert_eq!(content_type, "application/x-tar");
	assert_eq!(body, cluster::archive());

	// 3. Invalid checkpoint descriptor returns 400 invalid_request.
	let mut bad_body = checkpoint_body.clone();
	bad_body["checkpoint"] = json!({"of": "unknown", "id": 1});
	let (status, payload) = server.exchange(checkpoint_path, Some(&bad_body)).await;
	assert_eq!(status, 400);
	assert_eq!(payload["code"], "invalid_request");

	// 4. Unbound Pending PVC returns the empty 10240-byte tar archive without binding.
	cluster.pending(&claim_name);
	let (status, content_type, body) = server
		.exchange_raw(checkpoint_path, Some(&checkpoint_body))
		.await;
	assert_eq!(status, 200);
	assert_eq!(content_type, "application/x-tar");
	assert_eq!(body, vec![0u8; 10240]);

	// 5. Missing PVC returns 409 layer_gone.
	server.call(delete_path, Some(&delete_req["body"])).await;
	let (status, payload) = server
		.exchange(checkpoint_path, Some(&checkpoint_body))
		.await;
	assert_eq!(status, 409, "expected layer_gone: {payload}");
	assert_eq!(payload["code"], "layer_gone");
}
