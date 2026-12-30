use super::*;
use crate::ports::capabilities::reconciliation::{
	ExternalArtifactWriter, PermissionVerdict, SignInStart, SignInWait,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::capabilities::operations::OperationState;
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
	capabilities: CoreCapabilities,
	health: Value,
	observed: Value,
	artifact_writer: Arc<tokio::sync::Mutex<()>>,
	/// A material no longer holds its admitted bytes when a job is prepared.
	material_changed: bool,
	peer_settles_before_acquire: bool,
	calls: Vec<String>,
	saved: Vec<Snapshot>,
	events: Vec<Value>,
	external_history: Vec<(Uuid, Uuid, Vec<Value>)>,
	commit: bool,
	scopes: usize,
	failure: Option<(String, bool)>,
	/// Request bodies sent to the runner.
	bodies: Vec<Value>,
	credential_generation: u64,
	sign_in_start: crate::ports::capabilities::reconciliation::SignInStart,
	sign_in_wait: crate::ports::capabilities::reconciliation::SignInWait,
	direct_seat: bool,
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
			state: OperationState::Submitted,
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
			causes: Default::default(),
			lease_owner: None,
			updated_at: chrono::Utc::now(),
		},
		limits: Limits {
			admission: true,
			working_bytes: 1024,
			output_bytes: 1024,
			read_bytes: 8,
			maximum_seconds: 600,
		},
		capabilities: CoreCapabilities {
			shell: true,
			python: true,
			..Default::default()
		},
		health: json!({"instance":"runner","protocol":"aidash-runner/1","verified":true,"image":"image","runtime_class":"runsc","probe":{"resources":{"cpu":1,"memory_bytes":100,"swap_bytes":0,"processes":20,"working_bytes":200,"temporary_bytes":300}}}),
		observed: json!({"status":"running","stdout":""}),
		artifact_writer: Arc::default(),
		material_changed: false,
		peer_settles_before_acquire: false,
		calls: vec![],
		saved: vec![],
		events: vec![],
		external_history: vec![],
		commit: false,
		scopes: 0,
		failure: None,
		bodies: vec![],
		credential_generation: 1,
		sign_in_start: crate::ports::capabilities::reconciliation::SignInStart::Own,
		sign_in_wait: crate::ports::capabilities::reconciliation::SignInWait::Waiting,
		direct_seat: false,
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
				Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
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
	async fn prepare_external_agent_direct_control(
		&self,
		_outside: &mut crate::OutsideTx,
		_snapshot: &Snapshot,
		_job_id: Uuid,
		_profile_mode: aidash_domain::external_agent::AcpProfileMode,
		_job: &Value,
		_materials: &[crate::external_agent::ResolvedMaterial],
		_prior_exchange: Option<Uuid>,
	) -> Result<Option<crate::ports::capabilities::reconciliation::DirectAcpControl>> {
		if self.0.lock().unwrap().material_changed {
			return Err(Error::Conflict("FILE_CHANGED".into()));
		}
		Ok(None)
	}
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
	async fn check_external_agent_claude_gateway(
		&self,
		outside: &mut crate::OutsideTx,
		operation: Uuid,
		_tenant: &str,
		_subject: &str,
		_owner: aidash_domain::external_agent::SecretOwnerScope,
	) -> Result<()> {
		outside.assert_current_task("check_external_agent_claude_gateway");
		assert_eq!(operation, Uuid::from_u128(1));
		let trace = self.0.lock().unwrap();
		match &trace.claude_gateway {
			Some(Ok(_)) => Ok(()),
			Some(Err(error)) => Err(Error::Invalid(error.to_string())),
			None => Ok(()),
		}
	}
	async fn snapshot(&self, _outside: &mut crate::OutsideTx, id: Uuid) -> Result<Snapshot> {
		assert_eq!(id, Uuid::from_u128(1));
		self.call("snapshot")?;
		Ok(self.0.lock().unwrap().operation.clone())
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		_: &'o Snapshot,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn OperationReconciliationScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			outside.assert_current_task("OperationReconciliationRepository::with_scope");
			self.call("begin")?;
			self.0.lock().unwrap().scopes += 1;
			let mut scope = Scope {
				repository: self.clone(),
				pending: None,
			};
			let result = work(&mut scope, std::marker::PhantomData).await;
			self.call("finish")?;
			let mut trace = self.0.lock().unwrap();
			trace.commit = result.is_ok();
			if result.is_ok()
				&& let Some(operation) = &scope.pending
			{
				if operation.result["artifacts"].is_array() {
					assert!(trace.artifact_writer.try_lock().is_err());
				}
				trace.operation = operation.clone();
			}
			result
		})
	}
	async fn withdraw(&self, _outside: &mut crate::OutsideTx, snapshot: &Snapshot) -> Result<()> {
		assert_eq!(snapshot.id, Uuid::from_u128(1));
		assert_eq!(snapshot.area_id, Uuid::from_u128(2));
		self.call("withdraw")
	}
	async fn try_acquire_external_artifact_writer(
		&self,
		_: &mut crate::OutsideTx,
		job: Uuid,
	) -> Result<Option<ExternalArtifactWriter>> {
		let mut trace = self.0.lock().unwrap();
		assert_eq!(trace.scopes, 0);
		assert_eq!(job, trace.operation.id);
		if trace.peer_settles_before_acquire {
			trace.operation.state = OperationState::Completed;
		}
		Ok(trace
			.artifact_writer
			.clone()
			.try_lock_owned()
			.ok()
			.map(|guard| Box::new(guard) as ExternalArtifactWriter))
	}
	async fn retain_external_artifacts(
		&self,
		_: &mut crate::OutsideTx,
		_: &Snapshot,
		_: &dyn RunnerTransport,
		job: Uuid,
		files: &[crate::external_agent::TransferFile],
	) -> Result<Value> {
		self.call("retain_artifacts")?;
		let trace = self.0.lock().unwrap();
		assert_eq!(trace.scopes, 0);
		assert_eq!(job, trace.operation.id);
		assert!(trace.artifact_writer.try_lock().is_err());
		Ok(serde_json::to_value(files)?)
	}
	async fn read_external_material(
		&self,
		_: &mut crate::OutsideTx,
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
	async fn request(
		&self,
		_outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		assert_eq!(
			self.0.lock().unwrap().scopes,
			0,
			"Runner called while OperationReconciliationScope is open"
		);
		self.call(&format!("request:{method}:{path}"))?;
		let mut trace = self.0.lock().unwrap();
		trace.bodies.extend(body.cloned());
		if path == "/v1/health" {
			return Ok(trace.health.clone());
		}
		if method == "GET" && path == aidash_domain::external_agent::JOBS_PATH {
			let mut response = json!({"protocol":"aidash-external-agent-jobs/1","verified":true, "sign_in": trace.health["sign_in"],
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
		Ok(trace.observed.clone())
	}
}
#[async_trait]
impl OperationReconciliationScope for Scope {
	fn limits(&self) -> Limits {
		self.repository.0.lock().unwrap().limits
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
	async fn external_agent_begin_sign_in(
		&mut self,
		_job: Uuid,
		_harness: aidash_domain::external_agent::Harness,
		_observed_generation: u64,
	) -> Result<crate::ports::capabilities::reconciliation::SignInStart> {
		self.repository.call("external_agent_begin_sign_in")?;
		Ok(self.repository.0.lock().unwrap().sign_in_start)
	}
	async fn external_agent_join_sign_in(
		&mut self,
		operation: Uuid,
		_harness: aidash_domain::external_agent::Harness,
		_observed_generation: u64,
	) -> Result<()> {
		assert_eq!(operation, Uuid::from_u128(1));
		self.repository.call("external_agent_join_sign_in")
	}
	async fn external_agent_await_sign_in(
		&mut self,
		operation: Uuid,
		_job: Uuid,
		_harness: aidash_domain::external_agent::Harness,
		_observed_generation: u64,
	) -> Result<crate::ports::capabilities::reconciliation::SignInWait> {
		assert_eq!(operation, Uuid::from_u128(1));
		self.repository.call("external_agent_await_sign_in")?;
		Ok(self.repository.0.lock().unwrap().sign_in_wait)
	}
	async fn external_agent_leave_sign_in(&mut self, operation: Uuid) -> Result<()> {
		assert_eq!(operation, Uuid::from_u128(1));
		self.repository.call("external_agent_leave_sign_in")
	}
	async fn external_agent_authorization_basis(
		&mut self,
	) -> Result<aidash_domain::external_agent::ExternalAgentAuthorizationBasis> {
		use aidash_domain::external_agent::ExternalAgentAuthorizationBasis as Basis;
		Ok(if self.repository.0.lock().unwrap().direct_seat {
			Basis::DirectSeat {
				seat_id: "worker".into(),
				topology_revision: 1,
			}
		} else {
			Basis::ToolDelegation
		})
	}
	async fn require_external_agent_seat(&mut self) -> Result<()> {
		Ok(())
	}
	async fn external_agent_sign_in_ended(
		&mut self,
		_job: Uuid,
		_request: Option<Uuid>,
		_harness: aidash_domain::external_agent::Harness,
		end: crate::ports::capabilities::reconciliation::SignInEnd,
	) -> Result<()> {
		if end == crate::ports::capabilities::reconciliation::SignInEnd::SignedIn {
			self.repository.0.lock().unwrap().credential_generation += 1;
		}
		self.repository.call(&format!("sign_in_ended:{end:?}"))
	}
	async fn external_agent_credential_generation(
		&mut self,
		_harness: aidash_domain::external_agent::Harness,
	) -> Result<u64> {
		Ok(self.repository.0.lock().unwrap().credential_generation)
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
	async fn external_agent_claude_gateway_target(
		&mut self,
		pinned: Option<aidash_domain::external_agent::SecretOwnerScope>,
	) -> Result<Option<crate::ports::capabilities::reconciliation::ExternalAgentGatewayTarget>> {
		let trace = self.repository.0.lock().unwrap();
		Ok(match &trace.claude_gateway {
			// The owner set no key.
			None | Some(Ok(None)) => None,
			Some(_) => Some(
				crate::ports::capabilities::reconciliation::ExternalAgentGatewayTarget {
					tenant: "acme".into(),
					subject: "alice".into(),
					owner: pinned
						.unwrap_or(aidash_domain::external_agent::SecretOwnerScope::Personal),
					timeout_seconds: 600,
				},
			),
		})
	}
	async fn external_agent_claude_gateway_token(
		&mut self,
		operation: Uuid,
		_target: &crate::ports::capabilities::reconciliation::ExternalAgentGatewayTarget,
	) -> Result<Option<crate::external_agent::ExternalAgentGateway>> {
		assert_eq!(operation, Uuid::from_u128(1));
		self.repository.call("external_agent_claude_gateway")?;
		match &self.repository.0.lock().unwrap().claude_gateway {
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
}

async fn run(repository: &Repository) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| drive(outside, repository, repository, Uuid::from_u128(1)).await,
	))
	.await
}
#[rstest]
#[tokio::test]
async fn a_prepared_generic_operation_cannot_start(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = OperationState::Prepared;
		trace.operation.runner_instance = None;
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved.len(), 1);
	assert_eq!(trace.saved[0].state, OperationState::Failed);
	assert_eq!(trace.saved[0].result["runner_acknowledged"], true);
	// Only the identity read reaches the Runner; nothing is dispatched.
	assert!(
		!trace
			.calls
			.iter()
			.any(|call| call.starts_with("request:") && call != "request:GET:/v1/health")
	);
	assert!(trace.events.is_empty());
	assert!(trace.commit);
}
#[rstest]
#[tokio::test]
async fn a_prepared_cancelled_operation_never_contacts_the_runner(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.operation.state = OperationState::Prepared;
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
	assert_eq!(trace.saved[0].state.as_str(), "cancelled");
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
	assert_eq!(trace.saved[0].state.as_str(), "uncertain");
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
#[tokio::test]
async fn retired_writer_stays_uncertain_without_a_stop_receipt(repository: Repository) {
	repository.0.lock().unwrap().operation.state = OperationState::Running;
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.saved[0].state, OperationState::Uncertain);
	assert_eq!(trace.saved[0].result["termination_confirmed"], false);
	assert!(trace.calls.contains(&"area:uncertain".into()));
	// Only the identity read reaches the Runner; no retired route is asked.
	assert!(
		!trace
			.calls
			.iter()
			.any(|call| call.starts_with("request:") && call != "request:GET:/v1/health")
	);
}

#[rstest]
#[tokio::test]
async fn external_agent_opt_out_prevents_dispatch_of_a_prepared_operation(repository: Repository) {
	use aidash_domain::external_agent::TOOL;
	{
		let mut trace = repository.0.lock().unwrap();
		assert!(!trace.capabilities.external_agent);
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Prepared;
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
async fn external_artifact_writer_rechecks_the_job_and_allows_retry_after_failed_persistence(
	repository: Repository,
	#[values(false, true)] peer_settles: bool,
) {
	use aidash_domain::external_agent::TOOL;
	let writer = {
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code",
			"request":{"operation":"prompt","text":"Write a report"}}});
		trace.observed = json!({"operation_id":trace.operation.id,"status":"completed",
			"artifacts_state":"collected","artifacts":[{"id":Uuid::from_u128(99),
				"path":"report.txt","size":3,
				"digest":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}],
			"reply":{"status":"stopped","reason":"end_turn","prompt_queued":true,
				"session":"delegated","history_truncated":false,"records":[]}});
		trace.artifact_writer.clone()
	};
	let owner = writer.try_lock().unwrap();
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		assert!(!trace.calls.iter().any(|call| call == "retain_artifacts"));
		assert!(trace.saved.is_empty());
		trace.peer_settles_before_acquire = peer_settles;
		trace.failure = Some(("persist".into(), false));
	}
	drop(owner);

	let result = run(&repository).await;
	assert!(writer.try_lock().is_ok());
	if peer_settles {
		result.unwrap();
		let trace = repository.0.lock().unwrap();
		assert!(!trace.calls.iter().any(|call| call == "retain_artifacts"));
		assert!(trace.saved.is_empty());
		return;
	}
	assert!(matches!(result, Err(Error::Internal(message)) if message == "fault:persist"));
	repository.0.lock().unwrap().failure = None;
	run(&repository).await.unwrap();
	assert!(writer.try_lock().is_ok());
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.operation.state, OperationState::Completed);
	assert_eq!(
		trace.operation.result["artifacts"],
		trace.observed["artifacts"]
	);
	assert_eq!(
		trace
			.calls
			.iter()
			.filter(|call| *call == "retain_artifacts")
			.count(),
		2
	);
}

