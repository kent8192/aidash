//! Each reconciliation scope owns one native authority transaction until finish.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::{
	RunMetadata,
	capabilities::{
		CoreCapabilities,
		operations::{
			reconciliation::{Area, Limits, Snapshot},
			runner::HealthProfile,
		},
	},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Exclusive ownership of a job's output transfer until settlement or cancellation.
pub type ExternalArtifactWriter = Box<dyn Send + Sync>;

/// A request of an External Agent harness for permission, as its Runner reports it.
#[derive(Debug, Clone)]
pub struct ExternalAgentPermission {
	pub job: Uuid,
	/// The harness's own request id, unique within the job.
	pub request: String,
	pub harness: String,
	pub kind: Option<String>,
	pub title: Option<String>,
	pub locations: Vec<String>,
	pub action: aidash_domain::external_agent::permission::PermissionAction,
}

/// What the requesting person's Approval Mode and Approval Rules (or the person,
/// asked) decided. Only `Allow` lets the harness proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionVerdict {
	Allow,
	Reject,
	/// A person has yet to answer the approval prompt.
	Pending,
}

#[derive(Debug, Clone)]
pub struct ExternalAgentGatewayTarget {
	pub tenant: String,
	pub subject: String,
	pub owner: aidash_domain::external_agent::SecretOwnerScope,
	pub timeout_seconds: u64,
}

/// Short-lived direct ACP control endpoint and single-Operation bearer token
/// handed to the Runner for injection into a trusted ACP Pod (ADR 0279).
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct DirectAcpControl {
	pub url: String,
	pub token: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub egress_ip: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub egress_port: Option<u16>,
}

impl std::fmt::Debug for DirectAcpControl {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("DirectAcpControl")
			.field("url", &self.url)
			.field("token", &"[redacted]")
			.field("egress_ip", &self.egress_ip)
			.field("egress_port", &self.egress_port)
			.finish()
	}
}

/// Pending permission request raised directly by an ACP Pod against Aidash's
/// internal ACP control API (ADR 0279).
#[derive(Debug, Clone)]
pub struct DirectAcpPermission {
	pub id: String,
	pub kind: Option<String>,
	pub title: Option<String>,
	pub locations: Vec<String>,
}

