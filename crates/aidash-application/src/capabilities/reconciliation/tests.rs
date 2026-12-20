use super::*;
use crate::ports::capabilities::reconciliation::PermissionVerdict;
use aidash_domain::capabilities::operations::{FileScope, MountedFile};
use aidash_domain::{
	RunControl, RunMetadata, RunPhase,
	capabilities::{
		CoreCapabilities,
		operations::reconciliation::{Area, Limits},
	},
};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use serde_json::Value;
use std::sync::{Arc, Mutex};
struct Trace {
	operation: Snapshot,
	area: Area,
	run: RunMetadata,
	limits: Limits,
	timeout_ceiling: Option<u64>,
	capabilities: CoreCapabilities,
	health: Value,
	observed: Value,
	download: Value,
	files: Vec<MountedFile>,
	chunks: Vec<Vec<u8>>,
	calls: Vec<String>,
	saved: Vec<Snapshot>,
	events: Vec<Value>,
	published: Vec<MountedFile>,
	external_history: Vec<(Uuid, Uuid, Vec<Value>)>,
	commit: bool,
	scopes: usize,
	failure: Option<(String, bool)>,
	/// Request bodies sent to the runner.
	bodies: Vec<Value>,
	claude_auth_mode: aidash_domain::external_agent::ClaudeAuthMode,
	claude_gateway: Option<Result<Option<crate::external_agent::ExternalAgentGateway>>>,
	permission_verdict: crate::ports::capabilities::reconciliation::PermissionVerdict,
	permissions_asked: Vec<crate::ports::capabilities::reconciliation::ExternalAgentPermission>,
}
#[derive(Clone)]
struct Repository(Arc<Mutex<Trace>>);
struct Scope {
	repository: Repository,
	pending: Option<Snapshot>,
}
#[fixture]
fn repository() -> Repository {
	Repository(Arc::new(Mutex::new(Trace {
		operation: Snapshot {
			id: Uuid::from_u128(1),
			area_id: Uuid::from_u128(2),
			run_id: Uuid::from_u128(3),
			tenant: "tenant".into(),
			principal: "owner".into(),
			credential_id: Uuid::from_u128(4),
			subjects: json!(["owner"]),
			digest: "digest".into(),
			kind: "shell".into(),
			state: "submitted".into(),
			epoch: 5,
			generation: 6,
			revision: 7,
			policy_revision: 8,
			input: json!({"command":"echo fixture","seconds":1}),
			result: json!({}),
			runner_instance: Some("runner".into()),
		},
		area: Area {
			id: Uuid::from_u128(2),
			thread_id: Uuid::from_u128(10),
			generation: 6,
			revision: 7,
			epoch: 5,
			manifest: json!([]),
		},
		run: RunMetadata {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::from_u128(3),
			task_id: Uuid::from_u128(9),
			thread_id: Uuid::from_u128(10),
			home_node: "aidash://local".into(),
			agent_id: "agent".into(),
			agent_version: "1".into(),
			phase: RunPhase::Ready,
			control: RunControl::Active,
			step: 0,
			revision: 1,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			error: None,
			lease_owner: None,
			lease_until: None,
			updated_at: chrono::Utc::now(),
		},
		limits: Limits {
			admission: true,
			working_bytes: 1024,
			output_bytes: 1024,
			read_bytes: 8,
			maximum_seconds: 600,
		},
		timeout_ceiling: None,
		capabilities: CoreCapabilities {
			shell: true,
			python: true,
			..Default::default()
		},
		health: json!({"instance":"runner","protocol":"aidash-runner/1","verified":true,"image":"image","runtime_class":"runsc","probe":{"resources":{"cpu":1,"memory_bytes":100,"swap_bytes":0,"processes":20,"working_bytes":200,"temporary_bytes":300}}}),
		observed: json!({"status":"running","stdout":""}),
		download: Value::Null,
		files: vec![],
		chunks: vec![],
		calls: vec![],
		saved: vec![],
		events: vec![],
		published: vec![],
		external_history: vec![],
		commit: false,
		scopes: 0,
		failure: None,
		bodies: vec![],
		claude_auth_mode: aidash_domain::external_agent::ClaudeAuthMode::SubscriptionOAuth,
		permission_verdict: crate::ports::capabilities::reconciliation::PermissionVerdict::Reject,
		permissions_asked: vec![],
		claude_gateway: None,
	})))
}
impl Repository {
	fn call(&self, name: &str) -> Result<()> {
		let mut trace = self.0.lock().unwrap();
		trace.calls.push(name.into());
		if let Some((boundary, forbidden)) = &trace.failure
			&& boundary == name
		{
			if *forbidden {
				Err(Error::Forbidden)
			} else {
				Err(Error::Internal(format!("fault:{name}")))
			}
		} else {
			Ok(())
		}
	}
}
impl Drop for Scope {
	fn drop(&mut self) {
		let mut trace = self.repository.0.lock().unwrap();
		trace.scopes -= 1;
		trace.calls.push("drop".into());
	}
}
#[async_trait]
impl OperationReconciliationRepository for Repository {
	fn health_profile(
		&self,
	) -> Result<aidash_domain::capabilities::operations::runner::HealthProfile> {
		Ok(
			aidash_domain::capabilities::operations::runner::HealthProfile {
				image: "image".into(),
				runtime_class: "runsc".into(),
				cpu: 1,
				memory_bytes: 100,
				processes: 20,
				working_bytes: 200,
				temporary_bytes: 300,
			},
		)
	}
	async fn snapshot(&self, id: Uuid) -> Result<Snapshot> {
		assert_eq!(id, Uuid::from_u128(1));
		self.call("snapshot")?;
		Ok(self.0.lock().unwrap().operation.clone())
	}
	async fn begin(&self, _: &Snapshot) -> Result<Box<dyn OperationReconciliationScope + '_>> {
		self.call("begin")?;
		self.0.lock().unwrap().scopes += 1;
		Ok(Box::new(Scope {
			repository: self.clone(),
			pending: None,
		}))
	}
	async fn withdraw(&self, snapshot: &Snapshot) -> Result<()> {
		assert_eq!(snapshot.id, Uuid::from_u128(1));
		assert_eq!(snapshot.area_id, Uuid::from_u128(2));
		self.call("withdraw")
	}
	async fn read_external_material(
		&self,
		_: &Snapshot,
		_material: &crate::external_agent::ResolvedMaterial,
		_offset: u64,
	) -> Result<Vec<u8>> {
		assert_eq!(
			self.0.lock().unwrap().scopes,
			0,
			"read_external_material called while scope is open"
		);
		Ok(b"wrong version".to_vec())
	}
}
#[async_trait]
impl RunnerTransport for Repository {
	async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
		assert_eq!(
			self.0.lock().unwrap().scopes,
			0,
			"Runner called while OperationReconciliationScope is open"
		);
		self.call(&format!("request:{method}:{path}"))?;
		// Tests that set no download read the `abc` output chunk.
		if method == "GET" && path.contains("/files/") && self.0.lock().unwrap().download.is_null()
		{
			return Ok(
				json!({"data":STANDARD.encode("abc"),"offset":0,"size":3,"digest":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}),
			);
		}
		if path == "/v1/operations" {
			assert!(body.unwrap()["operation_id"] == json!(Uuid::from_u128(1)));
		}
		let mut trace = self.0.lock().unwrap();
		trace.bodies.extend(body.cloned());
		if path == "/v1/health" {
			return Ok(trace.health.clone());
		}
		if method == "GET" && path == aidash_domain::external_agent::JOBS_PATH {
			let mut response = json!({
				"protocol": "aidash-external-agent-jobs/1",
				"verified": true,
				"sign_in": trace.health["sign_in"],
			});
			if !trace.health["capabilities"].is_null() {
				response["capabilities"] = trace.health["capabilities"].clone();
			}
			return Ok(response);
		}
		if path.starts_with(aidash_domain::external_agent::JOBS_PATH) {
			if path.ends_with("/ack") {
				return Ok(json!({"acknowledged":true}));
			}
			if path.ends_with("/auth") {
				return Ok(json!({
					"flow": "loopback_redirect",
					"harness": "codex",
					"authorization_url": "https://auth.openai.com/oauth/authorize?response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=fake-state",
					"callback_host": "127.0.0.1",
					"callback_port": 1455,
					"callback_path": "/auth/callback"
				}));
			}
		}
		if path.contains("/files/") {
			return Ok(trace.download.clone());
		}
		Ok(trace.observed.clone())
	}
}
#[async_trait]
impl OperationReconciliationScope for Scope {
	fn limits(&self) -> Limits {
		self.repository.0.lock().unwrap().limits
	}
	fn timeout_ceiling(&self, _: &str) -> Option<u64> {
		self.repository.0.lock().unwrap().timeout_ceiling
	}
	async fn load(&mut self, _: Uuid, run: Uuid) -> Result<Loaded> {
		assert_eq!(run, Uuid::from_u128(3));
		self.repository.call("load")?;
		let trace = self.repository.0.lock().unwrap();
		Ok(Loaded {
			run: trace.run.clone(),
			area: trace.area.clone(),
			operation: trace.operation.clone(),
		})
	}
	async fn configuration(&mut self) -> Result<CoreCapabilities> {
		self.repository.call("configuration")?;
		Ok(self.repository.0.lock().unwrap().capabilities.clone())
	}
	async fn require_builtin(&mut self, kind: &str) -> Result<()> {
		self.repository.call(&format!("require:{kind}"))
	}
	async fn set_area(&mut self, state: &str) -> Result<()> {
		self.repository.call(&format!("area:{state}"))
	}
	async fn persist(&mut self, operation: &Snapshot) -> Result<()> {
		self.repository.call("persist")?;
		self.repository
			.0
			.lock()
			.unwrap()
			.saved
			.push(operation.clone());
		self.pending = Some(operation.clone());
		Ok(())
	}
	async fn dispatch_files(&mut self, _: &Snapshot) -> Result<Vec<MountedFile>> {
		self.repository.call("dispatch_files")?;
		Ok(self.repository.0.lock().unwrap().files.clone())
	}
	async fn upload_files(&mut self, _: &Snapshot) -> Result<Vec<MountedFile>> {
		self.repository.call("upload_files")?;
		Ok(self.repository.0.lock().unwrap().files.clone())
	}
	async fn read_chunk(&mut self, _: &MountedFile, _: u64) -> Result<Vec<u8>> {
		self.repository.call("read_chunk")?;
		let mut trace = self.repository.0.lock().unwrap();
		Ok(if trace.chunks.is_empty() {
			vec![]
		} else {
			trace.chunks.remove(0)
		})
	}
	async fn record_external_agent_history(
		&mut self,
		run: Uuid,
		exchange: Uuid,
		records: Vec<Value>,
	) -> Result<()> {
		self.repository.call("external_history")?;
		self.repository
			.0
			.lock()
			.unwrap()
			.external_history
			.push((run, exchange, records));
		Ok(())
	}
	async fn open_external_agent_sign_in(
		&mut self,
		operation: Uuid,
		_job: Uuid,
		harness: &str,
	) -> Result<Uuid> {
		assert_eq!(operation, Uuid::from_u128(1));
		assert_eq!(harness, "codex");
		self.repository.call("open_external_agent_sign_in")?;
		Ok(Uuid::from_u128(88))
	}
	async fn close_external_agent_sign_in(&mut self, request: Uuid, done: bool) -> Result<()> {
		assert_eq!(request, Uuid::from_u128(88));
		assert!(done);
		self.repository.call("close_external_agent_sign_in")
	}
	fn external_agent_claude_auth_mode(&self) -> aidash_domain::external_agent::ClaudeAuthMode {
		self.repository.0.lock().unwrap().claude_auth_mode
	}
	fn external_agent_permission_wait_seconds(&self) -> Option<u64> {
		Some(86_400)
	}
	async fn external_agent_permission(
		&mut self,
		request: crate::ports::capabilities::reconciliation::ExternalAgentPermission,
	) -> Result<crate::ports::capabilities::reconciliation::PermissionVerdict> {
		let mut trace = self.repository.0.lock().unwrap();
		trace.permissions_asked.push(request);
		Ok(trace.permission_verdict)
	}
	async fn external_agent_claude_gateway(
		&mut self,
		operation: Uuid,
	) -> Result<Option<crate::external_agent::ExternalAgentGateway>> {
		assert_eq!(operation, Uuid::from_u128(1));
		self.repository.call("external_agent_claude_gateway")?;
		let trace = self.repository.0.lock().unwrap();
		match &trace.claude_gateway {
			Some(Ok(gateway)) => Ok(gateway.clone()),
			Some(Err(error)) => Err(Error::Invalid(error.to_string())),
			None => Ok(None),
		}
	}
	async fn event(&mut self, data: Value) -> Result<()> {
		self.repository.call("event")?;
		self.repository.0.lock().unwrap().events.push(data);
		Ok(())
	}
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()> {
		self.repository.call("finish")?;
		let mut trace = self.repository.0.lock().unwrap();
		trace.commit = result.is_ok();
		if result.is_ok()
			&& let Some(operation) = &self.pending
		{
			trace.operation = operation.clone();
		}
		result
	}
}

