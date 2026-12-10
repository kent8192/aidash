//! Private registration keeps document admission and publication atomic.
use super::{DefinitionValidation, register_definition};
use crate::{
	Error, Result,
	ports::registry::{DefinitionLookup, PrivateKnowledgeRead, PrivateKnowledgeScope},
};
use aidash_domain::registry::{
	AgentConfig, Entry, ReferenceDocument,
	knowledge::{self, delivery},
};
use serde_json::{Value, json};
use uuid::Uuid;

pub struct PersonalDraft {
	entry: Entry,
	documents: Vec<ReferenceDocument>,
}
pub struct PersonalRegistration {
	pub entry: Entry,
	pub documents: Value,
	pub source: Entry,
	/// The object keeping each uploaded original, by document index; the
	/// server takes the uploads in the registration's transaction.
	pub objects: std::collections::BTreeMap<usize, Uuid>,
}

/// Validate private image inputs before provider work or Registry writes.
pub fn reference_images(
	registration: &PersonalRegistration,
) -> Result<
	Option<(
		aidash_domain::registry::EntityRef,
		Vec<knowledge::ValidatedImage>,
	)>,
> {
	let documents: Vec<ReferenceDocument> = serde_json::from_value(registration.documents.clone())?;
	let images = knowledge::validated_images(&documents)?;
	if images.is_empty() {
		return Ok(None);
	}
	let config: aidash_domain::registry::bindings::AgentBindings =
		serde_json::from_value(registration.entry.config.clone())?;
	let reference = config.reference_embedding.ok_or_else(|| {
		Error::Invalid("reference images require a pinned embedding definition".into())
	})?;
	Ok(Some((reference, images)))
}

/// Shape validation precedes transport-level idempotency-key parsing.
pub fn validate_input(entry: Entry, documents: Vec<ReferenceDocument>) -> Result<PersonalDraft> {
	validate_with_uploads(entry, documents, Vec::new())
}

/// [`validate_input`] for documents some of which the server resolved from
/// uploads (#1168 decision 16): it records where each original is stored, by
/// document index, which only the server knows; such a document is validated
/// as waiting for its extraction.
pub fn validate_with_uploads(
	entry: Entry,
	mut documents: Vec<ReferenceDocument>,
	originals: Vec<(usize, aidash_domain::registry::DocumentOriginal)>,
) -> Result<PersonalDraft> {
	let mut uploaded = Vec::with_capacity(originals.len());
	for (index, original) in originals {
		documents
			.get_mut(index)
			.ok_or_else(|| Error::Invalid("reference document order changed".into()))?
			.original = Some(original);
		uploaded.push(index);
	}
	if entry.binding_normalization.is_some() {
		return Err(Error::Invalid("Binding normalization is read-only".into()));
	}
	if entry.kind != "agent" {
		return Err(Error::Invalid(
			"personal registration requires an agent".into(),
		));
	}
	let _: AgentConfig = serde_json::from_value(entry.config.clone())
		.map_err(|error| Error::Invalid(error.to_string()))?;
	knowledge::validate_with_originals(&documents, &uploaded)?;
	Ok(PersonalDraft { entry, documents })
}

