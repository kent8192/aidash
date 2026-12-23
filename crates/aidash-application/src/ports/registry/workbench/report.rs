//! Report sources retain their own current inspection, execution-context and incident authorization.
use crate::{OutsideTx, Result};
use aidash_domain::{
	identity::Principal,
	registry::{
		EntityRef,
		workbench::{
			incident::Incident,
			inspection::Inspection,
			permissions::{PermissionContext, PermissionInput},
		},
	},
};
use async_trait::async_trait;
#[async_trait]
pub trait ReportSources: Send + Sync {
	fn principal(&self) -> Principal;
	async fn inspect(&self, outside: &mut OutsideTx, reference: &EntityRef) -> Result<Inspection>;
	async fn permission_context(
		&self,
		outside: &mut OutsideTx,
		reference: &EntityRef,
		input: PermissionInput,
	) -> Result<PermissionContext>;
	async fn incidents(
		&self,
		outside: &mut OutsideTx,
		reference: &EntityRef,
	) -> Result<Vec<Incident>>;
}