async fn run(repository: &Repository) -> Result<()> {
	drive(repository, repository, Uuid::from_u128(1)).await
}
#[rstest]
#[tokio::test]
async fn a_prepared_operation_journals_submission_before_dispatching_to_another_process(
	repository: Repository,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = "prepared".into();
		trace.operation.runner_instance = None;
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(
		trace.calls,
		vec![
			"snapshot",
			"begin",
			"load",
			"configuration",
			"require:shell",
			"finish",
			"drop",
			"request:GET:/v1/health",
			"begin",
			"load",
			"configuration",
			"require:shell",
			"dispatch_files",
			"persist",
			"finish",
			"drop"
		]
	);
	assert_eq!(trace.saved.len(), 1);
	assert_eq!(trace.saved[0].state, "submitted");
	assert_eq!(trace.saved[0].runner_instance.as_deref(), Some("runner"));
	assert_eq!(trace.saved[0].result["dispatch_pending"], true);
	assert_eq!(
		trace.saved[0].result["dispatch_request"]["operation_id"],
		json!(Uuid::from_u128(1))
	);
	assert!(trace.events.is_empty());
	assert!(trace.commit);
}
#[rstest]
#[tokio::test]
async fn a_prepared_cancelled_operation_never_contacts_the_runner(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = "prepared".into();
		trace.run.control = RunControl::Cancelled;
		trace.capabilities.shell = false;
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(
		trace.calls,
		vec![
			"snapshot",
			"begin",
			"load",
			"area:active",
			"persist",
			"finish",
			"drop"
		]
	);
	assert_eq!(trace.saved[0].state, "cancelled");
	assert_eq!(
		trace.saved[0].result,
		json!({"termination_confirmed":true,"effects_may_have_occurred":false})
	);
}
#[rstest]
#[case::begin("begin")]
#[case::current_run("load")]
#[case::configuration("configuration")]
#[case::tool_authority("require:shell")]
#[tokio::test]
async fn withdrawn_authority_narrows_to_cancellation_instead_of_driving_effects(
	repository: Repository,
	#[case] boundary: &str,
) {
	repository.0.lock().unwrap().failure = Some((boundary.into(), true));
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.calls.last().unwrap(), "withdraw");
	assert!(trace.saved.is_empty());
	assert!(!trace.commit);
}
#[rstest]
#[case::snapshot("snapshot")]
#[case::begin("begin")]
#[case::current_run("load")]
#[case::runner("request:GET:/v1/health")]
#[case::persist("persist")]
#[case::finish("finish")]
#[tokio::test]
async fn external_failures_keep_their_identity_without_impersonating_withdrawal(
	repository: Repository,
	#[case] boundary: &str,
) {
	repository.0.lock().unwrap().failure = Some((boundary.into(), false));
	let outcome = run(&repository).await;
	if boundary == "request:GET:/v1/health" {
		assert!(
			matches!(outcome, Err(Error::Conflict(message)) if message.starts_with("RUNTIME_UNAVAILABLE"))
		);
	} else {
		assert!(
			matches!(outcome, Err(Error::Internal(message)) if message==format!("fault:{boundary}"))
		);
	}
	let trace = repository.0.lock().unwrap();
	assert!(!trace.calls.contains(&"withdraw".into()));
	assert!(trace.saved.is_empty());
	if boundary != "request:GET:/v1/health" {
		assert!(!trace.commit);
	}
}
#[rstest]
#[tokio::test]
async fn mismatched_writer_fences_stop_before_health_or_dispatch(repository: Repository) {
	repository.0.lock().unwrap().area.epoch += 1;
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(!trace.calls.iter().any(|call| call.starts_with("request:")));
	assert_eq!(trace.calls.last().unwrap(), "withdraw");
}
#[rstest]
#[tokio::test]
async fn changed_runner_identity_records_uncertainty_without_resubmitting(repository: Repository) {
	repository.0.lock().unwrap().health["instance"] = json!("replacement");
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "uncertain");
	assert_eq!(
		trace.saved[0].result,
		json!({"error":"runner journal identity changed"})
	);
	assert!(trace.calls.contains(&"area:uncertain".into()));
	assert!(trace.events.is_empty());
	assert!(
		!trace
			.calls
			.iter()
			.any(|call| call.contains("/v1/operations"))
	);
}
#[rstest]
#[case::accepted("accepted", "submitted")]
#[case::starting("starting", "submitted")]
#[case::running("running", "running")]
#[case::finishing("finishing", "running")]
#[tokio::test]
async fn active_runner_states_keep_the_original_progress_mapping(
	repository: Repository,
	#[case] observed: &str,
	#[case] expected: &str,
) {
	repository.0.lock().unwrap().observed = json!({"status":observed,"stdout":STANDARD.encode("こんにちは"),"stdout_offset":10,"truncated":true});
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, expected);
	assert_eq!(
		trace.saved[0].result,
		json!({"preview":"ちは","preview_bytes":STANDARD.encode("ちは"),"preview_offset":19,"truncated":true})
	);
	assert_eq!(trace.events.len(), 1);
	assert!(trace.commit);
}
/// The command's deadline counts from these, and only the runner knows them.
#[rstest]
#[case::shell(json!({"status":"running","stdout":"","started_at":1000.5,"running_at":1002.0}), Some(1000.5))]
#[case::python(json!({"status":"running","stdout":"","running_at":1002.0}), Some(1002.0))]
#[case::not_started(json!({"status":"accepted","stdout":""}), None)]
#[tokio::test]
async fn an_active_operation_keeps_when_its_command_started(
	repository: Repository,
	#[case] observed: Value,
	#[case] started_at: Option<f64>,
) {
	repository.0.lock().unwrap().observed = observed;
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].result["started_at"].as_f64(), started_at);
}
#[rstest]
#[tokio::test]
async fn running_preview_preserves_the_runner_bytes_and_absolute_offset(repository: Repository) {
	repository.0.lock().unwrap().observed = json!({"status":"running", "stdout":STANDARD.encode([0xff, b'x']), "stdout_offset":4, "truncated":false});
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(
		trace.saved[0].result,
		json!({"preview":"�x", "preview_bytes":STANDARD.encode([0xff, b'x']), "preview_offset":4, "truncated":false})
	);
}

