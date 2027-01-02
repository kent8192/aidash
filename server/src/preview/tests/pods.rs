//! A Run serves a Live preview from its Pod. The Runner here starts nothing: it records what the
//! server asks of it, and gives each start the answer that its operation stands for.
use super::*;
use crate::{registry::tests::participant, worker::volume};
use aidash_domain::capabilities::faults::PodFault;
use aidash_harness::recovery::ScratchStorage as _;
use aidash_integrations::runner::fixture::Fixture;
use aidash_test_infra::isolated::isolated_process;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

const PORT: u16 = 3000;
const FIRST: Uuid = Uuid::from_u128(1);
const SECOND: Uuid = Uuid::from_u128(2);
/// The Runner tells an address that only the Runner itself can reach.
const LOOPBACK: Uuid = Uuid::from_u128(3);
const REFUSED: Uuid = Uuid::from_u128(4);
const LAST: Uuid = Uuid::from_u128(5);
/// Its Scratch Space has a link by then.
const LINKED: Uuid = Uuid::from_u128(6);
const PAGE: &str = "<h1>Report</h1>";
/// One byte more than the server sends at once.
const LARGE: usize = 1024 * 1024 + 1;

/// `previews/start` for the path of that route.
fn route(url: &str) -> String {
	let mut parts = url.rsplit('/');
	let verb = parts.next().unwrap();
	format!("{}/{verb}", parts.next().unwrap())
}

fn runner() -> MockServiceWorker {
	let server = MockServiceWorker::new();
	let pods = regex::Regex::new("/v3/tasks/[0-9a-f-]+/[a-z]+/[a-z]+$").unwrap();
	server.handle(rest::post(pods).respond_with(|request| {
		let body: Value = request.body_json().unwrap();
		let operation = &body["operation_id"];
		match route(&request.url).as_str() {
			"pods/ensure" => MockResponse::json(json!({
				"protocol": "aidash-runner/3", "pod": "new", "claim": "new-scratch",
				"pod_uid": "uid-1", "node": "node-1", "reused": false,
				"reset": false, "image_changed": false, "claim_uid": null, "clears": 0,
			})),
			"files/write" => {
				let bytes = STANDARD.decode(body["data"].as_str().unwrap()).unwrap();
				let end = body["offset"].as_u64().unwrap() + bytes.len() as u64;
				MockResponse::json(json!({ "size": end }))
			}
			"previews/start" if *operation == json!(REFUSED) => {
				let refusal = json!({"code": "request_rejected", "message": "nothing listens"});
				MockResponse::json(refusal).with_status(422)
			}
			"previews/start" => {
				let host = match *operation == json!(LOOPBACK) {
					true => "127.0.0.1",
					false => "10.0.0.9",
				};
				let address = format!("{host}:{PORT}");
				MockResponse::json(json!({"operation_id": operation, "address": address}))
			}
			"previews/stop" => {
				MockResponse::json(json!({"operation_id": operation, "status": "stopped"}))
			}
			other => panic!("unexpected {other}"),
		}
	}));
	server
}

