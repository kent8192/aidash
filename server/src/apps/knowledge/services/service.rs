use super::*;
use crate::{
	authorization::{access::Access, identity::Actor},
	store::Store,
};

pub(crate) use crate::apps::knowledge::repositories::access::Lease;
pub(crate) use crate::apps::knowledge::repositories::storage::{history, index, schedule_point};

pub async fn configure(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	input: ConfigureIndex,
) -> Result<Index> {
	aidash_application::semantic::mutations::configure(
		&crate::bootstrap::semantic_configuration_repository(store, actor, thread),
		outside,
		thread,
		input.expected_revision,
		input.spec.into(),
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}
pub async fn get_index(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
) -> Result<Index> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		aidash_application::semantic::mutations::get_index(
			&mut crate::bootstrap::semantic_entries_scope(lease),
			thread,
		)
		.await
		.map(Into::into)
		.map_err(crate::Error::from)
	})
	.await
}
pub async fn put(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	input: PutEntry,
) -> Result<Entry> {
	input.validate()?;
	Lease::scoped(outside, store, actor, thread, async |lease| {
		let input = input.into();
		aidash_application::semantic::mutations::validate_public_put(&input)?;
		aidash_application::semantic::mutations::put(
			&mut crate::bootstrap::semantic_entries_scope(lease),
			thread,
			input,
		)
		.await
		.map(Into::into)
		.map_err(crate::Error::from)
	})
	.await
}

pub async fn entries(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
) -> Result<Vec<Entry>> {
	entries_counted(outside, store, actor, thread)
		.await
		.map(|list| list.entries)
}
/// The entries a reader may see, and those a silent Node left out (#770).
pub async fn entries_counted(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
) -> Result<crate::apps::knowledge::serializers::contracts::EntryList> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		lease.lists();
		aidash_application::semantic::mutations::entries(
			&mut crate::bootstrap::semantic_entries_scope(lease),
			thread,
		)
		.await
		.map(
			|(rows, unconfirmed)| crate::apps::knowledge::serializers::contracts::EntryList {
				entries: rows.into_iter().map(Into::into).collect(),
				unconfirmed,
			},
		)
		.map_err(crate::Error::from)
	})
	.await
}
pub async fn change(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	id: Uuid,
	revision: i64,
	delete: bool,
) -> Result<Entry> {
	aidash_domain::semantic::mutations::validate_revision(revision, "invalid source revision")?;
	Lease::scoped(outside, store, actor, thread, async |lease| {
		aidash_application::semantic::mutations::change(
			&mut crate::bootstrap::semantic_entries_scope(lease),
			thread,
			id,
			revision,
			delete,
		)
		.await
		.map(Into::into)
		.map_err(crate::Error::from)
	})
	.await
}
struct NativeRetrievalPhases<'a> {
	store: &'a Store,
	thread: Uuid,
	saved: &'a crate::apps::knowledge::services::native_memory::SavedLease,
}

struct NativeRetrievalPhase<'l, 's, 'a> {
	store: &'s Store,
	lease: &'l mut Lease<'a>,
}

impl aidash_application::ports::authorization::visibility::RowOutcome
	for NativeRetrievalPhase<'_, '_, '_>
{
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
	for NativeRetrievalPhase<'_, '_, '_>
{
	async fn thread(&mut self, thread: Uuid, action: &str) -> aidash_application::Result<()> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.thread(thread, action)
			.await
	}
	async fn index(
		&mut self,
		thread: Uuid,
	) -> aidash_application::Result<aidash_domain::semantic::mutations::Index> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.index(thread)
			.await
	}
	async fn configured(
		&mut self,
		thread: Uuid,
	) -> aidash_application::Result<Option<aidash_domain::semantic::mutations::Index>> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.configured(thread)
			.await
	}
	async fn candidates(
		&mut self,
		thread: Uuid,
	) -> aidash_application::Result<Vec<aidash_domain::semantic::mutations::Entry>> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.candidates(thread)
			.await
	}
	async fn permits(
		&mut self,
		entry: &aidash_domain::semantic::mutations::Entry,
		action: &str,
	) -> aidash_application::Result<bool> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.permits(entry, action)
			.await
	}
	async fn source(
		&mut self,
		thread: Uuid,
		source: &aidash_domain::semantic::Source,
	) -> aidash_application::Result<Option<String>> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.source(thread, source)
			.await
	}
	async fn image_pointer(
		&mut self,
		thread: Uuid,
		source: &aidash_domain::semantic::Source,
	) -> aidash_application::Result<Option<serde_json::Value>> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.image_pointer(thread, source)
			.await
	}
	async fn attachment_seen(
		&mut self,
		query: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
	) -> aidash_application::Result<bool> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.attachment_seen(query)
			.await
	}
	async fn query_attachment(
		&mut self,
		thread: Uuid,
		query: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
		max_bytes: usize,
	) -> aidash_application::Result<aidash_application::ports::semantic::PlannedImage> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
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
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.prepare_embed_image(thread, config, image, run)
			.await
	}
	async fn digest(&mut self, point: Uuid) -> aidash_application::Result<String> {
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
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
		crate::bootstrap::semantic_retrieval_scope(self.store, self.lease)
			.prepare_embed(thread, config, text, run)
			.await
	}
}