pub struct Loaded {
	pub run: RunMetadata,
	pub area: Area,
	pub operation: Snapshot,
}
/// Work that borrows one [`OperationReconciliationScope`] and leaves the transaction with its scope.
pub type OperationReconciliationScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn OperationReconciliationScope,
			Within<'s, 'o>,
		) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait OperationReconciliationRepository: Send + Sync {
	async fn snapshot(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Snapshot>;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		snapshot: &'o Snapshot,
		work: OperationReconciliationScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	async fn withdraw(&self, outside: &mut crate::OutsideTx, snapshot: &Snapshot) -> Result<()>;
	fn health_profile(&self) -> Result<HealthProfile>;
	async fn read_external_material(
		&self,
		_outside: &mut crate::OutsideTx,
		_snapshot: &Snapshot,
		_source: &crate::external_agent::ResolvedMaterial,
		_offset: u64,
	) -> Result<Vec<u8>> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Return `None` when another reconciler owns this job. The guard must
	/// survive Runner I/O and settlement without borrowing a transaction.
	async fn try_acquire_external_artifact_writer(
		&self,
		_outside: &mut crate::OutsideTx,
		_job: Uuid,
	) -> Result<Option<ExternalArtifactWriter>> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn retain_external_artifacts(
		&self,
		_outside: &mut crate::OutsideTx,
		_snapshot: &Snapshot,
		_runner: &dyn super::runner::RunnerTransport,
		_job: Uuid,
		_files: &[crate::external_agent::TransferFile],
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Pre-validate the Claude API key Tenant Secret outside any database
	/// transaction (ADR 0234).
	async fn check_external_agent_claude_gateway(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation: Uuid,
		_tenant: &str,
		_subject: &str,
		_owner: aidash_domain::external_agent::SecretOwnerScope,
	) -> Result<()> {
		Err(crate::Error::Invalid(
			aidash_domain::tenant_secrets::UNAVAILABLE.into(),
		))
	}
	/// Register an in-flight External Agent job for direct ACP control and mint
	/// its single-Operation bearer token (ADR 0279). Returns `Ok(None)` when
	/// direct control is not configured on this host.
	#[allow(clippy::too_many_arguments)]
	async fn prepare_external_agent_direct_control(
		&self,
		_outside: &mut crate::OutsideTx,
		_snapshot: &Snapshot,
		_job_id: Uuid,
		_profile_mode: aidash_domain::external_agent::AcpProfileMode,
		_job: &Value,
		_materials: &[crate::external_agent::ResolvedMaterial],
		_prior_exchange: Option<Uuid>,
	) -> Result<Option<DirectAcpControl>> {
		Ok(None)
	}
	/// Mint fresh single-Operation direct-control credentials for an already
	/// registered ACP job when Runner leadership fails over before dispatch.
	async fn reattach_external_agent_direct_control(
		&self,
		_outside: &mut crate::OutsideTx,
		_snapshot: &Snapshot,
		_job_id: Uuid,
	) -> Result<Option<DirectAcpControl>> {
		Ok(None)
	}
	/// List unanswered permission requests raised directly by a live ACP Pod.
	async fn direct_control_pending_permissions(
		&self,
		_outside: &mut OutsideTx,
		_snapshot: &Snapshot,
		_job_id: Uuid,
	) -> Result<Vec<DirectAcpPermission>> {
		Ok(Vec::new())
	}
	/// Answer a direct-control permission request. Returns `Ok(true)` when
	/// handled directly without calling the Runner.
	async fn direct_control_answer_permission(
		&self,
		_outside: &mut OutsideTx,
		_snapshot: &Snapshot,
		_job_id: Uuid,
		_permission_id: &str,
		_answer: &str,
	) -> Result<bool> {
		Ok(false)
	}
	/// Read a sign-in challenge published directly by an ACP Pod, if registered.
	async fn direct_control_sign_in_challenge(
		&self,
		_outside: &mut OutsideTx,
		_snapshot: &Snapshot,
		_job_id: Uuid,
	) -> Result<Option<Result<Value>>> {
		Ok(None)
	}
	/// Read the committed completion payload posted directly by an ACP Pod.
	async fn direct_control_completion(
		&self,
		_outside: &mut OutsideTx,
		_snapshot: &Snapshot,
		_job_id: Uuid,
	) -> Result<Option<Value>> {
		Ok(None)
	}
	/// Clean up direct-control job state and release any held profile lease.
	async fn direct_control_finish(
		&self,
		_outside: &mut OutsideTx,
		_snapshot: &Snapshot,
		_job_id: Uuid,
	) -> Result<()> {
		Ok(())
	}
}

pub async fn in_scope<'o, T: Send + 'static>(
	repository: &'o dyn OperationReconciliationRepository,
	outside: &'o mut OutsideTx,
	snapshot: &'o Snapshot,
	work: impl for<'s> FnOnce(
		&'s mut dyn OperationReconciliationScope,
		Within<'s, 'o>,
	) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			snapshot,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("reconciliation scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	Ok(slot
		.lock()
		.expect("reconciliation scope slot")
		.take()
		.expect("with_scope returned Ok without running closure"))
}
/// Whether an Operation drives the account's sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInStart {
	Own,
	/// Another job is signing in to the same account.
	Busy,
	/// The credentials are newer than the ones that were refused.
	Renewed,
}

/// What an Operation that waits for another job's sign-in finds out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInWait {
	Waiting,
	/// The other job stopped, and this Operation drives the sign-in now.
	Own,
	/// The account signed in.
	Renewed,
	/// A person declined the sign-in for everyone who waits.
	Declined,
}

/// How a sign-in job ended. Only `Declined` is a person's refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInEnd {
	SignedIn,
	Declined,
	/// Nobody completed it in time, or the job failed.
	Expired,
	/// The Operation that drove it was cancelled. Someone else must take over.
	Abandoned,
}

