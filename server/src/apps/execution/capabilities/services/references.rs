//! Native reference DTO conversion delegates every workflow to application scopes.
use super::records::Record;
pub use crate::apps::execution::capabilities::serializers::references::{
	Added, FromUpload, Reference,
};
use crate::{Result, authorization::access::Access, registry::AgentConfig, store::Store};
use aidash_application::{
	OutsideTx, capabilities::references::Examined, ports::uploads::UploadedFile,
};
use uuid::Uuid;
pub(crate) async fn get(access: &mut Access, id: Uuid, action: &str) -> Result<Record> {
	let mut scope = crate::bootstrap::reference_scope(None, access);
	aidash_application::capabilities::references::get(&mut scope, id, action)
		.await
		.map(|record| crate::apps::execution::repositories::capability_records::native(&record))
		.map_err(Into::into)
}
pub(crate) async fn inspect(access: &mut Access, id: Uuid) -> Result<Reference> {
	let mut scope = crate::bootstrap::reference_scope(None, access);
	aidash_application::capabilities::references::inspect(&mut scope, id)
		.await
		.map(Into::into)
		.map_err(Into::into)
}
/// The upload whose bytes must be examined before it becomes a Reference file.
pub(crate) async fn to_examine(
	store: &Store,
	access: &mut Access,
	upload: Uuid,
) -> Result<Option<UploadedFile>> {
	let mut scope = crate::bootstrap::reference_scope(Some(store), access);
	aidash_application::capabilities::references::to_examine(&mut scope, upload)
		.await
		.map_err(Into::into)
}
/// Look at a finished upload's bytes, with no transaction open.
pub(crate) async fn examine(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: &str,
	file: &UploadedFile,
) -> Result<Examined> {
	let mut bytes = crate::apps::uploads::service::Bytes::new(store, outside, tenant, file);
	aidash_application::capabilities::references::examine(&mut bytes, file)
		.await
		.map_err(Into::into)
}
/// Make a finished upload a Reference file (ADR 0168).
pub(crate) async fn from_upload(
	store: &Store,
	access: &mut Access,
	input: FromUpload,
	examined: Option<Examined>,
) -> Result<Added> {
	let mut scope = crate::bootstrap::reference_scope(Some(store), access);
	aidash_application::capabilities::references::from_upload(
		&mut scope,
		aidash_domain::capabilities::references::lifecycle::FromUpload {
			upload_id: input.upload_id,
			path: input.path,
		},
		examined,
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}
pub(crate) async fn revocation(
	access: &mut Access,
	id: Uuid,
) -> Result<super::management::ReferenceRevocation> {
	let mut scope = crate::bootstrap::reference_scope(None, access);
	aidash_application::capabilities::references::revocation(&mut scope, id)
		.await
		.map(|record| super::management::ReferenceRevocation {
			reference_id: record.id,
			revision: record.revision,
			state: record.state,
		})
		.map_err(Into::into)
}
pub(crate) async fn revoke(access: &mut Access, id: Uuid, revision: i64) -> Result<()> {
	let mut scope = crate::bootstrap::reference_scope(None, access);
	aidash_application::capabilities::references::revoke(&mut scope, id, revision)
		.await
		.map_err(Into::into)
}
pub(crate) async fn require_bound(
	store: &Store,
	access: &mut Access,
	config: &AgentConfig,
) -> Result<()> {
	let mut scope = crate::bootstrap::reference_scope(Some(store), access);
	aidash_application::capabilities::references::require_bound(&mut scope, config)
		.await
		.map_err(Into::into)
}
pub(crate) async fn bound_files(
	store: &Store,
	access: &mut Access,
	config: &AgentConfig,
) -> Result<Vec<aidash_domain::capabilities::operations::MountedFile>> {
	let mut scope = crate::bootstrap::reference_scope(Some(store), access);
	aidash_application::capabilities::references::bound_files(&mut scope, config)
		.await
		.map_err(Into::into)
}
pub(crate) async fn run(store: Store, stopping: tokio::sync::watch::Receiver<bool>) -> Result<()> {
	crate::database::provider_io::run_service("capabilities.references", move |outside| {
		let (store, stopping) = (store.clone(), stopping.clone());
		Box::pin(async move {
			aidash_runtime::references::run(
				outside,
				&crate::bootstrap::reference_repository(&store),
				stopping,
			)
			.await
			.map_err(crate::Error::from)
		})
	})
	.await
}
#[cfg(test)]
use aidash_domain::capabilities::references::lifecycle::next_receipt_cursor;
#[cfg(test)]
#[path = "../tests/services_references_tests.rs"]
mod tests;
