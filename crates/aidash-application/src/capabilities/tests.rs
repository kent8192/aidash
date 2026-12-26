use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::{
	RunControl, RunPhase,
	capabilities::{
		faults::PodFault,
		operations::{AdmissionLimits, AreaSnapshot, MountedFile},
	},
};
use async_trait::async_trait;
use chrono::Utc;
use rstest::{fixture, rstest};
use uuid::Uuid;

struct Control {
	operation: aidash_domain::capabilities::operations::OperationScope,
	result: Value,
	calls: Vec<&'static str>,
	failure: Option<&'static str>,
	offset: Option<usize>,
}
#[fixture]
fn control() -> Control {
	Control {
		operation: aidash_domain::capabilities::operations::OperationScope {
			area_id: Uuid::from_u128(11),
			run_id: Uuid::from_u128(12),
			principal: "subject".into(),
			kind: "code_interpreter".into(),
			state: OperationState::Prepared,
			pod: false,
		},
		result: json!({"prior":"unchanged"}),
		calls: vec![],
		failure: None,
		offset: None,
	}
}
impl Control {
	fn record(&mut self, stage: &'static str) -> Result<()> {
		self.calls.push(stage);
		if self.failure == Some(stage) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
}
#[async_trait]
impl crate::ports::capabilities::OperationControlScope for Control {
	fn area_id(&self) -> Uuid {
		Uuid::from_u128(11)
	}
	fn run_id(&self) -> Uuid {
		Uuid::from_u128(12)
	}
	fn principal(&self) -> &str {
		"subject"
	}
	async fn load(
		&mut self,
		id: Uuid,
	) -> Result<aidash_domain::capabilities::operations::OperationScope> {
		assert_eq!(id, Uuid::from_u128(13));
		self.record("load")?;
		Ok(self.operation.clone())
	}
	fn apply_cancellation(
		&mut self,
		change: aidash_domain::capabilities::operations::Cancellation,
	) -> Result<()> {
		self.record("change")?;
		self.operation.state = change.state;
		if let Some(result) = change.result {
			self.result = result;
		}
		Ok(())
	}
	async fn activate_area(&mut self) -> Result<()> {
		self.record("activate")
	}
	async fn persist(&mut self) -> Result<()> {
		self.record("persist")
	}
	async fn project(&mut self, offset: usize) -> Result<Value> {
		self.record("project")?;
		self.offset = Some(offset);
		Ok(json!({"state":self.operation.state,"result":self.result}))
	}
}
#[rstest]
#[case::python("code_interpreter")]
#[case::shell("shell")]
#[tokio::test]
async fn cancelling_prepared_operations_releases_the_area_before_persisting_a_safe_result(
	mut control: Control,
	#[case] kind: &str,
) {
	control.operation.kind = kind.into();
	let result = poll(&mut control, Uuid::from_u128(13), None, kind, true)
		.await
		.unwrap();
	assert_eq!(
		result,
		json!({"state":"cancelled","result":{"termination_confirmed":true,"effects_may_have_occurred":false}})
	);
	assert_eq!(
		control.calls,
		["load", "change", "activate", "persist", "project"]
	);
	assert_eq!(control.offset, Some(0));
}
#[rstest]
#[case::submitted("submitted")]
#[case::running("running")]
#[case::uncertain("uncertain")]
#[tokio::test]
async fn dispatched_cancellation_preserves_saved_results_and_leaves_writer_reconciliation_pending(
	mut control: Control,
	#[case] state: &str,
) {
	control.operation.state = state.parse().unwrap();
	assert_eq!(
		poll(
			&mut control,
			Uuid::from_u128(13),
			Some(17),
			"code_interpreter",
			true
		)
		.await
		.unwrap(),
		json!({"state":"cancelling","result":{"prior":"unchanged"}})
	);
	assert_eq!(control.calls, vec!["load", "change", "persist", "project"]);
	assert_eq!(control.offset, Some(17));
}
#[rstest]
#[case::completed("completed")]
#[case::cancelled("cancelled")]
#[case::failed("failed")]
#[case::withdrawn("withdrawn")]
#[tokio::test]
async fn terminal_operations_only_project_the_saved_result_even_on_cancel(
	mut control: Control,
	#[case] state: &str,
) {
	control.operation.state = state.parse().unwrap();
	assert_eq!(
		poll(
			&mut control,
			Uuid::from_u128(13),
			None,
			"code_interpreter",
			true
		)
		.await
		.unwrap(),
		json!({"state":state,"result":{"prior":"unchanged"}})
	);
	assert_eq!(control.calls, vec!["load", "project"]);
}
#[rstest]
#[case::principal("principal")]
#[case::area("area")]
#[case::run("run")]
#[case::kind("kind")]
#[tokio::test]
async fn hidden_operations_never_project_or_cancel_foreign_rows(
	mut control: Control,
	#[case] mismatch: &str,
) {
	match mismatch {
		"principal" => control.operation.principal = "other".into(),
		"area" => control.operation.area_id = Uuid::nil(),
		"run" => control.operation.run_id = Uuid::nil(),
		"kind" => control.operation.kind = "shell".into(),
		_ => unreachable!(),
	}
	assert!(
		matches!(poll(&mut control,Uuid::from_u128(13),None,"code_interpreter",true).await,Err(Error::NotFound(message)) if message=="operation unavailable")
	);
	assert_eq!(control.calls, vec!["load"]);
}
#[rstest]
#[case::area("activate", 2)]
#[case::persist("persist", 3)]
#[tokio::test]
async fn cancelled_result_is_not_projected_before_every_transactional_effect_succeeds(
	mut control: Control,
	#[case] failure: &'static str,
	#[case] last: usize,
) {
	control.failure = Some(failure);
	assert!(matches!(
		poll(
			&mut control,
			Uuid::from_u128(13),
			None,
			"code_interpreter",
			true
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(
		control.calls,
		vec!["load", "change", "activate", "persist"][..=last]
	);
	assert_eq!(control.offset, None);
}
#[fixture]
fn input() -> ShellRequest {
	ShellRequest {
		background: false,
		notify_on_exit: false,
		idempotency_key: Uuid::from_u128(1),
		command: "printf 'ok'".into(),
		timeout_seconds: None,
		expected_revision: 7,
	}
}
#[fixture]
fn run() -> RunMetadata {
	RunMetadata {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::from_u128(2),
		task_id: Uuid::from_u128(3),
		thread_id: Uuid::from_u128(4),
		home_node: "aidash://home".into(),
		agent_id: "agent".into(),
		agent_version: "1".into(),
		phase: RunPhase::Ready,
		control: RunControl::Active,
		step: 3,
		revision: 5,
		observed_input_seq: 7,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: Utc::now(),
	}
}
struct Scope {
	limits: AdmissionLimits,
	area: AreaSnapshot,
	active: Option<Uuid>,
	previous: Option<(Uuid, String)>,
	files: Vec<MountedFile>,
	failure: Option<&'static str>,
	calls: Vec<String>,
	accepted: Vec<AcceptedOperation>,
	external_continuation: Option<crate::external_agent::Continuation>,
}
#[fixture]
fn scope(run: RunMetadata) -> Scope {
	Scope {
		limits: AdmissionLimits {
			admission: true,
			working_bytes: 16,
			operation_seconds: 10,
			maximum_seconds: 20,
		},
		area: AreaSnapshot {
			id: Uuid::from_u128(5),
			thread_id: run.thread_id,
			state: "active".into(),
			epoch: 9,
			revision: 7,
		},
		active: Some(run.id),
		previous: None,
		files: vec![],
		failure: None,
		calls: vec![],
		accepted: vec![],
		external_continuation: None,
	}
}
impl Scope {
	fn record(&mut self, stage: impl Into<String>) -> Result<()> {
		let stage = stage.into();
		self.calls.push(stage.clone());
		if self.failure.is_some_and(|failure| failure == stage) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
}
#[async_trait]
impl OperationAdmissionScope<Uuid> for Scope {
	fn limits(&self) -> AdmissionLimits {
		self.limits
	}
	fn area(&self) -> AreaSnapshot {
		self.area.clone()
	}
	async fn previous(&mut self, key: &str) -> Result<Option<(Uuid, String)>> {
		assert_eq!(
			key,
			format!("core:{}:{}", Uuid::from_u128(2), Uuid::from_u128(1))
		);
		self.record("previous")?;
		Ok(self.previous.clone())
	}
	async fn result(&mut self, operation: &Uuid, offset: usize) -> Result<Value> {
		assert_eq!(offset, 0);
		self.record("result")?;
		Ok(json!({"operation_id":operation,"saved":true}))
	}
	async fn active_run(&mut self) -> Result<Option<Uuid>> {
		self.record("active")?;
		Ok(self.active)
	}
	async fn require_write(&mut self) -> Result<()> {
		self.record("file.write")
	}
	async fn request_files(&mut self, run: Uuid) -> Result<Vec<MountedFile>> {
		assert_eq!(run, Uuid::from_u128(2));
		self.record("files")?;
		Ok(self.files.clone())
	}
	async fn external_agent_continuation(
		&mut self,
		exchange: Uuid,
		profile: &str,
		harness: &aidash_domain::external_agent::Harness,
	) -> Result<crate::external_agent::Continuation> {
		assert_eq!(exchange, Uuid::from_u128(40));
		assert_eq!(profile, "fixture-profile");
		assert_eq!(*harness, aidash_domain::external_agent::Harness::Codex);
		self.record("continuation")?;
		self.external_continuation
			.take()
			.ok_or_else(|| Error::Internal("unused fixture continuation".into()))
	}
	async fn external_agent_credential_generation(
		&mut self,
		_harness: aidash_domain::external_agent::Harness,
	) -> Result<u64> {
		Ok(3)
	}
	async fn resolve_external_material(
		&mut self,
		source: aidash_domain::external_agent::Material,
	) -> Result<crate::external_agent::ResolvedMaterial> {
		self.record("external-file")?;
		Ok(crate::external_agent::ResolvedMaterial {
			source,
			file: crate::external_agent::TransferFile {
				id: Uuid::from_u128(99),
				path: "materials/new-id/brief.txt".into(),
				digest: "a".repeat(64),
				size: 4,
			},
		})
	}
	async fn admit_sandboxed_tool(&mut self) -> Result<()> {
		self.record("admit")
	}
	fn operation_id(&self) -> Uuid {
		Uuid::from_u128(6)
	}
	async fn set_running(&mut self, epoch: i64) -> Result<()> {
		self.record("running")?;
		assert_eq!(epoch, 10);
		self.area.epoch = epoch;
		Ok(())
	}
	async fn accept(&mut self, operation: AcceptedOperation) -> Result<Uuid> {
		self.record("accept")?;
		let id = operation.id;
		self.accepted.push(operation);
		Ok(id)
	}
}
#[rstest]
#[case::resumable(None)]
#[case::unknown_outcome(Some("continuation"))]
#[case::withdrawn_material(Some("external-file"))]
#[tokio::test]
async fn external_agent_continuation_restages_the_original_material_under_its_original_path(
	mut scope: Scope,
	run: RunMetadata,
	#[case] failure: Option<&'static str>,
) {
	use crate::external_agent::{Continuation, ResolvedMaterial, TransferFile};
	use aidash_domain::external_agent::Material;

	let exchange = Uuid::from_u128(40);
	let delegation = Uuid::from_u128(39);
	let file = TransferFile {
		id: Uuid::from_u128(60),
		path: "materials/original-id/brief.txt".into(),
		digest: "a".repeat(64),
		size: 4,
	};
	scope.failure = failure;
	scope.external_continuation = Some(Continuation {
		delegation_id: delegation,
		session: "slide-session".into(),
		model: Some("reported-model".into()),
		materials: vec![ResolvedMaterial {
			source: Material::Scratch {
				path: "brief.txt".into(),
				expected_digest: file.digest.clone(),
			},
			file: file.clone(),
		}],
	});
	let arguments = json!({
		"harness": "codex",
		"source": {"kind": "agent_instruction"},
		"direction": "Use Codex for these revisions",
		"selection_reason": "Requester named Codex",
		"continue_from_exchange": exchange,
		"prompt": "Revise the selected work.",
		"materials": [{"kind":"scratch","path":"brief.txt","expected_digest":file.digest}],
	});
	let key = format!("core:{}:{}", Uuid::from_u128(2), Uuid::from_u128(1));
	let result = crate::external_agent::admit(
		&mut scope,
		&run,
		"fixture-profile",
		&key,
		20,
		arguments.clone(),
	)
	.await;
	if failure.is_some() {
		assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
		assert!(scope.accepted.is_empty());
		return;
	}
	let first_map = result.unwrap();
	let input = &scope.accepted[0].input;
	assert_eq!(input["delegation_id"], json!(delegation));
	assert_eq!(input["continuation_of"], json!(exchange));
	assert_eq!(input["credential_generation"], 3);
	assert_eq!(input["job"]["request"]["session"], "slide-session");
	assert_eq!(input["job"]["request"]["model"], "reported-model");
	assert_eq!(input["materials"].as_array().unwrap().len(), 1);
	assert_eq!(input["materials"][0]["file"], json!(file));
	assert!(
		input["job"]["request"]["text"]
			.as_str()
			.unwrap()
			.contains(&file.path)
	);
	let accepted = &scope.accepted[0];
	scope.previous = Some((accepted.id, accepted.digest.clone()));
	let recovered =
		crate::external_agent::admit(&mut scope, &run, "fixture-profile", &key, 20, arguments)
			.await
			.unwrap();
	assert_eq!(recovered, first_map);
	assert_eq!(scope.accepted.len(), 1);
}

#[rstest]
#[tokio::test]
async fn pod_python_admission_preserves_the_expected_session_in_idempotency(
	mut scope: Scope,
	run: RunMetadata,
	input: ShellRequest,
) {
	let session = Uuid::from_u128(11);
	super::pod::accept(
		&mut scope,
		&run,
		input.clone(),
		Some(session),
		super::pod::PYTHON,
		"space",
		"threads/test",
	)
	.await
	.unwrap();
	let accepted = &scope.accepted[0];
	assert_eq!(accepted.input["expected_session_id"], json!(session));
	scope.previous = Some((accepted.id, accepted.digest.clone()));

	super::pod::accept(
		&mut scope,
		&run,
		input.clone(),
		Some(session),
		super::pod::PYTHON,
		"space",
		"threads/test",
	)
	.await
	.unwrap();
	assert!(matches!(
		super::pod::accept(&mut scope, &run, input, Some(Uuid::from_u128(12)), super::pod::PYTHON, "space", "threads/test").await,
		Err(error) if error.pod_fault() == Some(&PodFault::IdempotencyConflict)
	));
	assert_eq!(scope.accepted.len(), 1);
}

#[rstest]
#[tokio::test]
async fn background_admission_uses_a_separate_ceiling(
	mut scope: Scope,
	run: RunMetadata,
	mut input: ShellRequest,
) {
	let directory = "threads/00000000-0000-0000-0000-000000000007";
	input.background = true;
	input.notify_on_exit = true;
	input.timeout_seconds = Some(14_401);
	let error = super::pod::accept(
		&mut scope,
		&run,
		input.clone(),
		None,
		super::pod::SHELL,
		"space",
		directory,
	)
	.await
	.unwrap_err();
	assert_eq!(
		error.pod_fault(),
		Some(&PodFault::BackgroundTimeLimitExceeded { maximum: 14_400 })
	);
	assert!(scope.accepted.is_empty());

	input.timeout_seconds = Some(9_000);
	super::pod::accept(
		&mut scope,
		&run,
		input,
		None,
		super::pod::SHELL,
		"space",
		directory,
	)
	.await
	.unwrap();
	assert_eq!(scope.accepted[0].input["working_directory"], directory);
	assert_eq!(scope.accepted[0].input["seconds"], 9_000);
	assert_eq!(scope.accepted[0].input["background"], true);
	assert_eq!(scope.accepted[0].input["notify_on_exit"], true);
}

#[rstest]
#[case::shell("shell", vec!["admit"])]
#[case::python("code_interpreter", vec!["admit"])]
#[tokio::test]
async fn operation_admission_keeps_authorization_mount_probe_release_and_accept_order(
	mut scope: Scope,
	run: RunMetadata,
	input: ShellRequest,
	#[case] kind: &str,
	#[case] extra_stages: Vec<&str>,
) {
	let extra = json!({"session_id":Uuid::from_u128(7)});
	let digest = input.digest(kind, run.id, &extra);
	let result = prepare(&mut scope, &run, input, kind, extra, Ok(()))
		.await
		.unwrap();
	assert_eq!(
		result,
		json!({"operation_id":Uuid::from_u128(6),"saved":true})
	);
	let mut calls = vec!["previous", "active", "file.write", "files"];
	calls.extend(extra_stages);
	calls.extend(["running", "accept", "result"]);
	assert_eq!(scope.calls, calls);
	assert_eq!(scope.accepted.len(), 1);
	let operation = &scope.accepted[0];
	assert_eq!(operation.epoch, 10);
	assert_eq!(operation.digest, digest);
	assert_eq!(
		operation.input,
		json!({"command":"printf 'ok'","seconds":10,"session_id":Uuid::from_u128(7)})
	);
}
#[rstest]
#[tokio::test]
async fn matching_idempotent_replay_precedes_current_admission_and_area_checks(
	mut scope: Scope,
	run: RunMetadata,
	input: ShellRequest,
) {
	scope.previous = Some((
		Uuid::from_u128(8),
		input.digest("shell", run.id, &json!({})),
	));
	scope.limits.admission = false;
	scope.area.state = "uncertain".into();
	scope.active = None;
	assert_eq!(
		prepare(&mut scope, &run, input, "shell", json!({}), Ok(()))
			.await
			.unwrap(),
		json!({"operation_id":Uuid::from_u128(8),"saved":true})
	);
	assert_eq!(scope.calls, vec!["previous", "result"]);
	assert!(scope.accepted.is_empty());
}
#[rstest]
#[tokio::test]
async fn idempotent_replay_rejects_different_request_bytes_without_projection(
	mut scope: Scope,
	run: RunMetadata,
	input: ShellRequest,
) {
	scope.previous = Some((Uuid::from_u128(8), "different".into()));
	assert!(
		matches!(prepare(&mut scope,&run,input,"shell",json!({}),Ok(())).await,Err(Error::Conflict(code)) if code=="IDEMPOTENCY_CONFLICT")
	);
	assert_eq!(scope.calls, vec!["previous"]);
	assert!(scope.accepted.is_empty());
}
#[rstest]
#[case::area("AREA_BUSY")]
#[case::disabled("CAPABILITIES_DISABLED")]
#[case::revision("AREA_REVISION_CHANGED")]
#[case::inactive("RUN_NOT_ACTIVE")]
#[case::terminal("TERMINAL")]
#[tokio::test]
async fn new_operation_admission_stops_before_file_authority_on_invalid_saved_state(
	mut scope: Scope,
	mut run: RunMetadata,
	input: ShellRequest,
	#[case] condition: &str,
) {
	match condition {
		"AREA_BUSY" => scope.area.state = "running".into(),
		"CAPABILITIES_DISABLED" => scope.limits.admission = false,
		"AREA_REVISION_CHANGED" => scope.area.revision = 8,
		"RUN_NOT_ACTIVE" => scope.active = None,
		"TERMINAL" => run.phase = RunPhase::Completed,
		_ => unreachable!(),
	}
	let expected = if condition == "TERMINAL" {
		"RUN_NOT_ACTIVE"
	} else if condition == "AREA_REVISION_CHANGED" {
		"AREA_REVISION_CHANGED: the working area is at revision 8; retry with expected_revision 8"
	} else {
		condition
	};
	assert_eq!(
		prepare(&mut scope, &run, input, "shell", json!({}), Ok(()))
			.await
			.unwrap_err()
			.to_string(),
		expected
	);
	assert!(!scope.calls.iter().any(|stage| stage == "file.write"));
	assert!(scope.accepted.is_empty());
}

#[rstest]
#[tokio::test]
async fn stale_revision_returns_a_recovery_hint(
	mut scope: Scope,
	run: RunMetadata,
	input: ShellRequest,
) {
	scope.area.revision = 8;
	let error = prepare(&mut scope, &run, input, "shell", json!({}), Ok(()))
		.await
		.unwrap_err();
	let response =
		aidash_domain::capabilities::errors::CapabilityError::message(409, &error.to_string());
	let value = serde_json::to_value(response).unwrap();
	assert_eq!(value["code"], "AREA_REVISION_CHANGED");
	assert_eq!(value["details"]["current_revision"], 8);
	assert_eq!(
		value["message"],
		"AREA_REVISION_CHANGED: the working area is at revision 8; retry with expected_revision 8"
	);
}
#[rstest]
#[case::authorization("file.write", 2)]
#[case::mounts("files", 3)]
#[case::health("health:shell", 3)]
#[case::admission("admit", 4)]
#[case::mark_running("running", 5)]
#[case::accept("accept", 6)]
#[tokio::test]
async fn faults_stop_before_later_admission_effects(
	mut scope: Scope,
	run: RunMetadata,
	input: ShellRequest,
	#[case] stage: &'static str,
	#[case] last: usize,
) {
	scope.failure = Some(stage);
	let health = if stage == "health:shell" {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	} else {
		Ok(())
	};
	assert!(matches!(
		prepare(&mut scope, &run, input, "shell", json!({}), health).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(
		scope.calls,
		vec![
			"previous",
			"active",
			"file.write",
			"files",
			"admit",
			"running",
			"accept"
		][..=last]
	);
	assert!(scope.accepted.is_empty());
}
#[rstest]
#[tokio::test]
async fn invalid_extra_shape_retains_the_original_rollback_boundary_after_running_mark(
	mut scope: Scope,
	run: RunMetadata,
	input: ShellRequest,
) {
	assert!(matches!(
		prepare(&mut scope, &run, input, "shell", json!([]), Ok(())).await,
		Err(Error::Internal(_))
	));
	assert_eq!(
		scope.calls,
		vec![
			"previous",
			"active",
			"file.write",
			"files",
			"admit",
			"running"
		]
	);
	assert!(scope.accepted.is_empty());
}

#[rstest]
#[tokio::test]
async fn duty_shell_admission_persists_thread_hint_and_serializes_command_request(
	mut scope: Scope,
	run: RunMetadata,
	input: ShellRequest,
) {
	use crate::capabilities::pod::{SHELL, accept, command_request};
	use crate::ports::capabilities::{
		execution_pod::{EgressCredential, ExecutionPodSettings},
		pod_operations::{PodContext, PodOperation},
	};
	use std::sync::Arc;

	let own_thread = run.thread_id;
	let space_id = Uuid::from_u128(55);
	accept(
		&mut scope,
		&run,
		input.clone(),
		None,
		SHELL,
		&space_id.to_string(),
		"duties/daily",
	)
	.await
	.unwrap();
	let admitted = scope.accepted.pop().expect("accepted Duty operation");
	assert_eq!(admitted.input["duty_thread_id"], json!(own_thread));

	let make_op = |input: Value| PodOperation {
		generation: 1,
		id: admitted.id,
		tenant: "acme".into(),
		run_id: run.id,
		kind: SHELL.into(),
		state: OperationState::Prepared,
		input,
		result: json!({}),
		run_finished: false,
		run_cancelled: false,
		admission_disabled: false,
	};
	let context = PodContext {
		runtime: Arc::new(crate::capabilities::pod::tests::Runtime::default()),
		admission: None,
		credential: Some(EgressCredential("cred".into())),
		browser_credential: String::new(),
		settings: ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: space_id.to_string(),
			image: "sandbox:latest".into(),
			cpu: 1,
			cpu_millis: None,
			task_capacity: None,
			task_reservation: Default::default(),
			memory_bytes: 1,
			capacity_bytes: 1,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		},
	};

	let req = command_request(&make_op(admitted.input.clone()), &context).unwrap();
	assert_eq!(req.duty_thread_id, Some(own_thread));
	let wire = serde_json::to_value(&req).unwrap();
	assert_eq!(wire["duty_thread_id"], json!(own_thread));
	assert_eq!(wire["cwd"], json!("duties/daily"));

	// A pre-upgrade admitted Duty operation lacks `duty_thread_id` and must omit
	// it on retry so its command identity matches the original Runner journal.
	let mut legacy_input = admitted.input.clone();
	legacy_input
		.as_object_mut()
		.unwrap()
		.remove("duty_thread_id");
	let legacy_req = command_request(&make_op(legacy_input), &context).unwrap();
	assert_eq!(legacy_req.duty_thread_id, None);
	let legacy_wire = serde_json::to_value(&legacy_req).unwrap();
	assert!(legacy_wire.get("duty_thread_id").is_none());

	// A non-Duty (Thread) shell command does not persist or send `duty_thread_id`.
	let mut thread_scope = self::scope(run.clone());
	accept(
		&mut thread_scope,
		&run,
		input,
		None,
		SHELL,
		&space_id.to_string(),
		&format!("threads/{own_thread}"),
	)
	.await
	.unwrap();
	let thread_admitted = thread_scope
		.accepted
		.pop()
		.expect("accepted Thread operation");
	assert!(thread_admitted.input.get("duty_thread_id").is_none());
	let thread_req = command_request(&make_op(thread_admitted.input), &context).unwrap();
	assert_eq!(thread_req.duty_thread_id, None);
	assert!(
		serde_json::to_value(&thread_req)
			.unwrap()
			.get("duty_thread_id")
			.is_none()
	);
}
