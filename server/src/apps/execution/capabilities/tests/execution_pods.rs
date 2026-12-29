//! Execution Pod tools through the Runner `/v2` protocol (#697, #709, #713,
//! #722, #745, #756, ADR 0136). The composed server runs Runs whose Scratch
//! Space reaches a fake Runner served by `reinhardt_test::msw`; each test
//! asserts what the server sent to the Runner and what it persisted.
#![recursion_limit = "256"]
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
#[path = "execution_pods/runner.rs"]
mod runner;

use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::{capabilities::Profile, federation::Federation};
use common::{bootstrap, cleanup, request};
use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use runner::FakeRunner;
use serde_json::{Value, json};
use std::sync::{Arc, Once};
use std::time::Duration;
use uuid::Uuid;

/// Give the whole test process a Deployment profile with a Runner.
///
/// Registry provider availability reads the profile from the process
/// environment, so the Pod tools (shell, `file_save`, ...) bind only when it
/// names a Runner. Every test resolves this fixture first, so no other thread
/// reads the environment until it has returned (as `authority_changes` does).
/// The Store of each fixture then points its Runner at that test's fake.
#[rstest::fixture]
fn runner_profile() {
	static SET: Once = Once::new();
	SET.call_once(|| {
		let root = std::env::temp_dir().join(format!("aidash-pod-profile-{}", std::process::id()));
		std::fs::create_dir_all(&root).unwrap();
		let profile = root.join("profile.json");
		std::fs::write(
			&profile,
			json!({
				"admission":true, "storage":root.join("storage"),
				"outbound_origins":["https://example.com"],
				"runner":{"endpoint":"http://127.0.0.1:19999",
					"image":"stub","runtime_class":"stub","namespace":"stub"},
			})
			.to_string(),
		)
		.unwrap();
		// SAFETY: see the function documentation.
		unsafe {
			std::env::set_var("AIDASH_CAPABILITY_PROFILE", &profile);
		}
	});
}

type EndpointFuture = Shared<BoxFuture<'static, String>>;
pub(crate) type PodFuture = Shared<BoxFuture<'static, Pod>>;

/// The fake Runner and model provider of one test, started once.
#[rstest::fixture]
fn fake_runner(#[from(runner_profile)] _profile: ()) -> Arc<FakeRunner> {
	Arc::new(FakeRunner::new())
}

#[rstest::fixture]
fn runner_endpoint(fake_runner: Arc<FakeRunner>) -> EndpointFuture {
	async move { fake_runner.start().await }.boxed().shared()
}

#[rstest::fixture]
fn pod_storage(
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) -> Arc<tempfile::TempDir> {
	Arc::new(directory)
}

#[rstest::fixture]
fn pod_runtime(
	runner_endpoint: EndpointFuture,
	pod_storage: Arc<tempfile::TempDir>,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let mut owner = runtime.await;
		let f = &mut owner.federation;
		let mut profile = Profile {
			admission: true,
			outbound_origins: vec!["https://example.com".into()],
			storage: pod_storage.path().to_owned(),
			..Profile::default()
		};
		profile.runner = Some(
			serde_json::from_value(json!({
				"endpoint":runner_endpoint.await,
				"image":"stub","runtime_class":"stub","namespace":"stub",
			}))
			.unwrap(),
		);
		let (runtime, runner_fixture) = common::runner_stub(profile).await;
		f.store.capabilities = runtime;
		owner.runner_fixture = Some(Arc::new(runner_fixture));
		owner
	}
	.boxed()
	.shared()
}

#[derive(Clone)]
pub(crate) struct Pod {
	runner: Arc<FakeRunner>,
	_storage: Arc<tempfile::TempDir>,
	runner_fixture: Arc<aidash_integrations::runner::fixture::Fixture>,
	f: Federation,
	app: common::TestApplication,
	token: String,
	policy: Value,
	task: Uuid,
	url: String,
	schema: String,
}

