//! Each reconciliation scope owns one native authority transaction until finish.
use crate::Result;
use aidash_domain::{
	RunMetadata,
	capabilities::{
		CoreCapabilities,
		operations::{
			MountedFile,
			reconciliation::{Area, Limits, Snapshot},
		},
	},
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
pub struct Loaded {
	pub run: RunMetadata,
	pub area: Area,
	pub operation: Snapshot,
}
#[async_trait]
pub trait OperationReconciliationRepository: Send + Sync {
	async fn snapshot(&self, id: Uuid) -> Result<Snapshot>;
	async fn begin(
		&self,
		snapshot: &Snapshot,
	) -> Result<Box<dyn OperationReconciliationScope + '_>>;
	async fn withdraw(&self, snapshot: &Snapshot) -> Result<()>;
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
	async fn health(&mut self, cancelling: bool, python: bool) -> Result<Value>;
	async fn request(&mut self, method: &str, path: &str, body: Option<Value>) -> Result<Value>;
	async fn dispatch_files(&mut self, operation: &Snapshot) -> Result<Vec<MountedFile>>;
	async fn upload_files(&mut self, operation: &Snapshot) -> Result<Vec<MountedFile>>;
	async fn read_chunk(&mut self, file: &MountedFile, offset: u64) -> Result<Vec<u8>>;
	async fn event(&mut self, data: Value) -> Result<()>;
	async fn read_external_material(
		&mut self,
		_source: &crate::external_agent::ResolvedMaterial,
		_offset: u64,
	) -> Result<Vec<u8>> {
		Err(crate::Error::Forbidden)
	}
	async fn retain_external_artifacts(
		&mut self,
		_job: Uuid,
		_files: &[crate::external_agent::TransferFile],
	) -> Result<Value> {
		Err(crate::Error::Forbidden)
	}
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
	async fn external_agent_claude_gateway(
		&mut self,
		_operation: Uuid,
	) -> Result<Option<crate::external_agent::ExternalAgentGateway>> {
		Ok(None)
	}
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()>;
}
