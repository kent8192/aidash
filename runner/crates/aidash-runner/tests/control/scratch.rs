//! Exercise the production Runner, listener and actual helper through a fake Pod.
use super::{
	task_layers::{Rig, at},
	task_pods::{accepted, refused, send},
	*,
};
use aidash_runner_protocol::task::{
	MAX_ARCHIVE_FACTS_HEADER_BYTES, PackageInventoryResponse, ScratchArchiveFacts,
	ScratchArchiveWritten, ScratchFingerprint,
};
use base64::{Engine, engine::general_purpose::STANDARD};

async fn running() -> (Rig, std::path::PathBuf) {
	let rig = Rig::new().await;
	rig.running().await;
	let guest = rig.root.path().canonicalize().unwrap().join("guest");
	let work = guest.join("work");
	fs::create_dir_all(work.join(".git")).unwrap();
	fs::write(work.join(".git/HEAD"), b"ref: main").unwrap();
	fs::create_dir_all(guest.join("lib/apk/db")).unwrap();
	fs::write(guest.join("lib/apk/db/installed"), "P:tools\nV:1.2\n").unwrap();
	*rig.cluster.scratch_root.lock().unwrap() = Some(guest);
	(rig, work)
}

fn call(route: &str) -> Value {
	let case = request("file_manifest");
	let body = &case["body"];
	let path = case["path"]
		.as_str()
		.unwrap()
		.replace("files/manifest", route);
	let mut call = json!({"path":path,"body":{
		"placement":body["placement"],"lease_expires_at":body["lease_expires_at"],
		"scratch_space_id":body["scratch_space_id"],
	}});
	if route.starts_with("scratch/") {
		call["body"]["quota_bytes"] = json!(4 << 20);
	}
	call
}

async fn put(server: &Server, call: &Value, gzip: &[u8]) -> Answer {
	let path = call["path"].as_str().unwrap();
	let encoded = STANDARD.encode(call["body"].to_string());
	let mut conn = TcpStream::connect(server.addr).await.unwrap();
	let header = format!(
		"PUT {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/gzip\r\nX-Aidash-Task-Request: {encoded}\r\nContent-Length: {}\r\n\r\n",
		gzip.len()
	);
	conn.write_all(header.as_bytes()).await.unwrap();
	conn.write_all(gzip).await.unwrap();
	let mut raw = vec![];
	timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
		.await
		.unwrap()
		.unwrap();
	let response = Answer::read(&raw);
	assert!(response.complete);
	response
}

async fn capture(server: &Server) -> (ScratchArchiveFacts, Vec<u8>) {
	let request = call("scratch/archive");
	let response = server
		.fetch(request["path"].as_str().unwrap(), Some(&request["body"]))
		.await;
	assert_eq!(response.status, 200, "{}", response.json());
	assert!(response.complete && response.head.contains("content-type: application/gzip"));
	let encoded = response
		.head
		.lines()
		.find_map(|line| line.strip_prefix("x-aidash-archive-facts: "))
		.unwrap();
	let header = STANDARD.decode(encoded).unwrap();
	let facts: ScratchArchiveFacts = serde_json::from_slice(&header).unwrap();
	assert_eq!(
		serde_json::from_slice::<Value>(&header).unwrap(),
		json!(facts)
	);
	assert!(response.body.starts_with(&[0x1f, 0x8b]));
	(facts, response.body)
}

