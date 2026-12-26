//! Registry reads and immutable inserts on a caller-owned native transaction,
//! within the Registry of its Tenant scope.
use crate::apps::registry::models::{Definition, transaction_records};
use aidash_application::{
	Result,
	ports::registry::{DefinitionLookup, DefinitionWriter, PrivateKnowledgeRead},
};
use aidash_domain::registry::{Entry, knowledge::extraction::DocumentExtraction};
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use serde_json::Value;
pub(crate) struct SqlScope<'a>(pub(crate) &'a mut crate::database::native::Transaction);
#[async_trait]
impl DefinitionLookup for SqlScope<'_> {
	/// Only a Run's admission counts them: previews and registrations of
	/// other versions are not held up by an extraction (#1168).
	async fn unsettled_documents(
		&mut self,
		entry: &Entry,
	) -> Result<aidash_domain::registry::knowledge::extraction::Unsettled> {
		crate::apps::registry::models::extraction_records::unsettled_in(&mut **self.0, entry)
			.await
			.map_err(Into::into)
	}
	async fn definition(&mut self, id: &str, version: &str) -> Result<Entry> {
		Ok(Definition::read_in(&mut **self.0, id, version).await?)
	}
	async fn agent_plugin(
		&mut self,
		digest: &str,
	) -> Result<Option<aidash_application::ports::bindings::StoredAgentPlugin>> {
		super::agent_plugins::get(&mut **self.0, digest)
			.await
			.map_err(Into::into)
	}
	async fn binding_installation(
		&mut self,
		projection: &aidash_domain::registry::Projection,
	) -> Result<()> {
		super::bindings::installation_native(self.0, projection)
			.await
			.map_err(Into::into)
	}
	async fn executor_kind(&mut self, id: &str, version: &str) -> Result<Option<String>> {
		match Definition::read_in(&mut **self.0, id, version).await {
			Ok(entry) => Ok(Some(entry.kind)),
			Err(crate::Error::NotFound(_)) => Ok(None),
			Err(error) => Err(error.into()),
		}
	}
	async fn tenant_secret_hosts(&mut self, name: &str) -> Result<Option<Vec<String>>> {
		crate::apps::identity::repositories::tenant_secrets::active_hosts(&mut **self.0, name).await
	}
}
/// Private Reference Documents read on a transaction the caller keeps open.
pub(crate) struct KnowledgeScope<'a>(pub(crate) &'a mut dyn TransactionExecutor);
#[async_trait]
impl PrivateKnowledgeRead for KnowledgeScope<'_> {
	async fn documents(&mut self, entry: &Entry) -> Result<Option<Value>> {
		transaction_records::documents(self.0, entry)
			.await
			.map_err(Into::into)
	}
	async fn image_index(&mut self, entry: &Entry) -> Result<Option<Value>> {
		transaction_records::image_index(self.0, entry)
			.await
			.map_err(Into::into)
	}
	async fn texts(&mut self, entry: &Entry) -> Result<Vec<(usize, String)>> {
		transaction_records::texts(self.0, entry)
			.await
			.map_err(Into::into)
	}
	async fn extractions(&mut self, entry: &Entry) -> Result<Vec<(usize, DocumentExtraction)>> {
		crate::apps::registry::models::extraction_records::read_in(self.0, entry)
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl DefinitionWriter for SqlScope<'_> {
	async fn insert_definition(&mut self, entry: &Entry) -> Result<bool> {
		super::marketplace_recalls::check_acquisition_native(&mut **self.0, entry).await?;
		transaction_records::insert_definition(&mut **self.0, entry)
			.await
			.map_err(Into::into)
	}
	async fn replace_system_definition(&mut self, entry: &Entry) -> Result<()> {
		transaction_records::replace_definition(&mut **self.0, entry)
			.await
			.map_err(Into::into)
	}
}
