// Nested futures of the Router and the Duty tests exceed the default query depth.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::test_root;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
#[allow(unused_imports)]
use aidash_server_test_support::late_subnode;
use common::upstream_fixtures;
use common::{
	bootstrap, cleanup, request, tus_metadata, tus_reference, tus_request, tus_upload,
	tus_upload_in_parts,
};
use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use serde_json::json;
use std::sync::Arc;

/// Polls pass through the untagged Envelope before reaching HTTP and model
/// callers. RuntimeResult silently drops any missing operation fields (#1384).
#[test]
fn runtime_envelopes_preserve_all_operation_fields() {
	use aidash_server::capabilities::serializers::contracts::{OperationResult, RuntimeResult};
	let mut operation = json!(schemars::schema_for!(OperationResult));
	let runtime = json!(schemars::schema_for!(RuntimeResult));
	let fields = operation["properties"].as_object_mut().unwrap();
	// Envelope carries these separately from its flattened result.
	for field in [
		"operation_id",
		"status",
		"area_id",
		"generation",
		"revision",
		"policy_revision",
	] {
		fields.remove(field).unwrap();
	}
	assert_eq!(operation["properties"], runtime["properties"]);
}

#[rstest::rstest]
#[tokio::test]
async fn working_files_require_explicit_agent_settings(
	#[future(awt)]
	#[from(common::native_application)]
	application: common::ApplicationFixture,
) {
	let (f, url, schema) = application.runtime.parts();
	let app = application.application;
	let (mut policy, token, task) =
		common::bootstrap_unassigned(&f, &app, "http://localhost:19999", false, false).await;
	let mut stripped = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"research",
		"1.0.0",
	)
	.await;
	stripped.version = "1.0.1".into();
	stripped.binding_normalization = None;
	for name in ["file_read", "file_search"] {
		let removed = stripped.config["remove_default"].as_array_mut().unwrap();
		if !removed.contains(&json!(name)) {
			removed.push(json!(name));
		}
	}
	crate::common::register_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		stripped,
	)
	.await;
	policy["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
		"research",
		"1.0.1",
	)] = json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
	common::replace_policy(&f.store, "acme", policy.clone()).await;
	let (status, body) = app.post_as(
		&token,
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.1"},"expected_revision":0,"enabled":true}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, delegation) = app
		.post_as(
			&token,
			&format!("/api/tasks/{task}/delegate"),
			json!({"node_id":f.config.deployment,"agent":{"id":"research","version":"1.0.1"}}),
		)
		.await;
	assert_eq!(status, 200, "{delegation}");
	let (status, result) = app.get_as(&token, "/api/execution-scopes").await;
	assert_eq!(status, 200, "{result}");
	assert_eq!(
		result["items"],
		json!([]),
		"Agents that remove file Tools must not gain working files"
	);
	cleanup(f, &url, &schema).await;
}

use aidash_server::{
	capabilities::{Profile, Runtime},
	federation::Federation,
};
use serde_json::Value;
use uuid::Uuid;

async fn fixture_blob(pool: &sqlx::PgPool, root: &std::path::Path, digest: &str, bytes: &[u8]) {
	use reinhardt::query::{Alias, OnConflict, PostgresQueryBuilder, Query};
	let tenant_hash = aidash_server::capabilities::objects::digest(b"acme");
	let path = root
		.join("tenants")
		.join(tenant_hash)
		.join("sha256-g")
		.join(&digest[..2])
		.join(&digest[2..4])
		.join(digest)
		.join("g1");
	tokio::fs::create_dir_all(path.parent().unwrap())
		.await
		.unwrap();
	tokio::fs::write(path, bytes).await.unwrap();
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("core_blobs"))
			.columns(["tenant", "digest", "size", "storage_generation"].map(Alias::new))
			.values(vec![
				"acme".into(),
				digest.into(),
				(bytes.len() as i64).into(),
				1_i64.into(),
			])
			.unwrap()
			.on_conflict(
				OnConflict::columns(["tenant", "digest"].map(Alias::new))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.unwrap();
}

#[derive(Clone)]
struct CoreFixture {
	_storage: Arc<tempfile::TempDir>,
	_runner_fixture: Option<Arc<aidash_integrations::runner::fixture::Fixture>>,
	f: Federation,
	app: common::TestApplication,
	token: String,
	policy: Value,
	task: Uuid,
	url: String,
	schema: String,
	/// The schema owner's URL, for fixture-only DDL.
	owner_url: String,
	root: std::path::PathBuf,
	#[cfg(feature = "capability-runtime-tests")]
	runtime_space: Option<Uuid>,
}
impl CoreFixture {
	#[cfg(feature = "capability-runtime-tests")]
	fn task_pod_runner(&self) -> aidash_integrations::runner::RunnerHttp {
		let store = &self.f.store;
		let profile = store
			.capabilities
			.0
			.runner
			.as_ref()
			.expect("Runner profile");
		aidash_integrations::runner::RunnerHttp {
			directory: Some(Arc::new(store.clone())),
			placement: None,
			endpoint: profile.endpoint.clone(),
			tls: store.capabilities.runner_tls(),
		}
	}

