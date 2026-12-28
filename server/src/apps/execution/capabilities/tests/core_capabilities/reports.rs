//! The shipped Reports app on a real database (#1868): its pages, its Router and
//! its measurement tool, which run as the Duties a person makes from the app's
//! templates. Only the sandbox is not real. The test starts each script the
//! server sends to the Runner as a process of this host, with the launcher and
//! the SDK of the Runner image, behind the real Egress gateway.
use super::duty_tests::{
	RUNNER_INSTANCE, SHELL_PROFILE_CHILD, duty_runner, run_with_shell_profile,
};
use super::*;
use aidash_domain::{
	Task, TaskStatus,
	app_api::{AppCallerKind, AppTokenClaims, PlacementScope},
	nodes::NodeName,
	registry::EntityRef,
};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::{
	apps::{
		collections::scope_token,
		execution::repositories::scope_egress::{DurableScopes, ScratchAuthority},
		tenant_apps::builtins,
		workspaces::services::duties::pass,
	},
	database::lock_order::{LockKey, LockResource, execute_fresh_row},
};
use chrono::Utc;
use reinhardt_test::msw::{InterceptedRequest, MockResponse, MockServiceWorker, rest};
use sha2::{Digest as _, Sha256};
use std::{
	collections::HashMap,
	fs::File,
	path::{Path, PathBuf},
	process::{Child, Command, Stdio},
	sync::Mutex,
	time::Duration,
};

const TENANT: &str = "acme";
const APP: &str = "aidash.reports";
const VERSION: &str = "1.0.0";
const MEASURE: &str = "aidash.reports.measure-throughput";
const MEASUREMENTS: &str = "collection:measurement";
/// How long the whole of one firing may take.
const FIRING: Duration = Duration::from_secs(120);

fn repository() -> PathBuf {
	Path::new(env!("CARGO_MANIFEST_DIR"))
		.parent()
		.unwrap()
		.to_owned()
}

/// A started script. Its output goes to files, so that it never waits for a
/// reader.
struct Script {
	child: Child,
	directory: PathBuf,
}

impl Drop for Script {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

/// What the Runner knows of the scripts and the Pods it was asked for.
struct Sandbox {
	root: tempfile::TempDir,
	/// The Egress gateway's address.
	proxy: String,
	/// A Python that finds the SDK by itself, as the one of the image does.
	python: PathBuf,
	scripts: Mutex<HashMap<String, Script>>,
	pods: Mutex<HashMap<String, Value>>,
}

impl Sandbox {
	fn new(proxy: String) -> Self {
		let root = tempfile::tempdir().unwrap();
		let environment = root.path().join("python");
		let made = Command::new("python3")
			.args(["-m", "venv", "--without-pip"])
			.arg(&environment)
			.status()
			.unwrap();
		assert!(made.success(), "python3 -m venv");
		let packages = std::fs::read_dir(environment.join("lib"))
			.unwrap()
			.next()
			.unwrap()
			.unwrap()
			.path()
			.join("site-packages");
		std::fs::write(
			packages.join("aidash.pth"),
			repository().join("runner/sdk/python").to_str().unwrap(),
		)
		.unwrap();
		std::fs::create_dir(root.path().join("deno")).unwrap();
		Self {
			python: environment.join("bin/python3"),
			root,
			proxy,
			scripts: Mutex::default(),
			pods: Mutex::default(),
		}
	}

	/// Starts the operation's script once, however often it is sent.
	fn start(&self, request: &Value, command: impl FnOnce(&Path) -> Command) {
		let operation = request["operation_id"].as_str().unwrap().to_owned();
		let mut scripts = self.scripts.lock().unwrap();
		if scripts.contains_key(&operation) {
			return;
		}
		let directory = self.root.path().join(&operation);
		std::fs::create_dir(&directory).unwrap();
		let credential = request["proxy_credential"].as_str().unwrap_or_default();
		let proxy = format!("http://aidash:{credential}@{}", self.proxy);
		let mut command = command(&directory);
		command
			.current_dir(&directory)
			.env_clear()
			.env("PATH", std::env::var_os("PATH").unwrap())
			.env("HOME", &directory)
			.env("DENO_DIR", self.root.path().join("deno"))
			.env("LANG", "C.UTF-8")
			.stdin(Stdio::null())
			.stdout(File::create(directory.join("stdout")).unwrap())
			.stderr(File::create(directory.join("stderr")).unwrap());
		for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
			command.env(name, &proxy);
		}
		let child = command.spawn().unwrap();
		scripts.insert(operation, Script { child, directory });
	}