#[rstest]
#[tokio::test]
async fn running_preview_keeps_a_standalone_invalid_initial_byte(repository: Repository) {
	repository.0.lock().unwrap().observed = json!({"status":"running", "stdout":STANDARD.encode([0x80, b'x']), "stdout_offset":0, "truncated":false});
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(
		trace.saved[0].result,
		json!({"preview":"�x", "preview_bytes":STANDARD.encode([0x80, b'x']), "preview_offset":0, "truncated":false})
	);
}

#[rstest]
#[tokio::test]
async fn a_pending_dispatch_uploads_the_existing_inputs_before_start_and_records_the_observed_result(
	repository: Repository,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.result = json!({"dispatch_pending":true});
		trace.observed = json!({"status":"awaiting_files"});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let dispatch = trace
		.calls
		.iter()
		.position(|call| call == "request:POST:/v1/operations")
		.unwrap();
	let upload = trace
		.calls
		.iter()
		.position(|call| call == "upload_files")
		.unwrap();
	let start = trace
		.calls
		.iter()
		.position(|call| call.ends_with("/start"))
		.unwrap();
	assert!(dispatch < upload && upload < start);
	assert_eq!(trace.saved[0].state, "submitted");
	assert_eq!(trace.saved[0].result["dispatch_pending"], true);
	assert!(trace.saved[0].result["dispatch_request"].is_object());
	assert_eq!(trace.saved[1].state, "submitted");
	assert_eq!(trace.saved[1].result, json!({}));
}
#[rstest]
#[tokio::test]
async fn absent_runner_state_becomes_uncertain_instead_of_replaying_execution(
	repository: Repository,
) {
	repository.0.lock().unwrap().observed = json!({"status":"absent"});
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "uncertain");
	assert_eq!(
		trace.saved[0].result,
		json!({"error":"runner lost a previously accepted operation"})
	);
	assert!(trace.calls.contains(&"area:uncertain".into()));
}
#[rstest]
#[case::completed("completed")]
#[case::cancelled("cancelled")]
#[case::failed("failed")]
#[tokio::test]
async fn confirmed_unexecuted_operations_need_no_output_publication(
	repository: Repository,
	#[case] status: &str,
) {
	repository.0.lock().unwrap().observed =
		json!({"status":status,"termination_confirmed":true,"executed":false});
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, status);
	assert_eq!(
		trace.saved[0].result,
		json!({"termination_confirmed":true,"effects_may_have_occurred":false,"runner_acknowledged":false})
	);
	assert!(trace.published.is_empty());
	assert!(trace.events.is_empty());
}