/// Prompt admission includes private text but the discoverable definition carries only a digest.
pub async fn prepare(
	scope: &mut dyn DefinitionLookup,
	validation: &DefinitionValidation,
	draft: PersonalDraft,
	node: &str,
) -> Result<PersonalRegistration> {
	let (canonical, _) = knowledge::canonical_documents(&draft.documents)?;
	let documents = serde_json::to_value(&canonical)?;
	let raw_documents = serde_json::to_value(&draft.documents)?;
	let mut entry = draft.entry;
	let source = super::bindings::private::attach(&mut entry, node, &documents)?;

	let mut preview = super::bindings::private::Preview {
		scope,
		source: &source,
	};
	let mut catalog = super::bindings::catalog::LookupCatalog {
		definitions: &mut preview,
		node,
	};
	// Admission below repeats resolution after reserving the real identity.
	let mut preview_entry = entry.clone();
	if preview_entry.id.is_empty() {
		preview_entry.id = "pending-personal-agent".into();
	}
	let snapshot = super::bindings::resolve(
		&mut catalog,
		validation,
		aidash_domain::registry::bindings::QualifiedRef {
			registry_deployment: node.into(),
			id: preview_entry.id.clone(),
			version: entry.version.clone(),
		},
		&preview_entry,
		false,
	)
	.await?;
	// Measure what a Run of this version would send: the documents, or their
	// table of contents when they are too large to send whole (#624). An Agent
	// without a model has no window to measure until a Task Model is chosen.
	if !entry.config["model"].is_null() {
		let visible = draft_documents(&draft.documents, &snapshot)?;
		validation.bound_prompt_headroom(&snapshot, &json!({"reference_documents":visible}))?;
	}
	entry.binding_normalization = snapshot
		.definitions
		.iter()
		.find(|definition| definition.identity == snapshot.agent)
		.and_then(|definition| definition.definition.binding_normalization.clone());
	Ok(PersonalRegistration {
		entry,
		documents: raw_documents,
		source,
		objects: std::collections::BTreeMap::new(),
	})
}

/// Reservation, protected references, definition, private text and outbox share one scope.
pub async fn register(
	scope: &mut dyn PrivateKnowledgeScope,
	validation: &DefinitionValidation,
	mut registration: PersonalRegistration,
	prepared: Option<(Entry, Vec<Vec<f32>>)>,
	key: Uuid,
	node: &str,
) -> Result<Entry> {
	let documents: Vec<ReferenceDocument> = serde_json::from_value(registration.documents.clone())?;
	let images = knowledge::validated_images(&documents)?;
	let (canonical, image_data) = knowledge::canonical_documents(&documents)?;
	let mut image_collection = if images.is_empty() {
		None
	} else {
		let config: aidash_domain::registry::bindings::AgentBindings =
			serde_json::from_value(registration.entry.config.clone())?;
		let reference = config.reference_embedding.ok_or_else(|| {
			Error::Invalid("reference images require a pinned embedding definition".into())
		})?;
		let (embedding, vectors) = prepared.ok_or_else(|| {
			Error::Invalid("reference images were not embedded before registration".into())
		})?;
		if embedding.id != reference.id || embedding.version != reference.version {
			return Err(Error::Conflict(
				"reference embedding definition changed".into(),
			));
		}
		// Build and validate the complete collection before the first Registry write.
		Some(knowledge::ImageCollection::new(
			"pending-agent",
			&registration.entry.version,
			embedding,
			&documents,
			vectors,
		)?)
	};
	scope.assign_id(&mut registration.entry, Some(key)).await?;
	if let Some(collection) = &mut image_collection {
		collection.agent_id = registration.entry.id.clone();
		collection.verify(
			&registration.entry.id,
			&registration.entry.version,
			&collection.embedding,
			&canonical,
		)?;
	}
	scope.authorize(&registration.entry).await?;
	let preview_source = registration.source.id.clone();
	super::validation::check_registration_pins(&registration.entry)?;
	let mut input: aidash_domain::registry::bindings::AgentBindings =
		serde_json::from_value(registration.entry.config.clone())?;
	input.bindings.retain(|b| b.target.id != preview_source);
	registration.entry.config = serde_json::to_value(input)?;
	registration.documents = serde_json::to_value(&canonical)?;
	registration.source =
		super::bindings::private::attach(&mut registration.entry, node, &registration.documents)?;
	registration.entry.normalize_agent(node)?;
	// The caller receives the definition as stored, defaults included.
	super::apply_definition_defaults(scope, &mut registration.entry).await;
	scope.authorize(&registration.source).await?;
	register_definition(scope, validation, &registration.source, node).await?;
	let inserted = register_definition(scope, validation, &registration.entry, node).await?;
	scope
		.insert_documents(&registration.source, registration.documents)
		.await?;
	scope
		.insert_texts(&registration.source, knowledge::stored_texts(&documents))
		.await?;
	// Uploaded originals are extracted after registration (#1168); each keeps
	// its object until no row names it.
	let extractions = knowledge::new_extractions(&documents)
		.into_iter()
		.map(|extraction| {
			let object = registration
				.objects
				.get(&extraction.document_index)
				.copied()
				.ok_or_else(|| Error::Invalid("an uploaded original was not taken".into()))?;
			Ok((extraction, object))
		})
		.collect::<Result<Vec<_>>>()?;
	if !extractions.is_empty() {
		scope
			.insert_extractions(&registration.source, extractions)
			.await?;
	}
	if let Some(collection) = image_collection {
		scope
			.insert_image_data(&registration.source, image_data)
			.await?;
		if let Some(existing) = scope.image_index(&registration.source).await? {
			let existing: knowledge::ImageCollection = serde_json::from_value(existing)?;
			existing.verify(
				&registration.entry.id,
				&registration.entry.version,
				&collection.embedding,
				&canonical,
			)?;
		} else {
			scope
				.insert_image_index(&registration.source, serde_json::to_value(collection)?)
				.await?;
		}
	}
	if inserted {
		scope
			.append_event(
				"registry.registered",
				json!({"id":registration.entry.id,"version":registration.entry.version,"kind":"agent"}),
			)
			.await?;
	}
	Ok(registration.entry)
}

