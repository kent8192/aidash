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