	/// What the operation's script printed, once it ended.
	fn printed(&self, operation: &Value) -> Option<String> {
		let mut scripts = self.scripts.lock().unwrap();
		let script = scripts.get_mut(operation.as_str().unwrap()).unwrap();
		script.child.try_wait().unwrap()?;
		let read = |name| {
			let bytes = std::fs::read(script.directory.join(name)).unwrap();
			String::from_utf8_lossy(&bytes).into_owned()
		};
		let stderr = read("stderr");
		if !stderr.is_empty() {
			eprintln!("script {operation}: {stderr}");
		}
		Some(read("stdout"))
	}

	/// A Script tool, by the launcher of the image.
	fn run_tool(&self, request: &Value) -> MockResponse {
		let program = &request["program"];
		self.start(request, |directory| {
			let payload = json!({
				"language": program["language"], "source": program["source"],
				"effects": program["effects"], "bundled_app": program["bundled_app"],
				"artifacts": program["artifacts"], "node": request["node"],
				"input": request["input"], "seconds": request["seconds"],
			})
			.to_string();
			let work = directory.join("work");
			std::fs::create_dir(&work).unwrap();
			std::fs::write(work.join("payload.json"), &payload).unwrap();
			let digest: String = Sha256::digest(&payload)
				.iter()
				.map(|byte| format!("{byte:02x}"))
				.collect();
			let mut command = Command::new("python3");
			command
				.args(["-I", "-B"])
				.arg(repository().join("runner/script_launch.py"))
				.arg(work)
				.args([digest.as_str(), "file"]);
			command
		});
		let operation = &request["operation_id"];
		let mut receipt = json!({
			"operation_id": operation, "status": "running", "ok": false,
			"termination_confirmed": false,
		});
		if let Some(printed) = self.printed(operation) {
			receipt["termination_confirmed"] = json!(true);
			receipt["image_digest"] = json!(format!("sha256:{}", "a".repeat(64)));
			match aidash_domain::duties::scripts::script_output(&printed) {
				Ok(output) => {
					receipt["status"] = json!("completed");
					receipt["ok"] = json!(true);
					receipt["output"] = serde_json::from_str(&output).unwrap();
				}
				Err(error) => {
					receipt["status"] = json!("failed");
					receipt["error"] = json!(error);
				}
			}
		}
		MockResponse::json(receipt)
	}

	/// The answer to a Python cell, whose interpreter ends with its only cell.
	fn cell(&self, request: &Value) -> MockResponse {
		let operation = &request["operation_id"];
		let mut answer = json!({"operation_id": operation, "status": "running"});
		if let Some(printed) = self.printed(operation) {
			if printed.contains("aidash-duty-script-error") {
				eprintln!("Duty script {operation}: {printed}");
			}
			answer = json!({
				"operation_id": operation, "status": "completed", "outcome": "exited",
				"exit_code": 0, "session_id": operation,
				"python_result": {"status": "completed", "stdout": printed},
			});
		}
		MockResponse::json(answer)
	}

	fn ensure(&self, request: &Value) -> MockResponse {
		let placement = &request["placement"];
		let pod = placement["pod_id"].as_str().unwrap();
		let claim = format!("claim-{}", placement["layer_id"].as_str().unwrap());
		// A worker's own request names no incarnation of the Pod.
		if !request["pod_generation"].is_null() {
			self.pods.lock().unwrap().insert(
				pod.to_owned(),
				json!({
					"pod_id": pod, "task_layer_id": placement["layer_id"],
					"pod_generation": request["pod_generation"],
					"task_generation": request["task_generation"],
					"uid": format!("uid-{pod}"), "node": "node-1", "ready": true,
					"claim_uid": claim, "reservation": null, "capacity": null,
				}),
			);
		}
		MockResponse::json(
			json!({"protocol": "aidash-runner/3", "pod": format!("uid-{pod}"), "claim": claim}),
		)
	}

