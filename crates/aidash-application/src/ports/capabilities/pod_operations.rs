//! What Agent tools that run in the Execution Pod of a Scratch Space need from
//! their adapters (#745, ADR 0136).
use super::execution_pod::{
	CommandResult, EgressCredential, ExecutionPodErrorCode, ExecutionPodRuntime,
	ExecutionPodSettings,
};
use crate::Result;
use crate::recovery::DependencyWait;
use aidash_domain::capabilities::operations::OperationState;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

#[async_trait]
pub trait PodAdmission: Send + Sync {
	async fn ensure(
		&self,
		outside: &mut crate::OutsideTx,
		context: &PodContext,
	) -> super::execution_pod::Result<super::execution_pod::PodReceipt>;

	/// Report a refusal that happened outside `ensure` so it joins the shared
	/// Pod or Runner Outage instead of becoming one wait per Run.
	async fn refused(
		&self,
		_context: &PodContext,
		_code: &ExecutionPodErrorCode,
		_message: &str,
	) -> Result<Option<DependencyWait>> {
		Ok(None)
	}
}

/// The Execution Pod a Run's tools reach, as its Scratch Space is now.
#[derive(Clone)]
pub struct PodContext {
	pub runtime: Arc<dyn ExecutionPodRuntime>,
	pub admission: Option<Arc<dyn PodAdmission>>,
	/// Recomputed from the Scratch Space's current settings, never stored.
	pub settings: ExecutionPodSettings,
	/// The Run Credential for this Run and Scratch Space (ADR 0136). A server
	/// process reuses one per Run, but another process or a later call may
	/// carry another, so it never identifies a command (#1822).
	pub credential: Option<EgressCredential>,
	/// The Run's Agent Browser credential (ADR 0163): the same Run, but every
	/// host the Deployment and Tenant allow. Only the browser process gets it;
	/// empty in every other context (#1822).
	pub browser_credential: String,
}
impl PodContext {
	pub async fn ensure(
		&self,
		outside: &mut crate::OutsideTx,
	) -> super::execution_pod::Result<super::execution_pod::PodReceipt> {
		match &self.admission {
			Some(admission) => admission.ensure(outside, self).await,
			None => self.runtime.ensure(outside, &self.settings).await,
		}
	}

	/// Join the shared dependency wait for a refusal raised before a command was
	/// sent. Returns `None` when no admission adapter is installed.
	pub async fn refused(
		&self,
		code: &ExecutionPodErrorCode,
		message: &str,
	) -> Option<DependencyWait> {
		self.admission
			.as_ref()?
			.refused(self, code, message)
			.await
			.ok()
			.flatten()
	}

	pub fn scratch_space_id(&self) -> &str {
		&self.settings.scratch_space_id
	}
}

/// A durable command or Python cell that runs in an Execution Pod.
#[derive(Clone, Debug, PartialEq)]
pub struct PodOperation {
	pub generation: i64,
	pub id: Uuid,
	pub tenant: String,
	pub run_id: Uuid,
	/// `shell` or `code_interpreter`.
	pub kind: String,
	pub state: OperationState,
	/// The admitted request, including `scratch_space_id`, `command` and
	/// `seconds`. It never holds the Run credential.
	pub input: Value,
	pub result: Value,
	/// The Run has finished. Foreground work is stopped.
	pub run_finished: bool,
	/// Cancellation was requested or completed. Background work stops too.
	pub run_cancelled: bool,
	/// The Deployment restarted with capability admission off (the rollback
	/// contract): reconciliation stops this active operation.
	pub admission_disabled: bool,
}

/// The capability worker's view of Pod operations. Every call commits on its own.
/// The calls that open a transaction borrow the worker's token: a sweep already
/// runs under a root, and one task holds one token (ADR 0234).
#[async_trait]
pub trait PodOperationRepository: Send + Sync {
	/// Active Pod operations, oldest update first, at most a small batch.
	async fn pending(&self, outside: &mut crate::OutsideTx) -> Result<Vec<Uuid>>;
	async fn load(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<PodOperation>;
	/// Admission is repeated against the original prepared operation.
	async fn placement_ready(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation: &PodOperation,
	) -> Result<bool> {
		Ok(true)
	}
	async fn defer_placement(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation: &PodOperation,
		_space: Uuid,
	) -> Result<()> {
		Err(crate::Error::Invalid(
			"prepared placement journal unavailable".into(),
		))
	}
	/// The Pod this operation runs in, with its Run's credential.
	async fn context(
		&self,
		outside: &mut crate::OutsideTx,
		operation: &PodOperation,
	) -> Result<PodContext>;
	/// Recover a previously admitted Background receipt after its Space or authority ended.
	async fn background_after_context_lost(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation: &PodOperation,
	) -> Result<Option<CommandResult>> {
		Ok(None)
	}
	/// Resolve a placement attempt only under the exact generation and
	/// admission seen by the caller. This includes refusals and cancellation.
	async fn save_attempt(
		&self,
		outside: &mut crate::OutsideTx,
		operation: &PodOperation,
		state: OperationState,
		result: &Value,
	) -> Result<bool> {
		self.save(outside, operation.id, operation.state, state, result)
			.await
	}
	/// Record a new state and result, only while the row is still in `expected`.
	/// Returns whether it was written.
	async fn save(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		expected: OperationState,
		state: OperationState,
		result: &Value,
	) -> Result<bool>;
}
