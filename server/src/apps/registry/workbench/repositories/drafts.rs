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
	OutsideTx, Result,
	outside_tx::Within,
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
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::marker::PhantomData;
use uuid::Uuid;
pub(crate) struct Repository {
	pub runtime: Federation,
	pub actor: Actor,
}
pub(crate) struct Scope<'t> {
	pub tx: &'t mut crate::database::native::Transaction,
	pub actor: Actor,
	pub runtime: Federation,
	pub carry_results: Vec<aidash_domain::registry::workbench::RegistrationCarryResult>,
}
impl Scope<'_> {
	fn authority(&mut self) -> authority::Scope<'_> {
		authority::Scope {
			policy: self.tx.pool().dashboard_policy(),
			tx: self.tx,
			actor: &self.actor,
		}
	}
}
impl DraftRepository for Repository {
	fn principal(&self) -> Principal {
		authority::principal(&self.actor)
	}
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn DraftScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = &self.runtime.store.pool;
		let actor = self.actor.clone();
		let runtime = self.runtime.clone();
		Box::pin(async move {
			let tenancy = actor.tenancy()?;
			let checked = actor.checked_source(outside, pool).await?;
			pool.scoped_boxed(outside, &tenancy, move |tx, _within| {
				Box::pin(async move {
					tx.checked_actor = checked;
					let mut scope = Scope {
						tx,
						actor,
						runtime,
						carry_results: Vec::new(),
					};
					work(&mut scope, PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			})
			.await
			.map_err(Into::into)
		})
	}
	fn with_publication_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		preview: Option<&Entry>,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn PublicationScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = &self.runtime.store.pool;
		let actor = self.actor.clone();
		let runtime = self.runtime.clone();
		let preview = preview.cloned();
		Box::pin(async move {
			let tenancy = actor.tenancy()?;
			// A registration that may carry an approval takes the policy lock
			// exclusively before the draft and Node rows (#873). Whether it may is
			// decided under the shared lock that the same transaction then keeps,
			// so no approval can appear between the decision and the write.
			let mut work = Some(work);
			let mut exclusive = false;
			loop {
				let mut may_carry = false;
				let checked = actor.checked_source(outside, pool).await?;
				let outcome = pool
					.scoped_with(outside, &tenancy, async |tx| {
						tx.checked_actor = checked;
						if let (Some(preview), Actor::Subject(identity)) = (&preview, &actor) {
							identity.lock_with_mode(tx, exclusive).await?;
							if !exclusive
								&& crate::apps::identity::repositories::catalog_carry::has_source(
									tx,
									&identity.tenant,
									preview,
								)
								.await
								.map_err(crate::Error::from)?
							{
								may_carry = true;
								return Err(crate::Error::Conflict(
									"the registration may carry an approval".into(),
								));
							}
						}
						let work = work.take().expect("the publication runs once");
						let mut scope = Scope {
							tx,
							actor: actor.clone(),
							runtime: runtime.clone(),
							carry_results: Vec::new(),
						};
						work(&mut scope, PhantomData)
							.await
							.map_err(crate::Error::from)
					})
					.await;
				match outcome {
					Err(error)
						if may_carry
							&& !crate::database::native::is_unconfirmed_disposal(&error) =>
					{
						exclusive = true;
					}
					outcome => return outcome.map_err(Into::into),
				}
			}
		})
	}
	fn embed_reference_images<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		reference: &'o aidash_domain::registry::EntityRef,
		images: &'o [aidash_domain::registry::knowledge::ValidatedImage],
	) -> BoxFuture<'o, Result<(Entry, Vec<Vec<f32>>)>> {
		Box::pin(async move {
			let Actor::Subject(identity) = &self.actor else {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			};
			crate::apps::registry::services::knowledge::embed_before_registration(
				&self.runtime.store,
				outside,
				identity,
				reference,
				images,
			)
			.await
			.map_err(Into::into)
		})
	}
}
#[async_trait]
impl DefinitionLookup for Scope<'_> {
	async fn latest_version(&mut self, reference: &EntityRef, kind: &str) -> Result<String> {
		let Actor::Subject(identity) = &self.actor else {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let snapshot = identity.lock_with_mode(self.tx, false).await?;
		let store = &self.runtime.store;
		let mut access = crate::authorization::access::Access::borrow(
			self.tx,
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
		NativeScope(&mut **self.tx).binding_installation(p).await
	}

	async fn definition(&mut self, id: &str, version: &str) -> Result<Entry> {
		NativeScope(self.tx).definition(id, version).await
	}
	async fn agent_plugin(
		&mut self,
		digest: &str,
	) -> Result<Option<aidash_application::ports::bindings::StoredAgentPlugin>> {
		NativeScope(self.tx).agent_plugin(digest).await
	}
	async fn executor_kind(&mut self, id: &str, version: &str) -> Result<Option<String>> {
		NativeScope(self.tx).executor_kind(id, version).await
	}
}
#[async_trait]
impl DraftAuthority for Scope<'_> {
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
impl DraftScope for Scope<'_> {
	async fn read(&mut self, id: Uuid, lock: bool) -> Result<Draft> {
		// Lock the Tenant policy before the draft row, the order a publication
		// that may carry an approval takes with the exclusive policy lock, so a
		// concurrent save of the same draft cannot deadlock with it (#873).
		if lock {
			self.authority().lock_identity().await?;
		}
		Ok(AgentDraft::read(self.tx, id, lock).await?.into())
	}
	async fn insert(&mut self, draft: &Draft, managed_id: &str) -> Result<Draft> {
		Ok(
			AgentDraft::insert(self.tx, &NativeDraft::from(draft.clone()), managed_id)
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
			AgentDraft::save_content(self.tx, id, entry, documents, notes)
				.await?
				.into(),
		)
	}
	async fn page(
		&mut self,
		tenant: Option<&str>,
		cursor: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<Draft>> {
		Ok(AgentDraft::page(self.tx, tenant, cursor)
			.await?
			.into_iter()
			.map(Into::into)
			.collect())
	}
	async fn append_event(&mut self, kind: &str, payload: Value) -> Result<()> {
		crate::apps::execution::models::event_records::append(self.tx, None, kind, payload)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn shares(&mut self, draft: Uuid) -> Result<Vec<ShareRecord>> {
		Ok(AgentDraftShare::page(self.tx, draft)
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
		AgentDraftShare::save(self.tx, draft, subject, can_edit, digest)
			.await
			.map_err(Into::into)
	}
	async fn remove_share(&mut self, draft: Uuid, subject: &str) -> Result<()> {
		AgentDraftShare::remove(self.tx, draft, subject)
			.await
			.map_err(Into::into)
	}
	async fn transfer(&mut self, id: Uuid, owner: &str) -> Result<()> {
		AgentDraft::transfer(self.tx, id, owner)
			.await
			.map_err(Into::into)
	}
	async fn archive(&mut self, id: Uuid, archived: bool) -> Result<()> {
		AgentDraft::archive(self.tx, id, archived)
			.await
			.map_err(Into::into)
	}
}

#[async_trait]
impl DefinitionWriter for Scope<'_> {
	async fn insert_definition(&mut self, entry: &Entry) -> Result<bool> {
		let inserted = NativeScope(self.tx).insert_definition(entry).await?;
		if inserted {
			let Actor::Subject(identity) = &self.actor else {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			};
			let mut snapshot = identity.lock_with_mode(self.tx, false).await?;
			let results = crate::apps::identity::repositories::catalog_carry::carry_best_effort(
				&mut crate::apps::identity::repositories::catalog_carry::TenantCarry {
					tx: self.tx,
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
impl PublicationScope for Scope<'_> {
	fn carry_results(&self) -> Vec<aidash_domain::registry::workbench::RegistrationCarryResult> {
		self.carry_results.clone()
	}
	async fn validate_prepared_embedding(&mut self, entry: &Entry) -> Result<()> {
		let Actor::Subject(identity) = &self.actor else {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let snapshot = identity.lock_with_mode(self.tx, false).await?;
		let store = &self.runtime.store;
		let mut access = crate::authorization::access::Access::borrow(
			self.tx,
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
		Ok(AgentDraftRegistration::page(self.tx, draft, agent)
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
			AgentDraftRegistration::previous_registration(self.tx, entry)
				.await?
				.map(|row| RegistrationEvidence {
					draft_id: row.draft_id(),
					revision: row.revision,
					behavioral_tested: row.behavioral_tested,
				}),
		)
	}
	async fn completed_test(&mut self, draft: &Draft) -> Result<bool> {
		AgentDraftRegistration::completed_evidence(self.tx, &NativeDraft::from(draft.clone()))
			.await
			.map_err(Into::into)
	}
	async fn insert_documents(&mut self, entry: &Entry, documents: Value) -> Result<()> {
		crate::apps::registry::models::transaction_records::insert_documents(
			self.tx, entry, documents,
		)
		.await
		.map_err(Into::into)
	}
	async fn insert_image_index(&mut self, entry: &Entry, index: Value) -> Result<()> {
		crate::apps::registry::models::transaction_records::insert_image_index(
			self.tx, entry, index,
		)
		.await
		.map_err(Into::into)
	}
	async fn image_index(&mut self, entry: &Entry) -> Result<Option<Value>> {
		crate::apps::registry::models::transaction_records::image_index(self.tx, entry)
			.await
			.map_err(Into::into)
	}
	async fn insert_image_data(&mut self, entry: &Entry, data: Value) -> Result<()> {
		crate::apps::registry::models::transaction_records::insert_image_data(self.tx, entry, data)
			.await
			.map_err(Into::into)
	}
	async fn insert_texts(
		&mut self,
		entry: &Entry,
		texts: Vec<aidash_domain::registry::knowledge::StoredText>,
	) -> Result<()> {
		crate::apps::registry::models::transaction_records::insert_texts(self.tx, entry, texts)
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
			self.tx,
			&NativeDraft::from(draft.clone()),
			entry,
			actor,
			behavioral_tested,
		)
		.await
		.map_err(Into::into)
	}
}