	fn observed(&self) -> MockResponse {
		let pods: Vec<Value> = self.pods.lock().unwrap().values().cloned().collect();
		let volumes: Vec<Value> = pods
			.iter()
			.map(|pod| {
				json!({"task_layer_id": pod["task_layer_id"], "claim_uid": pod["claim_uid"], "bytes": null})
			})
			.collect();
		let now = Utc::now().timestamp();
		MockResponse::json(json!({
			"boot": Uuid::from_u128(1), "next": 0, "observed_at": now, "settled_at": now,
			"complete": true, "observations": [],
			"snapshot": {"pods": pods, "volumes": volumes,
				"nodes": [{"name": "node-1", "uid": "node-uid", "boot_id": "boot-1"}]},
		}))
	}

	fn serve(self: &Arc<Self>, runner: &MockServiceWorker) {
		let post = |path: &str, answer: fn(&Self, &Value) -> MockResponse| {
			let sandbox = self.clone();
			runner.handle(
				rest::post(path).respond_with(move |request: &InterceptedRequest| {
					answer(&sandbox, &request.body_json::<Value>().unwrap())
				}),
			);
		};
		post("/v3/tasks/:task/pods/ensure", Self::ensure);
		post("/v3/tasks/:task/scripts/run", Self::run_tool);
		post("/v3/tasks/:task/python/cell", |sandbox, request| {
			sandbox.start(request, |_| {
				let mut command = Command::new(&sandbox.python);
				command
					.args(["-I", "-B", "-c"])
					.arg(request["code"].as_str().unwrap());
				command
			});
			sandbox.cell(request)
		});
		post("/v3/tasks/:task/commands/result", Self::cell);
		post("/v3/tasks/:task/layer/release", |_, _| {
			MockResponse::json(json!({"released": true}))
		});
		post("/v3/tasks/:task/layer/quiesce", |_, _| {
			MockResponse::json(json!({"quiescent": true}))
		});
		post("/v3/tasks/:task/runs/stop", |_, _| {
			MockResponse::json(json!({"stopped": []}))
		});
		for path in ["/v3/tasks/:task/pods/stop", "/v3/tasks/:task/pods/delete"] {
			post(path, |sandbox, request| {
				if let Some(pod) = request["placement"]["pod_id"].as_str() {
					sandbox.pods.lock().unwrap().remove(pod);
				}
				MockResponse::json(json!({"gone": true}))
			});
		}
		// An empty archive: two zero blocks end a tar.
		post("/v3/tasks/:task/layer/checkpoint", |_, _| MockResponse {
			status: 200,
			headers: [("content-type".to_owned(), "application/x-tar".to_owned())].into(),
			body: "\0".repeat(1024),
		});
		let sandbox = self.clone();
		runner.handle(
			rest::get("/v3/task-pods/observations").respond_with(move |_| sandbox.observed()),
		);
		runner.handle(
			rest::get("/v1/health")
				.respond(MockResponse::json(json!({"instance": RUNNER_INSTANCE}))),
		);
	}
}

/// Alice, who administers the Tenant, with the app's Placement open.
struct Reports<'a> {
	c: &'a CoreFixture,
	harness: aidash_server::harness::Harness,
	placement: Uuid,
	/// The Tenant's default Node, where Tenant KGIs and follows live.
	node: String,
	token: String,
}

impl<'a> Reports<'a> {
	async fn open(c: &'a CoreFixture) -> Self {
		let placement = sqlx::query_scalar(
			"SELECT id FROM app_placements WHERE tenant = $1 AND app_id = $2 AND scope = 'tenant'",
		)
		.bind(TENANT)
		.bind(APP)
		.fetch_optional(c.f.store.pool.fixture_driver())
		.await
		.unwrap();
		let placement = match placement {
			Some(id) => id,
			None => {
				let (status, made) = request(
					&c.app,
					&c.token,
					"POST",
					"/api/app-placements",
					json!({"app_id": APP, "scope": "tenant", "name": "Reports", "settings": {}}),
				)
				.await;
				assert_eq!(status, 201, "{made}");
				serde_json::from_value(made["id"].clone()).unwrap()
			}
		};
		let manifest: Value = serde_json::from_slice(
			&std::fs::read(repository().join("apps/builtin/reports/app.json")).unwrap(),
		)
		.unwrap();
		let effects: Vec<String> =
			serde_json::from_value(manifest["declared_effects"].clone()).unwrap();
		let token = scope_token::mint(
			&c.f,
			&AppTokenClaims {
				tenant: TENANT.into(),
				subject: "alice".into(),
				caller_kind: AppCallerKind::ViewerToken,
				app_version_id: Some(builtins::builtin_version_id(APP, VERSION)),
				app: Some(EntityRef {
					id: APP.into(),
					version: VERSION.into(),
				}),
				placement: Some(PlacementScope::Tenant {
					placement_id: Some(placement),
					allowed_nodes: None,
				}),
				placement_settings: json!({}),
				node: None,
				declared_effects: aidash_domain::tool::script::parse_declared_effects(&effects)
					.unwrap(),
				run_id: None,
				run_task_id: None,
				duty_id: None,
				script_tool_version: None,
				invocation_id: None,
				exp: (Utc::now() + chrono::Duration::hours(1)).timestamp(),
			},
		)
		.unwrap();
		Self {
			harness: aidash_server::harness::Harness {
				federation: c.f.clone(),
			},
			c,
			placement,
			node: NodeName::derived(TENANT).into_string(),
			token,
		}
	}

