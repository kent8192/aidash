//! Advisory validation and immutable registration share current draft authority.
use super::{authorize, validate_content};
use crate::ports::registry::DefinitionLookup as _;
use crate::{
	Error, OutsideTx, Result,
	ports::registry::workbench::{DraftRepository, PublicationScope, with_draft, with_publication},
	registry::{self, DefinitionValidation},
};
use aidash_domain::{
	identity::Principal,
	registry::{
		Entry, ReferenceDocument,
		knowledge::digest,
		workbench::{Draft, RegisteredVersion, Registration, RevisionInput, Validation},
	},
};
use serde_json::json;
use uuid::Uuid;
pub async fn behavioral_evidence(
	scope: &mut (impl PublicationScope + ?Sized),
	draft: &Draft,
	entry: &Entry,
) -> Result<bool> {
	if let Some(previous) = scope.registered_evidence(entry).await? {
		if previous.draft_id != draft.id || previous.revision != draft.revision {
			return Err(Error::Conflict("version is already registered from another draft revision; choose a new semantic version".into()));
		}
		return Ok(previous.behavioral_tested);
	}
	scope.completed_test(draft).await
}

pub async fn validate<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	validation: &DefinitionValidation,
	id: Uuid,
	input: RevisionInput,
) -> Result<Validation> {
	let node_id = repository.node_id();
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, false).await?;
			authorize(scope, &draft, "agent_draft.write", true).await?;
			if input.expected_revision != draft.revision {
				return Err(Error::Conflict("draft revision changed".into()));
			}
			// Validation is advisory; Register repeats all checks on the locked revision.
			let result = validate_content(scope, validation, &draft, node_id).await;
			Ok(Validation {
				draft_id: id,
				revision: draft.revision,
				valid: result.is_ok(),
				message: result
					.err()
					.map_or_else(|| "Technical validation passed".into(), |e| e.to_string()),
			})
		})
	})
	.await
}

pub async fn versions<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<Vec<RegisteredVersion>> {
	let node_id = repository.node_id();
	with_publication(repository, outside, None, |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, false).await?;
			authorize(scope, &draft, "agent_draft.read", true).await?;
			let managed_id = draft.entry["id"]
				.as_str()
				.ok_or_else(|| Error::Invalid("draft has no managed identity".into()))?;

			let rows = scope.registrations(id, managed_id).await?;
			let draft_knowledge_digest = if draft
				.documents
				.as_array()
				.is_some_and(|docs| !docs.is_empty())
			{
				let documents: Vec<ReferenceDocument> =
					serde_json::from_value(draft.documents.clone())?;
				let (canonical, _) =
					aidash_domain::registry::knowledge::canonical_documents(&documents)?;
				Some(digest(&serde_json::to_value(canonical)?))
			} else {
				None
			};
			let mut versions = Vec::new();
			for row in rows {
				let entry = scope.definition(managed_id, &row.version).await?;
				let registered_knowledge_digest = private_digest(scope, &entry, node_id).await?;
				versions.push(RegisteredVersion {
					registered_knowledge_digest,
					draft_knowledge_digest: draft_knowledge_digest.clone(),
					entry,
					draft_revision: Some(row.revision),
					registered_by: Some(row.actor),
					registered_at: Some(row.registered_at),
					release_notes: row.release_notes,
					source_id: row.source_id,
					source_version: row.source_version,
					behavioral_tested: Some(row.behavioral_tested),
				});
			}
			if draft.source_id.as_deref() == Some(managed_id)
				&& let Some(source_version) = &draft.source_version
				&& !versions
					.iter()
					.any(|item| &item.entry.version == source_version)
			{
				let entry = scope.definition(managed_id, source_version).await?;
				let registered_knowledge_digest = private_digest(scope, &entry, node_id).await?;
				versions.push(RegisteredVersion {
					registered_knowledge_digest,
					draft_knowledge_digest: draft_knowledge_digest.clone(),
					entry,
					draft_revision: None,
					registered_by: None,
					registered_at: None,
					release_notes: String::new(),
					source_id: None,
					source_version: None,
					behavioral_tested: None,
				});
			}
			Ok(versions)
		})
	})
	.await
}

