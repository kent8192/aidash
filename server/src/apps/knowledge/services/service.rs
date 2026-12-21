use super::*;
use crate::{
	authorization::{access::Access, identity::Actor},
	store::Store,
};

pub(crate) use crate::apps::knowledge::repositories::access::Lease;
pub(crate) use crate::apps::knowledge::repositories::storage::{history, index, schedule_point};

pub async fn configure(
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	input: ConfigureIndex,
) -> Result<Index> {
	aidash_application::semantic::mutations::configure(
		&crate::bootstrap::semantic_configuration_repository(store, actor, thread),
		thread,
		input.expected_revision,
		input.spec.into(),
		input.acknowledge_memory_embeddings,
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}
pub async fn get_index(store: &Store, actor: &Actor, thread: Uuid) -> Result<Index> {
	let mut lease = Lease::begin(store, actor, thread).await?;
	let result = aidash_application::semantic::mutations::get_index(
		&mut crate::bootstrap::semantic_entries_scope(&mut lease),
		thread,
	)
	.await
	.map(Into::into)
	.map_err(Into::into);
	lease.finish(result).await
}
pub async fn put(store: &Store, actor: &Actor, thread: Uuid, input: PutEntry) -> Result<Entry> {
	input.validate()?;
	let mut lease = Lease::begin(store, actor, thread).await?;
	let result = async {
		let input = input.into();
		aidash_application::semantic::mutations::validate_public_put(&input)?;
		aidash_application::semantic::mutations::put(
			&mut crate::bootstrap::semantic_entries_scope(&mut lease),
			thread,
			input,
		)
		.await
		.map(Into::into)
		.map_err(Into::into)
	}
	.await;
	lease.finish(result).await
}

pub async fn entries(store: &Store, actor: &Actor, thread: Uuid) -> Result<Vec<Entry>> {
	entries_counted(store, actor, thread)
		.await
		.map(|list| list.entries)
}
/// The entries a reader may see, and those a silent Node left out (#770).
pub async fn entries_counted(
	store: &Store,
	actor: &Actor,
	thread: Uuid,
) -> Result<crate::apps::knowledge::serializers::contracts::EntryList> {
	let mut lease = Lease::begin(store, actor, thread).await?;
	lease.lists();
	let result = aidash_application::semantic::mutations::entries(
		&mut crate::bootstrap::semantic_entries_scope(&mut lease),
		thread,
	)
	.await
	.map(
		|(rows, unconfirmed)| crate::apps::knowledge::serializers::contracts::EntryList {
			entries: rows.into_iter().map(Into::into).collect(),
			unconfirmed,
		},
	)
	.map_err(Into::into);
	lease.finish(result).await
}
pub async fn change(
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	id: Uuid,
	revision: i64,
	delete: bool,
) -> Result<Entry> {
	aidash_domain::semantic::mutations::validate_revision(revision, "invalid source revision")?;
	let mut lease = Lease::begin(store, actor, thread).await?;
	let result = aidash_application::semantic::mutations::change(
		&mut crate::bootstrap::semantic_entries_scope(&mut lease),
		thread,
		id,
		revision,
		delete,
	)
	.await
	.map(Into::into)
	.map_err(Into::into);
	lease.finish(result).await
}
struct NativeRetrievalPhases<'a> {
	store: &'a Store,
	thread: Uuid,
	saved: &'a crate::apps::knowledge::services::native_memory::SavedLease,
}

struct NativeRetrievalPhase<'a> {
	store: &'a Store,
	saved: &'a crate::apps::knowledge::services::native_memory::SavedLease,
	lease: Lease<'static>,
}

impl aidash_application::ports::authorization::visibility::RowOutcome for NativeRetrievalPhase<'_> {
	fn begin_row(&mut self) {
		self.lease.begin_row();
	}
	fn row_silence(&self) -> Option<String> {
		self.lease.row_silence()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.lease.take_row_silence()
	}
}