#[rstest]
#[tokio::test]
async fn a_shell_writer_is_not_confirmed_stopped_by_a_python_freeze_claim(repository: Repository) {
	repository.0.lock().unwrap().observed =
		json!({"status":"completed","writer_frozen":true,"termination_confirmed":false});
	assert!(
		matches!(run(&repository).await,Err(Error::Internal(message)) if message=="invalid runner operation state")
	);
	let trace = repository.0.lock().unwrap();
	assert!(trace.saved.is_empty());
	assert!(!trace.commit);
}
#[rstest]
#[tokio::test]
async fn cancelling_a_running_operation_uses_the_same_runner_identity_and_cancel_endpoint(
	repository: Repository,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = "cancelling".into();
		trace.observed = json!({"status":"running","stdout":""});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(trace.calls.contains(&"request:GET:/v1/health".into()));
	assert!(
		trace
			.calls
			.iter()
			.any(|call| call.starts_with("request:POST:") && call.ends_with("/cancel"))
	);
	assert_eq!(trace.saved[0].state, "cancelling");
	assert!(!trace.calls.contains(&"configuration".into()));
}
/// However the stop came about, an operation that may not have reached the
/// Runner is never sent. The Runner refuses a later send and answers that the
/// command did not run, so nothing changed and the Run goes on.
#[rstest]
#[case::agent_cancel("cancelling", RunControl::Active, RunPhase::Ready, true)]
#[case::person_cancelled_the_run("submitted", RunControl::Cancelled, RunPhase::Ready, true)]
#[case::run_ended("submitted", RunControl::Active, RunPhase::Completed, true)]
#[case::admission_off("submitted", RunControl::Active, RunPhase::Ready, false)]
#[tokio::test]
async fn a_stopped_pending_operation_is_refused_and_ends_without_effects(
	repository: Repository,
	#[case] state: &str,
	#[case] control: RunControl,
	#[case] phase: RunPhase,
	#[case] admission: bool,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = state.into();
		trace.operation.result = json!({"dispatch_pending":true});
		trace.run.control = control;
		trace.run.phase = phase;
		trace.limits.admission = admission;
		trace.observed =
			json!({"status":"cancelled","termination_confirmed":true,"executed":false});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(
		trace.bodies,
		vec![json!({"digest":"digest","instance":"runner"})]
	);
	assert!(
		!trace
			.calls
			.contains(&"request:POST:/v1/operations".to_owned())
	);
	assert_eq!(trace.saved[0].state, "cancelled");
	assert_eq!(
		trace.saved[0].result,
		json!({"termination_confirmed":true,"effects_may_have_occurred":false,"runner_acknowledged":false})
	);
	assert!(trace.calls.contains(&"area:active".to_owned()));
	assert!(trace.published.is_empty());
	assert!(trace.commit);
}
/// A refusal the server never committed (its reply was lost, or the commit
/// failed) leaves the operation unsent in the journal. The next pass sends it
/// again, and the Runner answers with the refusal it recorded. That settles the
/// operation: it neither runs nor stays pending.
#[rstest]
#[tokio::test]
async fn a_resent_operation_the_runner_already_refused_ends_without_effects(
	repository: Repository,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.result = json!({"dispatch_pending":true});
		trace.observed = json!({"operation_id":Uuid::from_u128(1),"digest":"digest","status":"cancelled",
			"termination_confirmed":true,"executed":false});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(
		trace
			.calls
			.contains(&"request:POST:/v1/operations".to_owned())
	);
	assert!(!trace.calls.iter().any(|call| call.ends_with("/start")));
	assert!(!trace.calls.contains(&"upload_files".to_owned()));
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, "cancelled");
	assert_eq!(
		saved.result,
		json!({"termination_confirmed":true,"effects_may_have_occurred":false,"runner_acknowledged":false})
	);
	assert!(trace.calls.contains(&"area:active".to_owned()));
	assert!(trace.published.is_empty());
	assert!(trace.commit);
}
#[rstest]
#[case::shell("shell", None)]
#[tokio::test]
async fn every_kind_of_pending_operation_ends_the_same_way(
	repository: Repository,
	#[case] kind: &str,
	#[case] python: Option<&str>,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.kind = kind.into();
		trace.operation.state = "cancelling".into();
		trace.operation.result = json!({"dispatch_pending":true});
		trace.observed =
			json!({"status":"cancelled","termination_confirmed":true,"executed":false});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "cancelled");
	assert!(trace.calls.contains(&"area:active".to_owned()));
	assert_eq!(
		trace
			.calls
			.iter()
			.find(|call| call.starts_with("python:"))
			.map(String::as_str),
		python
	);
}
/// A send that did arrive is an ordinary cancel, and the reply clears the intent.
#[rstest]
#[tokio::test]
async fn a_pending_operation_the_runner_holds_is_cancelled_as_usual(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = "cancelling".into();
		trace.operation.result = json!({"dispatch_pending":true});
		trace.observed = json!({"status":"accepted","stdout":""});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "cancelling");
	assert_eq!(trace.saved[0].result["dispatch_pending"], Value::Null);
}
#[rstest]
#[tokio::test]
async fn a_cancel_after_the_runner_answered_asks_for_no_refusal(repository: Repository) {
	repository.0.lock().unwrap().operation.state = "cancelling".into();
	run(&repository).await.unwrap();
	assert!(repository.0.lock().unwrap().bodies.is_empty());
}
/// A replaced journal proves nothing about what the old Runner did, so neither
/// its absence nor a new Runner's word can say that nothing ran.
#[rstest]
#[case::runner_replaced(json!({"instance":"replacement"}), json!({"status":"cancelled","termination_confirmed":true,"executed":false}))]
#[case::runner_says_absent(json!({"instance":"runner"}), json!({"status":"absent"}))]
#[tokio::test]
async fn a_pending_cancel_the_runner_cannot_prove_stays_uncertain(
	repository: Repository,
	#[case] health: Value,
	#[case] observed: Value,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = "cancelling".into();
		trace.operation.result = json!({"dispatch_pending":true});
		trace.health = health;
		trace.observed = observed;
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "uncertain");
	assert!(trace.calls.contains(&"area:uncertain".to_owned()));
}
#[rstest]
#[tokio::test]
async fn short_input_reads_stop_before_starting_the_runner(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.observed = json!({"status":"awaiting_files"});
		trace.files = vec![MountedFile {
			file_id: Uuid::from_u128(11),
			path: "input".into(),
			digest: "digest".into(),
			size: 1,
			media_type: "text/plain".into(),
			scope: FileScope::Working,
			provenance: json!({}),
		}];
	}
	assert!(
		matches!(run(&repository).await,Err(Error::Conflict(message)) if message=="OBJECT_INTEGRITY")
	);
	let trace = repository.0.lock().unwrap();
	assert!(!trace.calls.iter().any(|call| call.ends_with("/start")));
	assert!(trace.saved.is_empty());
}
#[rstest]
#[tokio::test]
async fn oversized_previews_fail_without_publishing_or_journaling_a_result(repository: Repository) {
	repository.0.lock().unwrap().observed =
		json!({"status":"running","stdout":STANDARD.encode(vec![b'x';16385])});
	assert!(
		matches!(run(&repository).await,Err(Error::Invalid(message)) if message=="runner preview limit")
	);
	let trace = repository.0.lock().unwrap();
	assert!(trace.saved.is_empty());
	assert!(!trace.commit);
}
/// What the runner reports when a command's Time Limit passed while it ran.
fn past_its_limit(status: &str, exit_code: i64) -> Value {
	json!({"status":status,"termination_confirmed":true,"executed":true,"files":[],
		"stdout":STANDARD.encode("stdout"),"displays":[],"exit_code":exit_code,"error":null,
		"deadline_expired":true})
}
/// The limit decides, whatever exit code the command then gave and whoever
/// stopped it. Its files are published, so the error can say they were saved.
/// A command that ended before its limit keeps the runner's own word, and its
/// result does not grow a field that says nothing happened.
/// Nothing was saved, so the refusal stays the error and the limit is added to it.
/// A lost shell writer may still hold the Area.
#[rstest]
#[tokio::test]
async fn a_lost_shell_operation_with_a_live_writer_stays_uncertain(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.observed =
			json!({"status":"uncertain","error":"sandbox lost","termination_confirmed":false});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "uncertain");
	assert!(trace.calls.contains(&"area:uncertain".into()));
}

