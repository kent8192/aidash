//! HTTP input adaptation for private agent definitions.
pub use crate::apps::registry::serializers::knowledge::{PersonalAgent, ReferenceDocument};
use crate::{Error, Result, federation::Federation, registry::Entry};
use http::HeaderMap;
use reinhardt::injectable;
use serde_json::Value;
use uuid::Uuid;
pub async fn load(
	outside: &mut aidash_application::OutsideTx,
	registry: &crate::registry::Registry,
	tenant: &aidash_domain::tenancy::TenantName,
	entry: &Entry,
) -> Result<Value> {
	registry.private_documents(outside, tenant, entry).await
}

/// Complete provider calls without retaining the Registry write transaction.
pub(crate) async fn embed_before_registration(
	store: &crate::store::Store,
	outside: &mut aidash_application::OutsideTx,
	identity: &crate::authorization::identity::SubjectIdentity,
	reference: &aidash_domain::registry::EntityRef,
	images: &[aidash_domain::registry::knowledge::ValidatedImage],
) -> Result<(Entry, Vec<Vec<f32>>)> {
	use aidash_application::ports::{
		EmbeddingProvider, generation::embedding::GenerationEmbeddingAuthority,
	};
	use aidash_application::provider_access::MaintenancePurpose;
	use aidash_domain::semantic::{EmbeddingConfig, EmbeddingInput};
	let mut pinned: Option<Entry> = None;
	let mut vectors = Vec::with_capacity(images.len());
	for image in images {
		let (entry, config, thread, tenancy, authority) =
			crate::authorization::access::Access::scoped(
				outside,
				store,
				identity,
				async |access| {
					let entry =
						crate::authorization::catalog::entry(access, reference, "registry.read")
							.await?;
					// Sending images to the provider is an invocation, independent of reading the entry.
					crate::authorization::catalog::entry(access, reference, "embedding.invoke")
						.await?;
					aidash_application::generation::embedding::require_reference_policy(
						&mut crate::bootstrap::generation_embedding_authority_scope(access),
						store.deployment.as_str(),
						reference,
					)
					.await?;
					if entry.kind != "embedding" {
						return Err(Error::Invalid(
							"reference images require an embedding definition".into(),
						));
					}
					let config: EmbeddingConfig = serde_json::from_value(entry.config.clone())?;
					let input = EmbeddingInput::Image {
						media_type: &image.media_type,
						bytes: &image.bytes,
					};
					input.validate(&config)?;
					let jobs = crate::bootstrap::generation_embedding_authority_scope(access)
						.requests(store.deployment.as_str())
						.await?;
					let thread = jobs.first().map(|job| job.thread_id).unwrap_or(Uuid::nil());
					if jobs.iter().any(|job| job.thread_id != thread) {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::WrongScope,
						));
					}
					let tenancy = access.tenancy()?;
					let authority = access.pinned(&store.pool)?;
					Ok((entry, config, thread, tenancy, authority))
				},
			)
			.await?;
		let input = EmbeddingInput::Image {
			media_type: &image.media_type,
			bytes: &image.bytes,
		};
		let reservation = crate::generation::embedding::reserve_many(
			outside,
			&[&authority],
			store,
			tenancy,
			thread,
			&config,
			input,
			crate::generation::embedding::Origin::Reference,
			false,
		)
		.await?;
		if pinned.as_ref().is_some_and(|previous| previous != &entry) {
			return Err(Error::Conflict(
				"reference embedding definition changed".into(),
			));
		}
		let transport = crate::bootstrap::admitted_semantic_transport(
			store,
			None,
			identity.tenant.clone(),
			Some(MaintenancePurpose::ReferenceIndexing),
		);
		let output = transport
			.embed(
				outside,
				&config,
				EmbeddingInput::Image {
					media_type: &image.media_type,
					bytes: &image.bytes,
				},
			)
			.await?;
		if let Some(reservation) = reservation {
			reservation.settle(outside, output.tokens).await?;
		}
		pinned = Some(entry);
		vectors.push(output.vector);
	}
	Ok((
		pinned.ok_or_else(|| Error::Invalid("no reference images".into()))?,
		vectors,
	))
}

