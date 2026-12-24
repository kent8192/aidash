//! Maintenance scopes own the existing native transaction and object ownership fences.
use crate::{OutsideTx, Result};
use aidash_domain::capabilities::records::Record;
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub struct PendingReferenceRelease {
	pub revision: i64,
	pub instance: Value,
	pub operation: Uuid,
	pub dispatch_pending: bool,
	pub original: Value,
	pub document_job: Value,
}

#[async_trait]
pub trait ReclamationRepository: Send + Sync {
	async fn reclaim_or_prepare(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
	) -> Result<Option<PendingReferenceRelease>>;
	async fn finish_reference_release(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		pending: &PendingReferenceRelease,
	) -> Result<()>;
	async fn reclaim_working(&self, outside: &mut OutsideTx, id: Uuid) -> Result<()>;
	async fn retained(&self, outside: &mut crate::OutsideTx, after: Uuid) -> Result<Vec<Uuid>>;
	async fn working(&self, outside: &mut crate::OutsideTx, after: Uuid) -> Result<Vec<Uuid>>;
	/// Stops Run-owned Journal kernels after their Run ends.
	async fn journal(&self, _outside: &mut crate::OutsideTx, _cursor: &mut Uuid) -> Result<()> {
		Ok(())
	}
	async fn orphans(&self, outside: &mut OutsideTx) -> Result<()>;
	/// Releases Federation holds whose Retention Rules period has ended so that
	/// the objects they kept become reclaimable. A later release is a no-op.
	/// Deletes Preview tickets and viewing sessions whose lifetime ended. A
	/// stolen ticket or cookie can no longer be used, and the rows do not grow
	/// without bound.
	async fn expire_previews(&self, _outside: &mut crate::OutsideTx) -> Result<()> {
		Ok(())
	}
}
#[async_trait]
pub trait ReclamationScope: Send {
	async fn load(&mut self, id: Uuid) -> Result<Record>;
	async fn release_quota(&mut self, tenant: &str, reserved: i64) -> Result<()>;
	async fn release_transfer_refs(&mut self, tenant: &str, id: Uuid) -> Result<()>;
	async fn object_kind(&mut self, id: Uuid, tenant: &str) -> Result<Option<String>>;
	/// Lock the object and report whether another durable owner still names it.
	async fn object_named(&mut self, tenant: &str, id: Uuid) -> Result<bool>;
	async fn working_tenant(&mut self, id: Uuid) -> Result<Option<String>>;
	async fn erase(&mut self, tenant: &str, id: Uuid) -> Result<()>;
	async fn update(&mut self, record: &mut Record) -> Result<()>;
}