#[rstest]
#[tokio::test]
async fn unconfirmed_stop_stays_active_and_keeps_the_area_busy(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = "running".into();
		trace.observed = json!({"status":"cancelling","stdout":"","termination_confirmed":false,"output_fetched_at":1234});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "cancelling");
	assert!(trace.saved[0].active());
	assert_eq!(trace.saved[0].result["output_fetched_at"], 1234);
	assert_eq!(trace.saved[0].result["error"]["code"], "STOP_UNCONFIRMED");
	assert!(!trace.calls.iter().any(|call| call.starts_with("area:")));
	assert!(trace.published.is_empty());
}

#[rstest]
#[tokio::test]
async fn stopped_uncertain_shell_reopens_without_publishing_and_preserves_error(
	repository: Repository,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = "running".into();
		trace.observed = json!({"status":"uncertain","termination_confirmed":true,
			"error":{"code":"OUTPUT_LOST","message":"File changes were not saved."}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "uncertain");
	assert_eq!(
		trace.saved[0].result["error"]["message"],
		"File changes were not saved."
	);
	assert!(trace.calls.contains(&"area:active".into()));
	assert!(trace.published.is_empty());
}

/// What the runner reports when its collector refused to export `/work` (#682).
#[rstest]
#[tokio::test]
async fn timeout_advice_respects_the_binding_ceiling(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.timeout_ceiling = Some(120);
		trace.operation.input["seconds"] = json!(120);
		trace.observed = past_its_limit("failed", 143);
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let message = trace.saved[0].result["error"]["message"].as_str().unwrap();
	assert!(!message.contains("raise timeout_seconds"), "{message}");
}

#[rstest]
#[tokio::test]
async fn a_finished_shell_row_publishes_nothing(repository: Repository) {
	// Agent commands run in Execution Pods (#745); a per-command row that still
	// finishes here fails without touching the Working Area.
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.kind = "shell".into();
		trace.observed = json!({"status":"completed","termination_confirmed":true,"executed":true,"exit_code":0,"stdout":"","files":[]});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, "failed");
	assert_eq!(
		trace.saved[0].result["error"]["code"],
		"EXECUTION_PATH_REMOVED"
	);
	assert!(trace.published.is_empty());
	assert!(trace.calls.contains(&"area:active".to_owned()));
}