/// Distinguish a missing or withdrawn embedding from an independent policy denial.
pub(crate) async fn embedding_available(
	access: &mut crate::authorization::access::Access,
	reference: &aidash_domain::registry::EntityRef,
) -> Result<Option<Entry>> {
	let current = match crate::apps::registry::models::Definition::read_in(
		&mut **access.tx,
		&reference.id,
		&reference.version,
	)
	.await
	{
		Ok(entry) => entry,
		Err(Error::NotFound(_)) => return Ok(None),
		Err(error) => return Err(error),
	};
	if !aidash_application::registry::system::builtin_reference(reference) {
		let tenant = access.identity.tenant.clone();
		let node = access.catalog_node().await?;
		if crate::apps::identity::models::AuthorizationCatalog::enabled_in(
			&mut **access.tx,
			&tenant,
			node.as_str(),
			reference,
			true,
		)
		.await? != Some(true)
		{
			return Ok(None);
		}
	}
	Ok(Some(current))
}

/// The executing Agent version's private image collections and the pinned
/// embedding that searches them, as the Run's authority reads them now.
type References = (
	aidash_domain::semantic::EmbeddingConfig,
	Vec<(
		aidash_domain::registry::bindings::QualifiedRef,
		aidash_domain::registry::knowledge::ImageCollection,
	)>,
);

fn reference_unavailable() -> Error {
	Error::Invalid("reference embedding is unavailable; register a new agent version".into())
}

pub(crate) struct PreparedReferenceImageContext {
	config: aidash_domain::semantic::EmbeddingConfig,
	collections: Vec<(
		aidash_domain::registry::bindings::QualifiedRef,
		aidash_domain::registry::knowledge::ImageCollection,
	)>,
	call: Box<dyn aidash_application::ports::semantic::embedding::PendingEmbedding>,
}

/// Phase 1 (Read): verify collections and prepare the embedding without leaving
/// a transaction open across provider I/O (ADR 0234).
pub(crate) async fn prepare_reference_image_context(
	access: &mut crate::authorization::access::Access,
	store: &crate::store::Store,
	run: &crate::domain::Run,
	query: aidash_domain::semantic::EmbeddingInput<'_>,
) -> Result<Option<PreparedReferenceImageContext>> {
	let Some((config, collections)) = reference_collections(access, store, run).await? else {
		return Ok(None);
	};
	let mut lease = crate::semantic::service::Lease::Inherited(access);
	let call = crate::semantic::service::prepare_embedding_input(
		store,
		&mut lease,
		run.thread_id,
		&config,
		query,
		crate::generation::embedding::Origin::ReferenceQuery(run.id),
		None,
	)
	.await?;
	Ok(Some(PreparedReferenceImageContext {
		config,
		collections,
		call: Box::new(call),
	}))
}

/// Phase 2 (Call): send the prepared embedding outside any transaction.
pub(crate) async fn embed_reference_image_context(
	outside: &mut aidash_application::OutsideTx,
	prepared: PreparedReferenceImageContext,
) -> Result<(
	aidash_domain::semantic::EmbeddingConfig,
	Vec<(
		aidash_domain::registry::bindings::QualifiedRef,
		aidash_domain::registry::knowledge::ImageCollection,
	)>,
	Result<Vec<f32>>,
)> {
	let vector = prepared.call.embed(outside).await.map_err(Error::from);
	Ok((prepared.config, prepared.collections, vector))
}

/// Phase 3 (Verify): re-check collections and authority in a fresh transaction.
pub(crate) async fn finish_reference_image_context(
	access: &mut crate::authorization::access::Access,
	store: &crate::store::Store,
	run: &crate::domain::Run,
	config: &aidash_domain::semantic::EmbeddingConfig,
	collections: Vec<(
		aidash_domain::registry::bindings::QualifiedRef,
		aidash_domain::registry::knowledge::ImageCollection,
	)>,
	vector: Result<Vec<f32>>,
	limit: usize,
) -> Result<Option<Value>> {
	use aidash_domain::registry::knowledge;
	let unchanged = match reference_collections(access, store, run).await? {
		Some((now, found)) => {
			now == *config && serde_json::to_value(&found)? == serde_json::to_value(&collections)?
		}
		None => false,
	};
	if !unchanged {
		return Err(reference_unavailable());
	}
	let vector = vector.map_err(|error| match error {
		Error::RemoteSemantic(aidash_domain::semantic::Failure::EmbeddingModelNotFound) => {
			reference_unavailable()
		}
		other => other,
	})?;
	let agent = &run
		.context
		.binding_snapshot
		.as_deref()
		.ok_or_else(|| Error::Invalid("Run has no admitted Binding snapshot".into()))?
		.agent;
	let mut matches = Vec::new();
	for (source, collection) in collections {
		for found in collection.search(&agent.id, &agent.version, &vector, limit.min(8))? {
			matches.push((source.clone(), found));
		}
	}
	Ok(Some(Value::Array(
		knowledge::rank_matches(matches, limit.min(8))
			.into_iter()
			.map(|(source, document)| serde_json::json!({"source":source, "document":document}))
			.collect(),
	)))
}

