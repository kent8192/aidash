//! Durable steps of equal peers and independent Goal judges (ADRs 0283–0290).
//!
//! A Worker takes a Run for a bounded number of steps. The Worker owns no
//! durable state. A new lease can continue the conversation, resume a tool,
//! reconcile an outstanding charge or deliver a Task's terminal outcome.
//!
//! A Run works on a Model through Aidash's own loop ([`agent`]) or as an
//! External Agent, one ACP turn after the other ([`acp`]). What it does to the
//! shared Task ([`coordination`]), what it pays ([`dispatch`]) and what is
//! recorded of it ([`activity`]) is the same for both (ADR 0291).
pub mod acp;
mod activity;
mod agent;
mod brief;
mod coordination;
mod dispatch;
pub mod execution;
pub mod execution_pods;
pub mod recovery;
pub use execution::{Settings, Worker};
pub use execution_pods::{ExecutionPods, NoopExecutionPods, PodLeave, PodRecoveryFacts};

/// Compute the updated `harness.gap` JSON payload after a mid-lease Execution Pod
/// replacement, preserving any earlier unacknowledged `"Last save failed"` advice (ADR 0295 M5).
pub fn pod_replacement_gap(
	existing: Option<&serde_json::Value>,
	report: &aidash_domain::RecoveryReport,
	role: aidash_domain::RunKind,
) -> serde_json::Value {
	let mut told = serde_json::json!({ "scratch_recovery": report.summary(role) });
	if report.has_gap() || existing.is_some_and(|prior| prior["scratch_gap_detected"] == true) {
		told["scratch_gap_detected"] = serde_json::json!(true);
	}
	if report.failure.is_none()
		&& let Some(prior) = existing.and_then(|prior| prior["scratch_recovery"].as_str())
		&& prior.contains("Last save failed")
	{
		told["prior_scratch_recovery"] = serde_json::json!(prior);
	}
	told
}

use aidash_application::{
	OutsideTx, Result,
	ports::{InferenceProgressSink, ModelProvider},
};
use aidash_domain::{
	CompletionCandidate, RunAuthority, TaskRun,
	agent_result::AgentResult,
	ids::{AttemptId, ExecutionGeneration, OperationId},
	provider::{InputFormat, ToolCall, ToolSpec},
};
use async_trait::async_trait;
use coordination::Parting;
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// The named Agent version's currently authorized tools, instructions and
/// Connection.
pub struct Binding {
	pub route: aidash_application::coordination::InferenceRoute,
	pub provider: Arc<dyn ModelProvider>,
	pub progress: Arc<dyn InferenceProgressSink>,
	pub instructions: String,
	pub tools: Vec<ToolSpec>,
	pub input_format: InputFormat,
	pub max_output_tokens: Option<u32>,
	/// The tokens that the Model takes at once.
	pub context_window: usize,
	/// Without any, no request names a Cache Scope and the provider reuses little of a prompt.
	pub cache_keys: Option<CacheKeys>,
	/// Whether the Model takes marks at the end of what its provider shall cache.
	pub cache_breakpoints: bool,
}

/// The versions of the Cache Salt Keys that this deployment has (ADR 0016).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheKeys {
	pub current: u32,
	pub configured: BTreeSet<u32>,
}

impl CacheKeys {
	/// The version for a Run that `pinned` one on its first call. A Run keeps it when the current one
	/// changes, because another salt would lose all that the provider has cached for it.
	fn version(&self, pinned: Option<u32>) -> u32 {
		pinned
			.filter(|version| self.configured.contains(version))
			.unwrap_or(self.current)
	}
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
	/// The generation whose Worker opened this call. `None` if that Worker, or one that held the Run
	/// since, can have had an earlier version, which kept no note of a command that it sent to a Pod.
	/// The command may have run then.
	pub started_in: Option<ExecutionGeneration>,
}