#[tokio::test]
async fn a_run_has_one_live_preview_with_its_own_files_and_ends_it_at_the_runner() {
	if std::env::var("AIDASH_TEST_CHILD").ok().as_deref() != std::thread::current().name() {
		let server = runner();
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let dir = tempfile::tempdir().unwrap();
		let profile = dir.path().join("profile.json");
		let settings = json!({
			"admission": true, "storage": dir.path().join("blobs"),
			"runner": {"endpoint": front.endpoint, "image": "runner"},
			"egress": {"endpoint": "http://egress.test"},
			"preview_port": PORT, "preview_maximum_seconds": 600,
		});
		std::fs::write(&profile, settings.to_string()).unwrap();
		let material = front.tls().directory;
		assert!(
			!isolated_process(&[
				("AIDASH_CAPABILITY_PROFILE", profile.to_str().unwrap()),
				("AIDASH_WORKLOAD_DIR", material.to_str().unwrap()),
				("AIDASH_RUNNER_CONNECT_HOST", "127.0.0.1"),
			])
			.await
		);
		what_the_runner_was_asked(&server);
		return;
	}

	// Arrange
	let (_db, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "author", Default::default()).await;
		store.mount(outside, auth, None).await.unwrap();
		let files = volume(&store, outside, auth).await.unwrap();
		std::fs::create_dir_all(files.join("assets")).unwrap();
		std::fs::create_dir_all(files.join(".aidash")).unwrap();
		std::fs::write(files.join("index.html"), PAGE).unwrap();
		std::fs::write(files.join("assets/data.bin"), vec![b'x'; LARGE]).unwrap();
		std::fs::write(files.join(".aidash/secret"), "never sent").unwrap();
		let command = |port: u16| json!({"command": "serve .", "port": port});

		// Arguments that no Pod could serve are refused before the Runner hears of them.
		assert!(status(&store, outside, auth).await.is_err());
		let blank = json!({"command": " ", "port": PORT});
		let blank = start(&store, outside, auth, FIRST, blank)
			.await
			.unwrap_err();
		assert_eq!(blank.pod_fault(), Some(&PodFault::PreviewCommandEmpty));
		let low = start(&store, outside, auth, FIRST, command(80)).await;
		assert_eq!(
			low.unwrap_err().pod_fault(),
			Some(&PodFault::PreviewPortPrivileged)
		);
		let other = start(&store, outside, auth, FIRST, command(PORT + 1)).await;
		assert_eq!(
			other.unwrap_err().to_string(),
			"Live preview unavailable on this port"
		);

		// Act + Assert: the operator's maximum also bounds how long it may idle.
		let first = start(&store, outside, auth, FIRST, command(PORT))
			.await
			.unwrap();
		assert_eq!(first["id"], json!(FIRST));
		assert_eq!(first["state"], "running");
		assert_eq!(first["idle_seconds"], 600);
		assert_eq!(first["absolute_seconds"], 600);
		assert!(!first.to_string().contains("10.0.0.9"), "{first}");
		// The harness repeats a call whose answer it lost.
		let again = start(&store, outside, auth, FIRST, command(PORT)).await;
		assert_eq!(again.unwrap(), first);
		assert_eq!(status(&store, outside, auth).await.unwrap(), first);

		let second = start(&store, outside, auth, SECOND, command(PORT))
			.await
			.unwrap();
		assert_eq!(second["id"], json!(SECOND));
		assert_eq!(second["state"], "running");

		let failed = |shown: &Value, id: Uuid| {
			assert_eq!(shown["id"], json!(id));
			assert_eq!(shown["state"], "stopped");
			assert_eq!(shown["stop_reason"], "start_failed");
		};
		let loopback = start(&store, outside, auth, LOOPBACK, command(PORT)).await;
		failed(&loopback.unwrap(), LOOPBACK);
		let refused = start(&store, outside, auth, REFUSED, command(PORT)).await;
		assert!(refused.is_err());
		failed(&status(&store, outside, auth).await.unwrap(), REFUSED);

		// The person who gave the Task stops the last one from the dashboard.
		start(&store, outside, auth, LAST, command(PORT))
			.await
			.unwrap();
		let run = auth.run_id.to_string();
		let path = ["api", "executions", run.as_str(), "live-preview", "stop"];
		let by = Actor {
			person,
			subject: "person".into(),
			email: None,
			run: None,
			script: None,
		};
		let request = Request {
			method: "POST".into(),
			path: path.join("/"),
			headers: Default::default(),
			body: Default::default(),
			query: Default::default(),
		};
		let stopped = handle(&store, outside, &by, &path, &request).await;
		assert!(matches!(stopped, Ok(reply) if reply.status == http::StatusCode::NO_CONTENT));
		let shown = status(&store, outside, auth).await.unwrap();
		assert_eq!(shown["state"], "stopped");
		assert_eq!(shown["stop_reason"], "stopped");

		// A link could lead out of the Scratch Space.
		std::os::unix::fs::symlink("/etc", files.join("assets/outside")).unwrap();
		let linked = start(&store, outside, auth, LINKED, command(PORT)).await;
		assert!(matches!(linked, Err(app::Error::ForbiddenBecause(_))));
		failed(&status(&store, outside, auth).await.unwrap(), LINKED);
	})
	.await;
}

fn what_the_runner_was_asked(server: &MockServiceWorker) {
	let calls: Vec<(String, Value)> = server
		.all_calls()
		.iter()
		.map(|call| (route(&call.url), call.body_json().unwrap()))
		.collect();
	let of = |name: &str| {
		calls
			.iter()
			.filter(|(route, _)| route == name)
			.map(|(_, body)| body)
			.collect::<Vec<_>>()
	};
	// Every start that was admitted has a Pod; only a running or failed one is stopped, once.
	let operations = |name: &str| {
		of(name)
			.iter()
			.map(|body| body["operation_id"].clone())
			.collect::<Vec<_>>()
	};
	assert_eq!(of("pods/ensure").len(), 6);
	assert_eq!(
		operations("previews/start"),
		[FIRST, SECOND, LOOPBACK, REFUSED, LAST].map(|id| json!(id))
	);
	assert_eq!(
		operations("previews/stop"),
		[FIRST, SECOND, LOOPBACK, REFUSED, LAST, LINKED].map(|id| json!(id))
	);
	// The former server ends before the next one starts.
	let order = |name: &str, id: Uuid| {
		calls
			.iter()
			.position(|(route, body)| route == name && body["operation_id"] == json!(id))
			.unwrap()
	};
	assert!(order("previews/stop", FIRST) < order("previews/start", SECOND));

	let started = of("previews/start")[0];
	assert_eq!(started["code"], "serve .");
	assert_eq!(started["port"], PORT);
	let credential = started["proxy_credential"].as_str().unwrap();
	assert!(credential.starts_with("aidash-run-v1.egress."));

	// Five starts sent the files, each in full and in order, and never what Aidash keeps there.
	let writes = of("files/write");
	assert_eq!(writes.len(), 5 * 3);
	let mut sent = std::collections::BTreeMap::<&str, Vec<u8>>::new();
	for write in &writes[..3] {
		let file = sent.entry(write["path"].as_str().unwrap()).or_default();
		assert_eq!(write["offset"], file.len());
		file.extend(STANDARD.decode(write["data"].as_str().unwrap()).unwrap());
		let is_complete = file.len() == LARGE || file.as_slice() == PAGE.as_bytes();
		assert_eq!(write["final"], is_complete);
	}
	assert_eq!(
		sent.keys().copied().collect::<Vec<_>>(),
		["assets/data.bin", "index.html"]
	);
	assert_eq!(sent["index.html"], PAGE.as_bytes());
	assert_eq!(sent["assets/data.bin"].len(), LARGE);
}