	async fn close(self) {
		if let Some(runner) = &self.f.store.capabilities.0.runner {
			use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
			#[cfg(feature = "capability-runtime-tests")]
			if let Some(id) = self.runtime_space {
				use aidash_application::ports::capabilities::execution_pod::{
					ExecutionPodError, ExecutionPodErrorCode, ExecutionPodRuntime,
				};
				let runner = self.task_pod_runner();
				aidash_server::database::run_owner(aidash_server::database::run_root(
					async |outside| {
						let space = id.to_string();
						async fn confirm(
							outside: &mut aidash_application::OutsideTx,
							call: impl AsyncFn(
								&mut aidash_application::OutsideTx,
							) -> Result<(), ExecutionPodError>,
						) -> Result<(), ExecutionPodError> {
							for delay in [1, 2, 4, 8, 16] {
								match call(outside).await {
									Err(ExecutionPodError::Remote {
										code: ExecutionPodErrorCode::PurgeUnconfirmed,
										..
									}) => {
										tokio::time::sleep(std::time::Duration::from_secs(delay))
											.await
									}
									result => return result,
								}
							}
							call(outside).await
						}
						confirm(outside, async |tx| runner.delete(tx, &space).await).await?;
						// Pod deletion leaves its Task Layer intact (ADR 0217). Release
						// each fixture volume before dropping the database that names it.
						let directory = runner.directory.as_ref().expect("fixture directory");
						for placement in directory.placements(outside, Some(id), None, None).await?
						{
							let (_, claim) = directory.lease(outside, &placement, true).await?;
							let body =
								aidash_application::ports::capabilities::runner::layer_release(
									id,
									claim.as_deref(),
									placement.fence.task_generation,
								);
							confirm(outside, async |tx| {
								runner
									.lifecycle_call(tx, "/v2/layer/release", &body, &placement)
									.await
									.map(|_| ())
							})
							.await?;
						}
						Ok::<(), ExecutionPodError>(())
					},
				))
				.await
				.unwrap();
			}
			// Tear down only this fixture's persisted interpreter identities. The
			// real node guardian proves termination before the database is removed.
			let sessions: Vec<Value> = sqlx::query_scalar(
				&Query::select()
					.column(Alias::new("data"))
					.from(Alias::new("core_records"))
					.and_where(Expr::col(Alias::new("kind")).eq("journal_session"))
					.and_where(
						Expr::col(Alias::new("state")).is_in(["initial", "frozen", "running"]),
					)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(self.f.store.pool.fixture_driver())
			.await
			.unwrap();

			for session in sessions {
				if session["profile"] != "journal_eval" {
					continue;
				}
				let sid: Uuid = serde_json::from_value(session["session_id"].clone()).unwrap();
				let reply: Value = self
					.f
					.store
					.capabilities
					.runner_tls()
					.client(&runner.endpoint)
					.await
					.unwrap()
					.post(format!(
						"{}/v2/journal-eval/sessions/{sid}/stop",
						runner.endpoint.trim_end_matches('/')
					))
					.json(&json!({"run_id":session["run"],"instance":session["runner_instance"]}))
					.timeout(std::time::Duration::from_secs(60))
					.send()
					.await
					.unwrap()
					.error_for_status()
					.unwrap()
					.json()
					.await
					.unwrap();
				assert_eq!(
					reply["termination_confirmed"], true,
					"fixture interpreter must be stopped: {reply}"
				);
			}
		}
		cleanup(self.f, &self.url, &self.schema).await;
		let _ = tokio::fs::remove_dir_all(self.root).await;
	}
}
type CoreFuture = Shared<BoxFuture<'static, CoreFixture>>;
type EndpointFuture = Shared<BoxFuture<'static, String>>;

#[derive(Clone)]
enum FixtureRunner {
	Disabled,
	#[cfg(feature = "capability-runtime-tests")]
	Profile,
	Stub(EndpointFuture),
	Preview,
}

struct WorkerControl {
	stop: tokio::sync::watch::Sender<bool>,
	receiver: tokio::sync::watch::Receiver<bool>,
}

#[rstest::fixture]
fn worker_control() -> WorkerControl {
	let (stop, receiver) = tokio::sync::watch::channel(false);
	WorkerControl { stop, receiver }
}

struct CapabilityWorker {
	stop: tokio::sync::watch::Sender<bool>,
	handle: tokio::task::JoinHandle<aidash_server::Result<()>>,
}

impl std::future::Future for CapabilityWorker {
	type Output = Result<aidash_server::Result<()>, tokio::task::JoinError>;
	fn poll(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<Self::Output> {
		std::pin::Pin::new(&mut self.handle).poll(cx)
	}
}

impl Drop for CapabilityWorker {
	fn drop(&mut self) {
		let _ = self.stop.send(true);
		self.handle.abort();
	}
}

/// The Pod a stub Runner accepted, which its observation poll lists as started
/// with its claim. A write waits for the worker to observe that claim (#1731).
#[derive(Clone)]
struct ObservedPod {
	claim: &'static str,
	pod: Arc<std::sync::Mutex<Option<Value>>>,
}

impl ObservedPod {
	fn new(claim: &'static str) -> Self {
		Self {
			claim,
			pod: Arc::default(),
		}
	}

	/// Answer `pods/ensure` and list the Pod from now on.
	fn ensure(&self, body: &Value) -> Value {
		let placement = &body["placement"];
		*self.pod.lock().unwrap() = Some(json!({
			"pod_id": placement["pod_id"], "task_layer_id": placement["layer_id"],
			"pod_generation": body["pod_generation"], "task_generation": body["task_generation"],
			"uid": "stub-pod", "node": "stub-node", "ready": true, "claim_uid": self.claim,
			"reservation": null, "capacity": null,
		}));
		json!({"protocol":"aidash-runner/3","pod":"stub-pod","claim":self.claim,"claim_uid":self.claim})
	}

	/// Answer the observation poll.
	fn observations(&self) -> Value {
		Self::all_observations(std::slice::from_ref(self))
	}

	/// Whether both Pods hold the same Task Layer.
	fn same_layer(&self, other: &Self) -> bool {
		let layer = |pod: &Self| {
			let pod = pod.pod.lock().unwrap();
			pod.as_ref().map(|pod| pod["task_layer_id"].clone())
		};
		layer(self) == layer(other)
	}