/// Private context is available only on its owning node, with the original digest.
pub async fn load(scope: &mut dyn PrivateKnowledgeRead, entry: &Entry) -> Result<Value> {
	let Some(descriptor) = aidash_domain::registry::bindings::sources::validate_definition(entry)?
	else {
		return Ok(json!([]));
	};
	let aidash_domain::registry::bindings::sources::NativeSource::PrivateReferences {
		digest: expected,
	} = descriptor.source
	else {
		return Ok(json!([]));
	};
	let documents = scope.documents(entry).await?.ok_or_else(|| Error::Invalid("private documents are unavailable on this node; run the original agent on its owning node".into()))?;
	if knowledge::digest(&documents) != expected {
		return Err(Error::Conflict("private document digest mismatch".into()));
	}
	Ok(documents)
}

/// The Reference Document budgets of the snapshot's model (#624). They come
/// from the model's declared limits, so they are the same at registration and
/// on every step of every Run of the version.
pub fn reference_budget(
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
) -> Result<delivery::Budget> {
	// The Run's Task Model when one was selected, else the Agent's own model.
	let model = snapshot
		.model()
		.ok_or_else(|| Error::NotFound("the Agent version has no model".into()))?;
	Ok(budget_for_model(&model))
}

pub fn budget_for_model(model: &aidash_domain::model::ModelConfig) -> delivery::Budget {
	delivery::Budget::from_stable_quota(aidash_domain::context::stable_snapshot_quota(
		model.context_window,
		model.reply_room(model.context_window),
	))
}

/// What a Run would send of documents that are not registered yet, such as a
/// draft's or a registration's input, whose texts are inline.
pub fn draft_documents(
	documents: &[ReferenceDocument],
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
) -> Result<Value> {
	if documents.is_empty() {
		return Ok(json!([]));
	}
	let budget = reference_budget(snapshot)?;
	render_inline(documents, &budget)
}

/// [`draft_documents`] for a caller that already knows its budget.
pub fn render_inline(documents: &[ReferenceDocument], budget: &delivery::Budget) -> Result<Value> {
	if documents.is_empty() {
		return Ok(json!([]));
	}
	delivery::render(
		&delivery::Listed::all("draft", "0.0.0", documents.to_vec()),
		budget,
	)
	.map_err(Into::into)
}