#[rstest]
#[tokio::test]
async fn external_agent_opt_out_prevents_dispatch_of_a_prepared_operation(repository: Repository) {
	use aidash_domain::external_agent::TOOL;
	{
		let mut trace = repository.0.lock().unwrap();
		assert!(!trace.capabilities.external_agent);
		trace.operation.kind = TOOL.into();
		trace.operation.state = "prepared".into();
		trace.operation.runner_instance = None;
		trace.operation.input = json!({"profile_id":"person-hash", "job":{"harness":"claude_code",
			"request":{"operation":"prompt","text":"Make an outline"}}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(trace.calls.iter().any(|call| call == "withdraw"));
	assert!(!trace.calls.iter().any(|call| call.starts_with("request:")));
	assert!(trace.bodies.is_empty());
	assert!(trace.saved.is_empty());
	assert!(!trace.commit);
}

#[rstest]
#[tokio::test]
async fn external_agent_dispatch_is_committed_once_and_finishes_with_run_history(
	repository: Repository,
) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL};
	let id = Uuid::from_u128(1);
	let run_id = Uuid::from_u128(3);
	let records = vec![
		json!({"session_id":"delegated", "source":"client", "method":"session/prompt",
			"observed_at_unix_ms":1000, "payload":{"phase":"queued"}}),
		json!({"session_id":"delegated", "source":"replayed", "method":"session/update",
			"observed_at_unix_ms":1010,
			"payload":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Older answer"}}}),
		json!({"session_id":"child", "source":"live", "method":"session/update",
			"observed_at_unix_ms":1020,
			"payload":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Child reply"}}}),
		json!({"session_id":"delegated", "source":"live", "method":"session/update",
			"observed_at_unix_ms":1250,
			"payload":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Slide outline ready"}}}),
		json!({"session_id":"delegated", "source":"live", "method":"session/prompt",
			"observed_at_unix_ms":1700,"payload":{"phase":"response","stopReason":"end_turn"}}),
	];
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "prepared".into();
		trace.operation.runner_instance = None;
		trace.operation.input = json!({"profile_id":"person-hash", "job":{"harness":"claude_code",
			"request":{"operation":"prompt","text":"Make an outline"}}});
		// The isolated job is independent of a mutable Area revision.
		trace.area.revision += 1;
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		assert!(trace.commit && trace.bodies.is_empty());
		let saved = trace.saved.pop().unwrap();
		assert_eq!(saved.state, "submitted");
		assert_eq!(saved.result["dispatch_pending"], true);
		trace.operation = saved;
		trace.observed = json!({"operation_id":id,"status":"accepted"});
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		assert_eq!(trace.bodies.len(), 1);
		assert!(trace.calls.contains(&format!("request:POST:{JOBS_PATH}")));
		let saved = trace.saved.pop().unwrap();
		assert_eq!(saved.state, "running");
		trace.operation = saved;
		trace.observed = json!({"operation_id":id,"status":"completed","reply": {
			"status":"stopped","reason":"end_turn","prompt_queued":true,"session":"delegated",
			"history_truncated":false,"records":records}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(trace.commit);
	assert_eq!(trace.bodies.len(), 1);
	assert_eq!(trace.external_history, vec![(run_id, id, records)]);
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, "completed");
	assert_eq!(saved.result["response"], "Slide outline ready");
	assert_eq!(
		saved.result["turn_observation"],
		json!({"queued_at_unix_ms":1000,"first_response_at_unix_ms":1250,
			"stopped_at_unix_ms":1700,"first_response_ms":250,"turn_ms":700})
	);
	assert_eq!(saved.result["exchange_id"], json!(id));
	assert_eq!(saved.result["runner_acknowledged"], false);
	assert!(!trace.calls.iter().any(|call| call.starts_with("area:")));
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn external_agent_disconnect_recovers_history_without_repeating_the_prompt(
	repository: Repository,
	#[case] interrupted: bool,
) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL};

	let id = Uuid::from_u128(1);
	let run_id = Uuid::from_u128(3);
	let original = json!({"source":"client","session_id":"slide-session","sequence":1,
		"method":"session/prompt","payload":{"phase":"queued"}});
	let replayed = json!({"source":"replayed","session_id":"slide-session","sequence":2,
		"method":"session/update","payload":{"sessionUpdate":"agent_message_chunk"}});
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "running".into();
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code"}});
		trace.observed = json!({"operation_id":id,
			"status": if interrupted { "uncertain" } else { "completed" }, "reply":{
			"status":"failed","reason":"disconnected","prompt_queued":true,
			"session":"slide-session","history_truncated":interrupted,"records":[original.clone()]}});
	}
	run(&repository).await.unwrap();
	let replay_job = {
		let mut trace = repository.0.lock().unwrap();
		assert!(trace.bodies.is_empty());
		assert_eq!(trace.external_history, [(run_id, id, vec![original])]);
		trace.operation = trace.saved.pop().unwrap();
		assert_eq!(trace.operation.state, "running");
		assert_eq!(trace.operation.result["history_recovery"], "pending");
		assert_eq!(trace.operation.result["history_truncated"], interrupted);
		if interrupted {
			assert!(trace.operation.result["stop_reason"].is_null());
		}
		assert_eq!(trace.operation.result["status"], "uncertain");
		assert_eq!(trace.operation.result["termination_confirmed"], true);
		let job = crate::external_agent::replay_job(&trace.operation.result).unwrap();
		trace.observed = json!({"operation_id":job,"status":"accepted"});
		job
	};
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		assert_eq!(trace.bodies.len(), 1);
		assert_eq!(
			trace.bodies[0],
			json!({
				"operation_id":replay_job,"profile_id":"person-hash",
				"job":{"harness":"claude_code","timeout_seconds":45,
					"request":{"operation":"recover_history","session":"slide-session"}}
			})
		);
		assert!(
			trace
				.calls
				.contains(&format!("request:POST:{JOBS_PATH}/{id}/ack"))
		);
		trace.operation = trace.saved.pop().unwrap();
		trace.observed = json!({"operation_id":replay_job,
			"status": if interrupted { "uncertain" } else { "completed" }, "reply":{
			"status": if interrupted { "failed" } else { "history_replayed" },
			"prompt_queued":false,"session":"slide-session",
			"history_truncated":interrupted,"records":[{"source":"live","sequence":1}, replayed.clone()]}});
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation = trace.saved.pop().unwrap();
		assert_eq!(trace.operation.state, "running");
		assert_eq!(
			trace.operation.result["recovered_exchange_id"],
			json!(replay_job)
		);
		assert_eq!(
			trace.operation.result["history_recovery"],
			if interrupted { "partial" } else { "replayed" }
		);
		let mut expected = replayed;
		expected["sequence"] = json!(1);
		assert_eq!(
			trace.external_history[1],
			(run_id, replay_job, vec![expected])
		);
		assert!(
			!trace
				.calls
				.contains(&format!("request:POST:{JOBS_PATH}/{replay_job}/ack"))
		);
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let settled = trace.saved.last().unwrap();
	assert_eq!(settled.state, "uncertain");
	assert_eq!(settled.result["effects_may_have_occurred"], true);
	assert_eq!(settled.result["runner_acknowledged"], true);
	assert_eq!(crate::external_agent::replay_job(&settled.result), None);
	assert_eq!(trace.bodies.len(), 1);
	assert!(
		trace
			.calls
			.contains(&format!("request:POST:{JOBS_PATH}/{replay_job}/ack"))
	);
}

#[rstest]
#[tokio::test]
async fn external_agent_credential_withdrawal_never_replays_a_pending_submission(
	repository: Repository,
) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL};
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.kind = TOOL.into();
		trace.run.control = RunControl::Cancelled;
		trace.operation.result = json!({"dispatch_pending":true});
		trace.observed = json!({"operation_id":id,"status":"cancelled"});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(
		trace
			.calls
			.contains(&format!("request:POST:{JOBS_PATH}/{id}/cancel"))
	);
	assert!(!trace.calls.contains(&format!("request:POST:{JOBS_PATH}")));
	assert_eq!(trace.saved[0].state, "cancelled");
	assert_eq!(trace.saved[0].result["termination_confirmed"], true);
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn external_agent_reports_authentication_required_whether_the_prompt_was_queued(
	repository: Repository,
	#[case] prompt_queued: bool,
) {
	use aidash_domain::external_agent::TOOL;
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "running".into();
		trace.observed = json!({"operation_id":id,"status":"completed","reply": {
			"status":"failed","reason":"authentication_required","prompt_queued":prompt_queued,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, "failed");
	assert_eq!(saved.result["status"], "authentication_required");
	assert_eq!(saved.result["prompt_queued"], prompt_queued);
	assert_eq!(saved.result["effects_may_have_occurred"], prompt_queued);
}

#[rstest]
#[tokio::test]
async fn external_agent_sign_in_uses_the_same_profile_without_repeating_a_queued_prompt(
	repository: Repository,
) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL};
	let parent = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health["sign_in"] = json!(true);
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "running".into();
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"codex"}});
		trace.observed = json!({"operation_id":parent,"status":"completed","reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":true,
			"history_truncated":false,"records":[{"method":"session/prompt"}]}});
	}
	run(&repository).await.unwrap();
	let job = {
		let mut trace = repository.0.lock().unwrap();
		assert!(trace.bodies.is_empty());
		trace.operation = trace.saved.pop().unwrap();
		assert_eq!(trace.external_history.len(), 1);
		assert_eq!(
			crate::external_agent::view(parent, "running", &trace.operation.result)["status"],
			"running"
		);
		let job = crate::external_agent::login_job(&trace.operation.result).unwrap();
		trace.observed = json!({"operation_id":job,"status":"accepted"});
		job
	};
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		assert!(
			trace
				.calls
				.contains(&format!("request:POST:{JOBS_PATH}/{parent}/ack"))
		);
		assert_eq!(
			trace.bodies,
			vec![json!({"operation_id":job,"profile_id":"profile","job":{
			"harness":"codex","timeout_seconds":1890,"request":{"operation":"authenticate"}}})]
		);
		trace.operation = trace.saved.pop().unwrap();
		trace.observed = json!({"operation_id":job,"status":"dispatching"});
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation = trace.saved.pop().unwrap();
		assert_eq!(
			trace.operation.result["login"]["request"],
			json!(Uuid::from_u128(88))
		);
		trace.observed = json!({"operation_id":job,"status":"completed","reply":{
			"status":"authenticated","prompt_queued":false,"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation = trace.saved.pop().unwrap();
		assert_eq!(trace.operation.result["login"]["completed"], true);
		assert!(
			!trace
				.calls
				.contains(&format!("request:POST:{JOBS_PATH}/{job}/ack"))
		);
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert!(
		trace
			.calls
			.contains(&format!("request:POST:{JOBS_PATH}/{job}/ack"))
	);
	assert!(
		trace
			.calls
			.contains(&"close_external_agent_sign_in".to_owned())
	);
	assert_eq!(saved.result["status"], "authenticated");
	assert_eq!(saved.result["retry_after_sign_in"], false);
	assert_eq!(trace.bodies.len(), 1);
}

#[rstest]
#[tokio::test]
async fn external_agent_cancels_staging_when_source_bytes_no_longer_match(repository: Repository) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL};
	let id = Uuid::from_u128(1);
	let file = Uuid::from_u128(23);
	let digest = "a".repeat(64);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.input = json!({"materials": [{
			"source":{"kind":"file","file_id":file,"expected_digest":digest},
			"file":{"id":file,"path":"materials/brief.txt","digest":digest,"size":13}
		}]});
		trace.observed = json!({"operation_id":id,"status":"awaiting_files"});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(
		trace
			.calls
			.contains(&format!("request:POST:{JOBS_PATH}/{id}/cancel"))
	);
	assert!(
		!trace
			.calls
			.contains(&format!("request:POST:{JOBS_PATH}/{id}/start"))
	);
	assert_eq!(trace.saved.last().unwrap().result["error"], "FILE_CHANGED");
}

#[rstest]
#[tokio::test]
async fn claude_api_key_gateway_attaches_transiently_without_persisting_in_input(
	repository: Repository,
) {
	use aidash_domain::external_agent::{ClaudeAuthMode, GATEWAY_HEADER, JOBS_PATH, TOOL};
	let id = Uuid::from_u128(1);
	let gateway = crate::external_agent::ExternalAgentGateway {
		base_url: format!("http://10.0.0.5:8950/v3/external-agent-gateway/{id}"),
		headers: [(GATEWAY_HEADER.into(), "hmac-token-123".into())].into(),
	};
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.claude_auth_mode = ClaudeAuthMode::ApiKeyGateway;
		trace.claude_gateway = Some(Ok(Some(gateway.clone())));
		trace.operation.kind = TOOL.into();
		trace.operation.state = "submitted".into();
		trace.operation.result = json!({"dispatch_pending":true});
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code",
			"timeout_seconds":600,"request":{"operation":"prompt","text":"Draft deck"}}});
		trace.observed = json!({"operation_id":id,"status":"accepted"});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(trace.calls.contains(&format!("request:POST:{JOBS_PATH}")));
	assert_eq!(trace.bodies.len(), 1);
	assert_eq!(
		trace.bodies[0]["job"]["gateway"]["base_url"],
		gateway.base_url
	);
	assert_eq!(
		trace.bodies[0]["job"]["gateway"]["headers"][GATEWAY_HEADER],
		"hmac-token-123"
	);
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, "running");
	assert!(saved.input["job"].get("gateway").is_none());
	assert!(saved.result.get("gateway").is_none());
	assert!(!format!("{gateway:?}").contains("hmac-token-123"));
}