	/// Posts a form of the app, whose handler is the one Aidash ships.
	async fn submit(&self, path: &str, form: Value) -> String {
		use tokio::io::AsyncWriteExt as _;
		let mut app = tokio::process::Command::new("deno")
			.args(["run", "--quiet", "--no-prompt", "-A"])
			.arg(repository().join("apps/builtin/reports/tests/support/visit.ts"))
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.expect("deno runs the app");
		let visit = json!({
			"apiUrl": self.c.app.server.url, "token": self.token, "path": path, "form": form,
		});
		let mut stdin = app.stdin.take().unwrap();
		stdin.write_all(visit.to_string().as_bytes()).await.unwrap();
		drop(stdin);
		let output = app.wait_with_output().await.unwrap();
		assert!(output.status.success(), "{path}");
		let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
		let body = answer["body"].as_str().unwrap().to_owned();
		assert_eq!(answer["status"], 200, "{path}: {body}");
		body
	}

	/// Creates the Duty that the page offers for `template`, as the dashboard
	/// does: it reads the draft, then confirms it.
	async fn accept_duty(&self, page: &str, template: &str) -> Uuid {
		let offer = format!("data-open-id=\"{template}\" data-open-params=\"");
		let (_, params) = page
			.split_once(&offer)
			.unwrap_or_else(|| panic!("no {template}: {page}"));
		let params = params
			.split_once('"')
			.unwrap()
			.0
			.replace("&quot;", "\"")
			.replace("&#39;", "'")
			.replace("&lt;", "<")
			.replace("&gt;", ">")
			.replace("&amp;", "&");
		let mut params: Value = serde_json::from_str(&params).unwrap();
		let node = params.as_object_mut().unwrap().remove("node").unwrap();
		assert_eq!(node, self.node.as_str());
		let draft = json!({"template_id": template, "node": node, "params": params});
		let path = format!("/api/app-placements/{}", self.placement);
		let (status, shown) = request(
			&self.c.app,
			&self.c.token,
			"POST",
			&format!("{path}/duty-drafts"),
			draft.clone(),
		)
		.await;
		assert_eq!(status, 200, "{shown}");
		let (status, made) = request(
			&self.c.app,
			&self.c.token,
			"POST",
			&format!("{path}/duties"),
			json!({
				"draft": draft, "digest": shown["digest"],
				"agent": {"id": "research", "version": "1.1.0"},
			}),
		)
		.await;
		assert_eq!(status, 201, "{made}");
		serde_json::from_value(made["duty_id"].clone()).unwrap()
	}

	/// Lets the measurement tool bring `source`'s Tasks into the default Node's
	/// measurements, or not any more.
	async fn decide_flow(&self, source: &str, approved: bool) {
		let (status, answer) = request(
			&self.c.app,
			&self.c.token,
			"PUT",
			&format!("/api/registry/{MEASURE}/{VERSION}/script/data-flows"),
			json!({"node": self.node, "source": source, "to": MEASUREMENTS, "approved": approved}),
		)
		.await;
		assert_eq!(status, 204, "{answer}");
	}