	/// Answer the observation poll of a Runner that holds `accepted`.
	fn all_observations(accepted: &[Self]) -> Value {
		let pods: Vec<_> = accepted
			.iter()
			.filter_map(|accepted| accepted.pod.lock().unwrap().clone())
			.collect();
		let volumes: Vec<_> = pods
			.iter()
			.map(
				|pod| json!({"task_layer_id": pod["task_layer_id"], "claim_uid": pod["claim_uid"], "bytes": null}),
			)
			.collect();
		json!({
			"boot": Uuid::from_u128(1), "next": 0,
			"observed_at": chrono::Utc::now().timestamp(),
			"settled_at": chrono::Utc::now().timestamp(), "complete": true,
			"snapshot": {"pods": pods, "volumes": volumes,
				"nodes": [{"name": "stub-node", "uid": "n", "boot_id": "b"}]},
			"observations": [],
		})
	}
}

/// Run the capability worker of `store` until the returned handle is dropped.
fn start_capability_worker(
	store: &aidash_server::store::Store,
	control: WorkerControl,
) -> CapabilityWorker {
	CapabilityWorker {
		stop: control.stop,
		handle: tokio::spawn(aidash_server::capabilities::operations::run(
			store.clone(),
			control.receiver,
		)),
	}
}

#[cfg(feature = "capability-runtime-tests")]
#[rstest::fixture]
async fn running_runtime(
	#[future] runtime_fixture: CoreFixture,
	worker_control: WorkerControl,
) -> (CoreFixture, aidash_server::domain::Run, CapabilityWorker) {
	let c = Box::pin(runtime_fixture).await;
	let run = admit(&c).await;
	let worker = CapabilityWorker {
		stop: worker_control.stop,
		handle: tokio::spawn(aidash_server::capabilities::operations::run(
			c.f.store.clone(),
			worker_control.receiver,
		)),
	};
	(c, run, worker)
}

#[rstest::fixture]
fn core_storage(
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) -> Arc<tempfile::TempDir> {
	Arc::new(directory)
}
#[rstest::fixture]
fn core_runtime(
	#[default("aidash://execution-test")] node: &str,
	core_storage: Arc<tempfile::TempDir>,
	#[default(FixtureRunner::Disabled)] runner: FixtureRunner,
	#[from(common::execution_database)] database: common::DatabaseFuture,
	#[from(reinhardt::test::fixtures::http_client)] http_client: reqwest::Client,
) -> common::RuntimeFuture {
	let node = aidash_domain::nodes::DeploymentId::parse(node).unwrap();
	// bind_in_process snapshots the policy for the Store. Set the one-minute
	// live capacity deadline before the fixture binds it (#1384).
	let policy = match &runner {
		#[cfg(feature = "capability-runtime-tests")]
		FixtureRunner::Profile => {
			let mut policy = aidash_server::config::ScratchOperatorPolicy::default();
			policy.task_pods.capacity_wait_minutes = Some(1);
			policy
		}
		_ => Default::default(),
	};
	let runtime = common::runtime_with_scratch_policy(database, http_client, policy);
	async move {
		let mut owner = runtime.await;
		let f = &mut owner.federation;
		common::configure_webhook_store(f).await;
		f.config.deployment = node.clone();
		f.store.deployment = node.clone();
		f.registry = aidash_server::registry::Registry::new(f.store.pool.clone(), &node)
			.unwrap()
			.with_keyless_origins(f.store.keyless.clone());
		// Register the Agent with preview support before admission. Each
		// preview scenario supplies its own Runner for the actual start.
		let runner = match runner {
			FixtureRunner::Preview => {
				f.store.preview_domain = Some("localhost".into());
				FixtureRunner::Stub(async { "http://127.0.0.1:19999".into() }.boxed().shared())
			}
			other => other,
		};
		let mut profile = match runner {
			#[cfg(feature = "capability-runtime-tests")]
			FixtureRunner::Profile => (*Runtime::from_env().unwrap().0).clone(),
			FixtureRunner::Disabled | FixtureRunner::Stub(_) | FixtureRunner::Preview => Profile {
				admission: true,
				outbound_origins: vec!["https://example.com".into()],
				storage: core_storage.path().to_owned(),
				..Profile::default()
			},
		};
		profile.storage = core_storage.path().to_owned();
		if let FixtureRunner::Stub(endpoint) = runner {
			let stub = aidash_integrations::runner::fixture::Fixture::new(&endpoint.await).await;
			profile.runner = Some(
				serde_json::from_value(json!({
					"endpoint":stub.endpoint,
					"image":"stub","runtime_class":"stub","namespace":"stub",
				}))
				.unwrap(),
			);
			f.store.capabilities = Runtime::new(profile).unwrap().with_runner_tls(stub.tls());
			owner.runner_fixture = Some(Arc::new(stub));
			return owner;
		}
		f.store.capabilities = Runtime::new(profile).unwrap();
		owner
	}
	.boxed()
	.shared()
}
#[rstest::fixture]
fn capability_fixture(
	#[default("aidash://execution-test")] _node: &str,
	#[default(async { "http://localhost:19999".into() }.boxed().shared())] endpoint: EndpointFuture,
	#[default(FixtureRunner::Disabled)] _runner: FixtureRunner,
	#[from(core_storage)] storage: Arc<tempfile::TempDir>,
	#[from(core_runtime)]
	#[with(_node,storage.clone(),_runner.clone())]
	_runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(),aidash_server::sse::Service::new(Default::default()),Arc::new(|router|router),_runtime.clone())]
	application: common::ApplicationFuture,
) -> CoreFuture {
	async move {let application=application.await;let (f,url,schema)=application.runtime.parts();let owner_url=application.runtime.owner_url().to_owned();let app=application.application;let root=storage.path().to_owned();let endpoint=endpoint.await;
let (mut policy, token, task) = common::bootstrap_unassigned(&f, &app, &endpoint, false, false).await;
	policy["subjects"]
		[aidash_server::domain::qualified_agent(&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"), "research", "1.1.0")] =
		json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
	policy["subjects"]["bob"] = json!({"kind":"user"});
	let mut bundle = serde_json::from_value(policy).unwrap();
	aidash_application::registry::system::install_subjects(&mut bundle, &aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(),"acme"));
	let policy = json!(bundle);
	let (status, response) = app.post_as(
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy.clone()}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	let mut entry = crate::common::registry_entry(&f.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), "research", "1.0.0").await;
	entry.version = "1.1.0".into();
	entry.binding_normalization = None;
	entry.config["bindings"] = json!([]);
	entry.config["remove_default"] = json!([]);
	// The Registry also retains old bundle versions. Bind the declarations
	// offered by the current runtime so a batch never mixes both versions.
	let validation = aidash_server::bootstrap::registry_validation_for(&f.store);
	let has_runner = f.store.capabilities.0.runner.is_some();
	let offered: Vec<_> = aidash_application::registry::system::packages::offered(
		&validation,
		&validation,
		f.config.deployment.as_str(),
	)
	.unwrap()
	.into_iter()
	.filter(|group| group.bundle.tags.iter().any(|tag| tag == "sandboxed"))
	// Provider discovery reads the process profile. Keep the bindings within
	// the capabilities of this fixture's own Store.
	.filter(|group| has_runner || !group.operations.iter().any(|entry| {
		entry.capabilities.iter().any(|operation| aidash_domain::tool::providers::requires_runner(operation))
	}))
	.collect();
	let approvals: Vec<Value> = offered
		.iter()
		.flat_map(|group| std::iter::once(&group.bundle).chain(&group.operations))
		.map(|entry| json!({"entry":{"id":entry.id,"version":entry.version},"enabled":true,"expected_revision":0,"scope":"node"}))
		.collect();
	let (status, approved) = app.post_as(
		&token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"), "approvals": approvals }),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	entry.config["bindings"] = json!(offered.iter().map(|group| json!({"kind":"bundle","target":{"registry_deployment":f.config.deployment,"id":group.bundle.id,"version":group.bundle.version},"narrow":{}})).collect::<Vec<_>>());
	let instructions = "---\nname: analysis\ndescription: Analyze the selected CSV\nlicense: MIT\n---\nLoad this only when selected. Scripts are data.";
	let files = json!([{"path":"references/guide.md","content":"東京\n"},{"path":"scripts/analyze.py","content":"raise RuntimeError('must never run on activation')"}]);
	let digest =
		aidash_server::registry::digest(&json!({"instructions":instructions,"files":files}));
	let source = json!({"id":"fixture-skills","version":"1.0.0","kind":"source","name":{"en":"Fixture Skills"},"description":{"en":"Explicit immutable Skill attachments"},"schema":{},"config":{"schema_version":1,"source":{"adapter":"skill_attachments","attachments":[{"skill_id":Uuid::new_v4(),"origin":"fixture:project","digest":digest,"instructions":instructions,"files":files},{"skill_id":Uuid::new_v4(),"origin":"fixture:user","digest":digest,"instructions":instructions,"files":files}]}}});
	let (status, response) =
		app.post_as(&token, "/api/registry", source).await;
	assert_eq!(status, 200, "{response}");
	let (status, response) = app.post_as(
		&token,
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"fixture-skills","version":"1.0.0"},"expected_revision":0,"enabled":true,"scope":"node"}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	entry.config["bindings"].as_array_mut().unwrap().push(json!({"kind":"source","target":{"registry_deployment":f.config.deployment,"id":"fixture-skills","version":"1.0.0"},"narrow":{}}));

	let (status, response) = app.post_as(
		&token,
		"/api/registry",
		json!(entry),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	let (status, response) = app.post_as(
		&token,
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.1.0"},"expected_revision":0,"enabled":true,"carry_over":false,"scope":"node"}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	// Keep the shared disposable service fixture alive for the lifetime of this fixture.
	// The pool alone does not own the Compose services.

	CoreFixture {
		_storage: storage,
		_runner_fixture: application.runtime.runner_fixture.clone(),
		f,
		app,
		token,
		policy,
		task,
		url,
		schema,
		owner_url,
		root,
		#[cfg(feature = "capability-runtime-tests")]
		runtime_space: None,
	}
} .boxed().shared()
}

#[rstest::rstest]
#[tokio::test]
async fn shell_never_falls_back_to_the_host(#[future] capability_fixture: CoreFixture) {
	let c = capability_fixture.await;
	let run = admit(&c).await;
	let (status, result) = c.app.post_as(
		&c.token,
		&format!("/api/executions/{}/shell", run.id),
		json!({
		"idempotency_key":Uuid::new_v4(),"command":"printf unsafe > MUST_NOT_EXIST", "expected_revision":1
	}),
	).await;
	assert!(matches!(status, 400 | 403 | 409), "{result}");
	if status == 400 {
		assert_eq!(
			result["error"]["message"],
			"Run has no bound operation: shell"
		);
	}
	if status == 409 {
		assert!(
			result["error"]["code"]
				.as_str()
				.unwrap()
				.contains("RUNTIME_UNAVAILABLE")
		);
	}
	c.close().await;
}

#[cfg(feature = "capability-runtime-tests")]
#[rstest::fixture]
async fn runtime_fixture(
	#[from(capability_fixture)]
	#[with("aidash://execution-test", async { "http://localhost:19999".into() }.boxed().shared(), FixtureRunner::Profile)]
	core: CoreFuture,
) -> CoreFixture {
	let mut c = core.await;
	assert!(
		c.f.store.capabilities.0.runner.is_some(),
		"set a verified isolated runner profile"
	);
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, spaces) = c
		.app
		.get_as(&c.token, &format!("/api/scratch-spaces?node={node}"))
		.await;
	assert_eq!(status, 200, "{spaces}");
	let space = spaces
		.as_array()
		.unwrap()
		.iter()
		.find(|space| space["is_default"] == true)
		.unwrap();
	let id: Uuid = serde_json::from_value(space["id"].clone()).unwrap();
	let mut settings = space["settings"].clone();
	let capacity = aidash_domain::scratch::execution_pod::PodCapacity::default();
	settings["cpu_millis"] = json!(capacity.cpu_millis);
	settings["memory_bytes"] = json!(capacity.memory_bytes);
	settings["capacity_bytes"] = json!(capacity.storage_bytes);
	let (status, result) = c
		.app
		.put_as(
			&c.token,
			&format!("/api/scratch-spaces/{id}/settings"),
			json!({"revision":space["revision"], "settings":settings}),
		)
		.await;
	assert_eq!(status, 200, "{result}");
	c.runtime_space = Some(id);
	c
}

#[cfg(feature = "capability-runtime-tests")]
async fn operation_until(
	c: &CoreFixture,
	run: Uuid,
	kind: &str,
	operation: &Value,
	wanted: &[&str],
) -> Value {
	// The first operation provisions the PVC, copies the image and admits the Pod.
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
	loop {
		let (status, result) = c
			.app
			.post_as(
				&c.token,
				&format!("/api/executions/{run}/{kind}/poll"),
				json!({"operation_id":operation}),
			)
			.await;
		assert_eq!(status, 200, "{result}");
		if wanted.contains(&result["status"].as_str().unwrap()) {
			return result;
		}
		// Every terminal status not wanted fails now instead of at the deadline.
		assert!(
			!matches!(
				result["status"].as_str(),
				Some("completed" | "failed" | "cancelled" | "uncertain" | "withdrawn")
			),
			"unexpected terminal result: {result}"
		);
		assert!(
			tokio::time::Instant::now() < deadline,
			"operation did not reach {wanted:?}: {result}"
		);
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
	}
}

#[cfg(feature = "capability-runtime-tests")]
#[rstest::rstest]
#[tokio::test]
async fn isolated_shell_survives_worker_restart_and_confirms_descendant_cancellation(
	#[future] runtime_fixture: CoreFixture,
) {
	let c = Box::pin(runtime_fixture).await;
	let run = admit(&c).await;
	let (stopping, receiver) = tokio::sync::watch::channel(false);
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		receiver.clone(),
	));
	let path = format!("/api/executions/{}/shell", run.id);
	let input = json!({"idempotency_key":Uuid::new_v4(),"command":"printf '一度だけ\\n' >> count.txt; sleep 5; printf 'finished\\n'", "expected_revision":1});
	let (status, first) = c.app.post_as(&c.token, &path, input.clone()).await;
	assert_eq!(status, 200, "{first}");
	assert_eq!(first["status"], "prepared");
	operation_until(&c, run.id, "shell", &first["operation_id"], &["running"]).await;
	let (status, search) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/executions/{}/files/search", run.id),
			json!({"query":"","mode":"path","scope":"scratch"}),
		)
		.await;
	assert_eq!(status, 200, "{search}");
	assert!(search["matches"].is_array(), "{search}");
	worker.abort();
	let _ = worker.await;
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		receiver,
	));
	let (status, repeated) = c.app.post_as(&c.token, &path, input.clone()).await;
	assert_eq!(status, 200, "{repeated}");
	assert_eq!(repeated["operation_id"], first["operation_id"]);
	let mut changed = input;
	changed["command"] = json!("printf duplicate >> count.txt");
	// A typed refusal answers 400 and names its own code (ADR 0258).
	let (status, refused) = c.app.post_as(&c.token, &path, changed).await;
	assert_eq!(status, 400, "{refused}");
	assert_eq!(refused["error"]["code"], "idempotency_conflict");
	let finished =
		operation_until(&c, run.id, "shell", &first["operation_id"], &["completed"]).await;
	assert_eq!(finished["termination_confirmed"], true);
	assert!(finished["output"].as_str().unwrap().contains("finished"));
	let (_, area) = c
		.app
		.get_as(
			&c.token,
			&format!("/api/executions/{}/execution-scope", run.id),
		)
		.await;
	let (status, read) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/executions/{}/files/read", run.id),
			json!({"path":format!("threads/{}/count.txt",run.thread_id),"representation":"text"}),
		)
		.await;
	assert_eq!(status, 200, "{read}");
	assert_eq!(read["content"], "一度だけ\n");
	let (status, long) = c.app.post_as(&c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":area["revision"],"command":"python -c 'import os,signal,time; os.setsid(); signal.signal(signal.SIGTERM,signal.SIG_IGN); time.sleep(60)' & wait"})).await;
	assert_eq!(status, 200, "{long}");
	operation_until(&c, run.id, "shell", &long["operation_id"], &["running"]).await;
	let (status, cancel) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/executions/{}/shell/cancel", run.id),
			json!({"operation_id":long["operation_id"]}),
		)
		.await;
	assert_eq!(status, 200, "{cancel}");
	let cancelled =
		operation_until(&c, run.id, "shell", &long["operation_id"], &["cancelled"]).await;
	assert_eq!(cancelled["termination_confirmed"], true);
	assert_eq!(cancelled["effects_may_have_occurred"], true);
	stopping.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
