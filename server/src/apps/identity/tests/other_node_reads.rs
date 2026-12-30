#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
//! Reads that depend on another Node of the same Tenant and Deployment (#751).
//!
//! A Run on the default Node discovers an Agent that only the second Node
//! offers, creates a Task, and hands it over. Since #769 a read of what that Run
//! produced is decided on this Node, by `registry.read` and `federation.discover`,
//! without asking the second Node: its silence or its deletion hides nothing.
//! Delegation and admission still reach that Node.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::nodes::{NodeAddress, NodeName};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	domain::{Run, Task},
	federation::Federation,
	harness::Harness,
};
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use common::upstream_fixtures;
use common::*;
use futures_util::{FutureExt, future::BoxFuture};
use serde_json::{Value, json};
use std::{
	sync::{Arc, Mutex},
	time::Duration,
};
use upstream_fixtures::{async_upstream, reply};
use uuid::Uuid;

/// What the scripted model does, decided from the transcript it is sent so
/// that the coordinator and the receiver can share one endpoint.
struct Script {
	/// The address of the second Node, once it exists.
	sibling: Mutex<Option<String>>,
	/// Whether the coordinator hands the Task it created to the second Node.
	delegate: Mutex<bool>,
	/// What the Task the coordinator creates requires.
	requirements: Mutex<Value>,
	/// How many requests the coordinator has made.
	stage: std::sync::atomic::AtomicUsize,
	/// How many Tasks the coordinator creates before it finishes or delegates.
	tasks: std::sync::atomic::AtomicUsize,
	/// Wait for the delegated Run and read its message before creating more Tasks.
	read_delegated: std::sync::atomic::AtomicBool,
	child_completed: std::sync::atomic::AtomicBool,
	result_message: Mutex<Option<Uuid>>,
}

#[rstest::fixture]
fn script() -> Arc<Script> {
	Arc::new(Script {
		sibling: Mutex::new(None),
		delegate: Mutex::new(true),
		requirements: Mutex::new(json!({})),
		stage: Default::default(),
		tasks: std::sync::atomic::AtomicUsize::new(1),
		read_delegated: std::sync::atomic::AtomicBool::new(false),
		child_completed: std::sync::atomic::AtomicBool::new(false),
		result_message: Mutex::new(None),
	})
}