	/// Makes only this Duty's Watcher due and waits until everything it causes is over.
	async fn fire(&self, duty: Uuid) {
		let database = self.c.f.store.pool.fixture_driver();
		sqlx::query(
			"UPDATE duties SET watcher_next_at = now() + CASE WHEN id = $1 THEN interval '-1 min' ELSE interval '1 day' END WHERE watcher_next_at IS NOT NULL",
		)
			.bind(duty)
			.execute(database)
			.await
			.unwrap();
		let deadline = tokio::time::Instant::now() + FIRING;
		// A pass the database did not answer in time leaves the Watcher due.
		while aidash_server::database::test_root(async |outside| {
			pass(outside, &self.c.f, Utc::now()).await
		})
		.await
		.unwrap()
		.watchers_started
		.is_empty()
		{
			assert!(
				tokio::time::Instant::now() < deadline,
				"the Duty's Watcher does not start"
			);
		}
		loop {
			self.harness.worker_once().await.unwrap();
			let settled = aidash_server::database::test_root(async |outside| {
				pass(outside, &self.c.f, Utc::now()).await
			})
			.await
			.unwrap()
			.scripts_settled;
			let open: i64 = sqlx::query_scalar(
				"SELECT (SELECT count(*) FROM duty_script_runs WHERE settled_at IS NULL) + (SELECT count(*) FROM duty_events WHERE outcome IN ('pending', 'routing'))",
			)
			.fetch_one(database)
			.await
			.unwrap();
			if open == 0 && settled == 0 {
				break;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"the Duty's scripts do not end"
			);
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
		// Each script's Task ended well, and so did each Script tool it called.
		let failed: Vec<Value> = sqlx::query_scalar(
			"SELECT to_jsonb(t) || jsonb_build_object('role', s.role) FROM duty_script_runs s JOIN tasks t ON t.id = s.task_id WHERE t.status <> 'COMPLETED' UNION ALL SELECT to_jsonb(i) FROM script_tool_invocations i WHERE i.status <> 'succeeded' UNION ALL SELECT to_jsonb(d) FROM duties d WHERE d.consecutive_failures > 0 OR d.halt IS NOT NULL",
		)
		.fetch_all(database)
		.await
		.unwrap();
		assert_eq!(failed, [] as [Value; 0], "a script of the app failed");
	}

	/// Status and value of every measurement, oldest first.
	async fn measurements(&self) -> Vec<(String, Option<i64>)> {
		sqlx::query_as(
			"SELECT r.data->>'status', (r.data->>'value')::bigint FROM collection_records r JOIN collections c ON c.id = r.collection_id AND c.tenant = r.tenant WHERE c.name = 'measurement' AND r.data ? 'measuredAt' AND r.deleted_at IS NULL ORDER BY r.created_at",
		)
		.fetch_all(self.c.f.store.pool.fixture_driver())
		.await
		.unwrap()
	}

	/// What the bells of the Tenant's people say, oldest first.
	async fn bells(&self) -> Vec<(String, String)> {
		sqlx::query_as(
			"SELECT recipient, body FROM app_notifications WHERE tenant = $1 ORDER BY created_at",
		)
		.bind(TENANT)
		.fetch_all(self.c.f.store.pool.fixture_driver())
		.await
		.unwrap()
	}

	/// Moves everything 16 minutes into the past: within 15 minutes of a
	/// measurement the tool does not measure again.
	async fn wait_16_minutes(&self) {
		let text = |column: &str, field: &str| {
			format!(
				"jsonb_set({column}, '{{{field}}}', to_jsonb(to_char(({column}->>'{field}')::timestamptz AT TIME ZONE 'UTC' - interval '16 min', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')))"
			)
		};
		let measured = format!(
			"CASE WHEN data ? 'measuredAt' THEN {} ELSE data END",
			text("data", "measuredAt")
		);
		for statement in [
			format!(
				"UPDATE collection_records SET data = {measured}, created_at = created_at - interval '16 min', updated_at = updated_at - interval '16 min'"
			),
			format!(
				"UPDATE collection_record_versions SET data = {measured}, changed_at = changed_at - interval '16 min'"
			),
			format!(
				"UPDATE execution_task_settlements SET payload = {}, settled_at = settled_at - interval '16 min', created_at = created_at - interval '16 min'",
				text("payload", "settled_at")
			),
		] {
			sqlx::query(&statement)
				.execute(self.c.f.store.pool.fixture_driver())
				.await
				.unwrap();
		}
	}
}

/// A Thread of alice in `node`.
async fn thread_in(c: &CoreFixture, node: &str) -> Uuid {
	use reinhardt::query::{Alias, Expr};
	let database = c.f.store.pool.fixture_driver();
	let scratch: Uuid = sqlx::query_scalar(
		"SELECT id FROM scratch_spaces WHERE tenant = $1 AND node = $2 AND is_default",
	)
	.bind(TENANT)
	.bind(node)
	.fetch_one(database)
	.await
	.unwrap();
	let id = Uuid::new_v4();
	let mut tx = c.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	execute_fresh_row(
		&mut *tx,
		LockResource::Threads,
		LockKey::Uuid(id),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"title",
						"revision",
						"scratch_space_id",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(id),
					Expr::value(TENANT),
					Expr::value(node),
					Expr::value("Work"),
					Expr::value(1_i64),
					Expr::value(scratch),
					Expr::value("alice"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO authorization_threads (thread_id, tenant, owner_subject) VALUES ($1, $2, 'alice')",
	)
	.bind(id)
	.bind(TENANT)
	.execute(database)
	.await
	.unwrap();
	id
}

/// Completes `count` new Tasks of the Thread, each with its settlement.
async fn finish_tasks(c: &CoreFixture, thread: Uuid, count: usize) {
	let scope = aidash_application::tenancy::TenancyScope::tenant(TENANT).unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new(TENANT).unwrap();
	let agent = aidash_server::database::test_root(async |outside| {
		c.f.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	let store = &c.f.store;
	let owner = "worker";
	for number in 0..count {
		let new = aidash_domain::NewTask {
			task_model: None,
			title: format!("Work {number}"),
			description: "Do it.".into(),
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		};
		let task: Task = store
			.create_task(&scope, thread, &new, "alice", None)
			.await
			.unwrap();
		let task = aidash_server::database::test_root(async |outside| {
			store
				.claim(outside, &scope, task.id, task.revision, owner, &agent)
				.await
		})
		.await
		.unwrap();
		store
			.transition(&scope, task.id, task.revision, owner, TaskStatus::Running)
			.await
			.unwrap();
		let done =
			aidash_domain::deliverable::Completion::new(task.id, "done", "Done.".into(), None);
		store
			.complete(&scope, task.id, owner, &task.id.to_string(), &done)
			.await
			.unwrap();
	}
}

async fn new_node(c: &CoreFixture, label: &str) -> String {
	let (status, made) = common::administer_node(
		&c.f,
		TENANT,
		"/api/tenants/acme/nodes",
		json!({"label": label}),
	)
	.await;
	assert_eq!(status, 201, "{made}");
	made["name"].as_str().unwrap().to_owned()
}

/// The gateway the scripts reach Aidash through, on this application.
async fn gateway(
	c: &CoreFixture,
	stopping: tokio::sync::watch::Receiver<bool>,
) -> (
	String,
	tokio::task::JoinHandle<aidash_integrations::Result<()>>,
) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap().to_string();
	let key = scope_token::signing_key_from_seed(&c.f.config.transaction_seed_key).unwrap();
	let store = c.f.store.clone();
	let scopes = DurableScopes::new(
		store.clone(),
		Arc::new(ScratchAuthority::new(
			store,
			c.f.config.scratch_policy.clone(),
		)),
	)
	.with_app_api_signing_key(key.to_vec());
	let settings = aidash_integrations::egress::GatewaySettings {
		app_api: Some(aidash_integrations::egress::AppApiAddress {
			base_url: c.app.server.url.parse().unwrap(),
		}),
		..Default::default()
	};
	let serving = tokio::spawn(aidash_integrations::egress::serve_with_scopes(
		listener,
		Arc::new(scopes),
		settings,
		stopping,
	));
	(address, serving)
}

/// Three Nodes finish 10, 20 and 30 Tasks. The Tenant's throughput KGI counts
/// all 60 once, or nothing at all while an administrator has not approved one of
/// the Nodes for the exact tool version. The follower's bell rings once for a
/// change. The Tasks in which the Duties' own scripts ran are never counted.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_shipped_reports_measure_a_tenant_and_tell_its_follower(
	#[from(duty_runner)] runner: Shared<BoxFuture<'static, Arc<MockServiceWorker>>>,
	#[from(capability_fixture)]
	#[with("aidash://reports",super::deferred_exposure_tests::msw_endpoint(runner.clone()),FixtureRunner::Stub(super::deferred_exposure_tests::msw_endpoint(runner.clone())))]
	core: CoreFuture,
	worker_control: WorkerControl,
) {
	if std::env::var_os(SHELL_PROFILE_CHILD).is_none() {
		run_with_shell_profile().await;
		return;
	}
	// Arrange
	let c = core.await;
	let runner = runner.await;
	let (proxy, serving) = gateway(&c, worker_control.receiver.clone()).await;
	Arc::new(Sandbox::new(proxy)).serve(&runner);
	let worker = CapabilityWorker {
		stop: worker_control.stop,
		handle: tokio::spawn(aidash_server::capabilities::operations::run(
			c.f.store.clone(),
			worker_control.receiver,
		)),
	};
	let reports = Reports::open(&c).await;
	let (b, d) = (new_node(&c, "Sales").await, new_node(&c, "Support").await);
	let own = thread_in(&c, &reports.node).await;
	for (thread, count) in [
		(own, 10),
		(thread_in(&c, &b).await, 20),
		(thread_in(&c, &d).await, 30),
	] {
		finish_tasks(&c, thread, count).await;
	}
	reports
		.submit("/collections/setup", json!({"node": reports.node}))
		.await;
	// Where it is past noon now, no quarter begins during the test, and the KGI is
	// behind its pace on any day of the quarter.
	let zone = if chrono::Timelike::hour(&Utc::now()) < 12 {
		"Etc/GMT-12"
	} else {
		"UTC"
	};
	let page = reports
		.submit(
			"/kgis",
			json!({
				"scope": "tenant", "name": "Throughput", "unit": "Tasks",
				"direction": "higher_is_better", "target": "1000000000", "period": "quarter",
				"aggregation": "sum", "measurement_method": "certified_script", "time_zone": zone,
			}),
		)
		.await;
	let measuring = reports.accept_duty(&page, "reports.measurement").await;
	let page = reports
		.submit(
			"/follows",
			json!({"name": "All of it", "mode": "all_followed", "every_time": "true"}),
		)
		.await;
	let following = reports.accept_duty(&page, "reports.follow").await;

	// Act and assert: one approved Node of two is no part of a number.
	reports.decide_flow(&b, true).await;
	reports.fire(measuring).await;
	let failed = ("failed".to_owned(), None);
	assert_eq!(reports.measurements().await, std::slice::from_ref(&failed));
	reports.fire(following).await;
	assert_eq!(reports.bells().await, []);

	// With both approved it counts all 60, and nothing of its own Duties.
	reports.decide_flow(&d, true).await;
	reports.wait_16_minutes().await;
	reports.fire(measuring).await;
	let whole = ("ok".to_owned(), Some(60));
	assert_eq!(
		reports.measurements().await,
		[failed.clone(), whole.clone()]
	);
	// Every measurement is by the exact version, which Aidash recorded itself.
	let writers: Vec<Option<String>> = sqlx::query_scalar(
		"SELECT DISTINCT v.script_tool_version FROM collection_record_versions v JOIN collections c ON c.id = v.collection_id WHERE c.name = 'measurement' AND v.data ? 'measuredAt'",
	)
	.fetch_all(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(writers, [Some(format!("{MEASURE}@{VERSION}"))]);

	// One notice for the change and the pace, however often the day's check runs.
	reports.fire(following).await;
	let told = reports.bells().await;
	assert_eq!(told.len(), 1, "{told:?}");
	assert_eq!(told[0].0, "alice");
	assert!(told[0].1.contains("60"), "{told:?}");
	reports.fire(following).await;
	assert_eq!(reports.bells().await, told);

	// Without one approval nothing is counted, and the last value stands.
	finish_tasks(&c, own, 1).await;
	reports.decide_flow(&b, false).await;
	reports.wait_16_minutes().await;
	reports.fire(measuring).await;
	assert_eq!(
		reports.measurements().await,
		[failed.clone(), whole.clone(), failed.clone()]
	);
	reports.fire(following).await;
	assert_eq!(reports.bells().await, told);

	// Approved again, it counts what finished since the last good value, once.
	reports.decide_flow(&b, true).await;
	reports.wait_16_minutes().await;
	reports.fire(measuring).await;
	assert_eq!(
		reports.measurements().await,
		[failed.clone(), whole, failed, ("ok".to_owned(), Some(1))]
	);
	reports.fire(following).await;
	let bells = reports.bells().await;
	assert_eq!(bells.len(), 2, "{bells:?}");
	assert!(bells[1].1.contains("61"), "{bells:?}");
	assert_eq!(
		runner
			.calls_to(super::deferred_exposure_tests::CHAT)
			.count(),
		0,
		"Reports uses no model"
	);

	worker.stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	serving.await.unwrap().unwrap();
	c.close().await;
}