impl aidash_application::ports::semantic::retrieval::SemanticRetrievalPhases
	for NativeRetrievalPhases<'_>
{
	fn read_image<'o>(
		&'o mut self,
		outside: &'o mut aidash_application::OutsideTx,
		image: &'o aidash_application::ports::semantic::PlannedImage,
	) -> futures_util::future::BoxFuture<'o, aidash_application::Result<Vec<u8>>> {
		Box::pin(
			crate::apps::workspaces::repositories::attachment_bytes::read_image(
				self.store, outside, image,
			),
		)
	}
	fn with_phase<'o>(
		&'o mut self,
		outside: &'o mut aidash_application::OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn aidash_application::ports::semantic::retrieval::SemanticRetrievalSession,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, aidash_application::Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, aidash_application::Result<()>> {
		let store = self.store;
		let thread = self.thread;
		let saved = self.saved;
		Box::pin(async move {
			outside.require_disposed("NativeRetrievalPhases::with_phase")?;
			outside.assert_current_task("NativeRetrievalPhases::with_phase");
			saved
				.scoped_boxed(outside, store, thread, move |lease, within| {
					Box::pin(async move {
						let mut phase = NativeRetrievalPhase { store, lease };
						work(&mut phase, within).await.map_err(crate::Error::from)
					})
				})
				.await
				.map_err(Into::into)
		})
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
					let saved = Lease::scoped(outside, store, actor, thread, async |lease| {
						lease.durable();
						lease.lists();
						crate::apps::knowledge::services::native_memory::SavedLease::from_scoped(
							lease,
						)
					})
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

pub async fn history_list(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
) -> Result<Vec<History>> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		aidash_application::semantic::mutations::history(
			&mut crate::bootstrap::semantic_entries_scope(lease),
			thread,
		)
		.await
		.map(|rows| rows.into_iter().map(Into::into).collect())
		.map_err(crate::Error::from)
	})
	.await
}

#[allow(clippy::too_many_arguments)]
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

use crate::authorization::access::PinnedAuthority;
use aidash_application::{
	generation::embedding::{self as generation, Origin},
	ports::semantic::embedding::EmbeddingAllowance,
};

/// The authority whose generated ancestors pay for a call. The caller's lease
/// closes before the reservation opens, and a request may stop or expire in
/// between, so the reservation decides again instead of keeping an approval.
struct Allowance {
	authority: PinnedAuthority,
	thread: Uuid,
	origin: Origin,
}

impl Allowance {
	async fn reserve(
		self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		config: &EmbeddingConfig,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> aidash_application::Result<Option<Box<dyn EmbeddingAllowance>>> {
		Ok(crate::generation::embedding::reserve_many(
			outside,
			&[&self.authority],
			store,
			self.authority.tenancy()?,
			self.thread,
			config,
			input,
			self.origin,
			false,
		)
		.await?
		.map(|receipt| Box::new(receipt) as Box<dyn EmbeddingAllowance>))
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
	allowance: Option<Allowance>,
	replacement: Option<crate::apps::knowledge::repositories::paid::Replacement>,
}

#[async_trait::async_trait]
impl aidash_application::ports::semantic::embedding::PendingEmbedding for EmbeddingCall {
	async fn embed(
		self: Box<Self>,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<Vec<f32>> {
		crate::database::held::check_released("embedding");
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
			outside,
			&store,
			replacement,
			async |outside| match allowance {
				Some(allowance) => allowance.reserve(outside, &store, &config, input).await,
				None => Ok(None),
			},
			async |outside, reserved| {
				transport.embedding.dispatch = reserved.dispatch;
				aidash_application::semantic::embedding::call_input(
					outside,
					&transport,
					&config,
					input,
					reserved.allowance,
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

/// Validate the input and its authority under the caller's lease. The call
/// reserves its allowance after the lease closes, before provider I/O; a switch
/// does so only after its paid replay and blocking checks.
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
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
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
	input.validate(config)?;
	let allowance = if let Some(access) = lease.access() {
		let approved = generation::authorize(
			&mut crate::bootstrap::generation_embedding_authority_scope(access),
			store.deployment.as_str(),
			config,
		)
		.await?;
		// Pinned after the check, so the provider is one of its approved entries.
		match approved {
			Some(_) => Some(Allowance {
				authority: access.pinned(&store.pool)?,
				thread,
				origin,
			}),
			None => None,
		}
	} else {
		None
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
