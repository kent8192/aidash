use super::*;
use crate::outside_tx::Within;
use crate::ports::registry::workbench::sandbox::{
	SandboxScope,
	dispatch::{PreparedRealRequest, RealDispatchRepository, RealDispatchScope},
	execution::ExecutionScope,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	provider::{ModelResponse, ToolCall},
	registry::{
		Entry,
		workbench::{
			profile::{RealToolRule, TestProfile},
			sandbox::{Fixture, FixtureStatus, TestSession},
		},
	},
};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use futures_util::future::BoxFuture;
use rstest::rstest;
use std::{
	collections::{BTreeMap, VecDeque},
	marker::PhantomData,
	sync::Mutex,
};
async fn simulate(execution: &Execution, session_id: Uuid, job: &Job) -> Result<TestOutcome> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::simulate(outside, execution, session_id, job).await,
	))
	.await
}

struct State {
	active: bool,
	commits: usize,
	begun: usize,
	reads: usize,
	approvals: usize,
	session: TestSession,
	finished: Option<TestOutcome>,
	order: Vec<&'static str>,
}
struct Repository {
	entry: Entry,
	plugins: Vec<crate::ports::bindings::StoredAgentPlugin>,
	rules: Vec<RealToolRule>,
	state: Mutex<State>,
	failure: Option<(usize, &'static str)>,
	stop_after_progress: bool,
	/// The approval wait leaves its request pending and fails, as a database
	/// error or the runtime's time limit would end it.
	approval_fails: bool,
}
impl Repository {
	fn new() -> Self {
		Self {
			entry: simulated_agent(),
			plugins: vec![],
			rules: vec![],
			state: Mutex::new(State {
				active: false,
				commits: 0,
				begun: 0,
				reads: 0,
				approvals: 0,
				session: session(),
				finished: None,
				order: vec![],
			}),
			failure: None,
			stop_after_progress: false,
			approval_fails: false,
		}
	}
	fn failing(&self, name: &str) -> bool {
		self.failure
			.is_some_and(|(phase, kind)| phase == self.state.lock().unwrap().begun && kind == name)
	}
}
struct Scope<'a>(&'a Repository);
impl Drop for Scope<'_> {
	fn drop(&mut self) {
		self.0.state.lock().unwrap().active = false;
	}
}
fn draft(revision: i64) -> Draft {
	Draft {
		id: Uuid::from_u128(1),
		tenant: "tenant".into(),
		owner: "owner".into(),
		revision,
		entry: json!({}),
		documents: json!([]),
		release_notes: String::new(),
		source_id: None,
		source_version: None,
		archived: false,
		updated_at: Utc.timestamp_opt(100, 0).unwrap(),
	}
}
fn simulated_agent() -> aidash_domain::registry::Entry {
	let mut agent = crate::test_support::agent("agent");
	let mut binding =
		crate::test_support::binding("tool", "aidash://local", "aidash.thread_message");
	binding["target"] = json!(aidash_domain::registry::bindings::QualifiedRef::builtin(
		"aidash://local",
		"thread_message"
	));
	binding["exposure"] = json!("eager");
	agent.config["bindings"] = json!([binding]);
	agent
}
fn session() -> TestSession {
	TestSession {
		id: Uuid::from_u128(9),
		draft_id: Uuid::from_u128(1),
		tenant: "tenant".into(),
		revision: 7,
		status: "running".into(),
		scenario: json!({"binding_snapshot":crate::test_support::resolve("aidash://local", &simulated_agent(), false, vec![]).for_workbench_test()}),
		conversation: Some(json!([{"role":"user","content":"original"}])),
		tool_calls: Some(json!([])),
		usage: json!({"input_tokens":0,"output_tokens":0,"usage_complete":true}),
		error: None,
		created_at: Utc.timestamp_opt(100, 0).unwrap(),
		updated_at: Utc.timestamp_opt(100, 0).unwrap(),
		expires_at: Utc.timestamp_opt(200, 0).unwrap(),
		expired_at: None,
	}
}
impl RealDispatchRepository for Repository {
	fn with_real<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		_work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn RealDispatchScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		// Only asking for an approval reaches here in these tests.
		Box::pin(async move {
			let mut s = self.state.lock().unwrap();
			s.approvals += 1;
			assert!(
				self.approval_fails,
				"simulated fixtures must not dispatch real tools"
			);
			s.session.scenario["pending_approval"] = json!({"state":"pending"});
			Err(Error::Internal("database unavailable".into()))
		})
	}
}
#[async_trait]
impl ExecutionRepository for Repository {
	fn with_execution<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn ExecutionScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			{
				let mut s = self.state.lock().unwrap();
				assert!(!s.active);
				s.active = true;
				s.begun += 1;
				s.order.push("begin");
			}
			let mut scope = Scope(self);
			let result = work(&mut scope, PhantomData).await;
			if result.is_ok() {
				let mut s = self.state.lock().unwrap();
				s.commits += 1;
				s.order.push("commit");
			}
			drop(scope);
			result
		})
	}
	async fn read_session(&self, _outside: &mut crate::OutsideTx, id: Uuid) -> Result<TestSession> {
		assert_eq!(id, session().id);
		let mut s = self.state.lock().unwrap();
		assert!(!s.active);
		s.reads += 1;
		s.order.push("snapshot");
		Ok(s.session.clone())
	}
	async fn progress(
		&self,
		_outside: &mut crate::OutsideTx,
		id: Uuid,
		conversation: Value,
		calls: Value,
		usage: Value,
	) -> Result<()> {
		assert_eq!(id, session().id);
		let mut s = self.state.lock().unwrap();
		assert!(!s.active);
		s.order.push("progress");
		if s.session.status == "running" {
			s.session.conversation = Some(conversation);
			s.session.tool_calls = Some(calls);
			s.session.usage = usage;
			if self.stop_after_progress {
				s.session.status = "stopped".into();
			}
		}
		Ok(())
	}
	async fn finish(
		&self,
		_outside: &mut crate::OutsideTx,
		id: Uuid,
		outcome: &TestOutcome,
	) -> Result<()> {
		assert_eq!(id, session().id);
		let mut s = self.state.lock().unwrap();
		assert!(!s.active);
		s.order.push("finish");
		if s.session.status == "running" {
			s.finished = Some(outcome.clone());
			s.session.status = outcome.status.clone();
		}
		Ok(())
	}
}

