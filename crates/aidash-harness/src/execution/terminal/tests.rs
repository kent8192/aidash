use super::*;
use aidash_domain::{
	RunMetadata, RunPhase, Task,
	tool::{AuthorityRefusal, RefusalCheck},
};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::sync::Mutex;
use uuid::Uuid;

struct Scope {
	metadata: RunMetadata,
	calls: Vec<&'static str>,
	grant: bool,
	cancelled_declaration: bool,
	denied: bool,
	recovered: Option<TaskStatus>,
	input_failed: bool,
	status: TaskStatus,
	target: TaskStatus,
	finished: Option<TaskStatus>,
	paused: Option<AuthorityFailure>,
}
fn metadata() -> RunMetadata {
	RunMetadata {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		home_node: "fixture".into(),
		agent_id: "fixture".into(),
		agent_version: "1".into(),
		phase: RunPhase::Waiting,
		control: RunControl::Active,
		step: 1,
		revision: 2,
		observed_input_seq: 3,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: chrono::Utc::now(),
	}
}
#[fixture]
fn scope() -> Scope {
	Scope {
		metadata: metadata(),
		calls: vec![],
		grant: false,
		cancelled_declaration: false,
		denied: false,
		recovered: None,
		input_failed: false,
		status: TaskStatus::Running,
		target: TaskStatus::Failed,
		finished: None,
		paused: None,
	}
}
fn task(scope: &Scope, status: TaskStatus) -> Task {
	Task {
		id: scope.metadata.task_id,
		thread_id: scope.metadata.thread_id,
		title: "fixture".into(),
		description: String::new(),
		status,
		goal: None,
		outcome: None,
		outcome_reason: None,
		requirements: serde_json::json!({}),
		owner: None,
		created_by: "fixture".into(),
		dependencies: vec![],
		parent_id: None,
		task_model: None,
		started_by_duty: None,
		revision: 2,
		created_at: scope.metadata.updated_at,
	}
}
async fn deliver(scope: &mut Scope) -> Result<TaskStatus> {
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| super::deliver(outside, scope).await,
	))
	.await
}
#[async_trait]
impl FailureScope for Scope {
	fn metadata(&self) -> &RunMetadata {
		&self.metadata
	}
	fn target(&self) -> TaskStatus {
		self.target
	}
	async fn remote_grant(&mut self, _outside: &mut aidash_application::OutsideTx) -> Result<bool> {
		self.calls.push("grant");
		Ok(self.grant)
	}
	async fn finish_cancelled_declaration(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<bool> {
		self.calls.push("declaration");
		if self.cancelled_declaration {
			self.finished = Some(TaskStatus::Cancelled);
		}
		Ok(self.cancelled_declaration)
	}
	async fn admit(&mut self, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.calls.push("admit");
		if self.denied {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))
		} else {
			Ok(())
		}
	}
	async fn recover_terminal_transition(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Error,
	) -> Result<Option<TaskStatus>> {
		if self.recovered.is_some() {
			self.calls.push("recover_terminal_transition");
		}
		Ok(self.recovered)
	}
	async fn deliver_inputs(&mut self, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.calls.push("inputs");
		if self.input_failed {
			Err(Error::Unavailable("Home unavailable".into()))
		} else {
			Ok(())
		}
	}
	async fn task(&mut self, _outside: &mut aidash_application::OutsideTx) -> Result<Task> {
		self.calls.push("task");
		Ok(task(self, self.status))
	}
	async fn transition(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
		status: TaskStatus,
	) -> Result<Task> {
		self.calls.push("transition");
		Ok(task(self, status))
	}
	async fn finish_authority(&mut self, result: Result<TaskStatus>) -> Result<TaskStatus> {
		self.calls.push("authority");
		result
	}
	async fn pause_authority(&mut self, failure: &AuthorityFailure) -> Result<()> {
		self.calls.push("pause");
		self.paused = Some(failure.clone());
		Ok(())
	}
	async fn cancel(&mut self) -> Result<()> {
		self.calls.push("cancel");
		self.finished = Some(TaskStatus::Cancelled);
		Ok(())
	}
	async fn finish(&mut self, result: Result<TaskStatus>) -> Result<()> {
		let Ok(status) = result else {
			self.calls.push("retry");
			return Ok(());
		};
		self.calls.push("finish");
		self.finished = Some(status);
		Ok(())
	}
}