#[tokio::test]
async fn suspension_keeps_reads_but_only_a_running_grant_can_restore() {
	let (rig, work) = running().await;
	let server = &rig.server;
	let mut restore = call("scratch/archive");
	restore["body"]["replace"] = json!(true);
	let fingerprint = call("scratch/fingerprint");
	for suspended in [false, true] {
		if suspended {
			assert_eq!(
				accepted(server, &request("pod_suspend")).await["outcome"],
				"suspended"
			);
		}
		let fp: ScratchFingerprint =
			serde_json::from_value(accepted(server, &fingerprint).await).unwrap();
		assert_eq!(fp.bytes, 9);
		let packages: PackageInventoryResponse =
			serde_json::from_value(accepted(server, &call("packages")).await).unwrap();
		assert_eq!(
			json!(packages),
			json!({"complete":true,"present_managers":["apk"],"packages":[{"manager":"apk","name":"tools","version":"1.2"}]})
		);
		assert_eq!(
			accepted(server, &call("files/usage")).await,
			json!({"bytes":2048,"root_bytes":321})
		);
		let (facts, gzip) = capture(server).await;
		assert_eq!(facts.bytes, 9);
		assert_eq!(facts.fingerprint, fp.digest);
		if suspended {
			let answer = put(server, &restore, &gzip).await;
			assert_eq!(answer.status, 409);
			assert_eq!(answer.json()["code"], "pod_suspended");
			continue;
		}
		fs::write(work.join("old"), b"remove").unwrap();
		fs::remove_file(work.join(".git/HEAD")).unwrap();
		let bad = put(server, &restore, &gzip[..gzip.len() - 1]).await;
		assert_eq!(bad.status, 422, "{}", bad.json());
		assert!(work.join("old").exists());
		// Feed the HTTP body through the real helper's aidash_scratch_archive::verify
		// and read, then compare the resulting tree digest to the HTTP header.
		let answer = put(server, &restore, &gzip).await;
		assert_eq!(answer.status, 200, "{}", answer.json());
		let written: ScratchArchiveWritten = serde_json::from_slice(&answer.body).unwrap();
		assert_eq!((written.bytes, written.sha256), (9, facts.sha256));
		assert_eq!(fs::read(work.join(".git/HEAD")).unwrap(), b"ref: main");
		assert!(!work.join("old").exists());
	}
	accepted(server, &at(request("pod_ensure"), 1, 2)).await;
	refused(server, &fingerprint, "stale_generation").await;
	let stale = put(server, &restore, b"bad").await;
	assert_eq!(stale.status, 409);
	assert_eq!(stale.json()["code"], "stale_generation");
}

#[tokio::test]
async fn archive_refusals_precede_headers_even_after_output() {
	let (rig, work) = running().await;
	let mut archive = call("scratch/archive");
	archive["body"]["quota_bytes"] = json!(8);
	let (status, failure) = send(&rig.server, &archive).await;
	assert_eq!(status, 422);
	assert_eq!(failure["code"], "scratch_archive_quota_exceeded");
	assert_eq!(
		failure["detail"],
		json!({"kind":"quota_exceeded","bytes":9,"limit":8,"largest":[[".git/HEAD",9]]})
	);
	fs::write(work.join(".archiveignore"), "ok\n[bad\n").unwrap();
	let archive = call("scratch/archive");
	for request in [&archive, &call("scratch/fingerprint")] {
		let (status, failure) = send(&rig.server, request).await;
		assert_eq!(status, 422);
		assert_eq!(failure["code"], "scratch_archive_invalid_rules");
		assert_eq!(failure["detail"], json!({"kind":"invalid_rules","line":2}));
	}
	fs::remove_file(work.join(".archiveignore")).unwrap();
	for (status, code, detail) in [
		(409, "scratch_archive_unstable", json!({"kind":"unstable"})),
		(
			422,
			"scratch_archive_too_many_files",
			json!({"kind":"too_many_files","limit":12}),
		),
		(
			422,
			"scratch_archive_unsupported_file",
			json!({"kind":"unsupported_file","path":"lost"}),
		),
	] {
		*rig.cluster.scratch_refusal.lock().unwrap() = Some(detail.clone());
		let (actual, failure) = send(&rig.server, &archive).await;
		assert_eq!(actual, status);
		assert_eq!(failure["code"], code);
		assert_eq!(failure["detail"], detail);
	}
	// Even a successful remote exit cannot bless a clipped gzip stream.
	*rig.cluster.break_copy.lock().unwrap() = Some(350);
	assert_eq!(send(&rig.server, &archive).await.0, 503);
}

#[tokio::test]
async fn suspend_waits_for_remote_archive_completion() {
	let (rig, _) = running().await;
	let gate = Arc::new(Hold::default());
	*rig.cluster.scratch_finished.lock().unwrap() = Some(gate.clone());
	let copy = capture(&rig.server);
	tokio::pin!(copy);
	tokio::select! {
		_ = &mut copy => panic!("published before remote success"),
		_ = gate.entered() => {}
	}
	let request = request("pod_suspend");
	let suspension = accepted(&rig.server, &request);
	tokio::pin!(suspension);
	assert!(
		timeout(Duration::from_millis(100), &mut suspension)
			.await
			.is_err()
	);
	gate.release();
	copy.await;
	assert_eq!(suspension.await["outcome"], "suspended");
}