#[test]
fn workbench_disclosure_approvals_name_the_actual_destination_without_a_run() {
	use aidash_domain::registry::bindings::{
		BindingOrigin, Narrowing, QualifiedRef, ResolvedBinding,
	};
	let make = |descriptor: aidash_domain::tool::providers::ToolDescriptor| ResolvedBinding {
		identity: QualifiedRef {
			registry_deployment: "aidash://local".into(),
			id: "tool".into(),
			version: "1.0.0".into(),
		},
		definition: crate::test_support::entry(
			"tool",
			"tool",
			serde_json::to_value(descriptor).unwrap(),
		),
		digest: "fixture".into(),
		origin: BindingOrigin::Explicit,
		alias: Some("tool".into()),
		narrow: Narrowing::default(),
		installation: None,
		provider_contract_digest: None,
		provider_implementation: None,
		excluded_reason: None,
	};
	let plugins = PluginTools::default();
	let call = |arguments| ToolCall {
		id: "one".into(),
		name: "tool".into(),
		arguments,
	};
	let outbound = make(
		aidash_domain::tool::providers::core_descriptor("aidash://local", "outbound_get").unwrap(),
	);
	let result = approval_for(
		&plugins,
		Some(&outbound),
		"tenant",
		&call(json!({"url":"https://example.com/path"})),
	)
	.unwrap()
	.unwrap();
	assert_eq!(
		(
			result.resource.kind.as_str(),
			result.resource.id.as_str(),
			result.action
		),
		("outbound", "https://example.com", "network.get")
	);
	assert!(result.resource.attributes.get("run_id").is_none());
	assert!(!result.requires_approval);
	let page = make(
		aidash_domain::tool::providers::research_descriptor(
			"aidash://local",
			"research.page@1",
			"fetch",
		)
		.unwrap(),
	);
	let result = approval_for(
		&plugins,
		Some(&page),
		"tenant",
		&call(json!({"url":"https://example.com/a"})),
	)
	.unwrap()
	.unwrap();
	assert_eq!(
		(
			result.resource.kind.as_str(),
			result.resource.id.as_str(),
			result.action
		),
		("tool", "aidash.research.page.fetch", "tool.call_unapproved")
	);
	// Arguments that name no destination are the caller's mistake.
	for (binding, arguments) in [
		(&outbound, json!({})),
		(&outbound, json!({"url":"not a url"})),
		(&page, json!({})),
	] {
		assert!(matches!(
			approval_for(&plugins, Some(binding), "tenant", &call(arguments)),
			Err(Error::Invalid(_))
		));
	}
	assert!(result.resource.attributes.get("thread_id").is_none());
	assert!(!result.requires_approval);
}
#[async_trait]
impl SandboxScope for Scope<'_> {
	async fn draft(&mut self, id: Uuid, lock: bool) -> Result<Draft> {
		assert_eq!(id, draft(7).id);
		assert!(!lock);
		self.0.state.lock().unwrap().order.push("current_draft");
		Ok(draft(7))
	}
	async fn authorize_draft(&mut self, current: &Draft, action: &str, shares: bool) -> Result<()> {
		assert_eq!(current.revision, 7);
		assert_eq!(action, "agent_draft.test");
		assert!(shares);
		self.0.state.lock().unwrap().order.push("current_authority");
		if self.0.failing("authority") {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn limits(&mut self, _: &str) -> Result<TestLimits> {
		panic!("admitted limits must remain pinned")
	}
	async fn authorize_tenant(&mut self, _: &str, _: &str, _: &str) -> Result<()> {
		panic!("execution authorizes the draft")
	}
	async fn stored_limits(&mut self, _: &str) -> Result<TestLimits> {
		panic!("admitted limits must remain pinned")
	}
	async fn save_limits(&mut self, _: &TestLimits) -> Result<TestLimits> {
		panic!("execution must not alter limits")
	}
	async fn session(&mut self, _: Uuid, _: bool) -> Result<TestSession> {
		panic!("dispatch session lease is unused for fixtures")
	}
	async fn sessions(&mut self, _: Uuid) -> Result<Vec<TestSession>> {
		panic!("execution must not page sessions")
	}
	async fn stop(&mut self, _: Uuid) -> Result<TestSession> {
		panic!("execution must not overwrite stop")
	}
}
#[async_trait]
impl RealDispatchScope for Scope<'_> {
	async fn lock_identity(&mut self) -> Result<()> {
		self.0.state.lock().unwrap().order.push("identity");
		Ok(())
	}
	async fn profile(&mut self, tenant: &str, id: &str) -> Result<TestProfile> {
		assert_eq!((tenant, id), ("tenant", "profile"));
		self.0.state.lock().unwrap().order.push("profile");
		Ok(TestProfile {
			tenant: tenant.into(),
			id: id.into(),
			revision: if self.0.failing("profile_revision") {
				8
			} else {
				7
			},
			enabled: !self.0.failing("profile_disabled"),
			rules: if self.0.failing("profile_rules") {
				json!(["changed"])
			} else {
				json!(self.0.rules)
			},
			updated_at: Utc.timestamp_opt(100, 0).unwrap(),
		})
	}
	async fn effective(&mut self, _: &EntityRef) -> Result<Entry> {
		panic!("dispatch only")
	}
	async fn write_calls(&mut self, _: Uuid, _: Value, _: bool) -> Result<()> {
		panic!("dispatch only")
	}
}
#[async_trait]
impl ExecutionScope for Scope<'_> {
	async fn bindings(
		&mut self,
		_: &Draft,
		entry: &Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		Ok(crate::test_support::resolve_with_plugins(
			"aidash://local",
			entry,
			false,
			vec![],
			self.0.plugins.clone(),
		))
	}

	async fn validate_content(&mut self, pinned: &Draft) -> Result<Entry> {
		assert_eq!(pinned.revision, 7);
		self.0
			.state
			.lock()
			.unwrap()
			.order
			.push("pinned_dependencies");
		if self.0.failing("dependencies") {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(self.0.entry.clone())
		}
	}
}
impl ProfileConfiguration for Repository {
	fn destination(&self, _: &str) -> Result<aidash_domain::keyless::Destination> {
		panic!("fixtures must not reach a test endpoint")
	}
}
#[async_trait]
impl RealToolTransport for Repository {
	async fn prepare(
		&self,
		_: Uuid,
		_: &RealToolRule,
		_: &ToolCall,
		_: Option<&crate::tenant_secrets::CallSecret>,
	) -> Result<Box<dyn PreparedRealRequest>> {
		panic!("fixtures must never use transport")
	}
}
struct Model {
	repository: Arc<Repository>,
	responses: Mutex<VecDeque<ModelResponse>>,
	requests: Mutex<Vec<ModelRequest>>,
	failure: bool,
	pause: bool,
}
#[async_trait]
impl ModelProvider for Model {
	async fn infer(
		&self,
		_outside: &mut crate::OutsideTx,
		request: ModelRequest,
		_: &dyn crate::ports::InferenceProgressSink,
	) -> Result<ModelResponse> {
		{
			let mut s = self.repository.state.lock().unwrap();
			assert!(!s.active);
			assert_eq!(s.begun, s.commits);
			s.order.push("infer");
		}
		self.requests.lock().unwrap().push(request);
		if self.pause {
			return std::future::pending().await;
		}
		if self.failure {
			return Err(Error::upstream(
				crate::upstream::Service::ModelProvider,
				"run inference",
				"inference failed",
			));
		}
		Ok(self
			.responses
			.lock()
			.unwrap()
			.pop_front()
			.expect("unexpected additional inference"))
	}
}
fn response(tool: bool) -> ModelResponse {
	ModelResponse {
		text: if tool { "request" } else { "done" }.into(),
		tool_calls: if tool {
			vec![ToolCall {
				id: "call".into(),
				name: "thread_message".into(),
				arguments: json!({"content":"fixture"}),
			}]
		} else {
			vec![]
		},
		input_tokens: 3,
		output_tokens: 5,
		usage_complete: true,
		..Default::default()
	}
}
fn execution(repository: Arc<Repository>) -> Execution {
	Execution {
		repository: repository.clone(),
		configuration: repository.clone(),
		transport: repository,
	}
}
fn model(repository: Arc<Repository>, responses: Vec<ModelResponse>) -> Arc<Model> {
	Arc::new(Model {
		repository,
		responses: Mutex::new(responses.into()),
		requests: Mutex::new(vec![]),
		failure: false,
		pause: false,
	})
}
fn job(model: Arc<Model>) -> Job {
	Job {
		input: TestInput {
			expected_revision: 7,
			message: "original".into(),
			mode: "simulated".into(),
			profile_id: None,
			continue_from: None,
			fixtures: BTreeMap::new(),
		},
		profile: None,
		tool_references: Default::default(),
		limits: TestLimits {
			tenant: "tenant".into(),
			max_input_bytes: 65536,
			max_steps: 3,
			max_duration_secs: 30,
			max_concurrent: 2,
			payload_days: 3,
			incident_evidence_days: 7,
			revision: 0,
		},
		model_provider: model,
		request: ModelRequest {
			provider_tools: vec![],
			instructions: "sandbox".into(),
			context: ModelContext::native_data(&json!({"test_message":"original"})),
			tools: vec![],
			max_output_tokens: None,
			response_format: None,
			media_anchors: Default::default(),
			content_parts: vec![],
			cache_scope: None,
			cache_breakpoints: false,
			cache_ttl: None,
			tool_choice_none: false,
			in_history_exposure: false,
			routing_run: None,
			input_format: Default::default(),
		},
		initial_conversation: vec![json!({"role":"user","content":"original"})],
		pinned_draft: draft(7),
		plugin_tools: Default::default(),
		exposure: SessionExposure {
			prefix: "sandbox".into(),
			suffix: String::new(),
			state: ExposureState::default(),
		},
	}
}
#[tokio::test]
async fn explicit_fixture_is_recorded_and_reauthorized_before_each_inference() {
	// Arrange a model continuation after a fixture-only Tool call.
	let repository = Arc::new(Repository::new());
	let model = model(repository.clone(), vec![response(true), response(false)]);
	let mut job = job(model.clone());
	job.input.fixtures.insert(
		"thread_message".into(),
		Fixture {
			status: FixtureStatus::Success,
			response: json!({"fixture":true}),
		},
	);
	// Act using no real transport or runtime executor.
	let outcome = simulate(&execution(repository.clone()), session().id, &job)
		.await
		.unwrap();
	// Assert exact usage, remaining output budget and persisted fixture evidence.
	assert_eq!(outcome.status, "completed");
	assert_eq!(outcome.error, None);
	assert_eq!(
		outcome.usage,
		json!({"input_tokens":6,"output_tokens":10,"usage_complete":true})
	);
	assert_eq!(
		outcome.tool_calls,
		json!([{"id":"call","name":"thread_message","arguments":{"content":"fixture"},"fixture":{"status":"success","response":{"fixture":true}},"outcome":"simulated"}])
	);
	let requests = model.requests.lock().unwrap();
	assert_eq!(requests.len(), 2);
	assert_eq!(requests[1].max_output_tokens, None);
	let aidash_domain::provider::ModelContext::Native(context) = &requests[1].context else {
		panic!("Native request context");
	};
	let context: Value = serde_json::from_str(&context.volatile).unwrap();
	assert_eq!(context["conversation"].as_array().unwrap().len(), 3);
	let state = repository.state.lock().unwrap();
	assert_eq!(state.commits, 2);
	assert!(!state.active);
	assert_eq!(
		state.order,
		[
			"snapshot",
			"begin",
			"identity",
			"current_draft",
			"current_authority",
			"pinned_dependencies",
			"commit",
			"infer",
			"progress",
			"snapshot",
			"begin",
			"identity",
			"current_draft",
			"current_authority",
			"pinned_dependencies",
			"commit",
			"infer"
		]
	);
}
#[tokio::test]
async fn deferred_load_results_reshape_the_next_request() {
	// Arrange: a deferred Agent whose default thread tools are Discoverable.
	let mut repository = Repository::new();
	repository.entry.config["exposure"] = json!({"version":"deferred@1"});
	let snapshot = crate::test_support::resolve("aidash://local", &repository.entry, false, vec![]);
	repository.state.get_mut().unwrap().session.scenario =
		json!({"binding_snapshot":snapshot.clone().for_workbench_test()});
	let repository = Arc::new(repository);
	let digest = snapshot
		.bindings
		.iter()
		.find(|binding| binding.alias.as_deref() == Some("thread_observe"))
		.unwrap()
		.digest
		.clone();
	let call = |id: &str, name: &str, arguments: Value| ToolCall {
		id: id.into(),
		name: name.into(),
		arguments,
	};
	let respond = |tool_calls| ModelResponse {
		text: "step".into(),
		tool_calls,
		input_tokens: 3,
		output_tokens: 5,
		usage_complete: true,
		..Default::default()
	};
	let model = model(
		repository.clone(),
		vec![
			respond(vec![
				call("load", "capability_load", json!({"alias":"thread_observe"})),
				call("early", "thread_observe", json!({})),
			]),
			respond(vec![]),
		],
	);
	let mut job = job(model.clone());
	let state = ExposureState::default();
	let (text, tools) = deferred::Deferred::new(&snapshot, None)
		.unwrap()
		.request(&snapshot, &state)
		.unwrap();
	job.request.instructions = format!("sandbox{text}");
	job.request.tools = tools;
	job.exposure = SessionExposure {
		prefix: "sandbox".into(),
		suffix: String::new(),
		state,
	};
	// Act
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	// Assert: Load is evaluated natively and exposes the tool from the next request.
	assert_eq!(outcome.status, "completed");
	assert_eq!(outcome.error, None);
	assert_eq!(outcome.tool_calls[0]["outcome"], deferred::EVALUATED);
	assert_eq!(outcome.tool_calls[0]["result"]["status"], "loaded");
	assert_eq!(outcome.tool_calls[1]["outcome"], deferred::EVALUATED);
	assert_eq!(
		outcome.tool_calls[1]["result"]["error"]["code"],
		"capability_not_loaded_yet"
	);
	let requests = model.requests.lock().unwrap();
	let exposes = |request: &ModelRequest| {
		request
			.tools
			.iter()
			.any(|tool| tool.name == "thread_observe")
	};
	assert!(!exposes(&requests[0]));
	assert!(exposes(&requests[1]));
	assert!(requests[0].instructions.contains("thread_observe [tool]"));
	assert!(!requests[1].instructions.contains("thread_observe [tool]"));
	assert!(requests[1].instructions.starts_with("sandbox"));
	assert!(!format!("{:?}", requests[1].context).contains(&digest));
	// A continued session resumes the Exposure set it ended with.
	let replayed = deferred::replayed(outcome.conversation.as_array().unwrap()).unwrap();
	assert_eq!(replayed.loaded.len(), 1);
	assert_eq!(replayed.loaded[0].alias, "thread_observe");
}
#[tokio::test]
async fn deferred_search_without_room_stops_instead_of_retaining_a_result() {
	// Arrange: a deferred session whose window barely carries its first request.
	let mut repository = Repository::new();
	repository.entry.config["exposure"] = json!({"version":"deferred@1"});
	let snapshot = crate::test_support::resolve("aidash://local", &repository.entry, false, vec![]);
	repository.state.get_mut().unwrap().session.scenario =
		json!({"binding_snapshot":snapshot.clone().for_workbench_test()});
	let repository = Arc::new(repository);
	let search = ModelResponse {
		text: "step".into(),
		tool_calls: vec![ToolCall {
			id: "search".into(),
			name: "capability_search".into(),
			arguments: json!({}),
		}],
		input_tokens: 3,
		output_tokens: 5,
		usage_complete: true,
		..Default::default()
	};
	let model = model(repository.clone(), vec![search]);
	let mut job = job(model.clone());
	let state = ExposureState::default();
	let (text, tools) = deferred::Deferred::new(&snapshot, None)
		.unwrap()
		.request(&snapshot, &state)
		.unwrap();
	job.request.instructions = format!("sandbox{text}");
	job.request.tools = tools;
	job.limits.max_input_bytes =
		job.request.model_input_body().unwrap().to_string().len() as i32 + 20;
	job.exposure = SessionExposure {
		prefix: "sandbox".into(),
		suffix: String::new(),
		state,
	};
	// Act
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	// Assert: no search envelope is retained, and no oversized request is sent.
	assert_eq!(outcome.status, "blocked");
	assert!(
		outcome
			.error
			.as_deref()
			.is_some_and(|error| error.contains("no room for the capability_search result")),
		"{:?}",
		outcome.error
	);
	assert_eq!(outcome.tool_calls[0]["outcome"], "denied");
	assert!(outcome.tool_calls[0].get("result").is_none());
	assert_eq!(model.requests.lock().unwrap().len(), 1);
}
#[tokio::test]
async fn absent_fixture_blocks_without_claiming_a_tool_result() {
	let repository = Arc::new(Repository::new());
	let job = job(model(repository.clone(), vec![response(true)]));
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	assert_eq!(outcome.status, "blocked");
	assert_eq!(
		outcome.error.as_deref(),
		Some("a tool call has no explicit simulated fixture")
	);
	assert_eq!(outcome.tool_calls[0]["outcome"], "missing_fixture");
	assert_eq!(outcome.tool_calls[0]["fixture"], Value::Null);
}
#[rstest]
#[case("authority")]
#[case("dependencies")]
#[tokio::test]
async fn fresh_revocation_after_progress_prevents_a_second_inference(
	#[case] failure: &'static str,
) {
	let mut repository = Repository::new();
	repository.failure = Some((2, failure));
	let repository = Arc::new(repository);
	let model = model(repository.clone(), vec![response(true), response(false)]);
	let mut job = job(model.clone());
	job.input.fixtures.insert(
		"thread_message".into(),
		Fixture {
			status: FixtureStatus::Denied,
			response: json!({"denied":true}),
		},
	);
	let error = simulate(&execution(repository.clone()), session().id, &job)
		.await
		.unwrap_err();
	assert!(matches!(
		error,
		Error::ForbiddenBecause(ForbiddenReason::PolicyDenied)
	));
	crate::OutsideTx::test_root(async |outside| {
		settle(
			outside,
			repository.as_ref(),
			session().id,
			&job.input.message,
			Err(Failure::Execution(error)),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(model.requests.lock().unwrap().len(), 1);
	let state = repository.state.lock().unwrap();
	assert_eq!(state.commits, 1);
	assert!(!state.active);
	let outcome = state.finished.as_ref().unwrap();
	assert_eq!(outcome.status, "failed");
	assert_eq!(outcome.conversation.as_array().unwrap().len(), 3);
	assert_eq!(outcome.tool_calls[0]["outcome"], "simulated");
}
#[rstest]
#[case("profile_revision")]
#[case("profile_disabled")]
#[case("profile_rules")]
#[tokio::test]
async fn changed_profile_prevents_inference(#[case] failure: &'static str) {
	let mut repository = Repository::new();
	repository.failure = Some((1, failure));
	let repository = Arc::new(repository);
	let model = model(repository.clone(), vec![response(false)]);
	let mut job = job(model.clone());
	job.profile = Some(ProfilePin {
		id: "profile".into(),
		revision: 7,
		tenant: "tenant".into(),
		rules: vec![],
	});
	assert!(matches!(
		simulate(&execution(repository.clone()), session().id, &job).await,
		Err(Error::Conflict(_))
	));
	assert_eq!(model.requests.lock().unwrap().len(), 0);
	assert!(!repository.state.lock().unwrap().active);
}
#[tokio::test]
async fn stopped_session_performs_no_authority_or_inference() {
	let repository = Arc::new(Repository::new());
	repository.state.lock().unwrap().session.status = "stopped".into();
	let model = model(repository.clone(), vec![]);
	let job = job(model.clone());
	let outcome = simulate(&execution(repository.clone()), session().id, &job)
		.await
		.unwrap();
	assert_eq!(outcome.status, "stopped");
	assert_eq!(outcome.error, None);
	assert_eq!(repository.state.lock().unwrap().begun, 0);
	assert_eq!(model.requests.lock().unwrap().len(), 0);
}

#[rstest]
#[case("bytes")]
#[tokio::test]
async fn input_budget_rejection_occurs_before_inference(#[case] budget: &str) {
	let repository = Arc::new(Repository::new());
	let model = model(repository.clone(), vec![]);
	let mut job = job(model.clone());
	match budget {
		"bytes" => job.limits.max_input_bytes = 1,
		_ => unreachable!(),
	}
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	assert_eq!(outcome.status, "blocked");
	assert_eq!(
		outcome.error.as_deref(),
		Some("test context exceeds configured input limit")
	);
	assert_eq!(model.requests.lock().unwrap().len(), 0);
}
#[rstest]
#[case(false, false, "failed")]
#[case(false, true, "timed_out")]
#[case(true, false, "outcome_unknown")]
#[case(true, true, "outcome_unknown")]
#[tokio::test]
async fn completion_classifies_failure_from_durable_evidence(
	#[case] unknown: bool,
	#[case] timeout: bool,
	#[case] status: &str,
) {
	let repository = Arc::new(Repository::new());
	let job = job(model(repository.clone(), vec![]));
	let prior = json!([{"id":"call","outcome":if unknown {"outcome_unknown"} else {"real"}}]);
	repository.state.lock().unwrap().session.tool_calls = Some(prior.clone());
	let failure = if timeout {
		Failure::TimedOut
	} else {
		Failure::Execution(Error::upstream(
			crate::upstream::Service::ModelProvider,
			"run inference",
			"inference failed",
		))
	};
	crate::OutsideTx::test_root(async |outside| {
		settle(
			outside,
			repository.as_ref(),
			session().id,
			&job.input.message,
			Err(failure),
		)
		.await
	})
	.await
	.unwrap();
	let state = repository.state.lock().unwrap();
	let outcome = state.finished.as_ref().unwrap();
	assert_eq!(outcome.status, status);
	assert_eq!(outcome.tool_calls, prior);
	assert_eq!(outcome.conversation, session().conversation.unwrap());
	assert_eq!(outcome.usage, session().usage);
	assert_eq!(
		outcome.error.as_deref(),
		Some(if !timeout {
			"inference failed"
		} else if unknown {
			"test timed out while an external call was in flight; its outcome is unknown"
		} else {
			"model request timed out; provider outcome is unknown"
		})
	);
	assert_eq!(state.order, ["snapshot", "finish"]);
}
#[tokio::test]
async fn missing_payload_uses_only_the_original_message_and_finish_preserves_stop() {
	let repository = Arc::new(Repository::new());
	let job = job(model(repository.clone(), vec![]));
	{
		let mut state = repository.state.lock().unwrap();
		state.session.conversation = None;
		state.session.tool_calls = None;
	}
	crate::OutsideTx::test_root(async |outside| {
		settle(
			outside,
			repository.as_ref(),
			session().id,
			&job.input.message,
			Err(Failure::TimedOut),
		)
		.await
	})
	.await
	.unwrap();
	{
		let state = repository.state.lock().unwrap();
		assert_eq!(
			state.finished.as_ref().unwrap().conversation,
			json!([{"role":"user","content":"original"}])
		);
		assert_eq!(state.finished.as_ref().unwrap().tool_calls, json!([]));
	}
	{
		let mut state = repository.state.lock().unwrap();
		state.session.status = "stopped".into();
		state.finished = None;
	}
	crate::OutsideTx::test_root(async |outside| {
		settle(
			outside,
			repository.as_ref(),
			session().id,
			&job.input.message,
			Err(Failure::TimedOut),
		)
		.await
	})
	.await
	.unwrap();
	let state = repository.state.lock().unwrap();
	assert_eq!(state.session.status, "stopped");
	assert!(state.finished.is_none());
}
#[tokio::test]
async fn cancelled_inference_has_no_completion_or_progress_and_no_held_lease() {
	let repository = Arc::new(Repository::new());
	let model = Arc::new(Model {
		repository: repository.clone(),
		responses: Mutex::new(VecDeque::new()),
		requests: Mutex::new(vec![]),
		failure: false,
		pause: true,
	});
	let job = job(model.clone());
	let execution = execution(repository.clone());
	{
		let operation = simulate(&execution, session().id, &job);
		tokio::pin!(operation);
		assert!(futures_util::poll!(&mut operation).is_pending());
	}
	let state = repository.state.lock().unwrap();
	assert!(!state.active);
	assert!(state.finished.is_none());
	assert_eq!(state.session.tool_calls, Some(json!([])));
	assert_eq!(model.requests.lock().unwrap().len(), 1);
}

#[rstest]
#[case::scope("file_search", json!({"scope":{"scope":["allowed"]}}), json!({"scope":"fixture"}), true)]
#[case::limit("file_search", json!({"limits":{"limit":4}}), json!({"scope":"fixture","limit":5}), true)]
#[case::host("outbound_get", json!({"allowed_hosts":["allowed.example"]}), json!({"url":"https://denied.example"}), true)]
#[case::defaults("file_search", json!({"limits":{"limit":4}}), json!({"scope":"fixture"}), false)]
#[tokio::test]
async fn simulated_fixtures_obey_the_admitted_binding(
	#[case] operation: &str,
	#[case] narrow: Value,
	#[case] arguments: Value,
	#[case] denied: bool,
) {
	let mut repository = Repository::new();
	let mut binding =
		crate::test_support::binding("tool", "aidash://local", &format!("aidash.{operation}"));
	binding["narrow"] = narrow;
	binding["exposure"] = json!("eager");
	repository.entry.config["bindings"] = json!([binding]);
	let snapshot = crate::test_support::resolve("aidash://local", &repository.entry, false, vec![]);
	repository.state.get_mut().unwrap().session.scenario["binding_snapshot"] =
		json!(snapshot.clone().for_workbench_test());
	let repository = Arc::new(repository);
	let mut answer = response(true);
	answer.tool_calls[0].name = operation.into();
	answer.tool_calls[0].arguments = arguments;
	let model = model(repository.clone(), vec![answer, response(false)]);
	let mut job = job(model.clone());
	job.input.fixtures.insert(
		operation.into(),
		Fixture {
			status: FixtureStatus::Success,
			response: json!({"fixture":true}),
		},
	);
	let outcome = simulate(&execution(repository.clone()), session().id, &job)
		.await
		.unwrap();
	assert_eq!(outcome.status, if denied { "blocked" } else { "completed" });
	assert_eq!(
		outcome.tool_calls[0]["outcome"],
		if denied { "denied" } else { "simulated" }
	);
	assert_eq!(
		model.requests.lock().unwrap().len(),
		if denied { 1 } else { 2 }
	);
	if denied {
		assert!(outcome.error.as_ref().unwrap().contains("Binding"));
		assert!(outcome.tool_calls[0].get("fixture").is_none());
	} else {
		assert_eq!(outcome.tool_calls[0]["arguments"]["limit"], 4);
	}
	assert_eq!(
		repository
			.state
			.lock()
			.unwrap()
			.session
			.tool_calls
			.as_ref()
			.unwrap(),
		&outcome.tool_calls
	);
}
#[tokio::test]
async fn fixture_cannot_enable_an_unbound_tool_alias() {
	let repository = Arc::new(Repository::new());
	let mut answer = response(true);
	answer.tool_calls[0].name = "unbound".into();
	let model = model(repository.clone(), vec![answer]);
	let mut job = job(model.clone());
	job.input.fixtures.insert(
		"unbound".into(),
		Fixture {
			status: FixtureStatus::Success,
			response: json!({"fixture":true}),
		},
	);
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	assert_eq!(outcome.status, "blocked");
	assert_eq!(outcome.tool_calls[0]["outcome"], "denied");
	assert_eq!(model.requests.lock().unwrap().len(), 1);
}

const PLUGIN_TOOL: &str = "acme__docs__search";

/// A repository whose Agent takes in a plugin with one remote server, and what a
/// session pinned from that server's `search` tool.
async fn plugin_repository(
	exposure: Option<&str>,
) -> (
	Repository,
	aidash_domain::registry::bindings::BindingSnapshot,
	aidash_domain::agent_plugin::PluginTools,
) {
	let stored = crate::test_support::stored_plugin("acme", &[]);
	let mut repository = Repository::new();
	repository.entry.config["agent_plugins"] =
		json!([crate::test_support::plugin_reference(&stored)]);
	if let Some(exposure) = exposure {
		repository.entry.config["exposure"] = json!({"version":"deferred@1"});
		repository.entry.config["agent_plugin_settings"] =
			json!({"acme":{"docs":{"exposure":exposure}}});
	}
	repository.plugins = vec![stored];
	let snapshot = crate::test_support::resolve_with_plugins(
		"aidash://local",
		&repository.entry,
		false,
		vec![],
		repository.plugins.clone(),
	);
	repository.state.get_mut().unwrap().session.scenario =
		json!({"binding_snapshot":snapshot.clone().for_workbench_test()});
	let sessions = Arc::new(crate::test_support::FakeSessions::default());
	sessions.script(
		"docs",
		crate::test_support::Listed::Tools(vec![crate::test_support::listed_tool("search")]),
	);
	let dyn_sessions: Arc<dyn crate::ports::tools::PluginSessions> = sessions;
	let pinned = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			crate::plugin_tools::pin_for_run(outside, &dyn_sessions, Uuid::new_v4(), &snapshot)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(pinned.servers[0].tools[0].alias, PLUGIN_TOOL);
	(repository, snapshot, pinned)
}

/// `job` as admission builds it for a session that pinned `pinned`.
fn offering(
	mut job: Job,
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	pinned: aidash_domain::agent_plugin::PluginTools,
) -> Job {
	{
		let state = ExposureState::default();
		let (text, tools) = deferred::Deferred::new(snapshot, Some(&pinned))
			.unwrap()
			.request(snapshot, &state)
			.unwrap();
		job.request.instructions = format!("sandbox{text}");
		job.request.tools = tools;
		job.exposure = SessionExposure {
			prefix: "sandbox".into(),
			suffix: String::new(),
			state,
		};
	}
	job.plugin_tools = pinned;
	job
}

fn calling(name: &str) -> ModelResponse {
	let mut answer = response(true);
	answer.tool_calls[0].name = name.into();
	answer.tool_calls[0].arguments = json!({"q":"x"});
	answer
}

fn plugin_fixture() -> Fixture {
	Fixture {
		status: FixtureStatus::Success,
		response: json!({"content":[{"type":"text","text":"found"}]}),
	}
}

#[rstest]
#[case::deferred_with_fixture(Some("eager"), true)]
#[case::deferred_without_fixture(Some("eager"), false)]
#[tokio::test]
async fn a_pinned_plugin_tool_is_answered_only_by_its_fixture(
	#[case] exposure: Option<&str>,
	#[case] fixture: bool,
) {
	let (repository, snapshot, pinned) = plugin_repository(exposure).await;
	let repository = Arc::new(repository);
	let model = model(
		repository.clone(),
		vec![calling(PLUGIN_TOOL), response(false)],
	);
	let mut job = offering(job(model.clone()), &snapshot, pinned);
	if fixture {
		job.input
			.fixtures
			.insert(PLUGIN_TOOL.into(), plugin_fixture());
	}
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	let requests = model.requests.lock().unwrap();
	assert!(
		requests[0]
			.tools
			.iter()
			.any(|tool| tool.name == PLUGIN_TOOL)
	);
	if fixture {
		assert_eq!(outcome.status, "completed");
		assert_eq!(outcome.error, None);
		assert_eq!(outcome.tool_calls[0]["outcome"], "simulated");
		assert_eq!(outcome.tool_calls[0]["fixture"]["status"], "success");
		assert_eq!(requests.len(), 2);
	} else {
		assert_eq!(outcome.status, "blocked");
		assert_eq!(
			outcome.error.as_deref(),
			Some("a tool call has no explicit simulated fixture")
		);
		assert_eq!(outcome.tool_calls[0]["outcome"], "missing_fixture");
		assert_eq!(outcome.tool_calls[0]["fixture"], Value::Null);
		assert_eq!(requests.len(), 1);
	}
}

#[tokio::test]
async fn a_discoverable_plugin_tool_is_answered_only_after_it_is_loaded() {
	let (repository, snapshot, pinned) = plugin_repository(Some("deferred")).await;
	let digest = pinned.servers[0].tools[0].schema_digest.clone();
	let repository = Arc::new(repository);
	let respond = |tool_calls| ModelResponse {
		text: "step".into(),
		tool_calls,
		input_tokens: 3,
		output_tokens: 5,
		usage_complete: true,
		..Default::default()
	};
	let call = |id: &str, name: &str, arguments: Value| ToolCall {
		id: id.into(),
		name: name.into(),
		arguments,
	};
	let model = model(
		repository.clone(),
		vec![
			respond(vec![
				call("early", PLUGIN_TOOL, json!({"q":"x"})),
				call(
					"load",
					"capability_load",
					json!({"alias":PLUGIN_TOOL,"digest":digest}),
				),
				call("same", PLUGIN_TOOL, json!({"q":"x"})),
			]),
			respond(vec![call("late", PLUGIN_TOOL, json!({"q":"x"}))]),
			respond(vec![]),
		],
	);
	let mut job = offering(job(model.clone()), &snapshot, pinned);
	job.limits.max_steps = 8;
	job.input
		.fixtures
		.insert(PLUGIN_TOOL.into(), plugin_fixture());
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	assert_eq!(outcome.status, "completed");
	assert_eq!(outcome.error, None);
	assert_eq!(outcome.tool_calls[0]["outcome"], deferred::EVALUATED);
	assert_eq!(
		outcome.tool_calls[0]["result"]["error"]["code"],
		"capability_not_loaded"
	);
	assert_eq!(
		outcome.tool_calls[0]["result"]["error"]["available"],
		serde_json::json!(["capability_load"])
	);
	assert_eq!(outcome.tool_calls[1]["result"]["status"], "loaded");
	assert_eq!(
		outcome.tool_calls[2]["result"]["error"]["code"],
		"capability_not_loaded_yet"
	);
	assert_eq!(outcome.tool_calls[3]["outcome"], "simulated");
	let requests = model.requests.lock().unwrap();
	let advertises =
		|request: &ModelRequest| request.tools.iter().any(|tool| tool.name == PLUGIN_TOOL);
	assert!(!advertises(&requests[0]));
	assert!(
		requests[0]
			.instructions
			.contains(&format!("{PLUGIN_TOOL} [tool]"))
	);
	assert!(advertises(&requests[1]));
}

#[tokio::test]
async fn a_simulated_plugin_call_never_requests_approval() {
	let (repository, snapshot, pinned) = plugin_repository(Some("eager")).await;
	let repository = Arc::new(repository);
	let model = model(
		repository.clone(),
		vec![calling(PLUGIN_TOOL), response(false)],
	);
	let mut job = offering(job(model), &snapshot, pinned);
	job.input
		.fixtures
		.insert(PLUGIN_TOOL.into(), plugin_fixture());
	let outcome = simulate(&execution(repository.clone()), session().id, &job)
		.await
		.unwrap();
	assert_eq!(outcome.status, "completed");
	assert_eq!(outcome.tool_calls[0]["outcome"], "simulated");
	assert_eq!(repository.state.lock().unwrap().approvals, 0);
}

#[rstest]
#[case::offered_and_missing(false)]
#[case::offered_and_simulated(true)]
#[tokio::test]
async fn a_real_tool_profile_never_dispatches_a_plugin_tool(#[case] fixture: bool) {
	let (mut repository, snapshot, pinned) = plugin_repository(Some("eager")).await;
	let permitted = EntityRef {
		id: "message".into(),
		version: "1.0.0".into(),
	};
	repository.rules = vec![RealToolRule {
		read_only_verified: true,
		secret: None,
		tool: permitted.clone(),
		endpoint: "https://test.example/rpc".into(),
		allowed_actions: vec!["read".into()],
		allowed_resources: vec!["fixture".into()],
	}];
	let repository = Arc::new(repository);
	let model = model(
		repository.clone(),
		vec![calling(PLUGIN_TOOL), response(false)],
	);
	let mut job = offering(job(model), &snapshot, pinned);
	job.input.mode = "real".into();
	job.input.profile_id = Some("profile".into());
	job.profile = Some(ProfilePin {
		id: "profile".into(),
		revision: 7,
		tenant: "tenant".into(),
		rules: repository.rules.clone(),
	});
	job.tool_references = BTreeMap::from([("thread_message".to_owned(), permitted)]);
	if fixture {
		job.input
			.fixtures
			.insert(PLUGIN_TOOL.into(), plugin_fixture());
	}
	// The repository panics if the session reaches for a real dispatch.
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	assert_eq!(
		outcome.tool_calls[0]["outcome"],
		if fixture {
			"simulated"
		} else {
			"missing_fixture"
		}
	);
}

#[tokio::test]
async fn a_plugin_tool_the_session_did_not_pin_stays_denied_despite_a_fixture() {
	let (repository, snapshot, pinned) = plugin_repository(Some("eager")).await;
	let repository = Arc::new(repository);
	let alias = "acme__docs__other";
	let model = model(repository.clone(), vec![calling(alias)]);
	let mut job = offering(job(model.clone()), &snapshot, pinned);
	job.input.fixtures.insert(alias.into(), plugin_fixture());
	let outcome = simulate(&execution(repository), session().id, &job)
		.await
		.unwrap();
	assert_eq!(outcome.status, "blocked");
	assert_eq!(outcome.tool_calls[0]["outcome"], "denied");
	assert_eq!(model.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_unanswered_approval_keeps_the_tool_call_and_says_the_approval_timed_out() {
	let (mut repository, snapshot, pinned) = plugin_repository(Some("eager")).await;
	let permitted = EntityRef {
		id: "message".into(),
		version: "1.0.0".into(),
	};
	repository.rules = vec![RealToolRule {
		read_only_verified: true,
		secret: None,
		tool: permitted.clone(),
		endpoint: "https://test.example/rpc".into(),
		allowed_actions: vec!["read".into()],
		allowed_resources: vec!["fixture".into()],
	}];
	repository.approval_fails = true;
	let repository = Arc::new(repository);
	let model = model(repository.clone(), vec![calling(PLUGIN_TOOL)]);
	let mut job = offering(job(model), &snapshot, pinned);
	job.input.mode = "real".into();
	job.input.profile_id = Some("profile".into());
	job.profile = Some(ProfilePin {
		id: "profile".into(),
		revision: 7,
		tenant: "tenant".into(),
		rules: repository.rules.clone(),
	});
	job.tool_references = BTreeMap::from([(PLUGIN_TOOL.to_owned(), permitted)]);
	assert!(
		simulate(&execution(repository.clone()), session().id, &job)
			.await
			.is_err()
	);
	// The runtime settles a dropped wait from what is durable.
	crate::OutsideTx::test_root(async |outside| {
		settle(
			outside,
			repository.as_ref(),
			session().id,
			&job.input.message,
			Err(Failure::TimedOut),
		)
		.await
	})
	.await
	.unwrap();
	let state = repository.state.lock().unwrap();
	assert_eq!(state.approvals, 1);
	let outcome = state.finished.as_ref().unwrap();
	assert_eq!(outcome.status, "timed_out");
	assert_eq!(
		outcome.error.as_deref(),
		Some("test approval was not answered before the time limit")
	);
	let conversation = outcome.conversation.as_array().unwrap();
	assert_eq!(conversation.len(), 2);
	assert_eq!(conversation[1]["role"], "assistant");
	assert_eq!(conversation[1]["tool_calls"][0]["name"], PLUGIN_TOOL);
	assert_eq!(
		outcome.usage,
		json!({"input_tokens":3,"output_tokens":5,"usage_complete":true})
	);
	assert_eq!(outcome.tool_calls, json!([]));
}
