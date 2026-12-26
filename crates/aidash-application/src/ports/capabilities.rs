//! Admission effects borrow one current native authority transaction.
use crate::Result;
use aidash_domain::capabilities::operations::{AdmissionLimits, AreaSnapshot, MountedFile};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
pub struct AcceptedOperation {
	pub id: Uuid,
	pub key: String,
	pub digest: String,
	pub kind: String,
	pub epoch: i64,
	pub input: Value,
}
#[async_trait]
pub trait OperationAdmissionScope<O: Send>: Send {
	fn limits(&self) -> AdmissionLimits;
	async fn background_maximum_seconds(&mut self) -> Result<u64> {
		Ok(aidash_domain::capabilities::operations::DEFAULT_BACKGROUND_MAXIMUM_SECONDS)
	}
	fn area(&self) -> AreaSnapshot;
	async fn previous(&mut self, key: &str) -> Result<Option<(O, String)>>;
	async fn result(&mut self, operation: &O, offset: usize) -> Result<Value>;
	async fn active_run(&mut self) -> Result<Option<Uuid>>;
	async fn require_write(&mut self) -> Result<()>;
	async fn request_files(&mut self, run: Uuid) -> Result<Vec<MountedFile>>;
	async fn resolve_external_material(
		&mut self,
		_source: aidash_domain::external_agent::Material,
	) -> Result<crate::external_agent::ResolvedMaterial> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn external_agent_continuation(
		&mut self,
		_exchange: Uuid,
		_profile: &str,
		_harness: &aidash_domain::external_agent::Harness,
	) -> Result<crate::external_agent::Continuation> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// The Run's person's current credential generation for `harness`. Admission
	/// stores it, so an old job's sign-in failure can be told from a new one.
	async fn external_agent_credential_generation(
		&mut self,
		harness: aidash_domain::external_agent::Harness,
	) -> Result<u64>;

	/// Whether the build admits another Sandboxed tool in the Run's Tenant.
	async fn admit_sandboxed_tool(&mut self) -> Result<()>;
	fn operation_id(&self) -> Uuid;
	async fn set_running(&mut self, epoch: i64) -> Result<()>;
	async fn accept(&mut self, operation: AcceptedOperation) -> Result<O>;
}

/// The loaded operation remains under the same native row lock through control and projection.
#[async_trait]
pub trait OperationControlScope: Send {
	fn area_id(&self) -> Uuid;
	fn run_id(&self) -> Uuid;
	fn principal(&self) -> &str;
	async fn load(
		&mut self,
		id: Uuid,
	) -> Result<aidash_domain::capabilities::operations::OperationState>;
	fn apply_cancellation(
		&mut self,
		change: aidash_domain::capabilities::operations::Cancellation,
	) -> Result<()>;
	async fn activate_area(&mut self) -> Result<()>;
	async fn persist(&mut self) -> Result<()>;
	async fn project(&mut self, offset: usize) -> Result<Value>;
}

pub mod withdrawal;

pub mod execution_pod;
pub mod pod_operations;
pub mod runner;

pub mod reconciliation;

pub mod processing;

pub mod read_recheck;

pub mod outbound;

pub mod references;

pub mod approvals;

pub mod reclamation;

pub mod sessions;

pub mod journal_query;

pub mod files;

pub mod configuration;

pub mod skills;

pub mod thread_lifecycle;

pub mod transfer;

pub mod projection;

pub mod pod_usage;
