//! Authority scope adapter for Dreaming Phase 1 versioned-source extraction.
use super::{access::Lease, units};
use crate::semantic::services::{memory_models::Models, native_memory as service};
use crate::store::Store;
use aidash_application::ports::memory::*;
use aidash_domain::{memory::*, registry::EntityRef};
use async_trait::async_trait;
use uuid::Uuid;

pub(crate) struct Scope<'a, 'scope> {
	pub store: &'a Store,
	pub lease: &'a mut Lease<'scope>,
	pub models: &'a Models,
}

#[async_trait]
impl MemoryScope for Scope<'_, '_> {
	async fn authorize(
		&mut self,
		bank: &Bank,
		provider: &EntityRef,
		action: &str,
	) -> aidash_application::Result<()> {
		if bank != &self.models.bank || provider != &self.models.provider {
			return Err(aidash_application::Error::Forbidden);
		}
		service::scope(self.store, self.lease, bank, action).await?;
		service::bank_provider(self.lease, bank, provider)
			.await
			.map_err(Into::into)
	}
	async fn snapshot(
		&mut self,
		_bank: &Bank,
		_limit: usize,
	) -> aidash_application::Result<Snapshot> {
		Err(aidash_application::Error::Forbidden)
	}
	async fn current(
		&mut self,
		bank: &Bank,
		evidence: &[Evidence],
	) -> aidash_application::Result<()> {
		units::current_for_run(
			self.lease,
			bank.thread,
			evidence,
			self.models.policy.bounds.max_graph_visits,
			self.models.run,
		)
		.await
		.map_err(Into::into)
	}
	async fn mutate(
		&mut self,
		_mutation: &Mutation,
		_bounds: &Bounds,
	) -> aidash_application::Result<Vec<Unit>> {
		Err(aidash_application::Error::Forbidden)
	}
	async fn propose(
		&mut self,
		_bank: &Bank,
		run: &Evidence,
		_content: &[Content],
		_bounds: &Bounds,
	) -> aidash_application::Result<Vec<Candidate>> {
		use aidash_domain::registry::bindings::memory_defaults;
		if self.models.provider.id == memory_defaults::MEMORY_ID
			&& self.models.provider.version == memory_defaults::VERSION
			&& run.is_versioned_learning_source()
		{
			// Dreaming Phase 1 persists extracted facts through episodes::Source::publish.
			return Ok(Vec::new());
		}
		Err(aidash_application::Error::Forbidden)
	}
	async fn review(
		&mut self,
		_id: Uuid,
		_expected: i64,
		_mutation: Option<&Mutation>,
		_bounds: &Bounds,
	) -> aidash_application::Result<Option<Unit>> {
		Err(aidash_application::Error::Forbidden)
	}
	async fn publish(
		&mut self,
		_source: &Evidence,
		_mutation: &Mutation,
		_bounds: &Bounds,
	) -> aidash_application::Result<Vec<Unit>> {
		Err(aidash_application::Error::Forbidden)
	}
	async fn semantic(
		&mut self,
		_bank: &Bank,
		_model: &EntityRef,
		_text: &str,
		_allowed: &[Uuid],
		_limit: usize,
		_allowance: Allowance,
	) -> aidash_application::Result<Produced<Vec<Uuid>>> {
		Err(aidash_application::Error::Forbidden)
	}
	async fn keyword(
		&mut self,
		_bank: &Bank,
		_query: KeywordQuery<'_>,
		_allowed: &[Uuid],
		_limit: usize,
	) -> aidash_application::Result<Vec<Uuid>> {
		Err(aidash_application::Error::Forbidden)
	}
	async fn deliver(
		&mut self,
		_bank: &Bank,
		_authority_revision: &str,
		_evidence: &[Evidence],
	) -> aidash_application::Result<()> {
		Err(aidash_application::Error::Forbidden)
	}
}