async fn reference_collections(
	access: &mut crate::authorization::access::Access,
	store: &crate::store::Store,
	run: &crate::domain::Run,
) -> Result<Option<References>> {
	use aidash_domain::registry::{
		bindings::{
			AgentBindings,
			sources::{NativeSource, validate_definition},
		},
		knowledge,
	};
	let snapshot = run
		.context
		.binding_snapshot
		.as_deref()
		.ok_or_else(|| Error::Invalid("Run has no admitted Binding snapshot".into()))?;
	let agent = snapshot
		.definitions
		.iter()
		.find(|definition| definition.identity == snapshot.agent)
		.ok_or_else(|| Error::Invalid("Run has no pinned Agent definition".into()))?;
	let bindings: AgentBindings = AgentBindings::from_stored(agent.definition.config.clone())?;
	let Some(reference) = bindings.reference_embedding else {
		return Ok(None);
	};
	let unavailable = reference_unavailable;
	let current = embedding_available(access, &reference)
		.await?
		.ok_or_else(unavailable)?;
	let approved =
		crate::authorization::catalog::entry(access, &reference, "registry.read").await?;
	crate::authorization::catalog::entry(access, &reference, "embedding.invoke").await?;
	aidash_application::generation::embedding::require_reference_policy(
		&mut crate::bootstrap::generation_embedding_authority_scope(access),
		store.deployment.as_str(),
		&reference,
	)
	.await?;
	let pinned = snapshot
		.definitions
		.iter()
		.find(|definition| {
			definition.identity.id == reference.id
				&& definition.identity.version == reference.version
				&& definition.identity.registry_deployment == snapshot.agent.registry_deployment
		})
		.ok_or_else(unavailable)?;
	if current != approved || current != pinned.definition {
		return Err(unavailable());
	}
	let mut collections = Vec::new();
	for binding in snapshot
		.bindings
		.iter()
		.filter(|binding| binding.excluded_reason.is_none() && binding.definition.kind == "source")
	{
		let Some(context) = validate_definition(&binding.definition)? else {
			continue;
		};
		let NativeSource::PrivateReferences { digest } = context.source else {
			continue;
		};
		let documents = crate::apps::registry::models::transaction_records::documents(
			&mut **access.tx,
			&binding.definition,
		)
		.await?
		.ok_or_else(unavailable)?;
		if knowledge::digest(&documents) != digest {
			return Err(unavailable());
		}
		let stored: Vec<aidash_domain::registry::ReferenceDocument> =
			serde_json::from_value(documents)?;
		let index = crate::apps::registry::models::transaction_records::image_index(
			&mut **access.tx,
			&binding.definition,
		)
		.await?;
		let Some(index) = index else {
			if stored
				.iter()
				.any(|document| document.image_digest.is_some())
			{
				return Err(unavailable());
			}
			continue;
		};
		let collection: knowledge::ImageCollection = serde_json::from_value(index)?;
		if collection.agent_id != snapshot.agent.id
			|| collection.agent_version != snapshot.agent.version
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		collection
			.verify(
				&snapshot.agent.id,
				&snapshot.agent.version,
				&approved,
				&stored,
			)
			.map_err(|_| unavailable())?;
		collections.push((binding.identity.clone(), collection));
	}
	if collections.is_empty() {
		return Ok(None);
	}
	let config: aidash_domain::semantic::EmbeddingConfig =
		serde_json::from_value(approved.config.clone())?;
	Ok(Some((config, collections)))
}
#[derive(Clone)]
pub struct PersonalAgents {
	pub(crate) runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide_personal_agents(#[inject] runtime: Federation) -> PersonalAgents {
	PersonalAgents { runtime }
}
impl PersonalAgents {
	/// An agent version with its Reference Documents, under `registry.create`.
	pub(crate) async fn create(
		&self,
		actor: crate::authorization::identity::Actor,
		headers: HeaderMap,
		input: PersonalAgent,
	) -> Result<crate::apps::registry::serializers::contracts::RegistryCreateResult> {
		let crate::authorization::identity::Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let key = headers
			.get("idempotency-key")
			.and_then(|value| value.to_str().ok())
			.and_then(|value| Uuid::parse_str(value).ok())
			.ok_or_else(|| Error::Invalid("Idempotency-Key must be a UUID".into()))?;
		let f = &self.runtime;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				// Uploaded originals are looked up, not extracted: the extraction
				// worker reads them after registration, so a book never holds this
				// request open (#1168). Only the server records where they are stored.
				let mut documents = input.documents;
				let uploads = super::reference_documents::resolve(
					&f.store,
					outside,
					&identity,
					&mut documents,
				)
				.await?;
				let draft = aidash_application::registry::personal::validate_with_uploads(
					input.entry,
					documents,
					uploads.originals().collect(),
				)?;
				let (registration, replay) = crate::authorization::access::Access::scoped(
					outside,
					&f.store,
					&identity,
					async |access| {
						let mut scope =
							crate::apps::registry::repositories::requests::TenantRegistration {
								access,
								store: &f.store,
								carry_results: Vec::new(),
							};
						let registration = aidash_application::registry::personal::prepare(
							&mut scope,
							&f.registry.validation(),
							draft,
							f.config.deployment.as_str(),
						)
						.await?;
						let replay = scope.replay(&registration.entry, key).await?;
						Ok((registration, replay))
					},
				)
				.await?;
				if let Some(entry) = replay {
					return Ok(
						crate::apps::registry::serializers::contracts::RegistryCreateResult::new(
							entry,
							Vec::new(),
						),
					);
				}
				let prepared = if let Some((reference, images)) =
					aidash_application::registry::personal::reference_images(&registration)?
				{
					Some(
						embed_before_registration(
							&f.store, outside, &identity, &reference, &images,
						)
						.await?,
					)
				} else {
					None
				};
				crate::authorization::access::Access::scoped_change(
					outside,
					&f.store,
					&identity,
					&["registry.create"],
					async |access| {
						let mut registration = registration;
						registration.objects = uploads.take(&f.store, access).await?;
						register(f, access, registration, prepared, key).await
					},
				)
				.await
			},
		))
		.await
	}
}