#[cfg(feature = "capability-runtime-tests")]
#[rstest::rstest]
#[tokio::test]
async fn isolated_python_keeps_its_heap_across_a_scratch_patch(
	#[future] runtime_fixture: CoreFixture,
) {
	let c = Box::pin(runtime_fixture).await;
	let run = admit(&c).await;
	let (stop, receiver) = tokio::sync::watch::channel(false);
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		receiver,
	));
	let path = format!("/api/executions/{}/python", run.id);
	let input = json!({"idempotency_key":Uuid::new_v4(),"code":"counter = 41\nfrom pathlib import Path\nPath('value.txt').write_text('東京')\nprint(counter)","expected_revision":1});
	let (status, first) = c.app.post_as(&c.token, &path, input.clone()).await;
	assert_eq!(status, 200, "{first}");
	let done = operation_until(&c, run.id, "python", &first["operation_id"], &["completed"]).await;
	assert_eq!(done["termination_confirmed"], true, "{done}");
	assert!(done["session_id"].is_string(), "{done}");
	assert!(done["output"].as_str().unwrap().contains("41"));
	let (status, duplicate) = c.app.post_as(&c.token, &path, input).await;
	assert_eq!(status, 200, "{duplicate}");
	assert_eq!(duplicate["operation_id"], first["operation_id"]);
	let input = json!({"idempotency_key":Uuid::new_v4(),"code":"counter += 1\nprint(counter)","expected_revision":done["revision"],"expected_session_id":done["session_id"]});
	let (status, next) = c.app.post_as(&c.token, &path, input).await;
	assert_eq!(status, 200, "{next}");
	let second = operation_until(&c, run.id, "python", &next["operation_id"], &["completed"]).await;
	assert_eq!(second["session_id"], done["session_id"]);
	assert!(second["output"].as_str().unwrap().contains("42"));
	let patch = format!(
		"*** Begin Patch\n*** Add File: threads/{}/changed.txt\n+changed outside Python\n*** End Patch",
		run.thread_id
	);
	let (status, patched) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/executions/{}/patch", run.id),
			json!({"idempotency_key":Uuid::new_v4(),"patch":patch}),
		)
		.await;
	assert_eq!(status, 200, "{patched}");
	let input = json!({"idempotency_key":Uuid::new_v4(),"code":"print(counter, Path('changed.txt').read_text().strip())","expected_revision":second["revision"],"expected_session_id":second["session_id"]});
	let (status, after) = c.app.post_as(&c.token, &path, input).await;
	assert_eq!(status, 200, "{after}");
	let after = operation_until(&c, run.id, "python", &after["operation_id"], &["completed"]).await;
	assert_eq!(after["session_id"], second["session_id"]);
	assert!(
		after["output"]
			.as_str()
			.unwrap()
			.contains("42 changed outside Python")
	);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