#[tokio::test]
async fn binary_upload_exceeds_the_json_limit_and_restores_into_empty_work() {
	let (rig, work) = running().await;
	let mut content = vec![0; (2 << 20) + 65536];
	// Incompressible input exercises the HTTP body limit after compression.
	std::io::Read::read_exact(&mut fs::File::open("/dev/urandom").unwrap(), &mut content).unwrap();
	fs::write(work.join("binary"), &content).unwrap();
	let (facts, gzip) = capture(&rig.server).await;
	assert!(gzip.len() > 2 << 20);
	fs::remove_file(work.join("binary")).unwrap();
	fs::remove_dir_all(work.join(".git")).unwrap();
	let response = put(&rig.server, &call("scratch/archive"), &gzip).await;
	assert_eq!(response.status, 200, "{}", response.json());
	assert_eq!(response.json()["sha256"], facts.sha256);
	assert!(fs::read(work.join("binary")).unwrap() == content);
}

#[tokio::test]
async fn unfiltered_expected_fingerprint_and_header_budget_are_enforced_over_http() {
	let (rig, work) = running().await;
	fs::create_dir_all(work.join("node_modules/pkg")).unwrap();
	fs::write(work.join("node_modules/pkg/index.js"), b"ok").unwrap();
	fs::write(work.join(".archiveignore"), b"[invalid\n").unwrap();

	// Unfiltered capture preserves default-excluded directories and ignores invalid rules.
	let mut raw = call("scratch/archive");
	raw["body"]["unfiltered"] = json!(true);
	let response = rig
		.server
		.fetch(raw["path"].as_str().unwrap(), Some(&raw["body"]))
		.await;
	assert_eq!(response.status, 200, "{}", response.json());
	assert!(response.body.starts_with(&[0x1f, 0x8b]));

	// Mismatched expected_fingerprint returns 409 scratch_archive_unstable.
	fs::remove_file(work.join(".archiveignore")).unwrap();
	let mut checked = call("scratch/archive");
	checked["body"]["expected_fingerprint"] = json!("0".repeat(64));
	let (status, failure) = send(&rig.server, &checked).await;
	assert_eq!(status, 409);
	assert_eq!(failure["code"], "scratch_archive_unstable");

	// Many long excluded paths stay within the shared 64 KiB header budget via excluded_more.
	fs::write(work.join(".archiveignore"), "*.tmp\n").unwrap();
	let deep = work
		.join("a".repeat(180))
		.join("b".repeat(180))
		.join("c".repeat(180));
	fs::create_dir_all(&deep).unwrap();
	for index in 0..45 {
		fs::write(deep.join(format!("{index:02}.tmp")), b"").unwrap();
	}
	let response = rig
		.server
		.fetch(
			call("scratch/archive")["path"].as_str().unwrap(),
			Some(&call("scratch/archive")["body"]),
		)
		.await;
	assert_eq!(response.status, 200, "{}", response.json());
	let encoded = response
		.head
		.lines()
		.find_map(|line| line.strip_prefix("x-aidash-archive-facts: "))
		.unwrap();
	let decoded = STANDARD.decode(encoded).unwrap();
	assert!(decoded.len() <= MAX_ARCHIVE_FACTS_HEADER_BYTES);
	let facts: ScratchArchiveFacts = serde_json::from_slice(&decoded).unwrap();
	assert!(facts.excluded_more > 0);
}

async fn slow_put_open(server: &Server, call: &Value, gzip: &[u8]) -> TcpStream {
	let path = call["path"].as_str().unwrap();
	let encoded = STANDARD.encode(call["body"].to_string());
	let mut conn = TcpStream::connect(server.addr).await.unwrap();
	let header = format!(
		"PUT {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/gzip\r\nX-Aidash-Task-Request: {encoded}\r\nContent-Length: {}\r\n\r\n",
		gzip.len()
	);
	conn.write_all(header.as_bytes()).await.unwrap();
	conn.write_all(&gzip[..1]).await.unwrap();
	conn
}

async fn slow_put_finish(mut conn: TcpStream, gzip: &[u8]) -> Answer {
	conn.write_all(&gzip[1..]).await.unwrap();
	let mut raw = vec![];
	timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
		.await
		.unwrap()
		.unwrap();
	let response = Answer::read(&raw);
	assert!(response.complete);
	response
}

