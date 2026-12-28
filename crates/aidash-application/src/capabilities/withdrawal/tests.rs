use super::*;
use crate::Error;
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::capabilities::operations::withdrawal::{Change, Snapshot};
use async_trait::async_trait;
use futures_util::FutureExt;
use rstest::{fixture, rstest};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
struct State {
	snapshot: Snapshot,
	calls: Vec<&'static str>,
	alive: usize,
	stopped: bool,
	failure: Option<&'static str>,
	pending: bool,
	/// Every commit, in order. The first of a dispatched operation's is the marker.
	committed: Vec<Change>,
	/// What the Runner answers, when it says more than `stopped`.
	reply: Option<Value>,
	refusals: Vec<Option<Value>>,
	/// How many scopes were open each time the Runner was asked.
	open_when_asked: Vec<usize>,
	/// The state another pass of the sweep leaves the row in while the Runner is asked.
	settled_by_the_sweep: Option<&'static str>,
}
#[derive(Clone)]
struct Repository(Arc<Mutex<State>>);
struct Scope(Arc<Mutex<State>>);
impl Drop for Scope {
	fn drop(&mut self) {
		let mut state = self.0.lock().unwrap();
		state.alive -= 1;
		state.calls.push("drop");
	}
}
#[fixture]
fn repository() -> Repository {
	Repository(Arc::new(Mutex::new(State {
		snapshot: Snapshot {
			operation_id: Uuid::from_u128(1),
			digest: "immutable-intent".into(),
			runner_instance: Some("original-runner".into()),
			kind: "shell".into(),
			state: OperationState::Running,
			result: json!({}),
			epoch: 8,
			generation: 3,
			area_epoch: 8,
			area_generation: 3,
			area_state: "running".into(),
			pod: false,
		},
		calls: vec![],
		alive: 0,
		stopped: true,
		failure: None,
		pending: false,
		committed: vec![],
		reply: None,
		refusals: vec![],
		open_when_asked: vec![],
		settled_by_the_sweep: None,
	})))
}
impl Repository {
	fn lock_scope(&self, area: Uuid, operation: Uuid) -> Result<Scope> {
		assert_eq!(area, Uuid::from_u128(2));
		assert_eq!(operation, Uuid::from_u128(1));
		{
			let mut state = self.0.lock().unwrap();
			state.calls.push("lock");
			if state.failure == Some("lock") {
				return Err(Error::Internal("lock fault".into()));
			}
			state.alive += 1;
		}
		Ok(Scope(self.0.clone()))
	}
}
#[async_trait]
impl OperationWithdrawalRepository for Repository {
	async fn prepare_withdrawal(
		&self,
		_outside: &mut crate::OutsideTx,
		area: Uuid,
		operation: Uuid,
	) -> Result<Option<Snapshot>> {
		let scope = self.lock_scope(area, operation)?;
		let snapshot = scope.snapshot();
		match plan_withdrawal(&snapshot)? {
			WithdrawalPlan::Skip => Ok(None),
			WithdrawalPlan::Commit(change) => {
				scope.commit(change).await?;
				Ok((!snapshot.never_dispatched()).then_some(snapshot))
			}
			WithdrawalPlan::Cancel(snapshot) => {
				scope.finish_read().await?;
				Ok(Some(snapshot))
			}
		}
	}
	async fn finish_withdrawal(
		&self,
		_outside: &mut crate::OutsideTx,
		area: Uuid,
		operation: Uuid,
		reply: &Value,
	) -> Result<()> {
		let scope = self.lock_scope(area, operation)?;
		let settled = scope.snapshot();
		let stop = WriterStop::from_reply(reply);
		if let Some(change) = withdrawal_outcome(&settled, reply, stop)? {
			scope.commit(change).await?;
		}
		Ok(())
	}
	async fn prepare_captured_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		area: Uuid,
		operation: Uuid,
	) -> Result<Option<Snapshot>> {
		let scope = self.lock_scope(area, operation)?;
		let snapshot = scope.snapshot();
		match plan_captured_stop(&snapshot)? {
			CapturedStopPlan::Skip => Ok(None),
			CapturedStopPlan::Commit(change) => {
				scope.commit(change).await?;
				Ok(None)
			}
			CapturedStopPlan::Cancel(snapshot) => {
				scope.finish_read().await?;
				Ok(Some(snapshot))
			}
		}
	}
	async fn finish_captured_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		area: Uuid,
		operation: Uuid,
		expected: &Snapshot,
		stop: WriterStop,
	) -> Result<()> {
		let scope = self.lock_scope(area, operation)?;
		let current = scope.snapshot();
		match captured_stop_outcome(expected, &current, stop)? {
			Some(change) => scope.commit(change).await,
			None => scope.finish_read().await,
		}
	}
	async fn cancel_bound(
		&self,
		outside: &mut crate::OutsideTx,
		operation: Uuid,
		digest: &str,
		instance: &str,
		refusal: Option<Value>,
	) -> Result<WriterStop> {
		assert_eq!(digest, "immutable-intent");
		assert_eq!(instance, "original-runner");
		Ok(WriterStop::from_reply(
			&self.cancel(outside, operation, refusal).await?,
		))
	}
	async fn cancel(
		&self,
		_outside: &mut crate::OutsideTx,
		operation: Uuid,
		refusal: Option<Value>,
	) -> Result<Value> {
		assert_eq!(operation, Uuid::from_u128(1));
		let pending = {
			let mut state = self.0.lock().unwrap();
			let open = state.alive;
			state.open_when_asked.push(open);
			state.calls.push("cancel");
			state.refusals.push(refusal);
			if state.failure == Some("cancel") {
				return Err(Error::Internal("cancel fault".into()));
			}
			if let Some(settled) = state.settled_by_the_sweep {
				state.snapshot.state = settled.parse().unwrap();
			}
			state.pending
		};
		if pending {
			futures_util::future::pending::<()>().await;
		}
		let state = self.0.lock().unwrap();
		Ok(state
			.reply
			.clone()
			.unwrap_or_else(|| json!({"termination_confirmed":state.stopped})))
	}
}
impl Scope {
	async fn finish_read(self) -> Result<()> {
		Ok(())
	}
	fn snapshot(&self) -> Snapshot {
		self.0.lock().unwrap().snapshot.clone()
	}
	async fn commit(self, change: Change) -> Result<()> {
		{
			let mut state = self.0.lock().unwrap();
			state.calls.push("commit");
			if state.failure == Some("commit") {
				return Err(Error::Internal("commit fault".into()));
			}
			state.snapshot.state = change.state;
			state.snapshot.result = change.result.clone();
			if let Some(area) = change.area_state {
				state.snapshot.area_state = area.into();
			}
			state.committed.push(change);
		}
		Ok(())
	}
}
async fn run_stop(repository: &Repository, area: Uuid, operation: Uuid) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| stop_captured_writer(outside, repository, area, operation).await,
	))
	.await
}