pub async fn register<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	validation: &DefinitionValidation,
	id: Uuid,
	input: RevisionInput,
) -> Result<Registration> {
	let actor = repository.principal();
	let node_id = repository.node_id();
	let expected_revision = input.expected_revision;
	// A short read scope checks for an exact replay and validates the inputs.
	// It is closed before any provider call and the locked revision is checked again.
	enum Preflight {
		Replayed(Registration),
		Proceed {
			preview_entry: Entry,
			images: Vec<aidash_domain::registry::knowledge::ValidatedImage>,
			reference: Option<aidash_domain::registry::EntityRef>,
		},
	}
	let preflight = with_publication(repository, outside, None, |preflight, _within| {
		Box::pin(async move {
			let preview = preflight.read(id, false).await?;
			authorize(preflight, &preview, "agent_draft.register", true).await?;
			if preview.archived || expected_revision != preview.revision {
				return Err(Error::Conflict(
					"draft revision changed or is archived".into(),
				));
			}
			let preview_entry =
				validate_content(preflight, validation, &preview, node_id).await?;
			super::authorize_creation(preflight, &preview.tenant, &preview_entry).await?;
			if let Some(previous) = preflight.registered_evidence(&preview_entry).await? {
				if previous.draft_id != preview.id || previous.revision != preview.revision {
					return Err(Error::Conflict("version is already registered from another draft revision; choose a new semantic version".into()));
				}
				let saved = preflight
					.definition(&preview_entry.id, &preview_entry.version)
					.await?;
				if saved != preview_entry {
					return Err(Error::Conflict(
						"published versions are immutable; choose a new version".into(),
					));
				}
				return Ok(Preflight::Replayed(Registration {
					draft_id: id,
					revision: preview.revision,
					entry: saved,
					behavioral_tested: previous.behavioral_tested,
					carry_results: Vec::new(),
				}));
			}
			let documents: Vec<ReferenceDocument> =
				serde_json::from_value(preview.documents.clone())?;
			let images = if documents.is_empty() {
				Vec::new()
			} else {
				aidash_domain::registry::knowledge::validated_images(&documents)?
			};
			let reference = if images.is_empty() {
				None
			} else {
				let bindings: aidash_domain::registry::bindings::AgentBindings =
					serde_json::from_value(preview_entry.config.clone())?;
				Some(bindings.reference_embedding.ok_or_else(|| {
					Error::Invalid("reference images require a pinned embedding definition".into())
				})?)
			};
			Ok(Preflight::Proceed {
				preview_entry,
				images,
				reference,
			})
		})
	})
	.await?;
	let (preview_entry, images, reference) = match preflight {
		Preflight::Replayed(registration) => return Ok(registration),
		Preflight::Proceed {
			preview_entry,
			images,
			reference,
		} => (preview_entry, images, reference),
	};
	let prepared = if let Some(reference) = &reference {
		Some(
			repository
				.embed_reference_images(outside, reference, &images)
				.await?,
		)
	} else {
		None
	};
	let expected_entry = preview_entry.clone();
	with_publication(repository, outside, Some(&preview_entry), move |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, true).await?;
			authorize(scope, &draft, "agent_draft.register", true).await?;
			if draft.archived || expected_revision != draft.revision {
				return Err(Error::Conflict(
					"draft revision changed or is archived".into(),
				));
			}
			let entry = validate_content(scope, validation, &draft, node_id).await?;
			if entry != expected_entry {
				return Err(Error::Conflict(
					"draft content changed during reference embedding".into(),
				));
			}
			super::authorize_creation(scope, &draft.tenant, &entry).await?;

			let behavioral_tested = behavioral_evidence(scope, &draft, &entry).await?;
			let documents: Vec<ReferenceDocument> =
				serde_json::from_value(draft.documents.clone())?;
			if !documents.is_empty() {
				let images = aidash_domain::registry::knowledge::validated_images(&documents)?;
				let (canonical, image_data) =
					aidash_domain::registry::knowledge::canonical_documents(&documents)?;
				let canonical = serde_json::to_value(canonical)?;
				let image_index = if images.is_empty() {
					None
				} else {
					let bindings: aidash_domain::registry::bindings::AgentBindings =
						serde_json::from_value(entry.config.clone())?;
					let reference = bindings.reference_embedding.ok_or_else(|| {
						Error::Invalid(
							"reference images require a pinned embedding definition".into(),
						)
					})?;
					let (embedding, vectors) = prepared.ok_or_else(|| {
						Error::Invalid(
							"reference images were not embedded before registration".into(),
						)
					})?;
					if embedding.id != reference.id || embedding.version != reference.version {
						return Err(Error::Conflict(
							"reference embedding definition changed".into(),
						));
					}
					scope.validate_prepared_embedding(&embedding).await?;
					Some(aidash_domain::registry::knowledge::ImageCollection::new(
						&entry.id,
						&entry.version,
						embedding,
						&documents,
						vectors,
					)?)
				};
				let mut raw: Entry = serde_json::from_value(draft.entry.clone())?;
				registry::bindings::private::detach(
					scope,
					&mut raw,
					node_id,
					draft
						.source_id
						.as_deref()
						.zip(draft.source_version.as_deref()),
				)
				.await?;
				let source = registry::bindings::private::attach(&mut raw, node_id, &canonical)?;
				super::authorize_creation(scope, &draft.tenant, &source).await?;
				registry::register_definition(scope, validation, &source, node_id).await?;
				scope.insert_documents(&source, canonical.clone()).await?;
				scope
					.insert_texts(
						&source,
						aidash_domain::registry::knowledge::stored_texts(&documents),
					)
					.await?;
				if let Some(index) = image_index {
					scope.insert_image_data(&source, image_data).await?;
					if let Some(existing) = scope.image_index(&source).await? {
						let existing: aidash_domain::registry::knowledge::ImageCollection =
							serde_json::from_value(existing)?;
						let metadata: Vec<ReferenceDocument> =
							serde_json::from_value(canonical.clone())?;
						existing.verify(&entry.id, &entry.version, &index.embedding, &metadata)?;
					} else {
						scope
							.insert_image_index(&source, serde_json::to_value(index)?)
							.await?;
					}
				}
			}
			let inserted =
				registry::register_definition(scope, validation, &entry, node_id).await?;
			let registered_by = match &actor {
				Principal::DeploymentAdministrator => "deployment_administrator",
				Principal::Subject { subject, .. } => subject,
			};
			scope
				.record_registration(&draft, &entry, registered_by, behavioral_tested)
				.await?;
			if inserted {
				scope.append_event("registry.registered", json!({"id":entry.id,"version":entry.version,"kind":"agent","draft_id":id,"draft_revision":draft.revision})).await?;
			}
			let carry_results = scope.carry_results();
			Ok(Registration {
				draft_id: id,
				revision: draft.revision,
				entry,
				behavioral_tested,
				carry_results,
			})
		})
	})
	.await
}

async fn private_digest(
	scope: &mut dyn crate::ports::registry::DefinitionLookup,
	entry: &Entry,
	node: &str,
) -> Result<Option<String>> {
	let config: aidash_domain::registry::bindings::AgentBindings =
		serde_json::from_value(entry.config.clone())?;
	for binding in config.bindings.iter().filter(|b| {
		b.kind == aidash_domain::registry::bindings::BindingKind::Source
			&& b.target.registry_deployment == node
	}) {
		let source = scope
			.definition(&binding.target.id, &binding.target.version)
			.await?;
		let Some(context) =
			aidash_domain::registry::bindings::sources::validate_definition(&source)?
		else {
			continue;
		};
		if let aidash_domain::registry::bindings::sources::NativeSource::PrivateReferences {
			digest,
		} = context.source
		{
			return Ok(Some(digest));
		}
	}
	Ok(None)
}
