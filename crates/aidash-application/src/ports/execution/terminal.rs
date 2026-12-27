//! Failure and terminal-input outboxes remain independent of runnable activation.
use crate::{
	Error, Result,
	ports::execution::worker::{TaskScope, noop_task_scope},
	recovery::AuthorityFailure,
};
use aidash_domain::{RunMetadata, Task, TaskStatus};
use async_trait::async_trait;
use uuid::Uuid;

#[async_trait]
pub trait FailureScope: Send {
	fn metadata(&self) -> &RunMetadata;
	fn target(&self) -> TaskStatus;
	async fn remote_grant(&mut self, outside: &mut crate::OutsideTx) -> Result<bool>;
	/// Finish an unfrozen declaration under a permanent receiver stop.
	/// False leaves the claim intact for ordinary delivery.
	async fn finish_cancelled_declaration(
		&mut self,
		outside: &mut crate::OutsideTx,
	) -> Result<bool>;
	async fn admit(&mut self, outside: &mut crate::OutsideTx) -> Result<()>;
	/// Reconcile an already-frozen remote terminal transition receipt when Home
	/// ended the grant on the first commit and only the reply was lost.
	async fn recover_terminal_transition(
		&mut self,
		_outside: &mut crate::OutsideTx,
		_error: &Error,
	) -> Result<Option<TaskStatus>> {
		Ok(None)
	}
	async fn deliver_inputs(&mut self, outside: &mut crate::OutsideTx) -> Result<()>;
	async fn task(&mut self, outside: &mut crate::OutsideTx) -> Result<Task>;
	async fn transition(
		&mut self,
		outside: &mut crate::OutsideTx,
		status: TaskStatus,
	) -> Result<Task>;
	async fn finish_authority(&mut self, result: Result<TaskStatus>) -> Result<TaskStatus>;
	async fn pause_authority(&mut self, failure: &AuthorityFailure) -> Result<()>;
	/// End a stopped local Run and its Task under the claimed lease, which needs
	/// no authority.
	async fn cancel(&mut self) -> Result<()>;
	async fn finish(&mut self, result: Result<TaskStatus>) -> Result<()>;
	/// Capture task-local context before entering an isolated keepalive child.
	fn capture_task_scope(&self) -> Box<dyn TaskScope> {
		noop_task_scope()
	}
	/// Rebind this delivery's Visibility Epoch holder to the current Tokio task.
	fn rebind_visibility(&mut self) {}
}

#[async_trait]
pub trait TerminalRepository: Send + Sync {
	/// Claim failure responsibility and retain the Visibility Epoch for delivery.
	async fn claim_failure(
		&self,
		outside: &mut crate::OutsideTx,
		token: Uuid,
		seconds: i32,
	) -> Result<Option<Box<dyn FailureScope>>>;
	async fn pending_inputs(&self, outside: &mut crate::OutsideTx) -> Result<Option<RunMetadata>>;
	async fn deliver_inputs(&self, outside: &mut crate::OutsideTx, run: &RunMetadata)
	-> Result<()>;
	async fn defer_inputs(&self, outside: &mut crate::OutsideTx, run: Uuid) -> Result<()>;
}