#[async_trait::async_trait]
impl aidash_application::ports::semantic::retrieval::SemanticRetrievalSession
	for NativeRetrievalPhase<'_>
{
	async fn thread(&mut self, thread: Uuid, action: &str) -> aidash_application::Result<()> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.thread(thread, action)
			.await
	}
	async fn index(
		&mut self,
		thread: Uuid,
	) -> aidash_application::Result<aidash_domain::semantic::mutations::Index> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.index(thread)
			.await
	}
	async fn configured(
		&mut self,
		thread: Uuid,
	) -> aidash_application::Result<Option<aidash_domain::semantic::mutations::Index>> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.configured(thread)
			.await
	}
	async fn candidates(
		&mut self,
		thread: Uuid,
	) -> aidash_application::Result<Vec<aidash_domain::semantic::mutations::Entry>> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.candidates(thread)
			.await
	}
	async fn permits(
		&mut self,
		entry: &aidash_domain::semantic::mutations::Entry,
		action: &str,
	) -> aidash_application::Result<bool> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.permits(entry, action)
			.await
	}
	async fn source(
		&mut self,
		thread: Uuid,
		source: &aidash_domain::semantic::Source,
	) -> aidash_application::Result<Option<String>> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.source(thread, source)
			.await
	}
	async fn image_pointer(
		&mut self,
		thread: Uuid,
		source: &aidash_domain::semantic::Source,
	) -> aidash_application::Result<Option<serde_json::Value>> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.image_pointer(thread, source)
			.await
	}
	async fn attachment_seen(
		&mut self,
		query: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
	) -> aidash_application::Result<bool> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.attachment_seen(query)
			.await
	}
	async fn query_attachment(
		&mut self,
		thread: Uuid,
		query: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
		max_bytes: usize,
	) -> aidash_application::Result<aidash_application::ports::semantic::IndexImage> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.query_attachment(thread, query, max_bytes)
			.await
	}
	async fn prepare_embed_image(
		&mut self,
		thread: Uuid,
		config: &aidash_domain::semantic::EmbeddingConfig,
		image: &aidash_application::ports::semantic::IndexImage,
		run: Option<Uuid>,
	) -> aidash_application::Result<
		Box<dyn aidash_application::ports::semantic::embedding::PendingEmbedding>,
	> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.prepare_embed_image(thread, config, image, run)
			.await
	}
	async fn digest(&mut self, point: Uuid) -> aidash_application::Result<String> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.digest(point)
			.await
	}
	async fn prepare_embed(
		&mut self,
		thread: Uuid,
		config: &aidash_domain::semantic::EmbeddingConfig,
		text: &str,
		run: Option<Uuid>,
	) -> aidash_application::Result<
		Box<dyn aidash_application::ports::semantic::embedding::PendingEmbedding>,
	> {
		crate::bootstrap::semantic_retrieval_scope(self.store, &mut self.lease)
			.prepare_embed(thread, config, text, run)
			.await
	}
}

#[async_trait::async_trait]
impl aidash_application::ports::semantic::retrieval::SemanticRetrievalPhase
	for NativeRetrievalPhase<'_>
{
	async fn commit(mut self: Box<Self>) -> aidash_application::Result<()> {
		self.saved.drain(&mut self.lease);
		self.lease.finish(Ok(())).await.map_err(Into::into)
	}
	async fn rollback(
		mut self: Box<Self>,
		error: aidash_application::Error,
	) -> aidash_application::Error {
		self.saved.drain(&mut self.lease);
		match self
			.lease
			.finish::<()>(Err(crate::Error::from(error)))
			.await
		{
			Ok(()) => unreachable!("rollback passed Err"),
			Err(error) => error.into(),
		}
	}
}

#[async_trait::async_trait]
impl aidash_application::ports::semantic::retrieval::SemanticRetrievalPhases
	for NativeRetrievalPhases<'_>
{
	async fn open(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<
		Box<dyn aidash_application::ports::semantic::retrieval::SemanticRetrievalPhase + '_>,
	> {
		outside.assert_current_task("NativeRetrievalPhases::open");
		let lease = self.saved.open(self.store, self.thread).await?;
		Ok(Box::new(NativeRetrievalPhase {
			store: self.store,
			saved: self.saved,
			lease,
		}))
	}
}

pub async fn search(
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	input: Search,
) -> Result<SearchResult> {
	store
		.pool
		.operation(&actor.tenancy()?, || async {
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| {
					let mut lease = Lease::begin(store, actor, thread).await?;
					lease.durable();
					lease.lists();
					let saved =
						crate::apps::knowledge::services::native_memory::SavedLease::from_lease(
							lease,
						)
						.await?;
					search_in(store, outside, &saved, thread, input, None, None).await
				},
			))
			.await
		})
		.await
}
pub(crate) async fn search_in(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &crate::apps::knowledge::services::native_memory::SavedLease,
	thread: Uuid,
	input: Search,
	run: Option<Uuid>,
	agent_controls: Option<&crate::registry::AgentConfig>,
) -> Result<SearchResult> {
	let mut phases = NativeRetrievalPhases {
		store,
		thread,
		saved,
	};
	aidash_application::semantic::retrieval::search(
		outside,
		&mut phases,
		&crate::bootstrap::semantic_transport(store),
		thread,
		&(&input).into(),
		run,
		agent_controls,
	)
	.await
	.map_err(Into::into)
}