impl PersonalAgents {
	/// Where each Reference Document of a personal Agent version stands, for
	/// the person who registered it; anyone else gets the same `NotFound` as
	/// for a version that does not exist.
	pub(crate) async fn documents(
		&self,
		actor: crate::authorization::identity::Actor,
		id: &str,
		version: &str,
	) -> Result<crate::apps::registry::serializers::knowledge::PersonalDocuments> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.with_registered_documents(
					outside,
					actor,
					id,
					version,
					async |_access, listed| Ok(listed.view()),
				)
				.await
			},
		))
		.await
	}

	/// Stop a waiting extraction of the document at `document` in the
	/// version's list (#1168): Runs of the version are refused until it is
	/// retried.
	pub(crate) async fn cancel_document(
		&self,
		actor: crate::authorization::identity::Actor,
		id: &str,
		version: &str,
		document: usize,
	) -> Result<crate::apps::registry::serializers::knowledge::PersonalDocuments> {
		use crate::apps::registry::models::extraction_records;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.with_registered_documents(
					outside,
					actor,
					id,
					version,
					async |access, mut listed| {
						let (source, index) = listed.extraction(document, cancellable)?;
						if !extraction_records::cancel(&mut **access.tx, &source, index).await? {
							return Err(Error::Conflict(
								"DOCUMENT_STATE: only a document still being extracted can be cancelled".into(),
							));
						}
						listed.reread(&mut **access.tx).await?;
						Ok(listed.view())
					},
				)
				.await
			},
		))
		.await
	}

	/// Have a waiting or cancelled extraction of the document at `document`
	/// tried at once (#1168).
	pub(crate) async fn retry_document(
		&self,
		actor: crate::authorization::identity::Actor,
		id: &str,
		version: &str,
		document: usize,
	) -> Result<crate::apps::registry::serializers::knowledge::PersonalDocuments> {
		use crate::apps::registry::models::extraction_records;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.with_registered_documents(
					outside,
					actor,
					id,
					version,
					async |access, mut listed| {
						let (source, index) = listed.extraction(document, retriable)?;
						if !extraction_records::retry_now(&mut **access.tx, &source, index).await? {
							return Err(Error::Conflict(
								"DOCUMENT_STATE: only a waiting or cancelled extraction can be retried".into(),
							));
						}
						listed.reread(&mut **access.tx).await?;
						Ok(listed.view())
					},
				)
				.await
			},
		))
		.await
	}

	/// Run `work` on the documents of a version the actor registered, within
	/// one scoped access transaction. Only that person sees them, so anyone
	/// else is told the agent is unavailable.
	async fn with_registered_documents<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: crate::authorization::identity::Actor,
		id: &str,
		version: &str,
		work: impl for<'a> AsyncFnOnce(
			&'a mut crate::authorization::access::Access,
			Listed,
		) -> Result<T>,
	) -> Result<T> {
		use crate::apps::registry::models::Definition;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let crate::authorization::identity::Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let f = &self.runtime;
		crate::authorization::access::Access::scoped(outside, &f.store, &identity, async |access| {
			let unavailable = || Error::NotFound("personal agent unavailable".into());
			let registered: Option<i32> = crate::database::native::query_scalar(
				&Query::select()
						.expr(Expr::value(1_i32))
						.from(Alias::new("registry_requests"))
						.and_where(Expr::col("tenant").eq(Expr::value(&identity.tenant)))
						.and_where(Expr::col("principal").eq(Expr::value(&identity.subject)))
						.and_where(Expr::col("entity_id").eq(Expr::value(id)))
						// The registration of this exact version, not another
						// version of the same id.
						.and_where(Expr::cust_with_values(
							"request->>'version' = ?",
							[Expr::value(version.to_owned())],
						))
						.limit(1)
						.to_owned()
						.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?;
			if registered.is_none() {
				return Err(unavailable());
			}
			let entry = Definition::read_in(&mut **access.tx, id, version)
				.await
				.map_err(|_| unavailable())?;
			let listed = Listed::read(&mut **access.tx, &entry).await?;
			work(access, listed).await
		})
		.await
	}
}