#[async_trait]
pub trait OperationReconciliationScope: Send {
	fn limits(&self) -> Limits;
	async fn load(&mut self, id: Uuid, run: Uuid) -> Result<Loaded>;
	async fn configuration(&mut self) -> Result<CoreCapabilities>;
	async fn require_builtin(&mut self, kind: &str) -> Result<()>;
	/// Authorization basis of the Run currently loaded in this reconciliation scope (ADR 0252).
	async fn external_agent_authorization_basis(
		&mut self,
	) -> Result<aidash_domain::external_agent::ExternalAgentAuthorizationBasis> {
		Ok(aidash_domain::external_agent::ExternalAgentAuthorizationBasis::ToolDelegation)
	}
	/// Verify active `agent.execute` Catalog Approval and pinned installation for
	/// a direct External Agent seat without requiring `permits(TOOL)` (ADR 0252).
	async fn require_external_agent_seat(&mut self) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn set_area(&mut self, state: &str) -> Result<()>;
	async fn persist(&mut self, operation: &Snapshot) -> Result<()>;
	async fn event(&mut self, data: Value) -> Result<()>;
	async fn record_external_agent_history(
		&mut self,
		_run: Uuid,
		_exchange: Uuid,
		_records: Vec<Value>,
	) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn open_external_agent_sign_in(
		&mut self,
		_operation: Uuid,
		_job: Uuid,
		_harness: &str,
	) -> Result<Uuid> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Claim the account's one sign-in for `job`. A sign-in that another job
	/// already drives serves this Operation too, so only its owner asks a person.
	async fn external_agent_begin_sign_in(
		&mut self,
		job: Uuid,
		harness: aidash_domain::external_agent::Harness,
		observed_generation: u64,
	) -> Result<SignInStart>;
	/// Subscribe the Run of a direct seat to the sign-in that another job drives,
	/// under the refused `operation`.
	async fn external_agent_join_sign_in(
		&mut self,
		operation: Uuid,
		harness: aidash_domain::external_agent::Harness,
		observed_generation: u64,
	) -> Result<()>;
	/// Wait for the sign-in that another job drives. The first call subscribes
	/// `operation`; later ones tell how that subscription was settled.
	async fn external_agent_await_sign_in(
		&mut self,
		operation: Uuid,
		job: Uuid,
		harness: aidash_domain::external_agent::Harness,
		observed_generation: u64,
	) -> Result<SignInWait>;
	/// `operation` was cancelled while it waited.
	async fn external_agent_leave_sign_in(&mut self, operation: Uuid) -> Result<()>;
	/// Record how the sign-in `job` ended, and settle everyone who waits for it.
	async fn external_agent_sign_in_ended(
		&mut self,
		job: Uuid,
		request: Option<Uuid>,
		harness: aidash_domain::external_agent::Harness,
		end: SignInEnd,
	) -> Result<()>;
	/// The Run's person's current credential generation for `harness`.
	async fn external_agent_credential_generation(
		&mut self,
		harness: aidash_domain::external_agent::Harness,
	) -> Result<u64>;
	async fn external_agent_sign_in_declined(&mut self, _request: Uuid) -> Result<bool> {
		Ok(false)
	}
	fn external_agent_claude_auth_mode(&self) -> aidash_domain::external_agent::ClaudeAuthMode {
		aidash_domain::external_agent::ClaudeAuthMode::SubscriptionOAuth
	}
	/// The Gateway target for a Claude Code job, and whose API key it uses. An
	/// Operation that was already sent keeps the owner in `pinned`.
	async fn external_agent_claude_gateway_target(
		&mut self,
		_pinned: Option<aidash_domain::external_agent::SecretOwnerScope>,
	) -> Result<Option<ExternalAgentGatewayTarget>> {
		Ok(None)
	}
	async fn external_agent_claude_gateway_token(
		&mut self,
		_operation: Uuid,
		_target: &ExternalAgentGatewayTarget,
	) -> Result<Option<crate::external_agent::ExternalAgentGateway>> {
		Ok(None)
	}
	/// Decide an External Agent harness's permission request as Aidash's own
	/// equivalent action is decided for the Run's person, asking them when their
	/// mode and rules leave it to them. An implementation that cannot decide
	/// rejects.
	async fn external_agent_permission(
		&mut self,
		_request: ExternalAgentPermission,
	) -> Result<PermissionVerdict> {
		Ok(PermissionVerdict::Reject)
	}
	/// The longest one permission request waits for an answer: the native
	/// approval expiry, which the job's own deadline cuts shorter.
	fn external_agent_permission_wait_seconds(&self) -> Option<u64> {
		None
	}
	/// Durably queue direct-control ACP blob-reference cleanup inside the
	/// operation-settlement transaction (ADR 0279) so transient post-commit
	/// cleanup failures are retried by the profile coordinator sweep.
	async fn schedule_direct_control_cleanup(
		&mut self,
		_snapshot: &Snapshot,
		_job_id: Uuid,
	) -> Result<()> {
		Ok(())
	}
}