/// A Tenant whose research Agent binds every sandboxed bundle, so its Runs
/// have the Execution Pod tools, and whose provider is the fake's script.
#[rstest::fixture]
fn pod(
	#[default(false)] restrict_tools: bool,
	fake_runner: Arc<FakeRunner>,
	#[from(runner_endpoint)]
	#[with(fake_runner.clone())]
	endpoint: EndpointFuture,
	pod_storage: Arc<tempfile::TempDir>,
	#[from(pod_runtime)]
	#[with(endpoint.clone(), pod_storage.clone())]
	_runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(),aidash_server::sse::Service::new(Default::default()),Arc::new(|router|router),_runtime.clone())]
	application: common::ApplicationFuture,
) -> PodFuture {
	async move {
		let application = application.await;
		let (f, url, schema) = application.runtime.parts();
		let app = application.application;
		let endpoint = endpoint.await;
		let (mut policy, token, task) = bootstrap(&f, &app, &endpoint).await;
		let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
		let node = aidash_domain::nodes::NodeName::derived("acme");
		policy["subjects"][aidash_server::domain::qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
			"research",
			"1.1.0",
		)] = json!({"kind":"agent", "node": node});
		policy["subjects"]["bob"] = json!({"kind":"user"});
		let (status, response) = request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy.clone()}),
		)
		.await;
		assert_eq!(status, 200, "{response}");
		let mut entry = crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
		entry.version = "1.1.0".into();
		entry.binding_normalization = None;
		entry.config["remove_default"] = json!([]);
		let validation = aidash_server::bootstrap::registry_validation_for(&f.store);
		let offered: Vec<_> = aidash_application::registry::system::packages::offered(
			&validation,
			&validation,
			f.config.deployment.as_str(),
		)
		.unwrap()
		.into_iter()
		.filter(|group| group.bundle.tags.iter().any(|tag| tag == "sandboxed"))
		.collect();
		assert!(!offered.is_empty(), "the Deployment offers sandboxed bundles");
		let approvals: Vec<Value> = offered
			.iter()
			.flat_map(|group| std::iter::once(&group.bundle).chain(&group.operations))
			.map(|entry| {
				let mut approval = json!({
					"entry":{"id":entry.id,"version":entry.version},
					"enabled":true,"expected_revision":0,"scope":"node"
				});
				if restrict_tools && entry.kind == "tool" {
					let address = aidash_domain::nodes::NodeAddress::derived(
						f.config.deployment.as_str(), "acme",
					);
					let subject = aidash_domain::qualified_agent(&address, "research", "1.1.0");
					approval["restriction"] = json!({"subjects":[subject],"groups":[]});
				}
				approval
			})
			.collect();
		let (status, approved) = request(
			&app,
			&token,
			"POST",
			"/api/authorization/acme/catalog/approvals",
			json!({"node":node, "approvals": approvals }),
		)
		.await;
		assert_eq!(status, 200, "{approved}");
		entry.config["bindings"] = json!(offered.iter().map(|group| json!({"kind":"bundle","target":{"registry_deployment":f.config.deployment,"id":group.bundle.id,"version":group.bundle.version},"narrow":{},"exposure":"eager"})).collect::<Vec<_>>());
		common::expose_every_tool(f.config.deployment.as_str(), &mut entry.config);
		let (status, response) = request(&app, &token, "POST", "/api/registry", json!(entry)).await;
		assert_eq!(status, 200, "{response}");
		let (status, response) = request(
			&app,
			&token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":node,"entry":{"id":"research","version":"1.1.0"},"expected_revision":0,"enabled":true,"carry_over":false,"scope":"node"}),
		)
		.await;
		assert_eq!(status, 200, "{response}");
		Pod {
			runner: fake_runner,
			_storage: pod_storage,
			runner_fixture: application.runtime.runner_fixture.clone().unwrap(),
			f,
			app,
			token,
			policy,
			task,
			url,
			schema,
		}
	}
	.boxed()
	.shared()
}

/// The capability worker: dispatches Pod operations, runs the Read Recheck
/// and its maintenance, like the server's supervised loops.
struct CapabilityWorker {
	stop: tokio::sync::watch::Sender<bool>,
	handle: tokio::task::JoinHandle<aidash_server::Result<()>>,
}

impl CapabilityWorker {
	fn start(pod: &Pod) -> Self {
		let (stop, receiver) = tokio::sync::watch::channel(false);
		Self {
			stop,
			handle: tokio::spawn(aidash_server::capabilities::operations::run(
				pod.f.store.clone(),
				receiver,
			)),
		}
	}
}

impl CapabilityWorker {
	/// Stop the worker and wait for a pass already in flight. Aborting instead
	/// lets that pass finish concurrently with the next one, which can re-admit
	/// the Pod under a new generation and make an in-flight command uncertain.
	async fn stop(mut self) {
		let _ = self.stop.send(true);
		let handle = std::mem::replace(
			&mut self.handle,
			tokio::spawn(async { Ok::<(), aidash_server::Error>(()) }),
		);
		let _ = handle.await;
	}
}

impl Drop for CapabilityWorker {
	fn drop(&mut self) {
		let _ = self.stop.send(true);
		self.handle.abort();
	}
}

impl Pod {
	async fn close(self) {
		cleanup(self.f, &self.url, &self.schema).await;
	}

	/// Delegate the fixture Task to the research Agent and return its Run.
	async fn admit(&self) -> aidash_server::domain::Run {
		self.admit_version("1.1.0").await
	}