async fn withdraw(
	repository: &dyn OperationWithdrawalRepository,
	area: Uuid,
	id: Uuid,
) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::withdraw(outside, repository, area, id).await,
	))
	.await
}

#[rstest]
#[case::prepared("prepared", true, false)]
#[case::stopped("running", true, true)]
#[case::pending("submitted", false, true)]
#[tokio::test]
async fn a_dispatched_operation_is_marked_before_the_runner_is_asked_and_the_stop_ends_it(
	repository: Repository,
	#[case] status: &str,
	#[case] stopped: bool,
	#[case] remote: bool,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.snapshot.state = status.parse().unwrap();
		state.stopped = stopped;
	}
	withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.alive, 0);
	assert_eq!(
		state.calls,
		match (remote, stopped) {
			// Never dispatched: no Runner, one commit.
			(false, _) => vec!["lock", "commit", "drop"],
			// The marker, the Runner, then the outcome under fresh locks.
			(true, true) => vec!["lock", "commit", "drop", "cancel", "lock", "commit", "drop"],
			// An unconfirmed stop leaves the marker as it is.
			(true, false) => vec!["lock", "commit", "drop", "cancel"],
		}
	);
	assert_eq!(state.open_when_asked, if remote { vec![0] } else { vec![] });
	let change = state.committed.last().unwrap();
	assert_eq!(
		change.state.as_str(),
		if stopped { "withdrawn" } else { "cancelling" }
	);
	assert_eq!(change.result["effects_may_have_occurred"], remote);
	assert_eq!(change.result["error"], "AUTHORITY_WITHDRAWN");
}
#[rstest]
#[tokio::test]
async fn external_agent_withdrawal_keeps_incomplete_history_metadata(repository: Repository) {
	let recovered = Uuid::from_u128(8);
	{
		let mut state = repository.0.lock().unwrap();
		state.snapshot.kind = aidash_domain::external_agent::TOOL.into();
		state.reply = Some(json!({
			"termination_confirmed": true,
			"history_truncated": true,
			"recovered_exchange_id": recovered,
		}));
	}
	withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	let change = state.committed.last().unwrap();
	assert_eq!(change.state.as_str(), "withdrawn");
	assert_eq!(change.result["history_truncated"], true);
	assert_eq!(change.result["history_recovery"], "partial");
	assert_eq!(change.result["recovered_exchange_id"], json!(recovered));
}

