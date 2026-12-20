//! Owned native draft transaction implementing portable editing ports.
use super::authority;
use crate::{
	apps::registry::{
		repositories::NativeScope,
		workbench::{
			models::{AgentDraft, AgentDraftRegistration, AgentDraftShare},
			serializers::contracts::Draft as NativeDraft,
		},
	},
	authorization::identity::Actor,
	federation::Federation,
};
use aidash_application::{
	Result,
	ports::registry::{
		DefinitionLookup, DefinitionWriter,
		workbench::{DraftAuthority, DraftRepository, DraftScope, PublicationScope},
	},
};
use aidash_domain::{
	identity::Principal,
	policy::{Decision, Evaluation, PolicyBundle},
	registry::{
		EntityRef, Entry,
		workbench::{Draft, RegistrationEvidence, RegistrationRecord, ShareRecord},
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct Repository {
	pub runtime: Federation,
	pub actor: Actor,
}
pub(crate) struct Scope {
	pub tx: crate::database::native::Transaction,
	pub actor: Actor,
	pub runtime: Federation,
	pub carry_results: Vec<aidash_domain::registry::workbench::RegistrationCarryResult>,
}
impl Scope {
	fn authority(&mut self) -> authority::Scope<'_> {
		authority::Scope {
			policy: self.tx.pool().dashboard_policy(),
			tx: &mut self.tx,
			actor: &self.actor,
		}
	}
}
#[async_trait]
impl DraftRepository for Repository {
	type Scope = Scope;
	fn principal(&self) -> Principal {
		authority::principal(&self.actor)
	}
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	async fn begin(&self) -> Result<Scope> {
		let result: crate::Result<Scope> = async {
			Ok(Scope {
				tx: self
					.runtime
					.store
					.pool
					.begin(&self.actor.tenancy()?)
					.await?,
				actor: self.actor.clone(),
				runtime: self.runtime.clone(),
				carry_results: Vec::new(),
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn begin_publication(&self, preview: &Entry) -> Result<Scope> {
		let mut scope = self.begin().await?;
		if let Actor::Subject(identity) = scope.actor.clone() {
			identity.lock_with_mode(&mut scope.tx, false).await?;
			let candidate = crate::apps::identity::repositories::catalog_carry::has_source(
				&mut scope.tx,
				&identity.tenant,
				preview,
			)
			.await?;
			if candidate {
				scope.tx.commit().await?;
				scope = self.begin().await?;
				identity.lock_with_mode(&mut scope.tx, true).await?;
			}
		}
		Ok(scope)
	}
	async fn embed_reference_images(
		&self,
		reference: &aidash_domain::registry::EntityRef,
		images: &[aidash_domain::registry::knowledge::ValidatedImage],
	) -> Result<(Entry, Vec<Vec<f32>>)> {
		let Actor::Subject(identity) = &self.actor else {
			return Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		crate::apps::registry::services::knowledge::embed_before_registration(
			&self.runtime.store,
			identity,
			reference,
			images,
		)
		.await
		.map_err(Into::into)
	}
}
#[async_trait]
impl DefinitionLookup for Scope {
	async fn latest_version(&mut self, reference: &EntityRef, kind: &str) -> Result<String> {
		let Actor::Subject(identity) = &self.actor else {
			return Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		let snapshot = identity.lock_with_mode(&mut self.tx, false).await?;
		let store = &self.runtime.store;
		let mut access = crate::authorization::access::Access::borrow(
			&mut self.tx,
			store.deployment.as_str(),
			Some(crate::apps::federation::remote::services::wire::Wire::without_peers(store)),
			identity,
			snapshot,
		);
		let result = crate::database::native::borrowed(crate::authorization::catalog::resolve(
			&mut access,
			reference,
			kind,
			"registry.read",
		))
		.await;
		access.finish_borrow().await?;
		Ok(result?.version)
	}

	async fn binding_installation(
		&mut self,
		p: &aidash_domain::registry::Projection,
	) -> Result<()> {
		NativeScope(&mut *self.tx).binding_installation(p).await
	}

	async fn definition(&mut self, id: &str, version: &str) -> Result<Entry> {
		NativeScope(&mut self.tx).definition(id, version).await
	}
	async fn agent_plugin(
		&mut self,
		digest: &str,
	) -> Result<Option<aidash_application::ports::bindings::StoredAgentPlugin>> {
		NativeScope(&mut self.tx).agent_plugin(digest).await
	}
	async fn executor_kind(&mut self, id: &str, version: &str) -> Result<Option<String>> {
		NativeScope(&mut self.tx).executor_kind(id, version).await
	}
}
#[async_trait]
impl DraftAuthority for Scope {
	fn principal(&self) -> Principal {
		authority::principal(&self.actor)
	}
	async fn lock_identity(&mut self) -> Result<()> {
		self.authority().lock_identity().await
	}
	async fn share(&mut self, draft: Uuid, subject: &str) -> Result<Option<(bool, String)>> {
		self.authority().share(draft, subject).await
	}
	async fn evaluate(&mut self, tenant: &str, evaluation: &Evaluation) -> Result<Decision> {
		self.authority().evaluate(tenant, evaluation).await
	}
	async fn bundle(&mut self, tenant: &str) -> Result<PolicyBundle> {
		self.authority().bundle(tenant).await
	}
}
#[async_trait]
impl DraftScope for Scope {
	async fn read(&mut self, id: Uuid, lock: bool) -> Result<Draft> {
		// Lock the Tenant policy before the draft row, the order a publication
		// that may carry an approval takes with the exclusive policy lock, so a
		// concurrent save of the same draft cannot deadlock with it (#873).
		if lock {
			self.authority().lock_identity().await?;
		}
		Ok(AgentDraft::read(&mut self.tx, id, lock).await?.into())
	}
	async fn insert(&mut self, draft: &Draft, managed_id: &str) -> Result<Draft> {
		Ok(
			AgentDraft::insert(&mut self.tx, &NativeDraft::from(draft.clone()), managed_id)
				.await?
				.into(),
		)
	}
	async fn save_content(
		&mut self,
		id: Uuid,
		entry: Value,
		documents: Value,
		notes: &str,
	) -> Result<Draft> {
		Ok(
			AgentDraft::save_content(&mut self.tx, id, entry, documents, notes)
				.await?
				.into(),
		)
	}
	async fn page(
		&mut self,
		tenant: Option<&str>,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<Draft>> {
		Ok(AgentDraft::page(&mut self.tx, tenant, cursor)
			.await?
			.into_iter()
			.map(Into::into)
			.collect())
	}
	async fn append_event(&mut self, kind: &str, payload: Value) -> Result<()> {
		crate::apps::execution::models::event_records::append(&mut self.tx, None, kind, payload)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn shares(&mut self, draft: Uuid) -> Result<Vec<ShareRecord>> {
		Ok(AgentDraftShare::page(&mut self.tx, draft)
			.await?
			.into_iter()
			.map(|row| ShareRecord {
				subject: row.subject,
				can_edit: row.can_edit,
				documents_digest: row.documents_digest,
			})
			.collect())
	}
	async fn save_share(
		&mut self,
		draft: Uuid,
		subject: &str,
		can_edit: bool,
		digest: &str,
	) -> Result<()> {
		AgentDraftShare::save(&mut self.tx, draft, subject, can_edit, digest)
			.await
			.map_err(Into::into)
	}
	async fn remove_share(&mut self, draft: Uuid, subject: &str) -> Result<()> {
		AgentDraftShare::remove(&mut self.tx, draft, subject)
			.await
			.map_err(Into::into)
	}
	async fn transfer(&mut self, id: Uuid, owner: &str) -> Result<()> {
		AgentDraft::transfer(&mut self.tx, id, owner)
			.await
			.map_err(Into::into)
	}
	async fn archive(&mut self, id: Uuid, archived: bool) -> Result<()> {
		AgentDraft::archive(&mut self.tx, id, archived)
			.await
			.map_err(Into::into)
	}
	async fn commit(self) -> Result<()> {
		Box::new(self.tx)
			.commit()
			.await
			.map_err(crate::Error::from)
			.map_err(Into::into)
	}
}

#[async_trait]
impl DefinitionWriter for Scope {
	async fn insert_definition(&mut self, entry: &Entry) -> Result<bool> {
		let inserted = NativeScope(&mut self.tx).insert_definition(entry).await?;
		if inserted {
			let Actor::Subject(identity) = &self.actor else {
				return Err(aidash_application::Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				));
			};
			let mut snapshot = identity.lock_with_mode(&mut self.tx, false).await?;
			let results = crate::apps::identity::repositories::catalog_carry::carry_best_effort(
				&mut crate::apps::identity::repositories::catalog_carry::TenantCarry {
					tx: &mut self.tx,
					snapshot: &mut snapshot,
					tenant: &identity.tenant,
					deployment: &self.runtime.config.deployment,
				},
				entry,
			)
			.await?;
			self.carry_results.extend(results.into_iter().map(|result| {
				aidash_domain::registry::workbench::RegistrationCarryResult {
					node: result.node.node.as_str().to_owned(),
					source_version: result.source_version,
					changed: result.changed,
					unapproved_dependencies: result.unapproved_dependencies,
					carried: result.carried,
				}
			}));
		}
		Ok(inserted)
	}
}
#[async_trait]
impl PublicationScope for Scope {
	fn carry_results(&self) -> Vec<aidash_domain::registry::workbench::RegistrationCarryResult> {
		self.carry_results.clone()
	}
	async fn validate_prepared_embedding(&mut self, entry: &Entry) -> Result<()> {
		let Actor::Subject(identity) = &self.actor else {
			return Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		let snapshot = identity.lock_with_mode(&mut self.tx, false).await?;
		let store = &self.runtime.store;
		let mut access = crate::authorization::access::Access::borrow(
			&mut self.tx,
			store.deployment.as_str(),
			// `finish_borrow` holds the Tenant audit lock through commit, so no
			// peer is asked meanwhile (#751).
			Some(crate::apps::federation::remote::services::wire::Wire::without_peers(store)),
			identity,
			snapshot,
		);
		let result: crate::Result<()> = crate::database::native::borrowed(async {
			let reference = aidash_domain::registry::EntityRef {
				id: entry.id.clone(),
				version: entry.version.clone(),
			};
			let current =
				crate::authorization::catalog::entry(&mut access, &reference, "registry.read")
					.await?;
			if current != *entry {
				return Err(crate::Error::Conflict(
					"reference embedding definition changed".into(),
				));
			}
			aidash_application::generation::embedding::require_reference_policy(
				&mut crate::bootstrap::generation_embedding_authority_scope(&mut access),
				store.deployment.as_str(),
				&reference,
			)
			.await?;
			Ok(())
		})
		.await;
		access.finish_borrow().await?;
		result.map_err(Into::into)
	}
	async fn registrations(&mut self, draft: Uuid, agent: &str) -> Result<Vec<RegistrationRecord>> {
		Ok(AgentDraftRegistration::page(&mut self.tx, draft, agent)
			.await?
			.into_iter()
			.map(|row| RegistrationRecord {
				version: row.version,
				revision: row.revision,
				actor: row.actor,
				registered_at: row.registered_at,
				release_notes: row.release_notes,
				source_id: row.source_id,
				source_version: row.source_version,
				behavioral_tested: row.behavioral_tested,
			})
			.collect())
	}
	async fn registered_evidence(&mut self, entry: &Entry) -> Result<Option<RegistrationEvidence>> {
		Ok(
			AgentDraftRegistration::previous_registration(&mut self.tx, entry)
				.await?
				.map(|row| RegistrationEvidence {
					draft_id: row.draft_id(),
					revision: row.revision,
					behavioral_tested: row.behavioral_tested,
				}),
		)
	}
	async fn completed_test(&mut self, draft: &Draft) -> Result<bool> {
		AgentDraftRegistration::completed_evidence(&mut self.tx, &NativeDraft::from(draft.clone()))
			.await
			.map_err(Into::into)
	}
	async fn insert_documents(&mut self, entry: &Entry, documents: Value) -> Result<()> {
		crate::apps::registry::models::transaction_records::insert_documents(
			&mut self.tx,
			entry,
			documents,
		)
		.await
		.map_err(Into::into)
	}
	async fn insert_image_index(&mut self, entry: &Entry, index: Value) -> Result<()> {
		crate::apps::registry::models::transaction_records::insert_image_index(
			&mut self.tx,
			entry,
			index,
		)
		.await
		.map_err(Into::into)
	}
	async fn image_index(&mut self, entry: &Entry) -> Result<Option<Value>> {
		crate::apps::registry::models::transaction_records::image_index(&mut self.tx, entry)
			.await
			.map_err(Into::into)
	}
	async fn insert_image_data(&mut self, entry: &Entry, data: Value) -> Result<()> {
		crate::apps::registry::models::transaction_records::insert_image_data(
			&mut self.tx,
			entry,
			data,
		)
		.await
		.map_err(Into::into)
	}
	async fn insert_texts(
		&mut self,
		entry: &Entry,
		texts: Vec<aidash_domain::registry::knowledge::StoredText>,
	) -> Result<()> {
		crate::apps::registry::models::transaction_records::insert_texts(&mut self.tx, entry, texts)
			.await
			.map_err(Into::into)
	}
	async fn record_registration(
		&mut self,
		draft: &Draft,
		entry: &Entry,
		actor: &str,
		behavioral_tested: bool,
	) -> Result<()> {
		AgentDraftRegistration::record(
			&mut self.tx,
			&NativeDraft::from(draft.clone()),
			entry,
			actor,
			behavioral_tested,
		)
		.await
		.map_err(Into::into)
	}
}