async fn admit(c: &CoreFixture) -> aidash_server::domain::Run {
	let (status, response) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/tasks/{}/delegate", c.task),
			json!({"node_id":c.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
		)
		.await;
	assert_eq!(status, 200, "{response}");
	aidash_server::database::test_root(async |outside| c.f.store.runs(outside, &TEST_FIXTURE).await)
		.await
		.unwrap()
		.remove(0)
}
async fn source(c: &CoreFixture, thread: Uuid, text: &str) -> Uuid {
	let (status, response) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/threads/{thread}/channel-messages"),
			json!({"content":text,"idempotency_key":Uuid::new_v4()}),
		)
		.await;
	assert_eq!(status, 200, "{response}");
	serde_json::from_value(response["message"]["id"].clone()).unwrap()
}
#[rstest::rstest]
#[tokio::test]
async fn only_the_requester_can_steer_with_an_idempotent_request(
	#[future] capability_fixture: CoreFixture,
) {
	let c = capability_fixture.await;
	let run = admit(&c).await;
	let (status, area) = c
		.app
		.get_as(
			&c.token,
			&format!("/api/executions/{}/execution-scope", run.id),
		)
		.await;
	assert_eq!(status, 200, "{area}");
	let steer_path = format!(
		"/api/execution-scopes/{}/steer",
		area["id"].as_str().unwrap()
	);
	let (status, result) = c.app.post_as(&c.token, &steer_path, json!({"idempotency_key":Uuid::new_v4(),"expected_run_id":Uuid::new_v4(),"content":"Must only reach the selected Run"})).await;
	assert_eq!(status, 409, "{result}");
	let steer = json!({"idempotency_key":Uuid::new_v4(),"expected_run_id":run.id,"content":"Prioritize the current question"});
	let (_, bob) = async {
		(
			200_u16,
			common::issued_credential(&c.f.store, "acme", "bob").await,
		)
	}
	.await;
	assert_eq!(
		c.app
			.post_as(bob["token"].as_str().unwrap(), &steer_path, steer.clone())
			.await
			.0,
		404
	);
	assert!(
		test_root(async |outside| c.f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.is_empty(),
		"another requester cannot steer a privileged Run"
	);
	// The requester may correct a refused input and reuse its idempotency key.
	let mut invalid = steer.clone();
	invalid["read_pages"] = json!(["https://example.com/page", "https://example.com/page"]);
	let (status, denied) = c.app.post_as(&c.token, &steer_path, invalid).await;
	assert_eq!(status, 400, "{denied}");
	assert!(
		denied
			.to_string()
			.contains("a page is requested more than once"),
		"{denied}"
	);
	assert!(
		test_root(async |outside| c.f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.is_empty()
	);
	let (status, result) = c.app.post_as(&c.token, &steer_path, steer.clone()).await;
	assert_eq!(status, 200, "{result}");
	assert_eq!(c.app.post_as(&c.token, &steer_path, steer).await.0, 200);
	let inputs =
		test_root(async |outside| c.f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap();
	assert_eq!(inputs.len(), 1);
	assert_eq!(inputs[0].content, "Prioritize the current question");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn direct_skills_are_pinned_and_loaded_progressively(
	#[future] capability_fixture: CoreFixture,
) {
	let c = capability_fixture.await;
	let run = admit(&c).await;
	let base = format!("/api/executions/{}/skills", run.id);
	let (status, list) = c
		.app
		.post_as(&c.token, &format!("{base}/list"), json!({}))
		.await;
	assert_eq!(status, 200, "{list}");
	let skills = list["skills"].as_array().unwrap();
	assert_eq!(skills.len(), 2);
	assert_eq!(skills[0]["name"], skills[1]["name"]);
	assert_ne!(skills[0]["skill_id"], skills[1]["skill_id"]);
	assert_ne!(skills[0]["origin"], skills[1]["origin"]);
	assert!(!list.to_string().contains("Load this only"));
	// #1844: a pinned Skill is selected by its ID alone, so no digest is listed.
	assert!(skills.iter().all(|skill| skill.get("digest").is_none()));
	let (status, page) = c
		.app
		.post_as(&c.token, &format!("{base}/list"), json!({"limit":1}))
		.await;
	assert_eq!(status, 200, "{page}");
	assert_eq!(page["skills"], json!([skills[0]]));
	assert_eq!(page["next_cursor"], 1);
	let (status, last) = c
		.app
		.post_as(
			&c.token,
			&format!("{base}/list"),
			json!({"cursor":page["next_cursor"],"limit":1}),
		)
		.await;
	assert_eq!(status, 200, "{last}");
	assert_eq!(last["skills"], json!([skills[1]]));
	assert_eq!(last["next_cursor"], Value::Null);
	let skill = &skills[0];
	let (status, loaded) = c
		.app
		.post_as(
			&c.token,
			&format!("{base}/load"),
			json!({"skill_id":skill["skill_id"]}),
		)
		.await;
	assert_eq!(status, 200, "{loaded}");
	assert!(
		loaded["content"]
			.as_str()
			.unwrap()
			.contains("Load this only")
	);
	assert_eq!(loaded["skill"]["license"], "MIT");
	let (status, read) = c
		.app
		.post_as(
			&c.token,
			&format!("{base}/read"),
			json!({"skill_id":skill["skill_id"],"path":"references/guide.md","max_chars":1}),
		)
		.await;
	assert_eq!(status, 200, "{read}");
	assert_eq!(read["content"], "東");
	assert_eq!(read["next_offset"], 1);
	let (status, tail) = c.app.post_as(&c.token, &format!("{base}/read"), json!({"skill_id":skill["skill_id"],"path":"references/guide.md","offset":read["next_offset"],"max_chars":2})).await;
	assert_eq!(status, 200, "{tail}");
	assert_eq!(tail["content"], "京\n");
	assert_eq!(tail["truncated"], false);
	for input in [
		json!({"skill_id":skill["skill_id"],"digest":"stale","path":"references/guide.md"}),
		json!({"skill_id":skill["skill_id"],"path":"../scripts/analyze.py"}),
	] {
		let (status, result) = c
			.app
			.post_as(&c.token, &format!("{base}/read"), input)
			.await;
		assert_eq!(status, 400, "{result}");
	}
	let (_, area) = c
		.app
		.get_as(
			&c.token,
			&format!("/api/executions/{}/execution-scope", run.id),
		)
		.await;
	assert_eq!(area["state"], "active");
	assert!(area.get("manifest").is_none());
	assert_eq!(area["epoch"], 1);
	c.close().await;
}

#[rstest::fixture]
async fn approval_fixture(
	#[future] capability_fixture: CoreFixture,
) -> (CoreFixture, aidash_server::domain::Run) {
	configure_approvals(Box::pin(capability_fixture).await).await
}
async fn configure_approvals(mut c: CoreFixture) -> (CoreFixture, aidash_server::domain::Run) {
	let run = admit(&c).await;
	c.policy["policies"][0]["resources"]["kinds"] = json!([
		"thread",
		"task",
		"run",
		"tool",
		"installation",
		"registry_entry",
		"bundle",
		"source",
		"message",
		"agent",
		"model",
		"skill",
		"memory",
		"working_area",
		"human_request"
	]);
	// A dormant default still requires current Registry metadata visibility.
	c.policy["policies"].as_array_mut().unwrap().push(json!({"id":"default-decider-access","effect":"allow","subjects":{"any":true},"actions":["registry.read","decision.invoke"],"resources":{"kinds":["decider"]}}));
	c.policy["policies"].as_array_mut().unwrap().push(json!({"id":"approvable-outbound","effect":"allow","subjects":{"any":true},"actions":["capability.request","capability.approve"],"resources":{"kinds":["outbound"]}}));
	common::replace_policy(&c.f.store, "acme", c.policy.clone()).await;
	(c, run)
}
#[rstest::rstest]
#[tokio::test]
async fn approvals_bind_invocations_and_never_override_upper_denials(
	#[future] approval_fixture: (CoreFixture, aidash_server::domain::Run),
) {
	let (c, run) = Box::pin(approval_fixture).await;
	let path = format!("/api/executions/{}/outbound", run.id);
	let input = json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/a"});
	let (status, pending) = c.app.post_as(&c.token, &path, input.clone()).await;
	assert_eq!(status, 200, "{pending}");
	assert_eq!(pending["status"], "approval_required");
	assert!(pending["decided_by"].is_null(), "{pending}");
	let decision_path = format!(
		"/api/capabilities/approvals/{}/decide",
		pending["approval_id"].as_str().unwrap()
	);
	let (_, bob) = async {
		(
			200_u16,
			common::issued_credential(&c.f.store, "acme", "bob").await,
		)
	}
	.await;
	let decision = json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1});
	assert_eq!(
		c.app
			.post_as(
				bob["token"].as_str().unwrap(),
				&decision_path,
				decision.clone(),
			)
			.await
			.0,
		404
	);
	let (status, allowed) = c
		.app
		.post_as(&c.token, &decision_path, decision.clone())
		.await;
	assert_eq!(status, 200, "{allowed}");
	assert_eq!(allowed["state"], "approved");
	assert!(allowed["grant_id"].is_null());
	assert_eq!(
		c.app.post_as(&c.token, &decision_path, decision).await,
		(200, allowed.clone())
	);
	assert_eq!(c.app.post_as(&c.token, &decision_path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"choice":"allow_run","targets":["https://example.com"],"expires_at":chrono::Utc::now()+chrono::Duration::minutes(5)})).await.0,409);
	let (_, second) = c
		.app
		.post_as(
			&c.token,
			&path,
			json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/b"}),
		)
		.await;
	assert_eq!(second["status"], "approval_required");
	let (status, revoked) = c
		.app
		.post_as(
			&c.token,
			&format!(
				"/api/capabilities/approvals/{}/revoke",
				pending["approval_id"].as_str().unwrap()
			),
			json!({"idempotency_key":Uuid::new_v4(),"expected_revision":2}),
		)
		.await;
	assert_eq!(status, 200, "{revoked}");
	let (_, again) = c.app.post_as(&c.token, &path, input).await;
	assert_eq!(again["status"], "blocked");
	let mut tightened = c.policy.clone();
	tightened["policies"].as_array_mut().unwrap().push(json!({"id":"upper-network-deny","effect":"deny","subjects":{"any":true},"actions":["network.get"],"resources":{"kinds":["outbound"]}}));
	common::replace_policy(&c.f.store, "acme", tightened.clone()).await;
	let (status, value) = c
		.app
		.post_as(
			&c.token,
			&path,
			json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/c"}),
		)
		.await;
	assert_eq!(status, 403, "{value}");
	c.close().await;
}
#[rstest::rstest]
#[tokio::test]
async fn withdrawing_the_agents_approval_stops_an_approved_request_before_it_is_sent(
	#[future] approval_fixture: (CoreFixture, aidash_server::domain::Run),
	worker_control: WorkerControl,
) {
	let (c, run) = Box::pin(approval_fixture).await;
	// The person approves the fetch, and no worker has started it yet.
	let (status, pending) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/executions/{}/outbound", run.id),
			json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/a"}),
		)
		.await;
	assert_eq!(status, 200, "{pending}");
	let approval = pending["approval_id"].as_str().unwrap();
	let (status, allowed) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/capabilities/approvals/{approval}/decide"),
			json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1}),
		)
		.await;
	assert_eq!(status, 200, "{allowed}");
	// The record is read from the database: once the Agent is withdrawn the Run's own routes
	// answer `403`, so they cannot report it.
	let record = async || -> (String, Value) {
		sqlx::query_as("SELECT state, data FROM core_records WHERE id = $1 AND kind = 'outbound'")
			.bind(approval.parse::<Uuid>().unwrap())
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	assert_eq!(record().await.0, "approved");
	// The Agent's Catalog Approval goes while the approval to fetch stays: only a Run that may
	// still use its Agent acts (the Use Recheck, #769).
	let authorization = aidash_server::authorization::Authorization {
		pool: c.f.store.pool.clone(),
	};
	let revision = aidash_server::database::test_root(async |outside| {
		authorization.catalog(outside, "acme", &run.node).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|binding| binding.entry_id == run.agent_id && binding.entry_version == run.agent_version)
	.unwrap()
	.revision;
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&run.node,
				&aidash_server::registry::EntityRef {
					id: run.agent_id.clone(),
					version: run.agent_version.clone(),
				},
				revision,
				false,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	let WorkerControl { stop, receiver } = worker_control;
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		receiver,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
	let (state, data) = loop {
		let (state, data) = record().await;
		if state != "approved" {
			break (state, data);
		}
		assert!(tokio::time::Instant::now() < deadline, "never picked up");
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	};
	// It was refused at the start, not sent: nothing was attempted and nothing was stored.
	assert_eq!(state, "uncertain", "{data}");
	assert_eq!(data["error"]["code"], "AUTHORITY_WITHDRAWN", "{data}");
	assert!(data.get("final_url").is_none(), "{data}");
	assert!(data.get("output_file").is_none(), "{data}");
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
#[rstest::rstest]
#[tokio::test]
async fn reusable_grants_require_explicit_scope_and_revocation_withdraws_reuse(
	#[future] approval_fixture: (CoreFixture, aidash_server::domain::Run),
) {
	let (c, run) = Box::pin(approval_fixture).await;
	let path = format!("/api/executions/{}/outbound", run.id);
	let (_, pending) = c
		.app
		.post_as(
			&c.token,
			&path,
			json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/a"}),
		)
		.await;
	let decision_path = format!(
		"/api/capabilities/approvals/{}/decide",
		pending["approval_id"].as_str().unwrap()
	);
	assert_eq!(
		c.app
			.post_as(
				&c.token,
				&decision_path,
				json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"choice":"allow_run"}),
			)
			.await
			.0,
		400
	);
	let (status,grant)=c.app.post_as(&c.token, &decision_path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"choice":"allow_run","targets":["https://example.com"],"expires_at":chrono::Utc::now()+chrono::Duration::minutes(5)})).await;
	assert_eq!(status, 200, "{grant}");
	let (_, reused) = c
		.app
		.post_as(
			&c.token,
			&path,
			json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/b"}),
		)
		.await;
	assert_eq!(reused["status"], "running");
	assert_eq!(reused["grant_id"], grant["grant_id"]);
	let (status, value) = c
		.app
		.post_as(
			&c.token,
			&format!(
				"/api/capabilities/grants/{}/revoke",
				grant["grant_id"].as_str().unwrap()
			),
			json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1}),
		)
		.await;
	assert_eq!(status, 200, "{value}");
	let (_, pending) = c
		.app
		.post_as(
			&c.token,
			&path,
			json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/c"}),
		)
		.await;
	assert_eq!(pending["status"], "approval_required");
	c.close().await;
}
#[path = "core_capabilities/lifecycle.rs"]
mod lifecycle_tests;