#[rstest]
#[tokio::test]
async fn an_answer_whose_session_was_not_saved_completes_without_a_session_to_continue(
	repository: Repository,
	#[values(false, true)] lost: bool,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = aidash_domain::external_agent::TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code",
			"request":{"operation":"prompt","text":"Write a report"}}});
		trace.observed = json!({"operation_id":trace.operation.id,"status":"completed",
			"write_back_failed": if lost { json!(["session"]) } else { json!([]) },
			"reply":{"status":"stopped","reason":"end_turn","prompt_queued":true,
				"session":"delegated","history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.operation.state, OperationState::Completed);
	let result = &trace.operation.result;
	assert_eq!(result["status"], "completed");
	if lost {
		assert!(result["session"].is_null());
		assert_eq!(result["write_back_failed"], json!(["session"]));
	} else {
		assert_eq!(result["session"], "delegated");
		assert!(result["write_back_failed"].is_null());
	}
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
		trace.operation.state = OperationState::Prepared;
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
		assert_eq!(saved.state.as_str(), "submitted");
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
		assert_eq!(saved.state.as_str(), "running");
		trace.operation = saved;
		trace.observed = json!({"operation_id":id,"status":"completed","dispatch_fact":"received_reply","reply": {
			"status":"stopped","reason":"end_turn","prompt_queued":true,"session":"delegated",
			"history_truncated":false,"records":records}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(trace.commit);
	assert_eq!(trace.bodies.len(), 1);
	assert_eq!(trace.external_history, vec![(run_id, id, records)]);
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state.as_str(), "completed");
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
#[case::observed(RunControl::Active, "GET", "", json!({"status":"absent"}))]
// The Runner answers with the record that keeps a delayed request from starting.
#[case::cancelled(RunControl::Cancelled, "POST", "/cancel",
	json!({"operation_id":Uuid::from_u128(1),"status":"cancelled","unknown":true}))]
#[tokio::test]
async fn an_external_agent_job_the_runner_does_not_know_stays_uncertain(
	repository: Repository,
	#[case] control: RunControl,
	#[case] method: &str,
	#[case] action: &str,
	#[case] observed: Value,
) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL};
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.run.control = control;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code"}});
		trace.observed = observed;
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let settled = trace.saved.last().unwrap();
	assert_eq!(settled.state, OperationState::Uncertain);
	assert_eq!(settled.result["effects_may_have_occurred"], true);
	assert_eq!(settled.result["termination_confirmed"], false);
	let id = Uuid::from_u128(1);
	assert!(
		trace
			.calls
			.contains(&format!("request:{method}:{JOBS_PATH}/{id}{action}"))
	);
	assert!(!trace.calls.contains(&format!("request:POST:{JOBS_PATH}")));
}