fn tool_call(id: &str, name: &str, arguments: Value) -> Value {
	json!({"role":"assistant","content":null,"tool_calls":[{"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]})
}

/// The coordinator's task text; the delegated Task carries other text.
const COORDINATOR_TASK: &str = "Use approved tools";
const HANDED_OVER: &str = "Handed over to the second Node";
/// Discover, create, then finish: the third request follows the saved creation.
const WITHOUT_DELEGATION: usize = 3;
/// Discover, create, delegate, then finish.
const WITH_DELEGATION: usize = 4;

fn next_message(script: &Script, request: &Value) -> Value {
	let context = common::captured_context(request);
	if context["snapshot"]["identity"]["agent_id"] == "sibling-agent"
		|| context["snapshot"]["task"]["description"] != COORDINATOR_TASK
	{
		return json!({"role":"assistant","content":"Done"});
	}
	let created = script.tasks.load(std::sync::atomic::Ordering::SeqCst);
	let read_delegated = script
		.read_delegated
		.load(std::sync::atomic::Ordering::SeqCst);
	match script
		.stage
		.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
	{
		0 => tool_call(
			"discover",
			"agent_discover",
			json!({"capability":"sibling.discovery"}),
		),
		// With delegation the first Task is handed over before the others are
		// created, so those others follow the delegated Run's results.
		stage
			if (1..=created).contains(&stage)
				&& !(*script.delegate.lock().unwrap() && stage > 1) =>
		{
			tool_call(
				&format!("create-{stage}"),
				"task_create",
				json!({
					"title":"Hand over",
					"description":HANDED_OVER,
					"requirements":script.requirements.lock().unwrap().clone(),
				}),
			)
		}
		2 if read_delegated => tool_call("wait-created", "task_wait", json!({"seconds":1})),
		stage
			if stage == (if read_delegated { 3 } else { 2 })
				&& *script.delegate.lock().unwrap() =>
		{
			let task = context["history"]
				.as_array()
				.unwrap()
				.iter()
				.find(|entry| entry["call"]["name"] == "task_create")
				.and_then(|entry| entry["result"]["data"]["id"].as_str())
				.expect("the task_create result carries the created Task's id");
			tool_call(
				"delegate",
				"task_delegate",
				json!({
					"task_id": task,
					"node_id": script.sibling.lock().unwrap().clone().expect("the second Node exists"),
					"agent": {"id":"sibling-agent","version":"1.0.0"},
				}),
			)
		}
		4 if read_delegated => tool_call("wait-child", "task_wait", json!({"seconds":1})),
		5 if read_delegated
			&& !script
				.child_completed
				.load(std::sync::atomic::Ordering::SeqCst) =>
		{
			script
				.stage
				.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
			tool_call("wait-again", "task_wait", json!({"seconds":1}))
		}
		5 if read_delegated => {
			let message = script
				.result_message
				.lock()
				.unwrap()
				.expect("the receiver's message exists");
			tool_call(
				"read-child",
				"thread_read",
				json!({"kind":"message", "id":message}),
			)
		}

		stage
			if *script.delegate.lock().unwrap()
				&& ((if read_delegated { 6 } else { 3 })
					..=created + if read_delegated { 4 } else { 1 })
					.contains(&stage) =>
		{
			tool_call(
				&format!("create-{stage}"),
				"task_create",
				json!({"title":"Hand over","description":HANDED_OVER,"requirements":{}}),
			)
		}
		_ => json!({"role":"assistant","content":"Completed"}),
	}
}

#[rstest::fixture]
fn router(#[from(script)] script: Arc<Script>) -> upstream_fixtures::RouterFuture {
	async move {
		let server = reinhardt::test::stub::StubRouter::new()
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				reply(move |request: reinhardt::Request| {
					let script = script.clone();
					async move {
						let body = request.json::<Value>().unwrap();
						let message = next_message(&script, &body);
						let reason = if message.get("tool_calls").is_some() {
							"tool_calls"
						} else {
							"stop"
						};
						reinhardt::Response::ok()
							.with_json(&json!({"choices":[{"index":0,"finish_reason":reason,"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}}))
							.unwrap()
					}
				}),
			)
			 .route(
                "/v1/embeddings", http::Method::POST,
                reply(|_request: reinhardt::Request| async move {
                    reinhardt::Response::ok().with_json(&json!({"model":"home-vector","data":[{"index":0,"embedding":[1.0,0.0,0.0]}],"usage":{"prompt_tokens":1,"total_tokens":1}})).unwrap()
                }),
            )
            .into_server_router();
		Arc::new(server)
	}
	.boxed()
	.shared()
}

struct Provider {
	application: ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	script: Arc<Script>,
}

#[rstest::fixture]
fn provider(
	#[from(script)] script: Arc<Script>,
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(router)]
	#[with(script.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	_server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(),aidash_server::sse::Service::new(Default::default()),Arc::new(|r|r),_runtime.clone())]
	_application: common::ApplicationFuture,
) -> BoxFuture<'static, Provider> {
	async move {
		Provider {
			application: _application.await,
			server: _server.await,
			script,
		}
	}
	.boxed()
}

/// Two Nodes of the Tenant `acme`: the default one, where Alice's Run works,
/// and a second one created through the Tenant's administration route.
struct World {
	f: Federation,
	app: TestApplication,
	token: String,
	task: Uuid,
	sibling: NodeAddress,
	script: Arc<Script>,
	/// Keeps the model endpoint and the disposable database alive.
	model_server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	_runtime: RuntimeFixture,
	url: String,
	schema: String,
}

async fn world(provider: Provider) -> World {
	let (f, url, schema) = provider.application.runtime.parts();
	let runtime = provider.application.runtime.clone();
	let app = provider.application.application;
	let endpoint = provider.server.url.clone();
	let semantic = provider
		.script
		.read_delegated
		.load(std::sync::atomic::Ordering::SeqCst);
	let (_policy, token, task) = bootstrap_with_context(&f, &app, &endpoint, semantic).await;
	if semantic {
		f.store.keyless.permit_origin_of(&endpoint).unwrap();
		f.store.keyless.declare_hosted_origin_of(&endpoint).unwrap();
		let embedding = json!({"provider":"openai_compatible","endpoint":format!("{endpoint}/v1"),"model":"home-vector","model_version":"1","dimensions":3});
		let (status, body) = request(&app, &token, "POST", "/api/registry", json!({"id":"home-embedding","version":"1.0.0","kind":"embedding","name":{"en":"Home embedding"},"description":{"en":"Deterministic semantic fixture"},"config":embedding})).await;
		assert_eq!(status, 200, "{body}");
		let (status, body) = request(&app, &token, "POST", "/api/authorization/acme/catalog", json!({"node":NodeName::derived("acme"),"entry":{"id":"home-embedding","version":"1.0.0"},"expected_revision":0,"enabled":true})).await;
		assert_eq!(status, 200, "{body}");
		let thread = aidash_server::database::test_root(async |outside| {
			f.store.task(outside, &TEST_FIXTURE, task).await
		})
		.await
		.unwrap()
		.thread_id;
		// Thread indexes take the Tenant embedding over HTTP; this fixture pins
		// its own model through the service, as the semantic tests do.
		let token = common::tenant_token(&f.store, "acme").await;
		let actor = aidash_server::database::test_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: f.store.pool.clone(),
			}
			.authenticate(outside, &token)
			.await
		})
		.await
		.unwrap();
		let configured = aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| aidash_server::semantic::service::configure(outside,
			&f.store,
			&actor,
			thread,
			serde_json::from_value(json!({"expected_revision":0,"spec":{"embedding":embedding,"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":true,"max_sources":100,"max_results":10,"max_result_tokens":4096,"max_input_bytes":32768}})).unwrap(),
		).await)).await;
		assert!(configured.is_ok(), "{configured:?}");
	}
	// The second Node comes from the real route, as a Tenant Administrator uses it.
	let (status, created) = administer_node(
		&f,
		"acme",
		"/api/tenants/acme/nodes",
		json!({"label":"Sibling"}),
	)
	.await;
	assert_eq!(status, 201, "{created}");
	let sibling = f
		.config
		.deployment
		.node(NodeName::parse(created["name"].as_str().unwrap()).unwrap());
	*provider.script.sibling.lock().unwrap() = Some(sibling.to_string());
	if semantic {
		// The receiver rechecks the entire executor chain for a RequiredHome Run.
		let (status, current) = request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"GET",
			"/api/authorization/acme",
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{current}");
		let mut bundle = current["bundle"].clone();
		bundle["subjects"]
			[aidash_domain::agent_subject(&sibling.to_string(), "sibling-agent", "1.0.0")] =
			json!({"kind":"agent", "node": sibling.node});
		let (status, body) = request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":current["revision"],"bundle":bundle}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}

	// An Agent that only the second Node offers. The Tenant approves it, and
	// everything it depends on, there.
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut entry = crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
	entry.id = "sibling-agent".into();
	entry.capabilities = vec!["sibling.discovery".into()];
	entry.binding_normalization = None;
	crate::common::register_entry(&f.registry, &tenant, entry.clone()).await;
	approve_agent_on(&f, "acme", &entry, &sibling).await;
	World {
		f,
		app,
		token,
		task,
		sibling,
		script: provider.script,
		model_server: provider.server,
		_runtime: runtime,
		url,
		schema,
	}
}

impl World {
	async fn get(&self, path: &str) -> (u16, Value) {
		common::get(&self.app, &self.token, path).await
	}

	/// Alice claims her Task with `research`, whose Run follows the script. The
	/// worker steps until the coordinator has made `requests` model requests,
	/// which is when what it did before has been saved. A Run with an open
	/// child Task does not complete, so completion is not awaited.
	async fn run_coordinator(&self, requests: usize) -> Run {
		let (status, claimed) = common::post(
			&self.app,
			&self.token,
			&format!("/api/tasks/{}/claim", self.task),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{claimed}");
		self.advance_coordinator(requests).await
	}

	async fn advance_coordinator(&self, requests: usize) -> Run {
		let worker = Harness {
			federation: self.f.clone(),
		};
		tokio::time::timeout(Duration::from_secs(120), async {
			loop {
				worker.worker_once().await.unwrap();
				let run = self.coordinator().await;
				assert!(
					run.causes.current_wait.is_none(),
					"the coordinator stopped: {:?} {}",
					run.causes,
					serde_json::to_string(&run.recovery).unwrap()
				);
				if self.script.stage.load(std::sync::atomic::Ordering::SeqCst) >= requests {
					return run;
				}
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the coordinator makes its requests")
	}

	async fn coordinator(&self) -> Run {
		aidash_server::database::test_root(async |outside| {
			self.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.agent_id == "research")
		.expect("the coordinator's Run exists")
	}

	/// Every Task the coordinator created.
	async fn all_handed_over(&self) -> Vec<Task> {
		let thread = aidash_server::database::test_root(async |outside| {
			self.f.store.task(outside, &TEST_FIXTURE, self.task).await
		})
		.await
		.unwrap();
		test_root(async |outside| {
			self.f
				.store
				.tasks(outside, &TEST_FIXTURE, Some(thread.thread_id))
				.await
		})
		.await
		.unwrap()
		.into_iter()
		.filter(|task| task.title == "Hand over")
		.collect()
	}

	/// The Task the coordinator created.
	async fn handed_over(&self) -> Task {
		let thread = aidash_server::database::test_root(async |outside| {
			self.f.store.task(outside, &TEST_FIXTURE, self.task).await
		})
		.await
		.unwrap();
		test_root(async |outside| {
			self.f
				.store
				.tasks(outside, &TEST_FIXTURE, Some(thread.thread_id))
				.await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|task| task.title == "Hand over")
		.expect("the coordinator created a Task")
	}

	/// The Run on the second Node, once the worker has finished it.
	async fn receiver(&self) -> Run {
		let worker = Harness {
			federation: self.f.clone(),
		};
		tokio::time::timeout(Duration::from_secs(120), async {
			loop {
				worker.worker_once().await.unwrap();
				let found = aidash_server::database::test_root(async |outside| {
					self.f.store.runs(outside, &TEST_FIXTURE).await
				})
				.await
				.unwrap()
				.into_iter()
				.find(|run| run.agent_id == "sibling-agent");
				if let Some(run) = found
					&& matches!(run.phase().as_str(), "COMPLETED" | "FAILED")
				{
					return run;
				}
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the receiver's Run finishes")
	}

	async fn close(self) {
		cleanup(self.f, &self.url, &self.schema).await;
	}
}

/// Whether the listing of Tasks holds `task`.
fn listed(tasks: &Value, task: Uuid) -> bool {
	tasks["tasks"]
		.as_array()
		.unwrap_or_else(|| panic!("a list of Tasks: {tasks}"))
		.iter()
		.any(|item| item["id"] == json!(task))
}

/// Adds `subjects` and `policies` to the Tenant's policy bundle.
async fn add_policies(world: &World, subjects: &[&str], policies: Vec<Value>) {
	let (status, current) = common::get(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"/api/authorization/acme",
	)
	.await;
	assert_eq!(status, 200, "{current}");
	let mut bundle = current["bundle"].clone();
	for subject in subjects {
		bundle["subjects"][*subject] = json!({"kind":"user"});
	}
	bundle["policies"].as_array_mut().unwrap().extend(policies);
	let (status, body) = common::post(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":current["revision"],"bundle":bundle}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

/// Bob may read the Thread but may not discover the second Node.
fn bob_cannot_discover() -> Value {
	json!({"id":"bob-cannot-discover","effect":"deny","subjects":{"ids":["bob"]},
		"actions":["federation.discover"],"resources":{"kinds":["node"]}})
}

/// Carol may not read Threads.
fn carol_reads_nothing() -> Value {
	json!({"id":"carol-reads-nothing","effect":"deny","subjects":{"ids":["carol"]},
		"actions":["thread.read"],"resources":{"kinds":["*"]}})
}

/// The receiver's Run is admitted and starts on the second Node, then stops
/// for a reason the system states. A Run admitted by a Remote Grant is judged
/// by the strictest Data Protection policy, because the receipt does not
/// publish the source Tenant's current policy. That policy forbids Keyless
/// endpoints (#961), so the fixture's Keyless model endpoint is refused. The
/// refusal is legitimate; delegation itself worked (#751, item 17).
fn stops_at_data_protection(receiver: &Run) {
	assert_eq!(receiver.phase().as_str(), "FAILED", "{:?}", receiver.causes);
	assert!(
		receiver
			.causes
			.end_detail()
			.is_some_and(|error| error.contains("forbids Keyless endpoints")),
		"{:?}",
		receiver.causes
	);
}

/// How many Agents of the second Node the Run recorded as read dependencies.
async fn recorded_remote_reads(f: &Federation, run: Uuid) -> i64 {
	sqlx::query_scalar("SELECT COUNT(*) FROM authorization_run_remote_reads WHERE run_id = $1")
		.bind(run)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// A Task whose producer discovered an Agent on another Node of the Tenant is
/// readable by the person who owns it, and a Run that did not discover is too.
/// Before the Store held the in-process handlers both Task reads answered 403.
#[rstest::rstest]
#[tokio::test]
async fn outputs_of_a_run_that_discovered_an_agent_on_another_node_are_readable(
	#[future(awt)] provider: Provider,
) {
	provider.script.delegate.lock().unwrap().clone_from(&false);
	let world = world(provider).await;
	let coordinator = world.run_coordinator(WITHOUT_DELEGATION).await;
	assert!(
		recorded_remote_reads(&world.f, coordinator.id).await > 0,
		"the Run recorded its discovery on the second Node"
	);
	let child = world.handed_over().await;
	for path in [
		format!("/api/tasks/{}/executions", child.id),
		format!("/api/executions/{}", coordinator.id),
	] {
		let (status, body) = world.get(&path).await;
		assert_eq!(status, 200, "{path}: {body}");
	}
	// The listing includes the Task the Run created.
	let (status, tasks) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{tasks}");
	assert!(listed(&tasks, child.id), "{tasks}");
	// The Task Alice created herself has no such producer.
	let (status, body) = world
		.get(&format!("/api/tasks/{}/executions", world.task))
		.await;
	assert_eq!(status, 200, "{body}");
	world.close().await;
}

/// Withdrawing the Agent's approval on the other Node governs its use, not reads
/// of what a Run already produced with it, so the reads stay 200 (#769).
#[rstest::rstest]
#[tokio::test]
async fn a_withdrawn_approval_on_the_other_node_hides_nothing(#[future(awt)] provider: Provider) {
	*provider.script.delegate.lock().unwrap() = false;
	let world = world(provider).await;
	let coordinator = world.run_coordinator(WITHOUT_DELEGATION).await;
	let child = world.handed_over().await;
	let path = format!("/api/tasks/{}/executions", child.id);
	let run = format!("/api/executions/{}", coordinator.id);
	let (status, body) = world.get(&path).await;
	assert_eq!(status, 200, "{body}");
	let authorization = aidash_server::authorization::Authorization {
		pool: world.f.store.pool.clone(),
	};
	let reference = aidash_domain::registry::EntityRef {
		id: "sibling-agent".into(),
		version: "1.0.0".into(),
	};
	let binding = aidash_server::database::test_root(async |outside| {
		authorization
			.catalog(outside, "acme", &world.sibling.node)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|binding| binding.entry_id == reference.id)
	.expect("the approval exists");
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&world.sibling.node,
				&reference,
				binding.revision,
				false,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	for path in [&path, &run] {
		let (status, body) = world.get(path).await;
		assert_eq!(status, 200, "{path}: {body}");
	}
	world.close().await;
}

/// A person's `POST /api/tasks/{id}/delegate` to the other Node creates the
/// Remote Grant, and the Run starts and finishes there.
#[rstest::rstest]
#[tokio::test]
async fn a_person_delegates_a_task_whose_producer_discovered_the_agent(
	#[future(awt)] provider: Provider,
) {
	*provider.script.delegate.lock().unwrap() = false;
	let world = world(provider).await;
	world.run_coordinator(WITHOUT_DELEGATION).await;
	let child = world.handed_over().await;
	let (status, body) = common::post(
		&world.app,
		&world.token,
		&format!("/api/tasks/{}/delegate", child.id),
		json!({"node_id":world.sibling.to_string(),"agent":{"id":"sibling-agent","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let grants: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM authorization_remote_grants WHERE task_id = $1 AND node_id = $2",
	)
	.bind(child.id)
	.bind(world.sibling.to_string())
	.fetch_one(world.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(grants, 1);
	let receiver = world.receiver().await;
	stops_at_data_protection(&receiver);
	world.close().await;
}

/// The Agent hands the Task over itself, `task_delegate` runs through to a
/// completed Run on the receiver, and the Run that delegated stays readable.
#[rstest::rstest]
#[tokio::test]
async fn an_agent_delegates_to_the_node_it_discovered_the_agent_on(
	#[future(awt)] provider: Provider,
) {
	let world = world(provider).await;
	let coordinator = world.run_coordinator(WITH_DELEGATION).await;
	let (status, details) = world
		.get(&format!("/api/executions/{}", coordinator.id))
		.await;
	assert_eq!(status, 200, "{details}");
	let delegation = details["invocations"]
		.as_array()
		.unwrap()
		.iter()
		.find(|invocation| invocation["tool"] == "task_delegate")
		.unwrap_or_else(|| panic!("the Run called task_delegate: {details}"));
	assert_eq!(delegation["status"], "COMPLETED", "{delegation}");
	assert!(
		delegation["result"].get("error").is_none(),
		"the delegation was refused: {delegation}"
	);
	let receiver = world.receiver().await;
	stops_at_data_protection(&receiver);
	// The Run that delegated, and what it produced, read the same way at Home.
	let child = world.handed_over().await;
	for path in [
		format!("/api/tasks/{}/executions", child.id),
		format!("/api/executions/{}", coordinator.id),
	] {
		let (status, body) = world.get(&path).await;
		assert_eq!(status, 200, "{path}: {body}");
	}
	// The Run on the other Node is a remote admission of the Home's grant. Its
	// own view is a separate question from the outputs of the Run that
	// delegated: the person is refused it today, with no Node blamed.
	let (status, body) = world.get(&format!("/api/executions/{}", receiver.id)).await;
	assert_eq!(status, 403, "{body}");
	assert_ne!(body["code"], "node_unreachable", "{body}");
	world.close().await;
}

/// Serves the application from a pool of `connections`, rebuilding it. With one
/// connection a reader holds the pool for its own authority, so the peer it
/// asks cannot get a connection within a second and does not answer. The
/// original pool is returned so that peers can answer again.
async fn limit_pool(world: &mut World, connections: u32) -> aidash_server::database::native::Pool {
	limit_pool_waiting(world, connections, Duration::from_secs(1)).await
}

/// [`limit_pool`] where a connection is waited for up to `acquire`.
async fn limit_pool_waiting(
	world: &mut World,
	connections: u32,
	acquire: Duration,
) -> aidash_server::database::native::Pool {
	let small = world
		.f
		.store
		.pool
		.options()
		.clone()
		.max_connections(connections)
		.min_connections(0)
		.acquire_timeout(acquire)
		.connect_with(world.f.store.pool.connect_options().as_ref().clone())
		.await
		.unwrap();
	let original = std::mem::replace(&mut world.f.store.pool, small.into());
	world.app = common::application_with_settings(
		world.f.clone(),
		aidash_server::http::Settings {
			auth_burst: 10000,
			..Default::default()
		},
	)
	.await;
	original
}

/// A second Node that does not answer leaves a read of what a Run found there
/// decided here (#769): the single read and the list answer, and a reader who may
/// not discover that Node is still refused, naming nothing.
#[rstest::rstest]
#[tokio::test]
async fn a_silent_node_of_the_tenant_leaves_the_read_decided_here(
	#[future(awt)] provider: Provider,
) {
	*provider.script.delegate.lock().unwrap() = false;
	let mut world = world(provider).await;
	world.run_coordinator(WITHOUT_DELEGATION).await;
	let child = world.handed_over().await;
	add_policies(&world, &["bob"], vec![bob_cannot_discover()]).await;
	let bob = subject_credential(&world.f.store, "acme", "bob").await;
	let single = format!("/api/tasks/{}/executions", child.id);

	let original = limit_pool(&mut world, 1).await;
	let (status, body) = world.get(&single).await;
	assert_eq!(status, 200, "{body}");
	let (status, tasks) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{tasks}");
	assert!(listed(&tasks, child.id), "{tasks}");
	let (status, body) = common::get(&world.app, &bob, &single).await;
	assert_eq!(status, 403, "{body}");
	assert_ne!(body["code"], "node_unreachable", "{body}");
	restore_pool(&mut world, original).await;

	let (status, body) = world.get(&single).await;
	assert_eq!(status, 200, "{body}");
	world.close().await;
}

/// With a pool too small for the nested checks, every read still ends, none
/// hangs, and the pool serves the next read (#751, item 12). The pool gives up
/// after 3 s here, before the 10 s limit on a check can matter; that limit is
/// fixed by `a_check_ends_at_the_ten_second_limit_not_at_the_pools`.
#[rstest::rstest]
#[tokio::test]
async fn reads_on_a_saturated_pool_end_within_the_limit(#[future(awt)] provider: Provider) {
	*provider.script.delegate.lock().unwrap() = false;
	let mut world = world(provider).await;
	world.run_coordinator(WITHOUT_DELEGATION).await;
	let child = world.handed_over().await;
	// Two connections for four readers: each holds one for its own
	// authority, so the checks they open compete for the rest. The Registry
	// the in-process handlers hold keeps the original pool.
	let small = world
		.f
		.store
		.pool
		.options()
		.clone()
		.max_connections(2)
		.min_connections(0)
		.acquire_timeout(Duration::from_secs(3))
		.connect_with(world.f.store.pool.connect_options().as_ref().clone())
		.await
		.unwrap();
	world.f.store.pool = small.clone().into();
	world.app = common::application_with_settings(
		world.f.clone(),
		aidash_server::http::Settings {
			auth_burst: 10000,
			..Default::default()
		},
	)
	.await;
	let path = format!("/api/tasks/{}/executions", child.id);
	let started = std::time::Instant::now();
	let answers = tokio::time::timeout(
		Duration::from_secs(60),
		futures_util::future::join_all((0..4).map(|_| world.get(&path))),
	)
	.await
	.expect("reads must not hang on pool capacity");
	for (status, body) in &answers {
		assert!(
			matches!(*status, 200 | 500 | 503),
			"a read ends with an answer or an error, never silence: {status} {body}"
		);
	}
	assert!(started.elapsed() < Duration::from_secs(60));
	// The pool recovers: once the abandoned checks release their connections, a
	// lone read confirms again.
	let recovering = std::time::Instant::now();
	let mut recovered = (0, Value::Null);
	while recovering.elapsed() < Duration::from_secs(30) {
		recovered = world.get(&path).await;
		if recovered.0 == 200 {
			break;
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
	assert_eq!(recovered.0, 200, "{}", recovered.1);
	let probe: i32 = sqlx::query_scalar("SELECT 1")
		.fetch_one(&small)
		.await
		.unwrap();
	assert_eq!(probe, 1);
	world.close().await;
}

/// What a Tenant Administrator gets once the Node a Run discovered an Agent on
/// is deleted (#751, item 18). Since #769 the read is decided here, so deleting
/// that Node hides nothing.
#[rstest::rstest]
#[tokio::test]
async fn deleting_the_discovered_node_hides_nothing(#[future(awt)] provider: Provider) {
	*provider.script.delegate.lock().unwrap() = false;
	let world = world(provider).await;
	world.run_coordinator(WITHOUT_DELEGATION).await;
	let child = world.handed_over().await;
	let path = format!("/api/tasks/{}/executions", child.id);
	let (status, body) = world.get(&path).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = administer_node(
		&world.f,
		"acme",
		&format!("/api/tenants/acme/nodes/{}/deletion", world.sibling.node),
		json!({"confirmation":world.sibling.node}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = world.get(&path).await;
	assert_eq!(status, 200, "{body}");
	let (status, tasks) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{tasks}");
	assert!(listed(&tasks, child.id), "{tasks}");
	world.close().await;
}

/// Opening a Run's live inference stream while the second Node is silent: what the
/// Run read there is decided here (#769), so the stream opens. A reader who may not
/// discover that Node, and one who may not read Threads, stay `403` naming no Node.
#[rstest::rstest]
#[tokio::test]
async fn opening_a_run_stream_while_a_node_is_silent_opens_and_a_refusal_stays(
	#[future(awt)] provider: Provider,
) {
	*provider.script.delegate.lock().unwrap() = false;
	let mut world = world(provider).await;
	let coordinator = world.run_coordinator(WITHOUT_DELEGATION).await;
	add_policies(
		&world,
		&["bob", "carol"],
		vec![bob_cannot_discover(), carol_reads_nothing()],
	)
	.await;
	let bob = subject_credential(&world.f.store, "acme", "bob").await;
	let carol = subject_credential(&world.f.store, "acme", "carol").await;
	let path = format!("/api/executions/{}/inference/stream", coordinator.id);
	let original = limit_pool(&mut world, 1).await;
	let response = world
		.app
		.clone()
		.native_oneshot(
			http::Request::get(path.clone())
				.header("authorization", format!("Bearer {}", world.token))
				.body(bytes::Bytes::new())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(response.status, 200);
	drop(response);
	for credential in [&bob, &carol] {
		// A stream opened by mistake stays open for an hour, so a refusal that does not come fails here.
		let (status, body) = tokio::time::timeout(
			Duration::from_secs(60),
			common::get(&world.app, credential, &path),
		)
		.await
		.expect("the reader must be refused, but a stream opened");
		assert_eq!(status, 403, "{body}");
		assert_ne!(body["code"], "node_unreachable", "{body}");
	}
	restore_pool(&mut world, original).await;
	world.close().await;
}

/// Entries of `unconfirmed` for one kind, as `(node, thread, count)`.
fn unconfirmed_of(body: &Value, kind: &str) -> Vec<(String, String, u64)> {
	body["unconfirmed"]
		.as_array()
		.unwrap_or_else(|| panic!("`unconfirmed` is always present: {body}"))
		.iter()
		.filter(|entry| entry["kind"] == kind)
		.map(|entry| {
			(
				entry["node"].as_str().unwrap().to_owned(),
				entry["thread_id"].as_str().unwrap().to_owned(),
				entry["count"].as_u64().unwrap(),
			)
		})
		.collect()
}

/// Bob may read the Thread but may not discover Nodes (#770, decision 4).
async fn credential_without_discovery(world: &World) -> String {
	let (status, current) = request(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"GET",
		"/api/authorization/acme",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{current}");
	let mut bundle = current["bundle"].clone();
	bundle["subjects"]["bob"] = json!({"kind":"user"});
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"bob-cannot-discover","effect":"deny","subjects":{"ids":["bob"]},
		"actions":["federation.discover"],"resources":{"kinds":["node"]}
	}));
	let (status, body) = request(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":current["revision"],"bundle":bundle}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	subject_credential(&world.f.store, "acme", "bob").await
}

/// Produce and read a real remote message under an explicitly disclosed Home context.
async fn establish_delegated_read(world: &World, created: usize) -> Task {
	world
		.f
		.store
		.keyless
		.declare_hosted_origin_of(&world.model_server.url)
		.unwrap();
	world.run_coordinator(3).await;
	// Prepare the explicitly disclosed Home context before the tool delegates;
	// the ordinary delegation route reuses a matching prepared grant.
	let delegated = world.handed_over().await;
	let (status, prepared) = request(&world.app, &world.token, "POST", &format!("/api/tasks/{}/remote-grants", delegated.id), json!({"id":Uuid::new_v4(),"node_id":world.sibling,"agent":{"id":"sibling-agent","version":"1.0.0"},"ttl_seconds":3600,"semantic":{"mode":"required_home","embedding":{"id":"home-embedding","version":"1.0.0"}}})).await;
	assert_eq!(status, 200, "{prepared}");
	world.advance_coordinator(4).await;
	let receiver = world.receiver().await;
	assert_eq!(
		receiver.phase().as_str(),
		"COMPLETED",
		"{:?}",
		receiver.causes
	);
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, JoinType, PostgresQueryBuilder, Query, QueryStatementBuilder,
		TableRef,
	};
	let query = Query::select()
		.column((Alias::new("t"), Alias::new("revision")))
		.column((Alias::new("e"), Alias::new("task_revision")))
		.column((Alias::new("e"), Alias::new("grant_id")))
		.from_as(Alias::new("tasks"), Alias::new("t"))
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(
				Alias::new("authorization_remote_execution"),
				Alias::new("e"),
			),
			Expr::col((Alias::new("e"), Alias::new("task_id")))
				.equals((Alias::new("t"), Alias::new("id"))),
		)
		.and_where(Expr::col((Alias::new("t"), Alias::new("id"))).eq(Expr::value(delegated.id)))
		.to_string(PostgresQueryBuilder);
	let revisions: (i64, i64, Uuid) = sqlx::query_as(&query)
		.fetch_one(world.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		revisions.0, revisions.1,
		"the completed Task stays bound to its grant: {revisions:?}"
	);
	assert_eq!(
		json!(revisions.2),
		prepared["id"],
		"delegation must reuse the prepared RequiredHome grant, including for a fixed-model Agent"
	);
	let remote_outputs: Vec<(String, Uuid)> = sqlx::query_as(
		"SELECT resource_kind, resource_id FROM authorization_remote_outputs WHERE thread_id = $1",
	)
	.bind(receiver.thread_id)
	.fetch_all(world.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let message = remote_outputs
		.iter()
		.find_map(|(kind, id)| (kind == "message").then_some(*id))
		.expect("the receiver recorded a remote message output");
	*world.script.result_message.lock().unwrap() = Some(message);
	world
		.script
		.child_completed
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let coordinator = world.advance_coordinator(created + 6).await;
	let (status, details) = world
		.get(&format!("/api/executions/{}", coordinator.id))
		.await;
	assert_eq!(status, 200, "{details}");
	let read = details["invocations"]
		.as_array()
		.unwrap()
		.iter()
		.find(|invocation| invocation["tool"] == "thread_read")
		.expect("the coordinator read the delegated message");
	assert_eq!(read["status"], "COMPLETED", "{read}");
	assert!(read["result"].get("error").is_none(), "{read}");
	let payload = aidash_domain::agent_result::payload(&read["result"]);
	let observed: Value = serde_json::from_str(payload["content"].as_str().unwrap()).unwrap();
	assert_eq!(observed["content"], "Done", "{read}");
	assert_eq!(observed["id"], message.to_string(), "{read}");
	let reads: Vec<(String, Uuid)> = sqlx::query_as(
		"SELECT resource_kind, resource_id FROM authorization_run_reads WHERE run_id = $1",
	)
	.bind(coordinator.id)
	.fetch_all(world.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		reads
			.iter()
			.any(|(kind, id)| kind == "message" && *id == message),
		"read={read}, reads={reads:?}"
	);
	delegated
}

/// Count failed requests to the sibling while the one-connection pool keeps
/// it silent. Driving the native router keeps server-side events in the
/// request's scoped subscriber.
async fn read_with_peer_attempts(world: &World, path: &str) -> ((u16, Value), usize) {
	use futures_util::StreamExt as _;
	use tracing::instrument::WithSubscriber as _;

	struct PeerLog(Arc<Mutex<Vec<u8>>>);

	impl std::io::Write for PeerLog {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(bytes);
			Ok(bytes.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	let log = Arc::new(Mutex::new(Vec::new()));
	let writer = log.clone();
	let subscriber = tracing_subscriber::fmt()
		.with_max_level(tracing::Level::WARN)
		.with_ansi(false)
		.with_writer(move || PeerLog(writer.clone()))
		.finish();
	let request = http::Request::get(path)
		.header("authorization", format!("Bearer {}", world.token))
		.body(bytes::Bytes::new())
		.unwrap();
	let response = async {
		let mut response = world.app.clone().native_oneshot(request).await.unwrap();
		let status = response.status.as_u16();
		// The native router can return finite JSON in its response stream.
		let body = if let Some(mut stream) = response.take_stream_body() {
			let mut body = bytes::BytesMut::new();
			while let Some(chunk) = stream.next().await {
				body.extend_from_slice(&chunk.unwrap());
			}
			body.freeze()
		} else {
			response.body
		};
		(status, serde_json::from_slice(&body).unwrap())
	}
	.with_subscriber(subscriber)
	.await;
	let log = log.lock().unwrap();
	let node = format!("node={}", world.sibling);
	let attempts = String::from_utf8_lossy(&log)
		.lines()
		.filter(|line| line.contains("a Node did not answer a check") && line.contains(&node))
		.count();
	(response, attempts)
}

/// A Run that delegated to the second Node and then created Tasks follows the
/// delegated Run's results. Those Tasks and the RequiredHome delegated Task
/// need the Node's answer, so while it is silent they are each counted once
/// and other rows are not (#770, decisions 1-3). A reader who may not discover the Node
/// sees neither an entry nor those rows, and a single read still asks while a
/// second list does not wait. The Tasks return once the Node answers.
#[rstest::rstest]
#[tokio::test]
async fn a_list_counts_the_tasks_that_follow_a_delegated_run_under_the_silent_node_and_a_reader_without_discovery_sees_no_entry(
	#[future(awt)] provider: Provider,
) {
	// The Agent delegates its first Task, then creates three more.
	provider
		.script
		.tasks
		.store(4, std::sync::atomic::Ordering::SeqCst);
	provider
		.script
		.read_delegated
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let mut world = world(provider).await;
	let delegated = establish_delegated_read(&world, 4).await;
	let children = world.all_handed_over().await;
	assert_eq!(children.len(), 4);
	let thread = children[0].thread_id.to_string();
	let bob = credential_without_discovery(&world).await;
	// Arrange: every Node answers, so nothing is left out.
	let (status, tasks) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{tasks}");
	assert_eq!(tasks["unconfirmed"], json!([]), "{tasks}");
	assert!(children.iter().all(|child| listed(&tasks, child.id)));

	// Act: the second Node stops answering.
	let original = limit_pool(&mut world, 1).await;
	let ((status, tasks), attempts) = read_with_peer_attempts(&world, "/api/tasks").await;
	// Assert: the Tasks that need the Node are left out and counted under it,
	// the rest stay, and every missing row is counted.
	assert_eq!(status, 200, "{tasks}");
	// The first list waits for the silent Node, which the second must not.
	assert_eq!(attempts, 1, "the first list asks the silent Node once");
	let hidden: Vec<_> = children
		.iter()
		.filter(|child| !listed(&tasks, child.id))
		.collect();
	assert_eq!(
		hidden.len(),
		4,
		"the delegated Task and three following Tasks are left out: {tasks}"
	);
	assert!(
		hidden.iter().any(|child| child.id == delegated.id),
		"{tasks}"
	);
	assert_eq!(
		hidden
			.iter()
			.filter(|child| child.id != delegated.id)
			.count(),
		3,
		"{tasks}"
	);
	assert!(listed(&tasks, world.task), "{tasks}");
	let expected = vec![(
		world.sibling.to_string(),
		thread.clone(),
		hidden.len() as u64,
	)];
	assert_eq!(unconfirmed_of(&tasks, "task"), expected, "{tasks}");
	// Read again before the slower reads below can outlast the 30 s memory
	// (#1006). Count peer attempts independently of the list's duration.
	let ((status, tasks), attempts) = read_with_peer_attempts(&world, "/api/tasks").await;
	assert_eq!(status, 200, "{tasks}");
	assert_eq!(unconfirmed_of(&tasks, "task"), expected, "{tasks}");
	assert_eq!(attempts, 0, "the second list remembers the silent Node");
	let single = format!("/api/tasks/{}/executions", hidden[0].id);
	// The same Node is named in the state and the Thread.
	let (status, state) = world.get("/api/state").await;
	assert_eq!(status, 200, "{state}");
	assert_eq!(unconfirmed_of(&state, "task"), expected, "{state}");
	let (status, snapshot) = world.get(&format!("/api/threads/{thread}")).await;
	assert_eq!(status, 200, "{snapshot}");
	assert_eq!(unconfirmed_of(&snapshot, "task"), expected, "{snapshot}");
	// The events of the missing rows are counted under the same Node.
	let (status, events) = world.get(&format!("/api/events?thread_id={thread}")).await;
	assert_eq!(status, 200, "{events}");
	let counted: u64 = unconfirmed_of(&events, "event")
		.iter()
		.map(|(node, ws, count)| {
			assert_eq!(
				(node, ws),
				(&world.sibling.to_string(), &thread),
				"{events}"
			);
			*count
		})
		.sum();
	assert!(
		counted > 0,
		"the events of the missing Tasks are counted: {events}"
	);
	// A reader who may not discover the Node learns nothing about it.
	let (status, tasks_bob) = request(&world.app, &bob, "GET", "/api/tasks", Value::Null).await;
	assert_eq!(status, 200, "{tasks_bob}");
	assert_eq!(tasks_bob["unconfirmed"], json!([]), "{tasks_bob}");
	assert!(hidden.iter().all(|child| !listed(&tasks_bob, child.id)));
	// A single read still asks the Node, whatever the lists remember.
	let ((status, body), attempts) = read_with_peer_attempts(&world, &single).await;
	assert_eq!(status, 503, "{body}");
	assert_eq!(body["code"], "node_unreachable", "{body}");
	assert_eq!(attempts, 1, "a single read asks the Node");

	// The Node answers again. A single read asks and clears what the lists
	// remembered, so the Tasks return and the count goes.
	world.f.store.pool = original;
	world.app = common::application_with_settings(
		world.f.clone(),
		aidash_server::http::Settings {
			auth_burst: 10000,
			..Default::default()
		},
	)
	.await;
	let (status, body) = world.get(&single).await;
	assert_eq!(status, 200, "{body}");
	let (status, tasks) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{tasks}");
	assert_eq!(tasks["unconfirmed"], json!([]), "{tasks}");
	assert!(children.iter().all(|child| listed(&tasks, child.id)));
	world.close().await;
}

/// A reader who may discover the Node but is refused `run.read` sees no Run
/// entry and no Human Request entry for the Runs a silent Node holds back: a
/// row counts only if every other check for this reader passed (#770,
/// decisions 3 and 4).
#[rstest::rstest]
#[tokio::test]
async fn a_reader_refused_run_read_is_told_of_no_unconfirmed_run(
	#[future(awt)] provider: Provider,
) {
	provider
		.script
		.tasks
		.store(3, std::sync::atomic::Ordering::SeqCst);
	provider
		.script
		.read_delegated
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let mut world = world(provider).await;
	establish_delegated_read(&world, 3).await;
	// Carol may read and discover, but not read Runs.
	let (status, current) = request(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"GET",
		"/api/authorization/acme",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{current}");
	let mut bundle = current["bundle"].clone();
	bundle["subjects"]["carol"] = json!({"kind":"user"});
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"carol-reads-no-runs","effect":"deny","subjects":{"ids":["carol"]},
		"actions":["run.read"],"resources":{"kinds":["*"]}
	}));
	let (status, body) = request(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":current["revision"],"bundle":bundle}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let carol = subject_credential(&world.f.store, "acme", "carol").await;
	let _original = limit_pool(&mut world, 1).await;
	let (status, alice) = world.get("/api/state").await;
	assert_eq!(status, 200, "{alice}");
	assert!(
		!unconfirmed_of(&alice, "run").is_empty(),
		"the person who may read Runs is told of the Run the Node holds back: {alice}"
	);
	let (status, carol_state) = request(&world.app, &carol, "GET", "/api/state", Value::Null).await;
	assert_eq!(status, 200, "{carol_state}");
	assert!(
		unconfirmed_of(&carol_state, "run").is_empty(),
		"{carol_state}"
	);
	assert!(
		unconfirmed_of(&carol_state, "human_request").is_empty(),
		"{carol_state}"
	);
	world.close().await;
}

/// A real refusal of the Run's root subject remains a refusal when the peer
/// subsequently stops answering: none of the refused Tasks is counted.
#[rstest::rstest]
#[tokio::test]
async fn a_task_the_other_node_refuses_is_not_counted(#[future(awt)] provider: Provider) {
	provider
		.script
		.tasks
		.store(2, std::sync::atomic::Ordering::SeqCst);
	provider
		.script
		.read_delegated
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let mut world = world(provider).await;
	establish_delegated_read(&world, 2).await;
	let children = world.all_handed_over().await;
	assert_eq!(children.len(), 2);
	let (status, current) = request(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"GET",
		"/api/authorization/acme",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{current}");
	let mut bundle = current["bundle"].clone();
	bundle["subjects"]["bob"] = json!({"kind":"user"});
	let (status, body) = request(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":current["revision"],"bundle":bundle}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let bob = subject_credential(&world.f.store, "acme", "bob").await;
	let (status, before) = request(&world.app, &bob, "GET", "/api/tasks", Value::Null).await;
	assert_eq!(status, 200, "{before}");
	assert!(
		children.iter().all(|child| listed(&before, child.id)),
		"{before}"
	);
	// The receiver's Catalog Approval is independently checked on that Node.
	let authorization = aidash_server::authorization::Authorization {
		pool: world.f.store.pool.clone(),
	};
	let reference = aidash_domain::registry::EntityRef {
		id: "sibling-agent".into(),
		version: "1.0.0".into(),
	};
	let binding = aidash_server::database::test_root(async |outside| {
		authorization
			.catalog(outside, "acme", &world.sibling.node)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|entry| entry.entry_id == reference.id)
	.unwrap();
	let revoked =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			authorization
				.set_catalog(
					outside,
					"acme",
					&world.sibling.node,
					&reference,
					binding.revision,
					false,
					"deployment_administrator",
				)
				.await
		}))
		.await
		.unwrap();
	let (status, refused_by_peer) =
		request(&world.app, &bob, "GET", "/api/tasks", Value::Null).await;
	assert_eq!(status, 200, "{refused_by_peer}");
	assert!(
		children
			.iter()
			.all(|child| !listed(&refused_by_peer, child.id)),
		"{refused_by_peer}"
	);
	assert_eq!(
		refused_by_peer["unconfirmed"],
		json!([]),
		"{refused_by_peer}"
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&world.sibling.node,
				&reference,
				revoked.revision,
				true,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	let (status, current) = request(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"GET",
		"/api/authorization/acme",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{current}");
	let mut bundle = current["bundle"].clone();
	bundle["subjects"]["alice"]["enabled"] = json!(false);
	let (status, body) = request(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":current["revision"],"bundle":bundle}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, refused) = request(&world.app, &bob, "GET", "/api/tasks", Value::Null).await;
	assert_eq!(status, 200, "{refused}");
	assert!(
		children.iter().all(|child| !listed(&refused, child.id)),
		"{refused}"
	);
	assert_eq!(refused["unconfirmed"], json!([]), "{refused}");
	let _original = limit_pool(&mut world, 1).await;
	let (status, silent) = request(&world.app, &bob, "GET", "/api/tasks", Value::Null).await;
	assert_eq!(status, 200, "{silent}");
	assert!(
		children.iter().all(|child| !listed(&silent, child.id)),
		"{silent}"
	);
	assert_eq!(silent["unconfirmed"], json!([]), "{silent}");
	world.close().await;
}

/// Closing the receiver Node revokes disclosure for a RequiredHome admission.
#[rstest::rstest]
#[tokio::test]
async fn closing_a_required_home_receiver_withholds_its_outputs(#[future(awt)] provider: Provider) {
	provider
		.script
		.tasks
		.store(2, std::sync::atomic::Ordering::SeqCst);
	provider
		.script
		.read_delegated
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let world = world(provider).await;
	establish_delegated_read(&world, 2).await;
	let children = world.all_handed_over().await;
	assert_eq!(children.len(), 2);
	let (status, before) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{before}");
	assert!(
		children.iter().all(|child| listed(&before, child.id)),
		"{before}"
	);
	let (status, body) = administer_node(
		&world.f,
		"acme",
		&format!("/api/tenants/acme/nodes/{}/deletion", world.sibling.node),
		json!({"confirmation":world.sibling.node}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, after) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{after}");
	assert!(
		children.iter().all(|child| !listed(&after, child.id)),
		"{after}"
	);
	assert_eq!(after["unconfirmed"], json!([]), "{after}");
	world.close().await;
}

/// A same-Tenant admission on another Node of this Deployment carries no Peer
/// Mapping: it reads only for the subject that began its chain. With any other
/// first subject the outputs are withheld as a refusal, not counted, and they
/// return once the chain names that subject again.
#[rstest::rstest]
#[tokio::test]
async fn a_same_tenant_admission_reads_only_for_the_subject_that_began_it(
	#[future(awt)] provider: Provider,
) {
	provider
		.script
		.tasks
		.store(2, std::sync::atomic::Ordering::SeqCst);
	provider
		.script
		.read_delegated
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let world = world(provider).await;
	establish_delegated_read(&world, 2).await;
	let children = world.all_handed_over().await;
	assert_eq!(children.len(), 2);
	let (status, before) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{before}");
	assert!(
		children.iter().all(|child| listed(&before, child.id)),
		"{before}"
	);
	// Another subject now heads the chain of every admission of the Tenant.
	let original: Vec<(Uuid, String)> = sqlx::query_as(
		"UPDATE authorization_remote_admissions a SET subject_chain[1] = 'mallory' \
		 FROM authorization_remote_admissions o WHERE a.id = o.id AND a.tenant = 'acme' \
		 RETURNING a.id, o.subject_chain[1]",
	)
	.fetch_all(world.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(!original.is_empty(), "the delegation admitted a Run");
	let (status, after) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{after}");
	assert!(
		children.iter().all(|child| !listed(&after, child.id)),
		"{after}"
	);
	assert_eq!(after["unconfirmed"], json!([]), "{after}");
	for (id, subject) in &original {
		sqlx::query(
			"UPDATE authorization_remote_admissions SET subject_chain[1] = $2 WHERE id = $1",
		)
		.bind(id)
		.bind(subject)
		.execute(world.f.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	let (status, restored) = world.get("/api/tasks").await;
	assert_eq!(status, 200, "{restored}");
	assert!(
		children.iter().all(|child| listed(&restored, child.id)),
		"{restored}"
	);
	world.close().await;
}

/// Serves the application from `pool` again, once the Node answers.
async fn restore_pool(world: &mut World, pool: aidash_server::database::native::Pool) {
	world.f.store.pool = pool;
	world.app = common::application_with_settings(
		world.f.clone(),
		aidash_server::http::Settings {
			auth_burst: 10000,
			..Default::default()
		},
	)
	.await;
}

/// A generation request for the Task the coordinator created, approved and
/// queued: its requester's view of that Task depends on a Run that read on
/// the second Node.
async fn queued_generation(world: &World) -> Uuid {
	let child = world.handed_over().await;
	let (_, mut template) =
		common::get(&world.app, &world.token, "/api/registry/research/1.0.0").await;
	template["id"] = json!("research-template");
	template["capabilities"] = json!(["special.research"]);
	let spec = json!({"enabled":true,"template":template,"permissions":{"roles":[],"groups":[],"attributes":{"team":"research"}},"approval_required":true,"limits":{"max_agents":4,"max_concurrent":2,"max_depth":2,"lifetime_seconds":3600}});
	let (status, body) = common::post(
		&world.app,
		&world.token,
		"/api/generation/acme/policies/research",
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, assigned) = common::post(&world.app, &world.token, &format!("/api/generation/acme/tasks/{}/assign", child.id), json!({"policy_id":"research","reason":"specialist for a Task another Node's Agent was found for"}))
	.await;
	assert_eq!(status, 200, "{assigned}");
	let id: Uuid = assigned["generation"]["id"]
		.as_str()
		.unwrap()
		.parse()
		.unwrap();
	let (status, approved) = common::post(
		&world.app,
		&world.token,
		&format!("/api/generation/acme/requests/{id}/control"),
		json!({"action":"approve","reason":"reviewed definition"}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	assert_eq!(approved["status"], "QUEUED");
	id
}

async fn generation_status(world: &World, id: Uuid) -> String {
	sqlx::query_scalar("SELECT status FROM generation_requests WHERE id = $1")
		.bind(id)
		.fetch_one(world.f.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// A queued generation request is activated under the exclusive lock. Its Task's
/// Read dependency on the second Node is decided here (#769), so it activates while
/// that Node is silent; afterwards a refusal to stop it is final and names no Node.
#[rstest::rstest]
#[tokio::test]
async fn a_queued_generation_request_activates_while_a_node_is_silent(
	#[future(awt)] provider: Provider,
) {
	*provider.script.delegate.lock().unwrap() = false;
	*provider.script.requirements.lock().unwrap() = json!({"capability":"special.research"});
	let mut world = world(provider).await;
	world.run_coordinator(WITHOUT_DELEGATION).await;
	let job = queued_generation(&world).await;
	let control = format!("/api/generation/acme/requests/{job}/control");
	add_policies(&world, &["carol"], vec![carol_reads_nothing()]).await;
	let carol = subject_credential(&world.f.store, "acme", "carol").await;

	let original = limit_pool(&mut world, 1).await;
	test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &world.f).await
	})
	.await
	.expect("a silent Node does not abandon the tick");
	assert_eq!(generation_status(&world, job).await, "ACTIVE");
	restore_pool(&mut world, original).await;

	let stop = json!({"action":"stop","reason":"changed my mind"});
	let (status, body) = common::post(&world.app, &carol, &control, stop.clone()).await;
	assert_eq!(status, 403, "{body}");
	assert_ne!(body["code"], "node_unreachable", "{body}");
	let (status, body) = common::post(&world.app, &world.token, &control, stop).await;
	assert_eq!(status, 200, "{body}");
	world.close().await;
}

/// A refusal at activation still writes `FAILED`: a requester who may no
/// longer read the Task is the admission denial it always was.
#[rstest::rstest]
#[tokio::test]
async fn a_real_refusal_at_activation_still_fails_the_request(#[future(awt)] provider: Provider) {
	*provider.script.delegate.lock().unwrap() = false;
	*provider.script.requirements.lock().unwrap() = json!({"capability":"special.research"});
	let world = world(provider).await;
	world.run_coordinator(WITHOUT_DELEGATION).await;
	let job = queued_generation(&world).await;
	let (status, current) = common::get(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"/api/authorization/acme",
	)
	.await;
	assert_eq!(status, 200, "{current}");
	let mut bundle = current["bundle"].clone();
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"alice-reads-no-thread","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["thread.read"],"resources":{"kinds":["*"]}
	}));
	let (status, body) = common::post(
		&world.app,
		&common::administrator_token(&world.f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":current["revision"],"bundle":bundle}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &world.f).await
	})
	.await
	.unwrap();
	assert_eq!(generation_status(&world, job).await, "FAILED");
	world.close().await;
}

/// #751 bounded a check of the second Node at 10 s so that a read did not wait for
/// the pool's 60 s (items 10 and 12). Since #769 that read asks no Node, so with a
/// pool that would make a peer wait 60 s it answers at once.
#[rstest::rstest]
#[tokio::test]
async fn a_read_decided_here_does_not_wait_for_a_silent_node(#[future(awt)] provider: Provider) {
	*provider.script.delegate.lock().unwrap() = false;
	let mut world = world(provider).await;
	world.run_coordinator(WITHOUT_DELEGATION).await;
	let child = world.handed_over().await;
	let path = format!("/api/tasks/{}/executions", child.id);
	let original = limit_pool_waiting(&mut world, 1, Duration::from_secs(60)).await;
	let started = std::time::Instant::now();
	let (status, body) = world.get(&path).await;
	let elapsed = started.elapsed();
	assert_eq!(status, 200, "{body}");
	assert!(
		elapsed < Duration::from_secs(9),
		"the read waited for a Node: {elapsed:?}"
	);
	restore_pool(&mut world, original).await;
	world.close().await;
}

/// A Run that was delegated and whose Node is then deleted. What the Run that
/// delegated produced is decided here (#769), so the Task it created and its own
/// view stay readable. The Run on the other Node stays refused at Home, and no
/// Node is blamed.
#[rstest::rstest]
#[tokio::test]
async fn deleting_the_delegated_node_hides_nothing_the_home_decides(
	#[future(awt)] provider: Provider,
) {
	let world = world(provider).await;
	let coordinator = world.run_coordinator(WITH_DELEGATION).await;
	let receiver = world.receiver().await;
	stops_at_data_protection(&receiver);
	let child = world.handed_over().await;
	let paths = [
		format!("/api/tasks/{}/executions", child.id),
		format!("/api/executions/{}", coordinator.id),
	];
	let (status, body) = administer_node(
		&world.f,
		"acme",
		&format!("/api/tenants/acme/nodes/{}/deletion", world.sibling.node),
		json!({"confirmation":world.sibling.node}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	for path in &paths {
		let (status, body) = world.get(path).await;
		assert_eq!(status, 200, "{path}: {body}");
	}
	let (status, body) = world.get(&format!("/api/executions/{}", receiver.id)).await;
	assert_eq!(status, 403, "{body}");
	assert_ne!(body["code"], "node_unreachable", "{body}");
	world.close().await;
}

/// Resuming a paused Run checks what it read again. Its read on the second Node is
/// decided here (#769), so a silent Node does not keep it paused.
#[rstest::rstest]
#[tokio::test]
async fn resuming_while_a_node_is_silent_resumes(#[future(awt)] provider: Provider) {
	*provider.script.delegate.lock().unwrap() = false;
	let mut world = world(provider).await;
	let run = world.run_coordinator(WITHOUT_DELEGATION).await;
	let control = format!("/api/executions/{}/control", run.id);
	let (status, body) = world_post(&world, &control, json!({"action":"pause"})).await;
	assert_eq!(status, 200, "{body}");
	let original = limit_pool(&mut world, 1).await;
	let (status, body) = world_post(&world, &control, json!({"action":"resume"})).await;
	assert_eq!(status, 200, "{body}");
	restore_pool(&mut world, original).await;
	assert_eq!(world.coordinator().await.control.as_str(), "ACTIVE");
	world.close().await;
}

async fn world_post(world: &World, path: &str, body: Value) -> (u16, Value) {
	common::post(&world.app, &world.token, path, body).await
}

/// #751 made the Node a reader asked run inside the reader's shared hold of the
/// distribution lock without requesting it again (decision 13). Since #769 the
/// read takes no catalog admission, so a writer holding that lock does not hold
/// the read up.
#[rstest::rstest]
#[tokio::test]
async fn a_read_does_not_wait_for_a_writer_holding_the_distribution_lock(
	#[future(awt)] provider: Provider,
) {
	*provider.script.delegate.lock().unwrap() = false;
	let world = world(provider).await;
	world.run_coordinator(WITHOUT_DELEGATION).await;
	let child = world.handed_over().await;
	let path = format!("/api/tasks/{}/executions", child.id);
	// The key is the one `marketplace::services::storage::lock` takes.
	let mut writer = world
		.f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::advisory_xact(
		writer.as_mut(),
		aidash_server::database::lock_order::LockResource::AdvisoryDistribution,
		aidash_server::database::lock_order::LockKey::Int(74_003_201),
		vec![reinhardt::query::Expr::value(74_003_201_i64).into()],
	)
	.await
	.unwrap();
	let started = std::time::Instant::now();
	let (status, body) = tokio::time::timeout(Duration::from_secs(30), world.get(&path))
		.await
		.expect("the read does not wait for the writer");
	let elapsed = started.elapsed();
	writer.commit().await.unwrap();
	assert_eq!(status, 200, "{body}");
	assert!(
		elapsed < Duration::from_secs(8),
		"the read waited for the writer: {elapsed:?}"
	);
	world.close().await;
}

/// A deny on `registry.read` for `sibling-agent`, written as for any definition of the Tenant.
fn alice_may_not_read_sibling_agent() -> Value {
	json!({"id":"no-definition","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["registry.read"],"resources":{"kinds":["agent"],"ids":["sibling-agent"]}})
}

/// A deny on `registry.read` for Agents found on the Node `node`.
fn alice_may_not_read_agents_found_on(id: &str, node: &str) -> Value {
	json!({"id":id,"effect":"deny","subjects":{"ids":["alice"]},
		"actions":["registry.read"],"resources":{"kinds":["agent"]},
		"condition":{"op":"eq","left":{"source":"resource","path":"/remote_node"},
			"right":{"source":"literal","value":node}}})
}

/// An Agent found on another Node of the Tenant is the Tenant's own definition,
/// so a deny on `registry.read` that names it hides the Run as for a local one
/// (#856, decisions 1 and 3).
#[rstest::rstest]
#[tokio::test]
async fn a_denied_registry_read_hides_a_run_that_found_the_agent_on_another_node(
	#[future(awt)] provider: Provider,
) {
	*provider.script.delegate.lock().unwrap() = false;
	let world = world(provider).await;
	let coordinator = world.run_coordinator(WITHOUT_DELEGATION).await;
	let run = format!("/api/executions/{}", coordinator.id);
	let (status, body) = world.get(&run).await;
	assert_eq!(status, 200, "{body}");

	add_policies(&world, &[], vec![alice_may_not_read_sibling_agent()]).await;
	let (status, body) = world.get(&run).await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(body["run_reads"], json!({"kind":"definition_not_readable"}));
	assert!(!body.to_string().contains("sibling-agent"), "{body}");
	world.close().await;
}

/// `remote_node` still singles out the Node an Agent was found on (#856, decision 2).
#[rstest::rstest]
#[tokio::test]
async fn a_remote_node_condition_hides_only_what_was_found_on_that_node(
	#[future(awt)] provider: Provider,
) {
	*provider.script.delegate.lock().unwrap() = false;
	let world = world(provider).await;
	let coordinator = world.run_coordinator(WITHOUT_DELEGATION).await;
	let run = format!("/api/executions/{}", coordinator.id);

	let elsewhere = world
		.f
		.config
		.deployment
		.node(NodeName::parse("quiet-heron-x2b7k9qa").unwrap())
		.to_string();
	add_policies(
		&world,
		&[],
		vec![alice_may_not_read_agents_found_on("elsewhere", &elsewhere)],
	)
	.await;
	let (status, body) = world.get(&run).await;
	assert_eq!(status, 200, "{body}");

	add_policies(
		&world,
		&[],
		vec![alice_may_not_read_agents_found_on(
			"sibling",
			&world.sibling.to_string(),
		)],
	)
	.await;
	let (status, body) = world.get(&run).await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(body["run_reads"], json!({"kind":"definition_not_readable"}));
	world.close().await;
}

/// Discovery names the Agent the same way, so the deny keeps it out of what a
/// person discovers (#856, decision 4).
#[rstest::rstest]
#[tokio::test]
async fn a_denied_registry_read_leaves_the_agent_out_of_discovery(
	#[future(awt)] provider: Provider,
) {
	let world = world(provider).await;
	let discover = || async {
		let (status, body) = request(
			&world.app,
			&world.token,
			"POST",
			"/api/discover",
			json!({"capability":"sibling.discovery"}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		body["agents"]
			.as_array()
			.unwrap_or_else(|| panic!("a list of Agents: {body}"))
			.iter()
			.any(|agent| agent["entity"]["id"] == "sibling-agent")
	};
	assert!(discover().await, "the second Node offers sibling-agent");
	add_policies(&world, &[], vec![alice_may_not_read_sibling_agent()]).await;
	assert!(!discover().await, "the deny keeps sibling-agent out");
	world.close().await;
}

/// A running Run that found the Agent stops at its next worker boundary once
/// its owner may no longer read it (#856).
#[rstest::rstest]
#[tokio::test]
async fn a_denied_registry_read_stops_a_running_run_that_found_the_agent(
	#[future(awt)] provider: Provider,
) {
	*provider.script.delegate.lock().unwrap() = false;
	let world = world(provider).await;
	// The discovery is saved once the next request is made.
	world.run_coordinator(2).await;
	add_policies(&world, &[], vec![alice_may_not_read_sibling_agent()]).await;
	let worker = Harness {
		federation: world.f.clone(),
	};
	let stopped = tokio::time::timeout(Duration::from_secs(120), async {
		loop {
			worker.worker_once().await.unwrap();
			let run = world.coordinator().await;
			assert!(
				world.script.stage.load(std::sync::atomic::Ordering::SeqCst) < WITHOUT_DELEGATION,
				"the coordinator went on: {:?}",
				run.phase()
			);
			if run.causes.current_wait.is_some()
				|| matches!(run.phase().as_str(), "FAILED" | "CANCELLED")
			{
				return run;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the coordinator stops");
	assert_ne!(
		stopped.phase().as_str(),
		"COMPLETED",
		"{:?}",
		stopped.causes
	);
	world.close().await;
}