/// The Reference Documents of these private Sources, in order.
pub async fn listed(
	scope: &mut dyn PrivateKnowledgeRead,
	sources: &[Entry],
) -> Result<Vec<delivery::Listed>> {
	let mut listed = Vec::new();
	for source in sources {
		let stored: Vec<ReferenceDocument> = serde_json::from_value(load(scope, source).await?)?;
		let mut items = delivery::Listed::all(&source.id, &source.version, stored);
		for (index, extraction) in scope.extractions(source).await? {
			if let Some(item) = items.get_mut(index) {
				item.with_extraction(extraction);
			}
		}
		listed.extend(items);
	}
	Ok(listed)
}

/// Load the stored texts of the listed documents of `source` that are not
/// loaded. Each text must match the digest its record carries.
pub async fn load_texts(
	scope: &mut dyn PrivateKnowledgeRead,
	source: &Entry,
	listed: &mut [delivery::Listed],
) -> Result<()> {
	if listed
		.iter()
		.filter(|item| item.source_id == source.id && item.source_version == source.version)
		.all(delivery::Listed::text_loaded)
	{
		return Ok(());
	}
	for (index, text) in scope.texts(source).await? {
		let Some(item) = listed.iter_mut().find(|item| {
			item.source_id == source.id
				&& item.source_version == source.version
				&& item.index == index
		}) else {
			continue;
		};
		if item.text_loaded() {
			continue;
		}
		if item.document.text_digest.as_deref()
			!= Some(
				aidash_domain::semantic::indexing::content_digest_bytes(text.as_bytes()).as_str(),
			) {
			return Err(Error::Conflict(
				"private document text digest mismatch".into(),
			));
		}
		item.document.text = text;
	}
	Ok(())
}

/// The `reference_documents` value for these private Sources: the documents,
/// or their table of contents. Stored texts are read only when the set could
/// be sent whole.
pub async fn deliver(
	scope: &mut dyn PrivateKnowledgeRead,
	sources: &[Entry],
	budget: &delivery::Budget,
) -> Result<Value> {
	let mut listed = listed(scope, sources).await?;
	if listed.is_empty() {
		return Ok(json!([]));
	}
	if delivery::may_load_full(&listed, budget) {
		for source in sources {
			load_texts(scope, source, &mut listed).await?;
		}
	}
	delivery::render(&listed, budget).map_err(Into::into)
}

/// The private Sources a Run reads its automatic references from, in binding order.
pub fn automatic_sources(
	bindings: &[aidash_domain::registry::bindings::ResolvedBinding],
) -> Result<Vec<Entry>> {
	sources(bindings, false)
}

/// Every private Source of a Run, OnDemand ones included: an Agent may open
/// any of them with `file_read` in scope `reference_documents`.
pub fn readable_sources(
	bindings: &[aidash_domain::registry::bindings::ResolvedBinding],
) -> Result<Vec<Entry>> {
	sources(bindings, true)
}

fn sources(
	bindings: &[aidash_domain::registry::bindings::ResolvedBinding],
	on_demand: bool,
) -> Result<Vec<Entry>> {
	use aidash_domain::registry::bindings::sources::{NativeSource, validate_definition};
	let mut sources = Vec::new();
	for binding in bindings
		.iter()
		.filter(|binding| binding.excluded_reason.is_none() && binding.definition.kind == "source")
	{
		let Some(descriptor) = validate_definition(&binding.definition)? else {
			continue;
		};
		if !matches!(descriptor.source, NativeSource::PrivateReferences { .. })
			|| (!on_demand
				&& descriptor
					.context_source
					.as_ref()
					.is_some_and(|declaration| {
						matches!(
							declaration.pin,
							aidash_domain::context::source::PinPolicy::OnDemand
						)
					})) {
			continue;
		}
		sources.push(binding.definition.clone());
	}
	Ok(sources)
}

/// Automatic references follow each admitted Source before touching its private store.
/// Manual document reads continue through `load`, including OnDemand Sources.
pub async fn automatic_documents(
	scope: &mut dyn PrivateKnowledgeRead,
	bindings: &[aidash_domain::registry::bindings::ResolvedBinding],
	budget: &delivery::Budget,
) -> Result<Value> {
	deliver(scope, &automatic_sources(bindings)?, budget).await
}