/// A withdrawal cancels a job outside the reconciliation. An accepted job whose
/// record the Runner lost may have written files, and may still do so.
#[rstest]
#[case::accepted(true, "uncertain", false)]
#[case::never_accepted(false, "cancelled", true)]
#[tokio::test]
async fn a_withdrawal_proves_no_stop_from_a_lost_record(
	repository: Repository,
	#[case] accepted: bool,
	#[case] status: &str,
	#[case] confirmed: bool,
) {
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health = json!({"instance":"runner"});
		trace.observed = json!({"operation_id":id,"status":"cancelled","unknown":true});
	}
	let (reply, _) = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			crate::external_agent::cancel(outside, &repository, id, "digest", "runner", accepted)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(reply["status"], status);
	assert_eq!(reply["termination_confirmed"], confirmed);
	assert_eq!(reply["executed"], accepted);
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
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code"}});
		trace.observed = json!({"operation_id":id,"artifacts_state":"not_collected","exit_code":137,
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
		assert_eq!(trace.operation.state.as_str(), "running");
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
				"operation_id":replay_job,"profile_id":"person-hash","tenant":"tenant",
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
		assert_eq!(trace.operation.state.as_str(), "running");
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
	assert_eq!(settled.state.as_str(), "uncertain");
	assert_eq!(settled.result["effects_may_have_occurred"], true);
	assert_eq!(settled.result["runner_acknowledged"], true);
	// The person who settles the turn still sees how it ended.
	assert_eq!(settled.result["artifacts_state"], "not_collected");
	assert_eq!(settled.result["exit_code"], 137);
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
	assert_eq!(trace.saved[0].state.as_str(), "cancelled");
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
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"codex"}});
		// A queued prompt asks for reconciliation even when a sign-in is on offer.
		trace.health["sign_in"] = json!(prompt_queued);
		trace.observed = json!({"operation_id":id,"status":"completed","reply": {
			"status":"failed","reason":"authentication_required","prompt_queued":prompt_queued,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(
		saved.state,
		if prompt_queued {
			OperationState::Uncertain
		} else {
			OperationState::Failed
		}
	);
	assert_eq!(saved.result["status"], "authentication_required");
	assert_eq!(saved.result["prompt_queued"], prompt_queued);
	assert_eq!(saved.result["effects_may_have_occurred"], prompt_queued);
	assert!(crate::external_agent::login_job(&saved.result).is_none());
}

#[rstest]
#[tokio::test]
async fn external_agent_sign_in_uses_the_same_profile_without_repeating_the_prompt(
	repository: Repository,
) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL};
	let parent = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health["sign_in"] = json!(true);
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"codex"}});
		trace.observed = json!({"operation_id":parent,"status":"completed","reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":false,
			"history_truncated":false,"records":[{"method":"initialize"}]}});
	}
	run(&repository).await.unwrap();
	let job = {
		let mut trace = repository.0.lock().unwrap();
		assert!(trace.bodies.is_empty());
		trace.operation = trace.saved.pop().unwrap();
		assert_eq!(trace.external_history.len(), 1);
		assert_eq!(
			crate::external_agent::view(parent, OperationState::Running, &trace.operation.result)["status"],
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
			vec![
				json!({"operation_id":job,"profile_id":"profile","tenant":"tenant","job":{
			"harness":"codex","timeout_seconds":1890,"request":{"operation":"authenticate"}}})
			]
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
	assert!(trace.calls.contains(&"sign_in_ended:SignedIn".to_owned()));
	assert_eq!(saved.state, OperationState::Failed);
	assert_eq!(saved.result["status"], "authenticated");
	assert_eq!(saved.result["retry_after_sign_in"], true);
	assert_eq!(trace.credential_generation, 2);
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
#[case::never_sent("absent", OperationState::Failed)]
#[case::sent_by_an_earlier_pass("accepted", OperationState::Running)]
#[tokio::test]
async fn a_changed_material_ends_a_direct_job_unless_it_was_already_sent(
	repository: Repository,
	#[case] found: &'static str,
	#[case] expected: OperationState,
) {
	use aidash_domain::external_agent::{JOBS_PATH, TOOL};
	struct Found(Repository, &'static str);
	#[async_trait]
	impl RunnerTransport for Found {
		async fn request(
			&self,
			outside: &mut crate::OutsideTx,
			method: &str,
			path: &str,
			body: Option<&Value>,
		) -> Result<Value> {
			let answer = self.0.request(outside, method, path, body).await?;
			let id = Uuid::from_u128(1);
			Ok(if path == format!("{JOBS_PATH}/{id}/cancel") {
				json!({"operation_id":id,"status":"cancelled"})
			} else if path == format!("{JOBS_PATH}/{id}") {
				json!({"operation_id":id,"status":self.1})
			} else {
				answer
			})
		}
	}
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.material_changed = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Submitted;
		trace.operation.result = json!({"dispatch_pending":true,
			"runner_capabilities":{"direct_control":true}});
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"codex",
			"timeout_seconds":600,"request":{"operation":"prompt","text":"Draft deck"}}});
	}
	let runner = Found(repository.clone(), found);
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| drive(outside, &repository, &runner, Uuid::from_u128(1)).await,
	))
	.await
	.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(trace.bodies.is_empty(), "the job is not sent");
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, expected);
	if expected == OperationState::Failed {
		assert_eq!(saved.result["error"], "FILE_CHANGED");
		assert_eq!(saved.result["cause"], "material_changed");
	}
	let cancel = format!("request:POST:{JOBS_PATH}/{}/cancel", Uuid::from_u128(1));
	assert_eq!(
		trace.calls.contains(&cancel),
		expected == OperationState::Failed
	);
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
		trace.operation.state = OperationState::Submitted;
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
	assert_eq!(saved.state.as_str(), "running");
	assert!(saved.input["job"].get("gateway").is_none());
	assert!(saved.result.get("gateway").is_none());
	// The owner of the key is saved before the job is sent.
	assert_eq!(trace.saved[0].state, OperationState::Submitted);
	assert_eq!(trace.saved[0].result["gateway_key_owner"], "personal");
	assert_eq!(saved.result["gateway_key_owner"], "personal");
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
		trace.operation.state = OperationState::Submitted;
		trace.operation.result = json!({"dispatch_pending":true});
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code",
			"timeout_seconds":600,"request":{"operation":"prompt","text":"Draft deck"}}});
		// No owner was saved, so the Runner says whether anything was sent.
		trace.observed = json!({"operation_id":Uuid::from_u128(1),"status":"cancelled"});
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
	assert_eq!(saved.state.as_str(), "failed");
	assert_eq!(saved.result["status"], "anthropic_api_key_required");
}