#[rstest]
#[tokio::test]
async fn revoked_remote_cancellation_finishes_without_reaching_home(mut scope: Scope) {
	scope.metadata.control = RunControl::Cancelled;
	scope.target = TaskStatus::Cancelled;
	scope.grant = true;
	assert!(
		aidash_application::OutsideTx::test_root(async |outside| finish_cancelled(
			outside, &mut scope
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(scope.finished, Some(TaskStatus::Cancelled));
	assert_eq!(scope.calls, ["grant", "finish"]);
}

#[rstest]
#[tokio::test]
async fn local_cancellation_still_requires_live_admission(mut scope: Scope) {
	scope.metadata.control = RunControl::Cancelled;
	scope.target = TaskStatus::Cancelled;
	assert!(
		!aidash_application::OutsideTx::test_root(async |outside| finish_cancelled(
			outside, &mut scope
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(scope.finished, None);
	assert_eq!(scope.calls, ["grant"]);
}

#[rstest]
#[tokio::test]
async fn cancelled_receiver_declaration_does_not_reenter_delivery(mut scope: Scope) {
	use aidash_domain::run_state::{TerminalCause, TerminalKind};
	scope.metadata.control = RunControl::Cancelled;
	scope.metadata.causes.end(TerminalCause::failed(
		TerminalKind::CouldNot,
		"instrument offline",
	));
	scope.cancelled_declaration = true;
	assert!(
		aidash_application::OutsideTx::test_root(async |outside| finish_cancelled(
			outside, &mut scope
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(scope.calls, ["declaration"]);
	assert_eq!(scope.finished, Some(TaskStatus::Cancelled));
}

#[rstest]
#[tokio::test]
async fn a_declaration_without_a_receiver_stop_keeps_its_failed_target(mut scope: Scope) {
	use aidash_domain::run_state::{TerminalCause, TerminalKind};
	scope.metadata.control = RunControl::Cancelled;
	scope.metadata.causes.end(TerminalCause::failed(
		TerminalKind::CouldNot,
		"instrument offline",
	));
	assert!(
		!aidash_application::OutsideTx::test_root(async |outside| finish_cancelled(
			outside, &mut scope
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(scope.calls, ["declaration"]);
	let result = deliver(&mut scope).await;
	settle(&mut scope, result).await.unwrap();
	assert_eq!(scope.finished, Some(TaskStatus::Failed));
}

#[rstest]
#[tokio::test]
async fn cancellation_does_not_replace_saved_failure_delivery(mut scope: Scope) {
	scope.metadata.control = RunControl::Cancelled;
	scope.grant = true;
	assert!(
		!aidash_application::OutsideTx::test_root(async |outside| finish_cancelled(
			outside, &mut scope
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(scope.finished, None);
	assert!(scope.calls.is_empty());
	let result = deliver(&mut scope).await;
	settle(&mut scope, result).await.unwrap();
	assert_eq!(scope.finished, Some(TaskStatus::Failed));
}

#[rstest]
#[case(TaskStatus::Running, TaskStatus::Failed, true)]
#[case(TaskStatus::Completed, TaskStatus::Completed, false)]
#[case(TaskStatus::Cancelled, TaskStatus::Cancelled, false)]
#[tokio::test]
async fn terminal_home_outcome_is_never_overwritten(
	mut scope: Scope,
	#[case] current: TaskStatus,
	#[case] expected: TaskStatus,
	#[case] transition: bool,
) {
	scope.status = current;
	assert_eq!(deliver(&mut scope).await.unwrap(), expected);
	let expected_calls = if transition {
		vec!["admit", "inputs", "task", "transition", "authority"]
	} else {
		vec!["admit", "inputs", "task", "authority"]
	};
	assert_eq!(scope.calls, expected_calls);
}

#[rstest]
#[tokio::test]
async fn input_delivery_failure_finishes_authority_before_outbox_retry(mut scope: Scope) {
	scope.input_failed = true;
	assert!(
		matches!(deliver(&mut scope).await, Err(Error::Unavailable(message)) if message == "Home unavailable")
	);
	assert_eq!(scope.calls, ["admit", "inputs", "authority"]);
}

#[rstest]
#[tokio::test]
async fn denied_background_delivery_has_no_remote_or_task_effects(mut scope: Scope) {
	scope.denied = true;
	let result = deliver(&mut scope).await;
	settle(&mut scope, result).await.unwrap();
	assert_eq!(scope.calls, ["admit", "pause"]);
	assert_eq!(scope.paused, Some(unnamed_failure()));
	assert_eq!(scope.finished, None);
}

#[rstest]
#[tokio::test]
async fn denied_delivery_admission_can_reconcile_already_committed_terminal_transition(
	mut scope: Scope,
) {
	scope.denied = true;
	scope.recovered = Some(TaskStatus::Failed);
	let result = deliver(&mut scope).await;
	assert_eq!(result.as_ref().ok().copied(), Some(TaskStatus::Failed));
	settle(&mut scope, result).await.unwrap();
	assert_eq!(
		scope.calls,
		["admit", "recover_terminal_transition", "finish"]
	);
	assert_eq!(scope.paused, None);
	assert_eq!(scope.finished, Some(TaskStatus::Failed));
}

#[rstest]
#[case::stopped(TaskStatus::Cancelled, &["admit", "cancel"], Some(TaskStatus::Cancelled))]
#[case::saved_failure(TaskStatus::Failed, &["admit", "retry"], None)]
#[tokio::test]
async fn a_denied_delivery_ends_a_stopped_run_but_keeps_a_saved_failure(
	mut scope: Scope,
	#[case] target: TaskStatus,
	#[case] calls: &[&str],
	#[case] finished: Option<TaskStatus>,
) {
	scope.metadata.control = RunControl::Cancelled;
	scope.target = target;
	scope.denied = true;
	let result = deliver(&mut scope).await;
	settle(&mut scope, result).await.unwrap();
	assert_eq!(scope.calls, calls);
	assert_eq!(scope.finished, finished);
}

#[rstest]
#[case::saved_failure(TaskStatus::Failed)]
#[case::stopped(TaskStatus::Cancelled)]
#[tokio::test]
async fn transport_failure_on_stopped_run_schedules_retry_instead_of_pausing_or_cancelling(
	mut scope: Scope,
	#[case] target: TaskStatus,
) {
	scope.metadata.control = RunControl::Cancelled;
	scope.target = target;
	scope.input_failed = true;
	let result = deliver(&mut scope).await;
	assert!(matches!(result, Err(Error::Unavailable(_))));
	settle(&mut scope, result).await.unwrap();
	assert_eq!(scope.calls, ["admit", "inputs", "authority", "retry"]);
	assert_eq!(scope.paused, None);
	assert_eq!(scope.finished, None);
}

/// A refusal nothing named, reported under the stage of failure delivery.
fn unnamed_failure() -> AuthorityFailure {
	AuthorityFailure::Denied(Some(AuthorityRefusal {
		tool: "failure delivery".into(),
		check: RefusalCheck::Unnamed,
		action: None,
		subject: None,
		call: None,
	}))
}

fn refusal() -> AuthorityRefusal {
	AuthorityRefusal {
		tool: "task_delegate".into(),
		check: RefusalCheck::Policy,
		action: Some("task.delegate".into()),
		subject: None,
		call: None,
	}
}

#[rstest]
#[case(
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
	unnamed_failure()
)]
#[case(Error::Unauthorized, unnamed_failure())]
#[case(
	Error::RemoteSemantic(aidash_domain::semantic::Failure::Authority),
	unnamed_failure()
)]
#[case(
	Error::IdentityStatusUnavailable,
	AuthorityFailure::IdentityUnavailable
)]
#[case(
	Error::AuthorityRefused(Box::new(refusal())),
	AuthorityFailure::Denied(Some(refusal()))
)]
#[tokio::test]
async fn lost_authority_pauses_instead_of_settling_failure(
	mut scope: Scope,
	#[case] error: Error,
	#[case] expected: AuthorityFailure,
) {
	settle(&mut scope, Err(error)).await.unwrap();
	assert_eq!(scope.paused, Some(expected));
	assert_eq!(scope.finished, None);
	assert_eq!(scope.calls, ["pause"]);
}

struct Repository {
	run: RunMetadata,
	calls: Mutex<Vec<&'static str>>,
}
#[async_trait]
impl TerminalRepository for Repository {
	async fn claim_failure(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
		_: i32,
	) -> Result<Option<Box<dyn FailureScope>>> {
		Ok(None)
	}
	async fn pending_inputs(
		&self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<RunMetadata>> {
		Ok(Some(self.run.clone()))
	}
	async fn deliver_inputs(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<()> {
		assert_eq!(run.id, self.run.id);
		self.calls.lock().unwrap().push("deliver");
		Err(Error::Unavailable("Home unavailable".into()))
	}
	async fn defer_inputs(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) -> Result<()> {
		assert_eq!(run, self.run.id);
		self.calls.lock().unwrap().push("defer");
		Ok(())
	}
}

#[rstest]
#[tokio::test]
async fn deferred_terminal_input_does_not_starve_runnable_work() {
	let repository = Repository {
		run: metadata(),
		calls: Mutex::new(vec![]),
	};
	assert!(
		!aidash_application::OutsideTx::test_root(
			async |outside| pending(outside, &repository).await
		)
		.await
		.unwrap()
	);
	assert_eq!(*repository.calls.lock().unwrap(), ["deliver", "defer"]);
}
