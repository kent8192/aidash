//! Durable steps of equal peers and independent Goal judges (ADRs 0280–0287).
//!
//! A Worker takes a Run for a bounded number of steps. The Worker owns no
//! durable state. A new lease can continue the conversation, resume a tool,
//! reconcile an outstanding charge or deliver a Task's terminal outcome.
mod agent;
pub mod execution;
pub mod recovery;
pub use execution::{Settings, Worker};

use aidash_application::{
	OutsideTx, Result,
	ports::{InferenceProgressSink, ModelProvider},
};
use aidash_domain::{
	CompletionCandidate, RunAuthority, TaskRun,
	agent_result::AgentResult,
	ids::{AttemptId, OperationId},
	provider::{InputFormat, ToolCall, ToolSpec},
};
use async_trait::async_trait;
use std::sync::Arc;
use uuid::Uuid;

/// The named Agent version's currently authorized tools, instructions and
/// Connection. The estimate bounds a *single* dispatch under this route.
pub struct Binding {
	pub route: aidash_application::coordination::InferenceRoute,
	pub provider: Arc<dyn ModelProvider>,
	pub progress: Arc<dyn InferenceProgressSink>,
	pub instructions: String,
	pub tools: Vec<ToolSpec>,
	pub input_format: InputFormat,
	pub max_output_tokens: Option<u32>,
	pub estimate_nanocredits: i64,
}

/// Id is stable over recovery. A mutating external effect is also reserved
/// under the Task's logical operation key, independently of this invocation.
#[derive(Debug, Clone)]
pub struct Invocation {
	pub id: Uuid,
	pub authority: RunAuthority,
	pub call: ToolCall,
	/// Present only for a judge. Its sandbox may inspect these exact versions,
	/// with no ability to publish or change the submitted work.
	pub investigating: Option<CompletionCandidate>,
}

/// A waiting tool returns a receipt. Its eventual answer arrives separately.
pub enum ToolOutcome {
	Returned(AgentResult),
	WaitingForOperation(OperationId),
	WaitingForEvent(String),
}

/// The adapter rechecks the Workspace, Run generation, Connection and claim
/// before sending. It runs checks in the Run's isolated Scratch Space.
#[async_trait]
pub trait Runtime: Send + Sync {
	/// Latest effective spare capacity, excluding occupied or draining Slots.
	/// With none, a help request is kept as demand for the scheduler.
	fn free_slots(&self) -> u64;

	/// Binds the provider's credentials and late usage callback to this attempt.
	/// No model dispatch or effect is made here.
	async fn bind(
		&self,
		outside: &mut OutsideTx,
		run: &TaskRun,
		attempt: AttemptId,
	) -> Result<Binding>;

	async fn invoke(&self, outside: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome>;

	/// Consult the operation record and receipts. A missing response cannot
	/// authorize dispatch, even if the original Worker is gone.
	async fn reconcile(
		&self,
		outside: &mut OutsideTx,
		invocation: Invocation,
	) -> Result<ToolOutcome>;
}

#[cfg(test)]
mod tests;