#[rstest]
#[case::terminal("completed")]
#[case::uncertain("uncertain")]
#[tokio::test]
async fn reloaded_terminal_state_drops_the_transaction_without_cancel_or_commit(
	repository: Repository,
	#[case] status: &str,
) {
	repository.0.lock().unwrap().snapshot.state = status.parse().unwrap();
	withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, vec!["lock", "drop"]);
	assert_eq!(state.alive, 0);
	assert!(state.committed.is_empty());
}
#[rstest]
#[case::lock("lock")]
#[case::commit("commit")]
#[tokio::test]
async fn a_failed_boundary_releases_its_scope_and_preserves_the_original_error(
	repository: Repository,
	#[case] failure: &'static str,
) {
	repository.0.lock().unwrap().failure = Some(failure);
	let result = withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1)).await;
	assert!(matches!(result,Err(Error::Internal(message)) if message==format!("{failure} fault")));
	let state = repository.0.lock().unwrap();
	assert_eq!(state.alive, 0);
	assert!(state.committed.is_empty());
	assert!(
		state.open_when_asked.is_empty(),
		"the Runner is not asked before the marker is committed"
	);
}
/// Egress refuses a stream from the operation row, so the row must say the
/// authority is gone even when the Runner cannot be asked to stop the command.
#[rstest]
#[tokio::test]
async fn an_unreachable_runner_leaves_the_operation_marked_withdrawn(repository: Repository) {
	repository.0.lock().unwrap().failure = Some("cancel");
	let result = withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1)).await;
	assert!(matches!(result, Err(Error::Internal(message)) if message == "cancel fault"));
	let state = repository.0.lock().unwrap();
	assert_eq!(state.alive, 0);
	assert_eq!(state.calls, vec!["lock", "commit", "drop", "cancel"]);
	let [marker] = state.committed.as_slice() else {
		panic!("one commit, the marker");
	};
	assert_eq!(marker.state.as_str(), "cancelling");
	assert_eq!(marker.result["error"], "AUTHORITY_WITHDRAWN");
	assert_eq!(marker.result["termination_confirmed"], false);
	assert_eq!(marker.result["effects_may_have_occurred"], true);
	assert_eq!(marker.area_state, Some("uncertain"));
}
#[rstest]
#[tokio::test]
async fn a_retry_asks_the_runner_again_without_marking_the_operation_twice(repository: Repository) {
	repository.0.lock().unwrap().failure = Some("cancel");
	withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap_err();
	{
		let mut state = repository.0.lock().unwrap();
		state.failure = None;
		state.calls.clear();
	}

	withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();

	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.calls,
		vec!["lock", "drop", "cancel", "lock", "commit", "drop"]
	);
	let outcome = state.committed.last().unwrap();
	assert_eq!(outcome.state.as_str(), "withdrawn");
	assert_eq!(outcome.area_state, Some("active"));
	assert_eq!(state.committed.len(), 2, "the marker and the outcome");
}
#[rstest]
#[tokio::test]
async fn an_operation_the_sweep_ended_meanwhile_keeps_its_outcome(repository: Repository) {
	repository.0.lock().unwrap().settled_by_the_sweep = Some("completed");

	withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();

	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.calls,
		vec!["lock", "commit", "drop", "cancel", "lock", "drop"]
	);
	assert_eq!(state.committed.len(), 1, "only the marker");
	assert_eq!(state.snapshot.state.as_str(), "completed");
}
#[rstest]
fn cancellation_during_runner_io_leaves_the_marker_and_nothing_else(repository: Repository) {
	repository.0.lock().unwrap().pending = true;
	assert!(
		withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
			.now_or_never()
			.is_none()
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, vec!["lock", "commit", "drop", "cancel"]);
	assert_eq!(state.alive, 0);
	let [marker] = state.committed.as_slice() else {
		panic!("one commit, the marker");
	};
	assert_eq!(marker.state.as_str(), "cancelling");
}

#[rstest]
#[case::completed("completed", true)]
#[case::uncertain("uncertain", true)]
#[case::still_running("uncertain", false)]
#[tokio::test]
async fn captured_terminal_writer_preserves_saved_outcome(
	repository: Repository,
	#[case] status: &str,
	#[case] stopped: bool,
) {
	let original = json!({"stdout":"saved output", "error":"saved error", "runner_acknowledged":true, "effects_may_have_occurred":true, "termination_confirmed":false});
	{
		let mut state = repository.0.lock().unwrap();
		state.snapshot.state = status.parse().unwrap();
		state.snapshot.result = original.clone();
		state.stopped = stopped;
	}
	run_stop(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	let change = state.committed.last().unwrap();
	assert_eq!(change.state.as_str(), status);
	assert!(change.area_state.is_none());
	let mut expected = original;
	expected["termination_confirmed"] = json!(stopped);
	assert_eq!(change.result, expected);
	assert_eq!(state.open_when_asked, vec![0]);
}

#[rstest]
#[tokio::test]
async fn a_saved_terminal_stop_schedules_missing_output_ack_without_repeating_cancel(
	repository: Repository,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.snapshot.state = OperationState::Uncertain;
		state.snapshot.result = json!({"termination_confirmed":true,"stdout":"retained"});
	}
	run_stop(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, vec!["lock", "commit", "drop"]);
	let change = state.committed.last().unwrap();
	assert_eq!(change.state.as_str(), "uncertain");
	assert_eq!(
		change.result,
		json!({"termination_confirmed":true,"runner_acknowledged":false,"stdout":"retained"})
	);
}