/// The answer to the first POST was lost, and the key was removed before the next
/// pass. Only the Runner knows whether the prompt ran.
#[rstest]
#[case::already_runs("dispatching", "running", None)]
#[case::never_arrived("absent", "failed", Some("anthropic_api_key_required"))]
#[tokio::test]
async fn a_lost_dispatch_is_looked_up_before_a_missing_key_ends_it(
	repository: Repository,
	#[case] found: &str,
	#[case] state: &str,
	#[case] status: Option<&str>,
) {
	use aidash_domain::external_agent::{ClaudeAuthMode, JOBS_PATH, TOOL};
	struct LosesPost(Repository, String);
	#[async_trait]
	impl RunnerTransport for LosesPost {
		async fn request(
			&self,
			outside: &mut crate::OutsideTx,
			method: &str,
			path: &str,
			body: Option<&Value>,
		) -> Result<Value> {
			let answer = self.0.request(outside, method, path, body).await?;
			if path == JOBS_PATH {
				return Err(Error::Invalid("connection lost".into()));
			}
			let id = Uuid::from_u128(1);
			Ok(if path == format!("{JOBS_PATH}/{id}/cancel") {
				json!({"operation_id":id,"status":"cancelled"})
			} else if path == format!("{JOBS_PATH}/{id}") {
				json!({"operation_id":id,"status":self.1})
			} else {
				answer
			})
		}
	}
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.claude_auth_mode = ClaudeAuthMode::ApiKeyGateway;
		trace.claude_gateway = Some(Ok(Some(crate::external_agent::ExternalAgentGateway {
			base_url: "http://gateway".into(),
			headers: Default::default(),
		})));
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Submitted;
		trace.operation.result = json!({"dispatch_pending":true});
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code",
			"timeout_seconds":600,"request":{"operation":"prompt","text":"Draft deck"}}});
	}
	let runner = LosesPost(repository.clone(), found.into());
	let pass = async || {
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| drive(outside, &repository, &runner, Uuid::from_u128(1)).await,
		))
		.await
	};
	assert!(pass().await.is_err());
	{
		let mut trace = repository.0.lock().unwrap();
		assert_eq!(trace.bodies.len(), 1);
		assert_eq!(trace.operation.state, OperationState::Submitted);
		trace.claude_gateway = Some(Err(Error::Invalid(
			aidash_domain::tenant_secrets::UNAVAILABLE.into(),
		)));
	}
	pass().await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.bodies.len(), 1, "the job is never sent again");
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state.as_str(), state);
	assert_eq!(saved.result["status"].as_str(), status);
	let cancel = format!("request:POST:{JOBS_PATH}/{}/cancel", Uuid::from_u128(1));
	assert_eq!(trace.calls.contains(&cancel), found == "absent");
}