use aidash_domain::registry::knowledge::extraction::{
	DocumentExtraction, ExtractionState, cancellable, retriable,
};

/// The Reference Documents of a personal Agent version, in the order the
/// status lists them: by Source binding, then by document index. A version
/// never changes, so a position names the same document every time.
struct Listed {
	documents: Vec<ListedDocument>,
}

struct ListedDocument {
	source: Entry,
	index: usize,
	name: String,
	media_type: String,
	pages: Option<u32>,
	/// `None` for a document sent with its text.
	extraction: Option<DocumentExtraction>,
}

impl Listed {
	async fn read(
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		entry: &Entry,
	) -> Result<Self> {
		use crate::apps::registry::models::{Definition, extraction_records, transaction_records};
		use aidash_domain::registry::ReferenceDocument;
		let mut documents = Vec::new();
		for binding in entry.config["bindings"].as_array().into_iter().flatten() {
			if binding["kind"] != "source" {
				continue;
			}
			let (Some(source_id), Some(source_version)) = (
				binding["target"]["id"].as_str(),
				binding["target"]["version"].as_str(),
			) else {
				continue;
			};
			let source = Definition::read_in(tx, source_id, source_version).await?;
			let Some(stored) = transaction_records::documents(tx, &source).await? else {
				continue;
			};
			let stored: Vec<ReferenceDocument> = serde_json::from_value(stored)?;
			let mut extractions: std::collections::BTreeMap<_, _> =
				extraction_records::read_in(tx, &source)
					.await?
					.into_iter()
					.collect();
			for (index, document) in stored.into_iter().enumerate() {
				documents.push(ListedDocument {
					source: source.clone(),
					index,
					name: document.name,
					media_type: document.media_type,
					pages: document.pages,
					extraction: extractions.remove(&index),
				});
			}
		}
		Ok(Self { documents })
	}

