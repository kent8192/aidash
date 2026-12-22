//! Each reconciliation scope owns one native authority transaction until finish.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::{
	RunMetadata,
	capabilities::{
		CoreCapabilities,
		operations::{
			MountedFile,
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
	pub timeout_seconds: u64,
}

pub struct Loaded {
	pub run: RunMetadata,
	pub area: Area,
	pub operation: Snapshot,
}
#[async_trait]
pub trait OperationReconciliationRepository: Send + Sync {
	async fn snapshot(&self, id: Uuid) -> Result<Snapshot>;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		snapshot: &'o Snapshot,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn OperationReconciliationScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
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
		Err(crate::Error::Forbidden)
	}
	async fn retain_external_artifacts(
		&self,
		_outside: &mut crate::OutsideTx,
		_snapshot: &Snapshot,
		_runner: &dyn super::runner::RunnerTransport,
		_job: Uuid,
		_files: &[crate::external_agent::TransferFile],
	) -> Result<Value> {
		Err(crate::Error::Forbidden)
	}
	/// Pre-validate the Claude API key Tenant Secret outside any database
	/// transaction (ADR 0234).
	async fn check_external_agent_claude_gateway(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation: Uuid,
		_tenant: &str,
		_subject: &str,
	) -> Result<()> {
		Err(crate::Error::Invalid(
			aidash_domain::tenant_secrets::UNAVAILABLE.into(),
		))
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
#[async_trait]
pub trait OperationReconciliationScope: Send {
	fn limits(&self) -> Limits;
	fn timeout_ceiling(&self, kind: &str) -> Option<u64>;
	async fn load(&mut self, id: Uuid, run: Uuid) -> Result<Loaded>;
	async fn configuration(&mut self) -> Result<CoreCapabilities>;
	async fn require_builtin(&mut self, kind: &str) -> Result<()>;
	async fn set_area(&mut self, state: &str) -> Result<()>;
	async fn persist(&mut self, operation: &Snapshot) -> Result<()>;
	async fn dispatch_files(&mut self, operation: &Snapshot) -> Result<Vec<MountedFile>>;
	async fn upload_files(&mut self, operation: &Snapshot) -> Result<Vec<MountedFile>>;
	async fn read_chunk(&mut self, file: &MountedFile, offset: u64) -> Result<Vec<u8>>;
	async fn event(&mut self, data: Value) -> Result<()>;
	async fn record_external_agent_history(
		&mut self,
		_run: Uuid,
		_exchange: Uuid,
		_records: Vec<Value>,
	) -> Result<()> {
		Err(crate::Error::Forbidden)
	}
	async fn open_external_agent_sign_in(
		&mut self,
		_operation: Uuid,
		_job: Uuid,
		_harness: &str,
	) -> Result<Uuid> {
		Err(crate::Error::Forbidden)
	}
	async fn close_external_agent_sign_in(&mut self, _request: Uuid, _done: bool) -> Result<()> {
		Err(crate::Error::Forbidden)
	}
	async fn external_agent_sign_in_declined(&mut self, _request: Uuid) -> Result<bool> {
		Ok(false)
	}
	fn external_agent_claude_auth_mode(&self) -> aidash_domain::external_agent::ClaudeAuthMode {
		aidash_domain::external_agent::ClaudeAuthMode::SubscriptionOAuth
	}
	async fn external_agent_claude_gateway_target(
		&mut self,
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
}
