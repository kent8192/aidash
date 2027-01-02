//! External services. A repository change runs inside a single short transaction.
use crate::{OutsideTx, Result, coordination::WorkspaceState, tenants::TenantState};
use aidash_domain::{RunAuthority, RunId, TaskId, TenantId, WorkspaceId, task::Stall};
use async_trait::async_trait;
use chrono::{DateTime, Utc};

pub mod blob_store;
pub mod cache;
pub mod inspection;
pub mod oauth;
pub mod research;
pub mod tools;

/// Lock the Tenant's row, then the Workspace and the affected Task rows under Workspace
/// RLS. Read the database clock after locking. Commit the changes together on success,
/// including Egress revocation. Discard all mutations on error. The synchronous
/// callback cannot borrow OutsideTx to issue external I/O while rows are held.
///
/// The Tenant, its members and its Registry are read in the same transaction and never written by
/// it.
#[async_trait]
pub trait WorkspaceRepository: Send + Sync {
	/// Only this Task, its attempts, current access and Registry are available.
	/// A storage conflict may repeat the decision against a newer snapshot.
	async fn transact_task<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		_task_id: TaskId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send + Clone,
	) -> Result<T> {
		self.transact(outside, workspace, change).await
	}

	async fn read_task<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		_task_id: TaskId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.read_workspace(outside, workspace, inspect).await
	}

	async fn acquire_task_run(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		task_id: TaskId,
		run_id: RunId,
		worker: &str,
		lease: chrono::Duration,
	) -> Result<RunAuthority> {
		self.transact(outside, workspace, |s, now| {
			s.acquire(task_id, run_id, worker, lease, now)
		})
		.await
	}

	async fn heartbeat_run(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		lease: chrono::Duration,
	) -> Result<Stall> {
		self.transact(outside, auth.workspace_id, |s, now| {
			s.heartbeat(auth, lease, now)
		})
		.await
	}

	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T>;

	/// Look at a Workspace and change nothing. What `inspect` sees was committed, and somebody may
	/// change it right after, as they may after [`Self::transact`] returns.
	///
	/// A repository with locks answers without them, so that checking the authority of a Run does
	/// not wait for all others of its Tenant. It may also leave out what the Runs said to their
	/// models ([`CONVERSATION`](crate::coordination::CONVERSATION)): reading that is refused then,
	/// and whoever needs it transacts.
	async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.transact(outside, workspace, |state, now| inspect(state, now))
			.await
	}

	/// Return up to `limit` most recent chronological OS package change records for `auth.run_id`
	/// (`run_package_events`, ADR 0295) together with the count of older omitted rows.
	async fn package_history(
		&self,
		_outside: &mut OutsideTx,
		_auth: RunAuthority,
		_limit: usize,
	) -> Result<(Vec<aidash_domain::OsPackageChange>, u32)> {
		Ok((Vec::new(), 0))
	}

	/// Return the current durable Execution Pod row (`execution_pods`) for `auth.run_id`,
	/// if any, so `recovery_details` and Run Monitoring share the exact same Pod state.
	async fn execution_pod(
		&self,
		_outside: &mut OutsideTx,
		_auth: RunAuthority,
	) -> Result<Option<aidash_domain::RunPod>> {
		Ok(None)
	}
}

/// Lock one Tenant in its own scope and read the database clock after that. Commit the change as a
/// whole or not at all.
///
/// Rows of a Workspace stay out of reach here, with two exceptions: new entries of
/// [`TenantState::workspaces`] and the memberships in [`TenantState::joined`] are inserted in the
/// same database transaction, each in the scope of its Workspace. An invitation is thereby used up
/// together with the access it gives, so nobody comes back with an old one.
#[async_trait]
pub trait TenantRepository: Send + Sync {
	async fn transact_tenant<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		change: impl for<'a> FnOnce(&'a mut TenantState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T>;

	/// Look at a Tenant and change nothing, as [`WorkspaceRepository::read_workspace`] does with a
	/// Workspace. A repository with locks answers without them, so that a person who only looks
	/// does not wait for the Runs at work.
	async fn read_tenant<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		inspect: impl for<'a> FnOnce(&'a TenantState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.transact_tenant(outside, tenant, |state, now| inspect(state, now))
			.await
	}
}

/// A read-only aggregate under the server's WorkerDemand system scan. It
/// exposes no Workspace data to a request handler. Missing counts are errors.
#[async_trait]
pub trait WorkerScan: Send + Sync {
	async fn demand(
		&self,
		outside: &mut OutsideTx,
	) -> Result<Vec<aidash_domain::scaling::ActionableUnits>>;
}

/// The selected Workspace input disappeared before the provider request left.
#[derive(Debug, thiserror::Error)]
#[error("Workspace input withdrawn before dispatch")]
pub struct InputWithdrawn;