#[rstest]
#[tokio::test]
async fn claude_api_key_gateway_fails_fast_when_secret_unavailable_without_spawning_pod(
	repository: Repository,
) {
	use aidash_domain::external_agent::{ClaudeAuthMode, JOBS_PATH, TOOL};
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.claude_auth_mode = ClaudeAuthMode::ApiKeyGateway;
		trace.claude_gateway = Some(Err(Error::Invalid(
			aidash_domain::tenant_secrets::UNAVAILABLE.into(),
		)));
		trace.operation.kind = TOOL.into();
		trace.operation.state = "submitted".into();
		trace.operation.result = json!({"dispatch_pending":true});
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code",
			"timeout_seconds":600,"request":{"operation":"prompt","text":"Draft deck"}}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(!trace.calls.contains(&format!("request:POST:{JOBS_PATH}")));
	assert!(trace.bodies.is_empty());
	assert!(
		!trace
			.calls
			.iter()
			.any(|c| c == "open_external_agent_sign_in")
	);
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, "failed");
	assert_eq!(saved.result["status"], "anthropic_api_key_required");
}

#[rstest]
#[case(false, "anthropic_api_key_required")]
#[case(true, "anthropic_api_key_rejected")]
#[tokio::test]
async fn claude_api_key_gateway_never_enters_oauth_login_on_authentication_required(
	repository: Repository,
	#[case] prompt_queued: bool,
	#[case] expected_status: &str,
) {
	use aidash_domain::external_agent::{ClaudeAuthMode, TOOL};
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health["sign_in"] = json!(true);
		trace.capabilities.external_agent = true;
		trace.claude_auth_mode = ClaudeAuthMode::ApiKeyGateway;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "running".into();
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"claude_code"}});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":prompt_queued,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, "failed");
	assert_eq!(saved.result["status"], expected_status);
	assert!(saved.result.get("login").is_none());
	assert!(
		!trace
			.calls
			.iter()
			.any(|c| c == "open_external_agent_sign_in")
	);
}

#[rstest]
#[tokio::test]
async fn claude_subscription_oauth_preserves_sign_in_when_mode_is_subscription_oauth(
	repository: Repository,
) {
	use aidash_domain::external_agent::{ClaudeAuthMode, TOOL};
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health["sign_in"] = json!(true);
		trace.capabilities.external_agent = true;
		trace.claude_auth_mode = ClaudeAuthMode::SubscriptionOAuth;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "running".into();
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"claude_code"}});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":false,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, "running");
	assert!(crate::external_agent::login_job(&saved.result).is_some());
}

#[rstest]
#[case::allow(PermissionVerdict::Allow, Some("allow_once"))]
#[case::reject(PermissionVerdict::Reject, Some("reject_once"))]
#[case::pending(PermissionVerdict::Pending, None)]
#[tokio::test]
async fn external_agent_permission_requests_are_answered_by_the_persons_decision(
	repository: Repository,
	#[case] verdict: PermissionVerdict,
	#[case] answer: Option<&str>,
) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL, permission::PermissionAction};
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "running".into();
		trace.operation.runner_instance = Some("runner".into());
		trace.operation.input = json!({"profile_id":"person-hash", "job":{"harness":"codex",
			"request":{"operation":"prompt","text":"Build it"}}});
		trace.permission_verdict = verdict;
		trace.observed = json!({"operation_id":id,"status":"dispatching","permissions":[
			{"id":"p1","kind":"execute","title":"cargo build","locations":["/work"]},
			{"id":"p2","kind":"mystery","title":null,"locations":[]}]});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let asked: Vec<_> = trace
		.permissions_asked
		.iter()
		.map(|request| {
			(
				request.request.as_str(),
				request.harness.as_str(),
				request.action,
			)
		})
		.collect();
	assert_eq!(
		asked,
		vec![
			("p1", "codex", PermissionAction::Command),
			("p2", "codex", PermissionAction::AskPerson),
		]
	);
	for request in ["p1", "p2"] {
		let call = format!("request:POST:{JOBS_PATH}/{id}/permissions/{request}");
		assert_eq!(trace.calls.contains(&call), answer.is_some(), "{call}");
	}
	let expected: Vec<Value> = answer
		.into_iter()
		.flat_map(|answer| [json!({"answer": answer}), json!({"answer": answer})])
		.collect();
	assert_eq!(trace.bodies, expected);
}

#[rstest]
#[tokio::test]
async fn retried_operation_dispatch_sends_byte_identical_request_across_passes(
	repository: Repository,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = "prepared".into();
		trace.operation.runner_instance = None;
		trace.files = vec![MountedFile {
			file_id: Uuid::from_u128(11),
			path: "a.txt".into(),
			digest: "d".repeat(64),
			size: 5,
			media_type: "text/plain".into(),
			scope: FileScope::Working,
			provenance: json!({}),
		}];
	}
	// Pass 1 commits submitted + dispatch_pending + dispatch_request.
	run(&repository).await.unwrap();
	// Simulate mounted files changing in DB before dispatch; dispatch must still
	// send the committed dispatch_request byte-for-byte. Also simulate a crash
	// after POST /v1/operations succeeded on the Runner by returning an error
	// on the apply scope's persist, then retrying.
	{
		let mut trace = repository.0.lock().unwrap();
		trace.files.clear();
		trace.observed = json!({"operation_id":Uuid::from_u128(1),"status":"accepted"});
		trace.failure = Some(("persist".into(), false));
	}
	assert!(run(&repository).await.is_err());
	{
		let mut trace = repository.0.lock().unwrap();
		trace.failure = None;
		// Runner answers an idempotent retry with the existing accepted record.
		trace.observed = json!({"operation_id":Uuid::from_u128(1),"status":"running","stdout":""});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.bodies.len(), 2);
	assert_eq!(trace.bodies[0]["files"][0]["path"], "a.txt");
	assert_eq!(trace.bodies[0]["usage_tenant"], "tenant");
	assert_eq!(
		serde_json::to_vec(&trace.bodies[0]).unwrap(),
		serde_json::to_vec(&trace.bodies[1]).unwrap()
	);
	assert_eq!(trace.operation.state, "running");
}