/// An image returned by a tool call (such as `file_read` with `as: "image"`),
/// pairing its durable history reference with the encoded bytes for immediate attachment.
#[derive(Debug, Clone)]
pub struct ToolMedia {
	pub reference: aidash_domain::media::MediaReference,
	pub part: aidash_domain::provider::ContentPart,
}

/// A waiting tool returns a receipt. Its eventual answer arrives separately.
#[derive(Clone)]
pub enum ToolOutcome {
	Returned(AgentResult),
	/// The answer gives `source_bytes` of the Workspace's files or Artifacts to the model.
	Read {
		result: AgentResult,
		source_bytes: u64,
	},
	/// The answer returns a validated image to attach as `ContentPart::EncodedImage` on the
	/// next model request (ADR 0295 AC8).
	Image {
		result: AgentResult,
		source_bytes: Option<u64>,
		media: Box<ToolMedia>,
	},
	WaitingForOperation(OperationId),
	WaitingForEvent(String),
}

impl ToolOutcome {
	/// The answer, the bytes it read from the Workspace, any attached media, and what the Run now waits for.
	fn into_parts(self) -> (AgentResult, Option<u64>, Option<ToolMedia>, Option<Parting>) {
		let parting = match self {
			Self::Returned(result) => return (result, None, None, None),
			Self::Read {
				result,
				source_bytes,
			} => return (result, Some(source_bytes), None, None),
			Self::Image {
				result,
				source_bytes,
				media,
			} => return (result, source_bytes, Some(*media), None),
			Self::WaitingForOperation(id) => Parting::Operation { id },
			Self::WaitingForEvent(key) => Parting::Key { key },
		};
		(parting.answer(), None, None, Some(parting))
	}
}

/// The adapter rechecks the Workspace, Run generation, Connection and claim
/// before sending. It runs checks in the Run's isolated Scratch Space.
#[async_trait]
pub trait Runtime: Send + Sync {
	/// Latest effective spare capacity, excluding occupied or draining Slots.
	/// With none, a help request is kept as demand for the scheduler.
	fn free_slots(&self) -> u64;

	/// Deployment's configured checkpoint quota in bytes (`AIDASH_CHECKPOINT_QUOTA_BYTES`).
	fn checkpoint_quota(&self) -> u64 {
		aidash_domain::CheckpointPolicy::default().quota_bytes
	}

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

	/// Re-resolve an anchored media reference (e.g., a Scratch Space image across a lease
	/// handoff) into `ContentPart::EncodedImage` before inference (ADR 0295 AC8).
	async fn resolve_media(
		&self,
		_outside: &mut OutsideTx,
		_auth: RunAuthority,
		_reference: &aidash_domain::media::MediaReference,
	) -> Result<Option<aidash_domain::provider::ContentPart>> {
		Ok(None)
	}

	/// A runtime with positive knowledge of safe, cancellable inference may
	/// attest to it here. A quiet event stream is insufficient.
	fn safe_to_cancel_turn(&self, _auth: RunAuthority, _operation: OperationId) -> bool {
		false
	}

	/// Request graceful cancellation of this exact job. Return true to await
	/// its report and archives. Otherwise dropping take_turn cancels the job.
	async fn cancel_turn(
		&self,
		_outside: &mut OutsideTx,
		_auth: RunAuthority,
		_intent: acp::UrgentCancel,
	) -> Result<bool> {
		Ok(false)
	}

	/// Have an External Agent take one turn, and return once its job has ended. A job that this
	/// operation already has is found again and never started twice.
	///
	/// What came of it arrives through [`acp::complete`] alone. `Ok` without such a report means
	/// that the turn is lost. `Err` promises that no job started, so the prompt never left: when in
	/// doubt, look for the job by its operation first. Dropping the future ends the job.
	async fn take_turn(&self, outside: &mut OutsideTx, turn: acp::Turn) -> Result<()>;
}

#[cfg(test)]
mod tests;