#[path = "core_capabilities/area_queue.rs"]
mod area_queue_tests;

#[path = "core_capabilities/duties.rs"]
mod duty_tests;

#[path = "core_capabilities/reports.rs"]
mod report_tests;

#[path = "core_capabilities/agent_nodes.rs"]
mod agent_node_tests;

#[cfg(feature = "capability-runtime-tests")]
#[path = "core_capabilities/runtime_faults.rs"]
mod runtime_fault_tests;

#[cfg(feature = "capability-runtime-tests")]
#[path = "core_capabilities/task_layer_room.rs"]
mod task_layer_room_tests;

#[cfg(feature = "capability-runtime-tests")]
#[path = "core_capabilities/task_layer_lifecycle.rs"]
mod task_layer_lifecycle_tests;

#[path = "core_capabilities/configuration.rs"]
mod configuration_tests;

#[cfg(feature = "capability-runtime-tests")]
#[path = "core_capabilities/reference_limits.rs"]
mod reference_limit_tests;

#[cfg(feature = "capability-runtime-tests")]
#[path = "core_capabilities/network.rs"]
mod network_tests;

#[path = "core_capabilities/session_boundaries.rs"]
mod session_boundary_tests;

#[path = "core_capabilities/previews.rs"]
mod preview_tests;