#[rstest]
#[tokio::test]
async fn operation_changed_during_runner_call_skips_apply_for_next_pass(repository: Repository) {
	struct ConcurrentRunner(Repository);
	#[async_trait]
	impl RunnerTransport for ConcurrentRunner {
		async fn request(&self, _method: &str, path: &str, _body: Option<&Value>) -> Result<Value> {
			let mut trace = self.0.0.lock().unwrap();
			assert_eq!(trace.scopes, 0);
			trace.calls.push(format!("request:{path}"));
			if path == "/v1/health" {
				return Ok(trace.health.clone());
			}
			// Simulate concurrent cancellation changing state while Runner call was in flight.
			trace.operation.state = "cancelling".into();
			trace.operation.revision += 1;
			Ok(json!({"status":"running","stdout":""}))
		}
	}
	drive(
		&repository,
		&ConcurrentRunner(repository.clone()),
		Uuid::from_u128(1),
	)
	.await
	.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.operation.state, "cancelling");
	assert!(trace.saved.is_empty());
}

#[rstest]
#[tokio::test]
async fn cancellation_during_health_prevents_dispatch(repository: Repository) {
	struct CancelOnHealth(Repository);
	#[async_trait]
	impl RunnerTransport for CancelOnHealth {
		async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
			if path == "/v1/health" {
				self.0.0.lock().unwrap().operation.state = "cancelling".into();
			}
			self.0.request(method, path, body).await
		}
	}
	repository.0.lock().unwrap().operation.result = json!({"dispatch_pending":true});
	drive(
		&repository,
		&CancelOnHealth(repository.clone()),
		Uuid::from_u128(1),
	)
	.await
	.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.operation.state, "cancelling");
	assert!(
		!trace
			.calls
			.iter()
			.any(|call| call == "request:POST:/v1/operations")
	);
}

#[rstest]
#[tokio::test]
async fn external_agent_negotiates_profile_mode_and_credential_generation_with_capable_runner(
	repository: Repository,
) {
	use aidash_domain::external_agent::TOOL;
	let id = Uuid::from_u128(1);
	let capabilities = json!({
		"profile_modes": ["ephemeral_snapshot", "master_serialized"],
		"snapshot_strategy": "csi_clone",
		"structured_failures": true,
		"credential_generation": true,
		"gateway_ephemeral_profile": true,
	});
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.health["capabilities"] = capabilities.clone();
		trace.health["sign_in"] = json!(true);
		trace.operation.kind = TOOL.into();
		trace.operation.state = "prepared".into();
		trace.operation.runner_instance = None;
		trace.operation.input = json!({
			"profile_id": "person-hash",
			"credential_generation": 4,
			"job": {"harness": "codex", "request": {"operation": "prompt", "text": "Work"}}
		});
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		let saved = trace.saved.pop().unwrap();
		assert_eq!(saved.result["runner_capabilities"], capabilities);
		assert!(
			crate::external_agent::view(id, "submitted", &saved.result)
				.get("runner_capabilities")
				.is_none()
		);
		trace.operation = saved;
		trace.observed = json!({"operation_id": id, "status": "accepted", "effective_profile_mode": "ephemeral_snapshot", "credential_generation": 4});
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		assert_eq!(trace.bodies[0]["profile_mode"], "ephemeral_snapshot");
		assert_eq!(trace.bodies[0]["credential_generation"], 4);
		trace.bodies.clear();
		trace.operation = trace.saved.pop().unwrap();
		trace.observed = json!({
			"operation_id": id,
			"status": "completed",
			"effective_profile_mode": "ephemeral_snapshot",
			"credential_generation": 4,
			"reply": {
				"status": "failed",
				"reason": "authentication_required",
				"prompt_queued": false,
				"history_truncated": false,
				"records": []
			}
		});
	}
	run(&repository).await.unwrap();
	let login_job = {
		let mut trace = repository.0.lock().unwrap();
		trace.operation = trace.saved.pop().unwrap();
		assert_eq!(
			trace.operation.result["effective_profile_mode"],
			"ephemeral_snapshot"
		);
		assert_eq!(trace.operation.result["credential_generation"], 4);
		let job = crate::external_agent::login_job(&trace.operation.result).unwrap();
		trace.observed = json!({"operation_id": job, "status": "accepted"});
		job
	};
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.bodies[0]["operation_id"], json!(login_job));
	assert_eq!(trace.bodies[0]["profile_mode"], "master_serialized");
	assert_eq!(trace.bodies[0]["credential_generation"], 4);
}

#[rstest]
#[tokio::test]
async fn external_agent_replay_sends_ephemeral_snapshot_when_runner_supports_it(
	repository: Repository,
) {
	use aidash_domain::external_agent::TOOL;
	let id = Uuid::from_u128(1);
	let capabilities = json!({
		"profile_modes": ["ephemeral_snapshot", "master_serialized"],
		"snapshot_strategy": "csi_clone",
		"structured_failures": true,
		"credential_generation": true,
		"gateway_ephemeral_profile": true,
	});
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "running".into();
		trace.operation.input = json!({"profile_id":"person-hash","credential_generation":9,"job":{"harness":"claude_code"}});
		trace.operation.result = json!({"runner_capabilities": capabilities});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"disconnected","prompt_queued":true,
			"session":"sess-9","history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let replay_job = {
		let mut trace = repository.0.lock().unwrap();
		trace.operation = trace.saved.pop().unwrap();
		let job = crate::external_agent::replay_job(&trace.operation.result).unwrap();
		trace.observed = json!({"operation_id": job, "status": "accepted"});
		job
	};
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.bodies[0]["operation_id"], json!(replay_job));
	assert_eq!(trace.bodies[0]["profile_mode"], "ephemeral_snapshot");
	assert_eq!(trace.bodies[0]["credential_generation"], 9);
}

#[rstest]
#[tokio::test]
async fn external_agent_preserves_rate_limited_and_api_key_rejected_replies(
	repository: Repository,
) {
	use aidash_domain::external_agent::{ClaudeAuthMode, TOOL};
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = "running".into();
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"codex"}});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"rate_limited","retry_after_secs":30,"prompt_queued":true,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		let saved = trace.saved.pop().unwrap();
		assert_eq!(saved.state, "failed");
		assert_eq!(saved.result["status"], "rate_limited");
		assert_eq!(saved.result["retry_after_secs"], 30);
		assert_eq!(saved.result["effects_may_have_occurred"], true);
		trace.claude_auth_mode = ClaudeAuthMode::ApiKeyGateway;
		trace.operation.state = "running".into();
		trace.operation.result = json!({});
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code"}});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"api_key_rejected","prompt_queued":false,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, "failed");
	assert_eq!(saved.result["status"], "anthropic_api_key_rejected");
	assert_eq!(saved.result["effects_may_have_occurred"], false);
}
