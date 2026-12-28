use super::*;
use aidash_application::OutsideTx;
use aidash_application::{Error, ports::ExecutionRecoveryStore, recovery::ExecutionFailure};
use aidash_domain::{Run, RunControl, RunMetadata, RunPhase};
use async_trait::async_trait;
use rstest::{fixture, rstest};

struct Scope {
	calls: Vec<&'static str>,
	cancelled: bool,
	denied: bool,
	recovered: bool,
	failed: bool,
}
#[fixture]
fn scope() -> Scope {
	Scope {
		calls: vec![],
		cancelled: false,
		denied: false,
		recovered: false,
		failed: false,
	}
}
#[async_trait]
impl ExecutionRecoveryStore for Scope {
	async fn leased_run(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<Option<Run>> {
		Ok(None)
	}
	async fn save(
		&self,
		_: &Run,
		_: Uuid,
		_: aidash_domain::run_state::RunEventKind,
	) -> Result<()> {
		panic!("admission must not recover a run")
	}
	async fn pause(
		&self,
		_: &Run,
		_: Uuid,
		_: &str,
		_: aidash_application::recovery::Pause,
		_: Option<&aidash_domain::tool::AuthorityRefusal>,
	) -> Result<()> {
		panic!("admission must not recover a run")
	}
	async fn pause_semantic(
		&self,
		_: &Run,
		_: Uuid,
		_: aidash_domain::semantic::Failure,
	) -> Result<()> {
		panic!("admission must not recover a run")
	}
	async fn pause_context(
		&self,
		_: &Run,
		_: Uuid,
		_: aidash_domain::context::recovery::Failure,
	) -> Result<()> {
		panic!("admission must not recover a run")
	}
}
#[async_trait]
impl WorkerStep for Scope {
	fn metadata(&self) -> RunMetadata {
		RunMetadata {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::nil(),
			task_id: Uuid::nil(),
			thread_id: Uuid::nil(),
			home_node: "fixture".into(),
			agent_id: "fixture".into(),
			agent_version: "1".into(),
			phase: RunPhase::Thinking,
			control: RunControl::Active,
			step: 0,
			revision: 0,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			causes: Default::default(),
			lease_owner: None,
			updated_at: chrono::Utc::now(),
		}
	}
	fn recovery_store(&self) -> &dyn ExecutionRecoveryStore {
		self
	}
	fn classify_failure(&self, error: Error) -> ExecutionFailure {
		ExecutionFailure::Other(error.to_string())
	}
	async fn cancel_scoped(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<bool> {
		self.calls.push("cancel");
		Ok(self.cancelled)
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
	async fn recover_terminal_completion(
		&mut self,
		_outside: &mut OutsideTx,
		_: Uuid,
		_: &Error,
	) -> Result<bool> {
		if self.recovered {
			self.calls.push("recover_terminal_completion");
		}
		Ok(self.recovered)
	}
	async fn invoke(&mut self, _outside: &mut OutsideTx, _: Uuid) -> Result<()> {
		self.calls.push("invoke");
		if self.failed {
			Err(Error::Conflict("stale response".into()))
		} else {
			Ok(())
		}
	}
	async fn finish_authority(&mut self, result: Result<()>) -> Result<()> {
		self.calls.push("finish");
		result
	}
	async fn resume_visibility(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		panic!("admission does not own visibility supervision")
	}
}

#[rstest]
#[tokio::test]
async fn scoped_cancellation_precedes_live_admission(mut scope: Scope) {
	// Arrange: revoked receiver cancellation can finish without contacting Home.
	scope.cancelled = true;
	// Act
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| advance(outside, &mut scope, Uuid::nil()).await,
	))
	.await
	.unwrap();
	// Assert
	assert_eq!(scope.calls, ["cancel"]);
}

#[rstest]
#[tokio::test]
async fn denied_worker_never_invokes_an_agent(mut scope: Scope) {
	scope.denied = true;
	let result = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| advance(outside, &mut scope, Uuid::nil()).await,
	))
	.await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied
		))
	));
	assert_eq!(scope.calls, ["cancel", "admit"]);
}

#[rstest]
#[tokio::test]
async fn denied_admission_can_reconcile_already_committed_terminal_completion(mut scope: Scope) {
	scope.denied = true;
	scope.recovered = true;
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| advance(outside, &mut scope, Uuid::nil()).await,
	))
	.await
	.unwrap();
	assert_eq!(
		scope.calls,
		["cancel", "admit", "recover_terminal_completion"]
	);
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn authority_boundary_receives_the_original_agent_outcome(
	mut scope: Scope,
	#[case] failed: bool,
) {
	scope.failed = failed;
	let result = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| advance(outside, &mut scope, Uuid::nil()).await,
	))
	.await;
	if failed {
		assert!(matches!(result, Err(Error::Conflict(message)) if message == "stale response"));
	} else {
		result.unwrap();
	}
	assert_eq!(scope.calls, ["cancel", "admit", "invoke", "finish"]);
}
