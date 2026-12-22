use crate::Result;
use crate::apps::knowledge::models::cleanup;
use crate::apps::knowledge::serializers::contracts::ConfigureThreadIndex;
use crate::apps::knowledge::services::core::service::Lease;
use crate::apps::knowledge::*;
use crate::{authorization::identity::Actor, federation::Federation};
use reinhardt::injectable;
use uuid::Uuid;

#[derive(Clone)]
pub struct SemanticEntries {
	runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> SemanticEntries {
	SemanticEntries { runtime }
}

impl SemanticEntries {
	pub async fn configure(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		input: ConfigureThreadIndex,
	) -> Result<Index> {
		let f = self.runtime.clone();
		aidash_application::semantic::mutations::configure_for_tenant(
			&crate::bootstrap::semantic_configuration_repository(&f.store, &actor, thread),
			outside,
			thread,
			input.expected_revision,
			input.spec.into(),
			input.acknowledge_memory_embeddings,
		)
		.await
		.map(Into::into)
		.map_err(Into::into)
	}
	pub async fn index(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
	) -> Result<Index> {
		let f = self.runtime.clone();
		service::get_index(outside, &f.store, &actor, thread).await
	}
	pub async fn put(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		input: PutEntry,
	) -> Result<Entry> {
		let f = self.runtime.clone();
		service::put(outside, &f.store, &actor, thread, input).await
	}
	pub async fn entries(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
	) -> Result<crate::apps::knowledge::serializers::contracts::EntryList> {
		let f = self.runtime.clone();
		service::entries_counted(outside, &f.store, &actor, thread).await
	}
	pub async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(thread, id): (Uuid, Uuid),
		input: Revision,
	) -> Result<Entry> {
		let f = self.runtime.clone();
		service::change(
			outside,
			&f.store,
			&actor,
			thread,
			id,
			input.expected_revision,
			true,
		)
		.await
	}
	pub async fn reindex(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(thread, id): (Uuid, Uuid),
		input: Revision,
	) -> Result<Entry> {
		let f = self.runtime.clone();
		service::change(
			outside,
			&f.store,
			&actor,
			thread,
			id,
			input.expected_revision,
			false,
		)
		.await
	}
	pub async fn search(&self, actor: Actor, thread: Uuid, input: Search) -> Result<SearchResult> {
		// Retrieval issues reads serially under one Work admission.
		service::search(&self.runtime.store, &actor, thread, input).await
	}
	pub async fn history(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
	) -> Result<Vec<History>> {
		let f = self.runtime.clone();
		service::history_list(outside, &f.store, &actor, thread).await
	}
	/// The Thread's cleanup state, under `semantic.read` for a Subject.
	pub async fn cleanup(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
	) -> Result<CleanupStatus> {
		let store = &self.runtime.store;
		Lease::scoped(outside, store, &actor, thread, async |lease| {
			if lease.access().is_some() {
				lease.thread(thread, "semantic.read").await?;
			}
			cleanup::status(&mut **lease.tx(), thread).await
		})
		.await
	}
}