	async fn admit_version(&self, version: &str) -> aidash_server::domain::Run {
		let (status, response) = request(
			&self.app,
			&self.token,
			"POST",
			&format!("/api/tasks/{}/delegate", self.task),
			json!({"node_id":self.f.config.deployment,"agent":{"id":"research","version":version}}),
		)
		.await;
		assert_eq!(status, 200, "{response}");
		aidash_server::database::test_root(async |outside| {
			self.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0)
	}

	async fn post(&self, path: &str, body: Value) -> (u16, Value) {
		request(&self.app, &self.token, "POST", path, body).await
	}

	async fn shell(&self, run: Uuid, body: Value) -> (u16, Value) {
		self.post(&format!("/api/executions/{run}/shell"), body)
			.await
	}

	async fn poll(&self, run: Uuid, operation: &Value) -> Value {
		self.poll_tool(run, "shell", operation).await
	}

	async fn poll_tool(&self, run: Uuid, tool: &str, operation: &Value) -> Value {
		let (status, result) = self
			.post(
				&format!("/api/executions/{run}/{tool}/poll"),
				json!({"operation_id":operation}),
			)
			.await;
		assert_eq!(status, 200, "{result}");
		result
	}

	/// Poll until the operation reports one of `wanted`.
	async fn poll_until(&self, run: Uuid, operation: &Value, wanted: &[&str]) -> Value {
		let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
		loop {
			let result = self.poll(run, operation).await;
			if wanted.contains(&result["status"].as_str().unwrap_or_default()) {
				return result;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"operation did not reach {wanted:?}: {result}"
			);
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	}

	/// The persisted state and result of an operation.
	async fn operation(&self, id: &Value) -> (String, Value) {
		let id: Uuid = serde_json::from_value(id.clone()).unwrap();
		sqlx::query_as("SELECT state, result FROM core_operations WHERE id = $1")
			.bind(id)
			.fetch_one(self.f.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	/// Wait until the persisted operation is in `state`.
	async fn operation_until(&self, id: &Value, state: &str) -> Value {
		let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
		loop {
			let (current, result) = self.operation(id).await;
			if current == state {
				return result;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"operation stayed {current}, not {state}: {result}"
			);
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	}

	/// The Scratch Space bound to a Run's Thread.
	async fn scratch_space(&self, run: &aidash_server::domain::Run) -> Uuid {
		sqlx::query_scalar("SELECT scratch_space_id FROM threads WHERE id = $1")
			.bind(run.thread_id)
			.fetch_one(self.f.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	/// Step the Run on the Harness until it ends.
	async fn drive(&self, run: Uuid) -> aidash_server::domain::Run {
		let harness = aidash_server::harness::Harness {
			federation: self.f.clone(),
		};
		let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
		loop {
			let worked = harness.worker_once().await.unwrap();
			let current = aidash_server::database::test_root(async |outside| {
				self.f.store.run(outside, &TEST_FIXTURE, run).await
			})
			.await
			.unwrap();
			if current.phase().is_terminal() {
				return current;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"Run did not settle: {:?} {:?}",
				current.causes,
				current.state
			);
			if !worked {
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		}
	}
}

/// A model reply that calls one tool.
fn call(name: &str, arguments: Value) -> Value {
	json!({"role":"assistant","content":null,"tool_calls":[{
		"id":format!("call-{}", Uuid::new_v4().simple()),"type":"function",
		"function":{"name":name,"arguments":arguments.to_string()},
	}]})
}

/// Each tool result the Run recorded, by tool name, in order.
fn tool_results(run: &aidash_server::domain::Run) -> Vec<(String, Value)> {
	run.context
		.events()
		.filter_map(|event| match event {
			aidash_server::context::ContextEvent::Tool { call, result, .. } => {
				Some((call.name.clone(), common::tool_receipt(result)))
			}
			_ => None,
		})
		.collect()
}

fn result_of<'a>(results: &'a [(String, Value)], name: &str) -> &'a Value {
	&results
		.iter()
		.find(|(called, _)| called == name)
		.unwrap_or_else(|| panic!("no {name} result in {results:?}"))
		.1
}

#[path = "execution_pods/background.rs"]
mod background;
#[path = "execution_pods/commands.rs"]
mod commands;
#[path = "execution_pods/files.rs"]
mod files;
#[path = "execution_pods/placement.rs"]
mod placement;
#[path = "execution_pods/pod_time.rs"]
mod pod_time;
#[path = "execution_pods/python.rs"]
mod python;
#[path = "execution_pods/revocation.rs"]
mod revocation;
#[path = "execution_pods/stdio.rs"]
mod stdio;
#[path = "execution_pods/task_layers.rs"]
mod task_layers;