pub(crate) use aidash_domain::semantic::indexing::content_digest;

pub async fn history_list(store: &Store, actor: &Actor, thread: Uuid) -> Result<Vec<History>> {
	let mut lease = Lease::begin(store, actor, thread).await?;
	let result = aidash_application::semantic::mutations::history(
		&mut crate::bootstrap::semantic_entries_scope(&mut lease),
		thread,
	)
	.await
	.map(|rows| rows.into_iter().map(Into::into).collect())
	.map_err(Into::into);
	lease.finish(result).await
}

pub(crate) async fn context_in(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	saved: &crate::apps::knowledge::services::native_memory::SavedLease,
	run: &crate::domain::Run,
	query: &str,
	budget: usize,
	agent: &crate::registry::AgentConfig,
	partial: bool,
) -> Result<aidash_application::semantic::retrieval::ThreadContext> {
	let mut phases = NativeRetrievalPhases {
		store,
		thread: run.thread_id,
		saved,
	};
	aidash_application::semantic::retrieval::thread_context(
		outside,
		&mut phases,
		&crate::bootstrap::semantic_transport(store),
		run,
		query,
		budget,
		agent,
		partial,
	)
	.await
	.map_err(Into::into)
}

impl Access {
	pub(crate) async fn semantic_reads_invalidity(
		&mut self,
		run: Uuid,
		pending: &mut Vec<Uuid>,
	) -> Result<Option<aidash_domain::semantic::Failure>> {
		aidash_application::semantic::memory::reads_invalidity(
			&mut crate::bootstrap::semantic_memory_scope(&mut Lease::Inherited(self)),
			run,
			pending,
		)
		.await
		.map_err(Into::into)
	}
	pub(crate) async fn semantic_reads_visible(&mut self, run: Uuid) -> Result<bool> {
		aidash_application::semantic::memory::reads_visible(
			&mut crate::bootstrap::semantic_memory_scope(&mut Lease::Inherited(self)),
			run,
		)
		.await
		.map_err(Into::into)
	}
}

/// One embedding input copied out of the caller's borrow, so the provider
/// call can run after the caller has left its transaction (ADR 0224).
enum OwnedInput {
	Text(String),
	Image {
		media_type: String,
		bytes: Vec<u8>,
	},
	DescribedImage {
		text: String,
		media_type: String,
		bytes: Vec<u8>,
	},
}

impl OwnedInput {
	fn new(input: aidash_domain::semantic::EmbeddingInput<'_>) -> Self {
		use aidash_domain::semantic::EmbeddingInput;
		match input {
			EmbeddingInput::Text(text) => Self::Text(text.to_owned()),
			EmbeddingInput::Image { media_type, bytes } => Self::Image {
				media_type: media_type.to_owned(),
				bytes: bytes.to_vec(),
			},
			EmbeddingInput::DescribedImage {
				text,
				media_type,
				bytes,
			} => Self::DescribedImage {
				text: text.to_owned(),
				media_type: media_type.to_owned(),
				bytes: bytes.to_vec(),
			},
		}
	}
	fn input(&self) -> aidash_domain::semantic::EmbeddingInput<'_> {
		use aidash_domain::semantic::EmbeddingInput;
		match self {
			Self::Text(text) => EmbeddingInput::Text(text),
			Self::Image { media_type, bytes } => EmbeddingInput::Image { media_type, bytes },
			Self::DescribedImage {
				text,
				media_type,
				bytes,
			} => EmbeddingInput::DescribedImage {
				text,
				media_type,
				bytes,
			},
		}
	}
}

use aidash_application::{
	generation::embedding::{self as generation, Approved, Origin},
	ports::{
		generation::embedding::GenerationEmbeddingRepository,
		semantic::embedding::EmbeddingAllowance,
	},
};

enum Allowance {
	Reserved(Option<Box<dyn EmbeddingAllowance>>),
	Switch {
		approved: Approved,
		repository: std::sync::Arc<dyn GenerationEmbeddingRepository>,
		thread: Uuid,
		origin: Origin,
	},
}