/// A cancel of an operation that may not have reached the Runner asks it to
/// refuse a later send, then ends on what the Runner proved: a refused or
/// unstarted command changed nothing, and an `absent` proves nothing.
#[rstest]
#[case::refused(json!({"status":"cancelled","termination_confirmed":true,"executed":false}), "withdrawn", false, Some("active"))]
#[case::delivered_and_stopping(json!({"status":"accepted","termination_confirmed":false,"executed":false}), "cancelling", true, Some("uncertain"))]
#[case::lost_journal(json!({"status":"absent"}), "cancelling", true, Some("uncertain"))]
#[tokio::test]
async fn a_withdrawn_pending_operation_ends_on_what_the_runner_proved(
	repository: Repository,
	#[case] reply: Value,
	#[case] status: &str,
	#[case] effects: bool,
	#[case] area: Option<&str>,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.snapshot.state = OperationState::Submitted;
		state.snapshot.result = json!({"dispatch_pending":true});
		state.reply = Some(reply);
	}
	withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.refusals,
		vec![Some(
			json!({"digest":"immutable-intent","instance":"original-runner"})
		)]
	);
	let change = state.committed.last().unwrap();
	assert_eq!(change.state.as_str(), status);
	assert_eq!(change.result["effects_may_have_occurred"], effects);
	assert_eq!(change.area_state, area);
}

#[rstest]
#[case::refused(json!({"status":"cancelled","termination_confirmed":true,"executed":false}), "withdrawn", false, Some("active"))]
#[case::lost_journal(json!({"status":"absent"}), "cancelling", true, Some("uncertain"))]
#[tokio::test]
async fn a_captured_pending_operation_ends_on_what_the_runner_proved(
	repository: Repository,
	#[case] reply: Value,
	#[case] status: &str,
	#[case] effects: bool,
	#[case] area: Option<&str>,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.snapshot.state = OperationState::Cancelling;
		state.snapshot.result = json!({"dispatch_pending":true});
		state.reply = Some(reply);
	}
	run_stop(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.refusals,
		vec![Some(
			json!({"digest":"immutable-intent","instance":"original-runner"})
		)]
	);
	let change = state.committed.last().unwrap();
	assert_eq!(change.state.as_str(), status);
	assert_eq!(change.result["effects_may_have_occurred"], effects);
	assert_eq!(change.area_state, area);
}

#[rstest]
#[tokio::test]
async fn a_withdrawal_after_the_runner_answered_asks_for_no_refusal(repository: Repository) {
	withdraw(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	assert_eq!(repository.0.lock().unwrap().refusals, vec![None]);
}

/// A Node deletion stops a Pod command through the Pod runtime: it has no
/// Runner instance to bind the stop to, active or left uncertain (#745).
#[rstest]
#[case::running("running", true)]
#[case::uncertain("uncertain", true)]
#[case::still_running("running", false)]
#[tokio::test]
async fn a_captured_pod_writer_is_stopped_through_the_pod(
	repository: Repository,
	#[case] status: &str,
	#[case] stopped: bool,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.snapshot.pod = true;
		state.snapshot.runner_instance = None;
		state.snapshot.epoch = -1;
		state.snapshot.state = status.parse().unwrap();
		// An uncertain row the sweep left behind carries no ACK flag.
		state.snapshot.result = json!({"termination_confirmed":false});
		state.stopped = stopped;
	}
	run_stop(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.open_when_asked, vec![0]);
	assert_eq!(state.refusals, vec![None]);
	let change = state.committed.last().unwrap();
	assert_eq!(change.result["termination_confirmed"], json!(stopped));
	// A confirmed stop leaves the row erasable; an unconfirmed one does not.
	assert_eq!(change.result["runner_acknowledged"], json!(stopped));
	// The Area's writer epoch is never a Pod operation's.
	assert!(change.area_state.is_none());
}

#[rstest]
#[tokio::test]
async fn captured_writer_does_not_overwrite_a_concurrent_completion(repository: Repository) {
	repository.0.lock().unwrap().settled_by_the_sweep = Some("completed");
	run_stop(&repository, Uuid::from_u128(2), Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.snapshot.state.as_str(), "completed");
	assert!(state.committed.is_empty());
}