#[rstest]
#[case::personal(json!("personal"), "the personal secret 'anthropic_api_key'")]
#[case::tenant(json!("tenant"), "the Tenant Secret 'anthropic_api_key'")]
#[case::unrecorded(json!(null), "the secret 'anthropic_api_key'")]
#[tokio::test]
async fn a_rejected_key_is_named_by_its_owner(
	repository: Repository,
	#[case] owner: Value,
	#[case] named: &str,
) {
	use aidash_domain::external_agent::{ClaudeAuthMode, TOOL};
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.claude_auth_mode = ClaudeAuthMode::ApiKeyGateway;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"claude_code"}});
		trace.operation.result = json!({"gateway_key_owner":owner});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"api_key_rejected","prompt_queued":false,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let message = trace.saved.last().unwrap().result["message"]
		.as_str()
		.unwrap()
		.to_owned();
	assert!(message.contains(named), "{message}");
}

#[rstest]
#[case::no_key(false, None, "anthropic_api_key_required")]
#[case::key_refused_before_the_prompt(false, Some("tenant"), "anthropic_api_key_rejected")]
#[case::key_refused_after_the_prompt(true, None, "anthropic_api_key_rejected")]
#[tokio::test]
async fn claude_api_key_gateway_never_enters_oauth_login_on_authentication_required(
	repository: Repository,
	#[case] prompt_queued: bool,
	#[case] key_owner: Option<&str>,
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
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"claude_code"}});
		trace.operation.result = json!({"gateway_key_owner":key_owner});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":prompt_queued,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(
		saved.state,
		if prompt_queued {
			OperationState::Uncertain
		} else {
			OperationState::Failed
		}
	);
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
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"claude_code"}});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":false,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state.as_str(), "running");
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
		trace.operation.state = OperationState::Running;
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
async fn cancellation_during_health_prevents_dispatch(repository: Repository) {
	struct CancelOnHealth(Repository);
	#[async_trait]
	impl RunnerTransport for CancelOnHealth {
		async fn request(
			&self,
			outside: &mut crate::OutsideTx,
			method: &str,
			path: &str,
			body: Option<&Value>,
		) -> Result<Value> {
			if path == "/v1/health" {
				self.0.0.lock().unwrap().operation.state = OperationState::Cancelling;
			}
			self.0.request(outside, method, path, body).await
		}
	}
	repository.0.lock().unwrap().operation.result = json!({"dispatch_pending":true});
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			drive(
				outside,
				&repository,
				&CancelOnHealth(repository.clone()),
				Uuid::from_u128(1),
			)
			.await
		},
	))
	.await
	.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.operation.state.as_str(), "cancelling");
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
		"snapshot_harnesses": ["codex"],
		"structured_failures": true,
		"credential_generation": true,
		"gateway_ephemeral_profile": true,
		"direct_control": false,
	});
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.health["capabilities"] = capabilities.clone();
		trace.health["sign_in"] = json!(true);
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Prepared;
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
			crate::external_agent::view(id, OperationState::Submitted, &saved.result)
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
async fn a_continued_session_uses_the_master_profile(repository: Repository) {
	use aidash_domain::external_agent::TOOL;
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Submitted;
		trace.operation.input = json!({
			"profile_id": "person-hash",
			"credential_generation": 1,
			"job": {"harness": "codex", "request": {
				"operation": "prompt", "text": "Work", "session": "sess-1"
			}}
		});
		trace.operation.result = json!({"dispatch_pending": true, "runner_capabilities": {
			"profile_modes": ["ephemeral_snapshot", "master_serialized"],
			"snapshot_strategy": "csi_clone",
			"structured_failures": true,
			"credential_generation": true,
			"gateway_ephemeral_profile": true,
		}});
		trace.observed = json!({"operation_id": id, "status": "accepted"});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.bodies[0]["job"]["request"]["session"], "sess-1");
	assert_eq!(trace.bodies[0]["profile_mode"], "master_serialized");
}