#[tokio::test]
async fn slow_restore_succeeds_with_lease_renewal_and_refuses_expiry_or_suspension() {
	let (rig, work) = running().await;
	let (facts, gzip) = capture(&rig.server).await;

	// 1. Replace lease-1.json with a short 2s lease via ensure (gen 2), start slow PUT,
	// extend via pods/renew, wait past the initial 2s expiry, then finish -> 200 OK.
	assert_eq!(
		accepted(&rig.server, &request("pod_suspend")).await["outcome"],
		"suspended"
	);
	let now_secs = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap()
		.as_secs() as i64;
	let mut ensure2 = at(request("pod_ensure"), 1, 2);
	ensure2["body"]["lease_expires_at"] = json!(now_secs + 2);
	accepted(&rig.server, &ensure2).await;
	let mut restore2 = at(call("scratch/archive"), 1, 2);
	restore2["body"]["replace"] = json!(true);
	restore2["body"]["lease_expires_at"] = json!(now_secs + 2);
	let conn = slow_put_open(&rig.server, &restore2, &gzip).await;
	tokio::time::sleep(Duration::from_millis(500)).await;
	let mut renew2 = at(request("pod_renew"), 1, 2);
	renew2["body"]["lease_expires_at"] = json!(now_secs + 25);
	accepted(&rig.server, &renew2).await;
	tokio::time::sleep(Duration::from_millis(1800)).await;
	let answer = slow_put_finish(conn, &gzip).await;
	assert_eq!(answer.status, 200, "{}", answer.json());
	assert_eq!(answer.json()["sha256"], facts.sha256);

	// 2. Suspend while a slow upload is in flight -> 409 pod_suspended.
	let now_secs = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap()
		.as_secs() as i64;
	restore2["body"]["lease_expires_at"] = json!(now_secs + 20);
	let conn = slow_put_open(&rig.server, &restore2, &gzip).await;
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert_eq!(
		accepted(&rig.server, &at(request("pod_suspend"), 1, 2)).await["outcome"],
		"suspended"
	);
	let answer = slow_put_finish(conn, &gzip).await;
	assert_eq!(answer.status, 409, "{}", answer.json());
	assert_eq!(answer.json()["code"], "pod_suspended");

	// 3. Rebind to gen 3 with a short 2s lease and let it expire without renew -> 409 stale_generation.
	let now_secs = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap()
		.as_secs() as i64;
	let mut ensure3 = at(request("pod_ensure"), 1, 3);
	ensure3["body"]["lease_expires_at"] = json!(now_secs + 2);
	accepted(&rig.server, &ensure3).await;
	let mut restore3 = at(call("scratch/archive"), 1, 3);
	restore3["body"]["replace"] = json!(true);
	restore3["body"]["lease_expires_at"] = json!(now_secs + 2);
	let conn = slow_put_open(&rig.server, &restore3, &gzip).await;
	tokio::time::sleep(Duration::from_millis(2300)).await;
	let answer = slow_put_finish(conn, &gzip).await;
	assert_eq!(answer.status, 409, "{}", answer.json());
	assert_eq!(answer.json()["code"], "stale_generation");

	// 4. Rebind to gen 4 while gen 3 upload is in flight -> 409 stale_generation.
	let now_secs = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap()
		.as_secs() as i64;
	let mut renew3 = at(request("pod_renew"), 1, 3);
	renew3["body"]["lease_expires_at"] = json!(now_secs + 20);
	accepted(&rig.server, &renew3).await;
	restore3["body"]["lease_expires_at"] = json!(now_secs + 20);
	let conn = slow_put_open(&rig.server, &restore3, &gzip).await;
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert_eq!(
		accepted(&rig.server, &at(request("pod_suspend"), 1, 3)).await["outcome"],
		"suspended"
	);
	let mut ensure4 = at(request("pod_ensure"), 1, 4);
	ensure4["body"]["lease_expires_at"] = json!(now_secs + 25);
	accepted(&rig.server, &ensure4).await;
	let answer = slow_put_finish(conn, &gzip).await;
	assert_eq!(answer.status, 409, "{}", answer.json());
	assert_eq!(answer.json()["code"], "stale_generation");
	assert!(work.join(".git/HEAD").exists());
}
