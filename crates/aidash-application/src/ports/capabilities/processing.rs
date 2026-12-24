//! Native scans and receipt updates do not grant a worker execution authority.
use super::{pod_usage::PodUsageRepository, reconciliation::OperationReconciliationRepository};
use crate::Result;
use aidash_domain::capabilities::operations::processing::Receipt;
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;
#[async_trait]
pub trait OperationProcessingRepository: OperationReconciliationRepository {
	async fn active_operations(&self, outside: &mut crate::OutsideTx) -> Result<Vec<Uuid>>;
	async fn receipts(&self, outside: &mut crate::OutsideTx, after: Uuid) -> Result<Vec<Receipt>>;
	async fn mark_acknowledged(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<()>;
	async fn storage_blocked(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		detail: Value,
	) -> Result<()>;
	async fn runner_request(
		&self,
		outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<Value>,
	) -> Result<Value>;
	/// Allocation receipts are collected only when an isolated Runner is configured.
	fn pod_usage(&self) -> Option<&dyn PodUsageRepository> {
		None
	}
	/// Commands and Python cells that run in Execution Pods (#745). None where
	/// the Deployment has no Execution Pods.
	fn pods(&self) -> Option<&dyn super::pod_operations::PodOperationRepository> {
		None
	}
}
#[async_trait]
pub trait CapabilityBackgroundJobs: Send + Sync {
	async fn network(&self, stopping: watch::Receiver<bool>) -> Result<()>;
	async fn references(&self, stopping: watch::Receiver<bool>) -> Result<()>;
	async fn reclamation(&self, stopping: watch::Receiver<bool>) -> Result<()>;
}