#[rstest]
#[tokio::test]
async fn external_agent_replay_reads_the_session_from_the_master_profile(repository: Repository) {
	use aidash_domain::external_agent::TOOL;
	let id = Uuid::from_u128(1);
	let capabilities = json!({
		"profile_modes": ["ephemeral_snapshot", "master_serialized"],
		"snapshot_strategy": "csi_clone",
		"snapshot_harnesses": ["codex"],
		"structured_failures": true,
		"credential_generation": true,
		"gateway_ephemeral_profile": true,
	});
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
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
	assert_eq!(trace.bodies[0]["profile_mode"], "master_serialized");
	assert_eq!(trace.bodies[0]["credential_generation"], 9);
}

/// The key was removed after the turn broke off. The history is not replayed
/// without it, and a person settles the turn.
#[rstest]
#[tokio::test]
async fn external_agent_replay_is_withdrawn_when_its_key_is_gone(repository: Repository) {
	use aidash_domain::external_agent::{ClaudeAuthMode, JOBS_PATH, TOOL};
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.claude_auth_mode = ClaudeAuthMode::ApiKeyGateway;
		trace.claude_gateway = Some(Err(Error::Invalid(
			aidash_domain::tenant_secrets::UNAVAILABLE.into(),
		)));
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code"}});
		trace.operation.result = json!({"gateway_key_owner":"personal"});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"disconnected","prompt_queued":true,
			"session":"sess-9","history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let job = {
		let mut trace = repository.0.lock().unwrap();
		trace.operation = trace.saved.pop().unwrap();
		let job = crate::external_agent::replay_job(&trace.operation.result).unwrap();
		trace.observed = json!({"operation_id": job, "status": "cancelled"});
		job
	};
	for _ in 0..2 {
		run(&repository).await.unwrap();
		let mut trace = repository.0.lock().unwrap();
		trace.operation = trace.saved.last().unwrap().clone();
	}
	let trace = repository.0.lock().unwrap();
	assert!(trace.bodies.is_empty(), "nothing is sent without the key");
	assert!(
		trace
			.calls
			.contains(&format!("request:GET:{JOBS_PATH}/{job}"))
	);
	assert_eq!(trace.operation.state, OperationState::Uncertain);
	assert_eq!(trace.operation.result["history_recovery"], "unavailable");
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
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"codex"}});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"rate_limited","retry_after_secs":30,"prompt_queued":true,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		let saved = trace.saved.pop().unwrap();
		assert_eq!(saved.state, OperationState::Uncertain);
		assert_eq!(saved.result["status"], "rate_limited");
		assert_eq!(saved.result["retry_after_secs"], 30);
		assert_eq!(saved.result["effects_may_have_occurred"], true);
		trace.claude_auth_mode = ClaudeAuthMode::ApiKeyGateway;
		trace.operation.state = OperationState::Running;
		trace.operation.result = json!({});
		trace.operation.input = json!({"profile_id":"person-hash","job":{"harness":"claude_code"}});
		trace.observed = json!({"operation_id":id,"status":"completed","reply":{
			"status":"failed","reason":"api_key_rejected","prompt_queued":false,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state, OperationState::Failed);
	assert_eq!(saved.result["status"], "anthropic_api_key_rejected");
	assert_eq!(saved.result["effects_may_have_occurred"], false);
}

#[rstest]
#[case::unsent(false, "failed")]
#[case::sent(true, "uncertain")]
#[tokio::test]
async fn a_sign_in_failure_from_older_credentials_never_opens_a_login(
	repository: Repository,
	#[case] prompt_queued: bool,
	#[case] state: &str,
	#[values(None, Some(4))] observed: Option<u64>,
) {
	use aidash_domain::external_agent::TOOL;
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health["sign_in"] = json!(true);
		trace.capabilities.external_agent = true;
		trace.credential_generation = 5;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input =
			json!({"profile_id":"profile","credential_generation":4,"job":{"harness":"codex"}});
		trace.observed = json!({"operation_id":id,"status":"completed",
			"credential_generation":observed,"reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":prompt_queued,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state.as_str(), state);
	assert_eq!(saved.result["status"], "authentication_required");
	assert_eq!(saved.result["retry_after_sign_in"], !prompt_queued);
	assert!(crate::external_agent::login_job(&saved.result).is_none());
}

#[rstest]
#[case::another_task_asks(SignInStart::Busy, false, "sign_in_pending")]
#[case::another_task_asks_after_the_prompt(SignInStart::Busy, true, "")]
#[case::renewed_meanwhile(SignInStart::Renewed, false, "retry_after_sign_in")]
#[case::renewed_after_the_prompt(SignInStart::Renewed, true, "")]
#[tokio::test]
async fn one_account_asks_for_one_sign_in(
	repository: Repository,
	#[case] start: SignInStart,
	#[case] prompt_queued: bool,
	#[case] flag: &str,
) {
	use aidash_domain::external_agent::TOOL;
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health["sign_in"] = json!(true);
		trace.capabilities.external_agent = true;
		trace.sign_in_start = start;
		trace.direct_seat = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"codex"},
			"authorization_basis":aidash_domain::external_agent::ExternalAgentAuthorizationBasis::DirectSeat {
				seat_id: "worker".into(), topology_revision: 1 }});
		trace.observed = json!({"operation_id":Uuid::from_u128(1),"status":"completed","reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":prompt_queued,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	let saved = trace.saved.last().unwrap();
	assert_eq!(
		saved.state,
		if prompt_queued {
			OperationState::Uncertain
		} else {
			OperationState::Failed
		}
	);
	assert!(crate::external_agent::login_job(&saved.result).is_none());
	for name in ["sign_in_pending", "retry_after_sign_in"] {
		assert_eq!(saved.result[name] == true, name == flag, "{name}");
	}
	// The Run is subscribed in the commit that saves the refusal. Work that may
	// have had effects waits for a person instead and asks for no sign-in.
	let calls = &trace.calls;
	assert_eq!(
		calls
			.iter()
			.any(|call| call == "external_agent_begin_sign_in"),
		!prompt_queued
	);
	let joined = calls
		.iter()
		.position(|call| call == "external_agent_join_sign_in");
	assert_eq!(
		joined.is_some(),
		start == SignInStart::Busy && !prompt_queued
	);
	if let Some(joined) = joined {
		let next = calls[joined..]
			.iter()
			.find(|call| ["begin", "persist"].contains(&call.as_str()));
		assert_eq!(next.map(String::as_str), Some("persist"));
	}
}

/// A delegation joins the sign-in another Card's job drives. It goes on by itself
/// however that sign-in ends (ADR 0252 §6).
#[rstest]
#[case::signed_in(SignInWait::Renewed, false, "failed", "signed_in")]
#[case::declined(SignInWait::Declined, false, "failed", "declined")]
#[case::owner_stopped(SignInWait::Own, false, "running", "")]
#[case::cancelled(SignInWait::Waiting, true, "cancelled", "abandoned")]
#[tokio::test]
async fn a_delegation_waits_for_the_sign_in_of_another_job(
	repository: Repository,
	#[case] end: SignInWait,
	#[case] cancelled: bool,
	#[case] state: &str,
	#[case] outcome: &str,
) {
	use aidash_domain::external_agent::TOOL;
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health["sign_in"] = json!(true);
		trace.capabilities.external_agent = true;
		trace.sign_in_start = SignInStart::Busy;
		trace.operation.kind = TOOL.into();
		trace.operation.state = OperationState::Running;
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"codex"}});
		trace.observed = json!({"operation_id":Uuid::from_u128(1),"status":"completed","reply":{
			"status":"failed","reason":"authentication_required","prompt_queued":false,
			"history_truncated":false,"records":[]}});
	}
	run(&repository).await.unwrap();
	let saves = {
		let mut trace = repository.0.lock().unwrap();
		assert_eq!(trace.operation.state, OperationState::Running);
		assert_eq!(trace.operation.result["login"]["waiting"], true);
		trace.bodies.clear();
		trace.saved.len()
	};
	// Nothing changed: nothing is saved, and the Runner is not asked.
	run(&repository).await.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		assert_eq!(trace.saved.len(), saves);
		assert!(trace.bodies.is_empty());
		trace.sign_in_wait = end;
		if cancelled {
			trace.operation.state = OperationState::Cancelling;
		}
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.operation.state.as_str(), state);
	assert_eq!(
		trace
			.calls
			.contains(&"external_agent_leave_sign_in".to_owned()),
		cancelled
	);
	let result = &trace.operation.result;
	if outcome.is_empty() {
		assert!(crate::external_agent::login_job(result).is_some());
		assert!(result["login"]["waiting"].is_null());
	} else {
		assert_eq!(result["sign_in_outcome"], outcome);
		assert_eq!(result["retry_after_sign_in"], outcome == "signed_in");
		assert!(result["login"].is_null());
	}
}

#[rstest]
#[case::cancelled(true, "cancelled")]
#[case::runner_replaced(false, "failed")]
#[tokio::test]
async fn a_sign_in_whose_owner_stops_is_handed_over(
	repository: Repository,
	#[case] cancelled: bool,
	#[case] state: &str,
) {
	use aidash_domain::external_agent::TOOL;
	let job = Uuid::from_u128(77);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.capabilities.external_agent = true;
		trace.operation.kind = TOOL.into();
		trace.operation.state = if cancelled {
			OperationState::Cancelling
		} else {
			OperationState::Running
		};
		if !cancelled {
			trace.operation.runner_instance = Some("replaced".into());
		}
		trace.operation.input = json!({"profile_id":"profile","job":{"harness":"codex"}});
		trace.operation.result = json!({"status":"authentication_required","prompt_queued":false,
			"login":{"job_id":job,"submitted":true,"request":null,
				"completed":cancelled.then_some(false)}});
	}
	run(&repository).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(trace.calls.contains(&"sign_in_ended:Abandoned".to_owned()));
	let saved = trace.saved.last().unwrap();
	assert_eq!(saved.state.as_str(), state);
	assert_eq!(saved.result["sign_in_outcome"], "abandoned");
}