/// Sink receiving streamed request bytes for disk-backed provider request
/// capture (ADR 0246). Implementations never retain the request body in RAM.
pub trait RequestCaptureSink: Send {
	fn write_chunk(&mut self, bytes: &[u8]) -> Result<()>;
	fn finish(self: Box<Self>) -> Result<()>;
	fn abort(self: Box<Self>);
}

/// Receives sanitized Inference Progress while an adapter streams. `offer`
/// never blocks inference; implementations coalesce or drop under pressure.
pub trait InferenceProgressSink: Send + Sync {
	/// Present only for an instrumented Native inference.
	fn cache_probe(&self) -> Option<&cache::CacheProbe> {
		None
	}
	fn offer(&self, progress: aidash_domain::provider::progress::InferenceProgress);

	/// Optional capture of the body sent by the provider adapter. No transport
	/// headers other than the provider session identifier are included.
	fn offer_request(
		&self,
		_wire: aidash_domain::model::WireApi,
		_provider: &str,
		_body: &serde_json::Value,
		_session: Option<&str>,
	) {
	}
	/// Begin streaming a text-only provider request capture straight to disk
	/// (ADR 0246). Returns `None` when disabled or when the disk spool is full
	/// (spool exhaustion never fails ordinary inference).
	fn begin_request_capture(
		&self,
		_wire: aidash_domain::model::WireApi,
		_provider: &str,
		_session: Option<&str>,
		_content_length: u64,
	) -> Option<Box<dyn RequestCaptureSink>> {
		None
	}
}

/// Sink for callers that do not display progress.
pub struct NoProgress;

impl InferenceProgressSink for NoProgress {
	fn offer(&self, _: aidash_domain::provider::progress::InferenceProgress) {}
}

/// One inference includes validation and the complete response body deadline.
/// Streaming adapters assemble and validate the complete response themselves and
/// offer only display data to `progress`; partial output never leaves the adapter
/// as a `ModelResponse`.
#[async_trait]
pub trait ModelProvider: Send + Sync {
	async fn infer(
		&self,
		outside: &mut crate::OutsideTx,
		request: aidash_domain::provider::ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<aidash_domain::provider::ModelResponse>;

	/// Pass the provider's shared gate before anything about the call is
	/// recorded, so a refusal here leaves no Usage Record or Inference Attempt
	/// and spends no allowance (#1707). The grant waits in `retry` for
	/// [`Self::infer_attempt`]; dropping `retry` gives an unused grant back.
	async fn admit(
		&self,
		_outside: &mut crate::OutsideTx,
		_retry: &mut crate::model_calls::PlanRetry,
	) -> Result<()> {
		Ok(())
	}

	/// Issue at most one provider request for an admitted Inference Attempt.
	/// A refreshed Plan credential returns the unsatisfied request to the
	/// caller for a fresh admission after settling the refused attempt.
	async fn infer_attempt(
		&self,
		outside: &mut crate::OutsideTx,
		request: aidash_domain::provider::ModelRequest,
		progress: &dyn InferenceProgressSink,
		_retry: &mut crate::model_calls::PlanRetry,
	) -> Result<aidash_domain::provider::ModelResponse> {
		self.infer(outside, request, progress).await
	}
}

/// Resolve a named credential at use time so rotation does not require a restart.
pub trait Credentials: Send + Sync {
	fn resolve(&self, reference: &str) -> Result<String>;
}

/// Return a complete observation; partial pages or partial resource lists fail.
#[async_trait]
pub trait DeploymentObserver: Send + Sync {
	async fn observe(&self) -> Result<aidash_domain::deployment::DeploymentInventory>;
}

/// Post-commit hints only. The adapter scopes subjects to a deployment, namespace and Cell.
/// Receivers re-read the committed rows with current access before acting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CoreNatsSignal {
	RunNews {
		workspace_id: WorkspaceId,
		task_id: TaskId,
		run_id: RunId,
		notice_id: aidash_domain::ids::NoticeId,
		goal_revision: aidash_domain::ids::GoalRevision,
		priority: aidash_domain::NoticePriority,
	},
	WorkReady {
		tenant_id: TenantId,
		workspace_id: WorkspaceId,
		task_id: TaskId,
	},
	DemandChanged {
		workspace_id: WorkspaceId,
	},
	Enforcement {
		workspace_id: WorkspaceId,
		task_id: TaskId,
		run_id: RunId,
		execution_generation: aidash_domain::ExecutionGeneration,
		cause: aidash_domain::notice::Interrupt,
	},
}

/// Optional optimization. Failure cannot roll back a commit or replace periodic recovery.
#[async_trait]
pub trait SignalPublisher: Send + Sync {
	async fn publish(&self, outside: &mut OutsideTx, signal: CoreNatsSignal) -> Result<()>;
}