#[path = "core_capabilities/scratch_patch.rs"]
mod scratch_patch;

#[path = "core_capabilities/live_previews.rs"]
mod live_preview_tests;

#[cfg(feature = "capability-runtime-tests")]
#[path = "core_capabilities/extraction_lifecycle.rs"]
mod extraction_lifecycle_tests;

#[path = "core_capabilities/subject_sessions.rs"]
mod subject_session_tests;

#[path = "core_capabilities/upload_bounds.rs"]
mod upload_bound_tests;

#[cfg(feature = "capability-runtime-tests")]
#[path = "core_capabilities/reference_dispatch.rs"]
mod reference_dispatch_tests;

#[cfg(feature = "capability-runtime-tests")]
#[path = "core_capabilities/publication_storage.rs"]
mod publication_storage_tests;

#[path = "core_capabilities/upload_scope.rs"]
mod upload_scope_tests;

#[path = "core_capabilities/quota_dedup.rs"]
mod quota_dedup_tests;

#[path = "core_capabilities/capacity_limits.rs"]
mod capacity_limits_tests;

#[path = "core_capabilities/torn_intents.rs"]
mod torn_intents_tests;

#[path = "core_capabilities/reclamation_lock.rs"]
mod reclamation_lock_tests;

#[path = "core_capabilities/review_regressions.rs"]
mod review_regression_tests;

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

#[rstest::fixture]
fn provider_endpoint(
	#[default(async { panic!("provider endpoint must be injected") }.boxed().shared())]
	provider: upstream_fixtures::UpstreamFuture,
) -> EndpointFuture {
	async move { provider.await.url.clone() }.boxed().shared()
}
#[path = "core_capabilities/deferred_exposure.rs"]
mod deferred_exposure_tests;

#[path = "core_capabilities/journal_query.rs"]
mod journal_query_tests;

#[path = "core_capabilities/reference_set.rs"]
mod reference_set_tests;