impl Allowance {
	async fn reserve(
		self,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> aidash_application::Result<Option<Box<dyn EmbeddingAllowance>>> {
		match self {
			Self::Reserved(receipt) => Ok(receipt),
			Self::Switch {
				approved,
				repository,
				thread,
				origin,
			} => Ok(
				generation::reserve_approved(vec![approved], repository, thread, input, origin)
					.await?
					.map(|receipt| Box::new(receipt) as Box<dyn EmbeddingAllowance>),
			),
		}
	}
}

/// An authorized embedding that holds no lease. Its caller leaves the
/// transaction, awaits [`PendingEmbedding::embed`], and rechecks what it read
/// before publishing the vector (ADR 0224).
pub(crate) struct EmbeddingCall {
	store: Store,
	transport: crate::apps::knowledge::repositories::postgres_vector::Transport,
	config: EmbeddingConfig,
	input: OwnedInput,
	allowance: Allowance,
	replacement: Option<crate::apps::knowledge::repositories::paid::Replacement>,
}

#[async_trait::async_trait]
impl aidash_application::ports::semantic::embedding::PendingEmbedding for EmbeddingCall {
	async fn embed(
		self: Box<Self>,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<Vec<f32>> {
		let Self {
			store,
			mut transport,
			config,
			input,
			allowance,
			replacement,
		} = *self;
		let input = input.input();
		crate::apps::knowledge::repositories::paid::run_reserved_index(
			&store,
			replacement,
			allowance.reserve(input),
			|dispatch, reservation| async move {
				transport.embedding.dispatch = dispatch;
				aidash_application::semantic::embedding::call_input(
					outside,
					&transport,
					&config,
					input,
					reservation,
				)
				.await
			},
		)
		.await
	}
}

pub(crate) async fn prepare_embedding(
	store: &Store,
	lease: &mut Lease<'_>,
	thread: Uuid,
	config: &EmbeddingConfig,
	text: &str,
	origin: crate::generation::embedding::Origin,
) -> Result<EmbeddingCall> {
	prepare_embedding_input(
		store,
		lease,
		thread,
		config,
		aidash_domain::semantic::EmbeddingInput::Text(text),
		origin,
		None,
	)
	.await
}

/// Validate authority under the caller's lease. A switch reserves its call
/// only after paid replay and blocking checks, before provider I/O.
pub(crate) async fn prepare_embedding_input(
	store: &Store,
	lease: &mut Lease<'_>,
	thread: Uuid,
	config: &EmbeddingConfig,
	input: aidash_domain::semantic::EmbeddingInput<'_>,
	origin: crate::generation::embedding::Origin,
	replacement: Option<crate::apps::knowledge::repositories::paid::Replacement>,
) -> Result<EmbeddingCall> {
	let transport = {
		use crate::generation::embedding::Origin;
		use aidash_application::provider_access::MaintenancePurpose;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let (table, identity) = if config.provider_credential.is_some() {
			("authorization_threads", "thread_id")
		} else {
			("threads", "id")
		};
		let tenant: String = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new(table))
				.and_where(Expr::col(identity).eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **lease.tx())
		.await?
		.ok_or_else(|| {
			crate::Error::Invalid("Data Protection requires a local embedding Tenant".into())
		})?;
		if lease
			.access()
			.is_some_and(|access| access.identity.tenant != tenant)
		{
			return Err(crate::Error::Forbidden);
		}
		let (run, maintenance) = match origin {
			Origin::Query(Some(run)) => (Some(run), None),
			Origin::Query(None) => (None, Some(MaintenancePurpose::MemoryRetrieval)),
			Origin::Index(_) => (None, Some(MaintenancePurpose::MemoryIndexing)),
			Origin::Reference => (None, Some(MaintenancePurpose::ReferenceIndexing)),
			Origin::ReferenceQuery(run) => (Some(run), None),
		};
		crate::bootstrap::admitted_semantic_transport(store, run, tenant, maintenance)
	};
	let allowance = if replacement.is_some() {
		input.validate(config)?;
		if let Some(access) = lease.access() {
			let tenancy = access.tenancy()?;
			let approved = generation::authorize(
				&mut crate::bootstrap::generation_embedding_authority_scope(access),
				store.deployment.as_str(),
				config,
			)
			.await?;
			match approved {
				Some(approved) => Allowance::Switch {
					approved,
					repository: std::sync::Arc::new(
						crate::bootstrap::generation_embedding_repository(store, tenancy),
					),
					thread,
					origin,
				},
				None => Allowance::Reserved(None),
			}
		} else {
			Allowance::Reserved(None)
		}
	} else {
		Allowance::Reserved(
			aidash_application::semantic::embedding::reserve_input(
				&mut crate::bootstrap::semantic_embedding_scope(store, lease),
				thread,
				config,
				input,
				origin,
			)
			.await?,
		)
	};
	Ok(EmbeddingCall {
		store: store.clone(),
		transport,
		config: config.clone(),
		input: OwnedInput::new(input),
		allowance,
		replacement,
	})
}
