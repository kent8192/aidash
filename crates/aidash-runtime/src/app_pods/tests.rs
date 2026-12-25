use super::*;
use rstest::rstest;

/// Stands in for `receive.py`: it stores what it got.
const RECEIVE: &str = "import pathlib, sys
files = pathlib.Path(sys.argv[2]) / 'files'
files.mkdir()
(files / 'page').write_bytes(sys.stdin.buffer.read())
";
/// Stands in for `supervisor.py`: every path but the health check is the page.
const SUPERVISOR: &str = "import http.server, pathlib, sys
port, package = int(sys.argv[4]), pathlib.Path(sys.argv[6])
class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b'' if self.path == '/_health' else (package / 'page').read_bytes()
        self.send_response(200)
        self.send_header('content-length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *_):
        pass
http.server.HTTPServer(('127.0.0.1', port), Page).serve_forever()
";
const TOOL: &str = "import json, os, sys
call = json.load(sys.stdin)
print(json.dumps({'outcome': 'succeeded', 'output': [
    call['tool'], call['token'], os.path.basename(os.environ['AIDASH_APP_PKG_DIR'])]}))
";

struct Programs(PathBuf);
impl Programs {
	fn new() -> Self {
		let directory = std::env::temp_dir().join(format!("app-pod-test-{}", uuid::Uuid::new_v4()));
		std::fs::create_dir(&directory).unwrap();
		for (name, text) in [
			("receive.py", RECEIVE),
			("supervisor.py", SUPERVISOR),
			("call_tool.py", TOOL),
		] {
			std::fs::write(directory.join(name), text).unwrap();
		}
		Self(directory)
	}
}
impl Drop for Programs {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

fn wanted() -> EnsureAppPod {
	EnsureAppPod {
		key: AppPodKey {
			tenant: "acme".into(),
			app: "reports".into(),
			version: "1.0.0".into(),
			package: "a".repeat(64),
		},
		always_on: false,
	}
}

#[rstest]
#[tokio::test]
async fn a_pod_takes_its_package_serves_it_and_ends() {
	let programs = Programs::new();
	let pods = LocalAppPods::new(&programs.0, "http://127.0.0.1:1/");
	let wanted = wanted();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let AppPodState::NeedsPackage { pod } = pods.ensure(outside, &wanted).await.unwrap()
			else {
				panic!("a new Pod asks for its package");
			};
			pods.send_package(outside, &pod, Arc::from(&b"hello"[..]))
				.await
				.unwrap();
			let mut state = AppPodState::Starting;
			for _ in 0..200 {
				state = pods.ensure(outside, &wanted).await.unwrap();
				if state != AppPodState::Starting {
					break;
				}
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
			assert!(matches!(state, AppPodState::Ready { .. }), "{state:?}");
			let listed = pods.list(outside).await.unwrap();
			assert_eq!(listed.len(), 1);
			assert!(listed[0].ready && listed[0].key == wanted.key);

			let reply = pods
				.call_tool(
					outside,
					&CallAppTool {
						key: wanted.key.clone(),
						tool: "measure".into(),
						input: serde_json::json!({}),
						token: serde_json::from_value("viewer".into()).unwrap(),
						node: None,
						dependencies: vec![],
						seconds: 10,
					},
				)
				.await
				.unwrap();
			assert_eq!(
				reply,
				AppToolReply::Succeeded {
					output: serde_json::json!(["measure", "viewer", "files"])
				}
			);

			let stop = StopAppPods {
				tenant: "acme".into(),
				app: "reports".into(),
				version: "1.0.0".into(),
				package: None,
			};
			assert_eq!(pods.stop(outside, &stop).await.unwrap(), 1);
			assert_eq!(pods.stop(outside, &stop).await.unwrap(), 0);
			assert!(pods.list(outside).await.unwrap().is_empty());
		},
	))
	.await;
}
