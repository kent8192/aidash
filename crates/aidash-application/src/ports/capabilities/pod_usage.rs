//! Authority-independent provider allocation receipt delivery. No Tenant row is required.
use crate::{Result, usage::PodTime};
use async_trait::async_trait;
use uuid::Uuid;

pub use aidash_runner_protocol::control::{AllocationEvidence, AllocationReceipt, ContainerStop};
#[derive(Clone, Debug)]
pub struct AllocationPage {
	pub instance: Uuid,
	pub receipts: Vec<AllocationReceipt>,
	pub next_after: Option<Uuid>,
	pub pending_evidence: u64,
}
#[async_trait]
pub trait PodUsageRepository: Send + Sync {
	async fn pending_allocations(
		&self,
		outside: &mut crate::OutsideTx,
		after: Option<Uuid>,
	) -> Result<AllocationPage>;
	async fn deliver_allocation(
		&self,
		outside: &mut crate::OutsideTx,
		event: PodTime,
	) -> Result<()>;
	async fn acknowledge_allocation(
		&self,
		outside: &mut crate::OutsideTx,
		receipt: &AllocationReceipt,
	) -> Result<()>;
}