	/// Read the extractions again after a change.
	async fn reread(
		&mut self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	) -> Result<()> {
		use crate::apps::registry::models::extraction_records;
		let mut sources: Vec<Entry> = Vec::new();
		for document in &self.documents {
			if !sources.iter().any(|source| {
				source.id == document.source.id && source.version == document.source.version
			}) {
				sources.push(document.source.clone());
			}
		}
		for source in sources {
			let mut extractions: std::collections::BTreeMap<_, _> =
				extraction_records::read_in(tx, &source)
					.await?
					.into_iter()
					.collect();
			for document in self.documents.iter_mut().filter(|document| {
				document.source.id == source.id && document.source.version == source.version
			}) {
				document.extraction = extractions.remove(&document.index);
			}
		}
		Ok(())
	}

	/// The Source and index of the document at `position`, if its extraction
	/// is in a state `allowed` accepts.
	fn extraction(
		&self,
		position: usize,
		allowed: fn(ExtractionState) -> bool,
	) -> Result<(Entry, usize)> {
		let document = self
			.documents
			.get(position)
			.ok_or_else(|| Error::NotFound("Reference Document unavailable".into()))?;
		match &document.extraction {
			Some(extraction) if allowed(extraction.state) => {
				Ok((document.source.clone(), document.index))
			}
			_ => Err(Error::Conflict(format!(
				"DOCUMENT_STATE: {} is {}",
				document.name,
				document
					.extraction
					.as_ref()
					.map_or(ExtractionState::Ready, |extraction| extraction.state)
					.as_str()
			))),
		}
	}

	fn view(&self) -> crate::apps::registry::serializers::knowledge::PersonalDocuments {
		use crate::apps::registry::serializers::knowledge::{
			PersonalDocumentState, PersonalDocuments,
		};
		let documents: Vec<PersonalDocumentState> = self
			.documents
			.iter()
			.enumerate()
			.map(|(id, document)| {
				let extraction = document.extraction.clone();
				let state = extraction
					.as_ref()
					.map_or(ExtractionState::Ready, |extraction| extraction.state);
				let details = extraction
					.as_ref()
					.map(|extraction| extraction.details.clone())
					.unwrap_or_default();
				PersonalDocumentState {
					id,
					name: document.name.clone(),
					media_type: document.media_type.clone(),
					state: state.as_str().into(),
					reason: extraction
						.as_ref()
						.and_then(|extraction| extraction.reason.clone()),
					// Only a waiting extraction has a next try.
					retry_at: extraction
						.as_ref()
						.filter(|extraction| extraction.state == ExtractionState::Extracting)
						.and_then(|extraction| extraction.retry_at),
					cancellable: cancellable(state) && extraction.is_some(),
					retriable: retriable(state) && extraction.is_some(),
					pages: details.pages.or(document.pages),
					pages_without_text: details.pages_without_text,
					skipped_pages: details.skipped_pages,
				}
			})
			.collect();
		let count = |state: ExtractionState| {
			documents
				.iter()
				.filter(|document| document.state == state.as_str())
				.count()
		};
		PersonalDocuments {
			extracting: count(ExtractionState::Extracting),
			cancelled: count(ExtractionState::Cancelled),
			documents,
		}
	}
}

async fn register(
	f: &Federation,
	access: &mut crate::authorization::access::Access,
	registration: aidash_application::registry::personal::PersonalRegistration,
	prepared: Option<(Entry, Vec<Vec<f32>>)>,
	key: Uuid,
) -> Result<crate::apps::registry::serializers::contracts::RegistryCreateResult> {
	if let Some((embedding, _)) = &prepared {
		let reference = aidash_domain::registry::EntityRef {
			id: embedding.id.clone(),
			version: embedding.version.clone(),
		};
		let current =
			crate::authorization::catalog::entry(access, &reference, "registry.read").await?;
		if current != *embedding {
			return Err(Error::Conflict(
				"reference embedding definition changed".into(),
			));
		}
		aidash_application::generation::embedding::require_reference_policy(
			&mut crate::bootstrap::generation_embedding_authority_scope(access),
			f.store.deployment.as_str(),
			&reference,
		)
		.await?;
	}
	let validation = f.registry.validation();
	let mut scope = crate::apps::registry::repositories::requests::TenantRegistration {
		access,
		store: &f.store,
		carry_results: Vec::new(),
	};
	let entry = aidash_application::registry::personal::register(
		&mut scope,
		&validation,
		registration,
		prepared,
		key,
		f.config.deployment.as_str(),
	)
	.await?;
	Ok(
		crate::apps::registry::serializers::contracts::RegistryCreateResult::new(
			entry,
			scope.carry_results,
		),
	)
}
