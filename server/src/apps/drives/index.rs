//! Drive-specific passages. The manifest and current authority own visibility.
use super::repository as db;
use crate::apps::knowledge::repositories::paid;
pub(crate) mod consent;
use crate::{Error, Result, apps::identity::repositories::embedding_settings, store::Store};
use aidash_application::{
	embedding::{EmbeddingRef, tenant_embedding},
	ports::EmbeddingProvider,
	provider_access::MaintenancePurpose,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::semantic::{EmbeddingConfig, EmbeddingInput, EmbeddingInputKind};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoValue, LockType, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

const CONFIRM_MICROS: u64 = 10_000_000;
/// An image is one embedding input, read whole into server memory to send it;
/// this bounds that memory per image (ADR 0146), and a larger image shows on
/// its Drive file why it is not indexed. Text and documents are read in parts
/// and have no such bound (#1168).
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);

fn embedding_key(reference: &EmbeddingRef) -> String {
	format!("{}@{}", reference.id, reference.version)
}

async fn config(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<(String, EmbeddingConfig)> {
	let reference = tenant_embedding(
		&embedding_settings::EmbeddingSettings(tokio::sync::Mutex::new(tx)),
		tenant,
	)
	.await?;
	config_for_reference(tx, tenant, &reference).await
}

async fn config_for_reference(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	reference: &EmbeddingRef,
) -> Result<(String, EmbeddingConfig)> {
	Ok((
		embedding_key(reference),
		embedding_settings::embedding_config(tx, tenant, reference).await?,
	))
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[schemars(rename = "DriveIndexConfirmation")]
pub struct Request {
	pub id: Uuid,
	pub version: i64,
	pub estimated_micros: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Pending {
	requester: String,
	id: Uuid,
	tenant: String,
	drive_id: Uuid,
	version: i64,
	state: String,
	attempts: i64,
}

/// One Drive file's index state under the Tenant's current embedding model:
/// `indexed`, `waiting` or `not_indexed`, with the reason (#1168).
#[derive(Debug, Serialize, JsonSchema)]
#[schemars(rename = "DriveFileIndexState")]
pub struct FileIndexState {
	pub path: String,
	pub state: String,
	pub reason: Option<String>,
}

/// The index states of these files; none while the Tenant has no embedding model.
pub(super) async fn file_states(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	files: &[aidash_domain::drive::File],
) -> Result<Vec<FileIndexState>> {
	if files.is_empty() {
		return Ok(Vec::new());
	}
	let Ok((key, _)) = config(tx, tenant).await else {
		return Ok(Vec::new());
	};
	#[derive(Deserialize)]
	struct Row {
		digest: String,
		state: String,
		reason: Option<String>,
	}
	let query = db::select("drive_index_files", tenant)
		.and_where(db::col("embedding_key").eq(Expr::value(&key)))
		.and_where(db::col("digest").is_in(files.iter().map(|file| file.digest.clone())))
		.to_owned();
	let rows: std::collections::BTreeMap<String, Row> = db::rows::<Row>(tx, &query)
		.await?
		.into_iter()
		.map(|row| (row.digest.clone(), row))
		.collect();
	Ok(files
		.iter()
		.filter_map(|file| {
			rows.get(&file.digest).map(|row| FileIndexState {
				path: file.path.clone(),
				state: row.state.clone(),
				reason: row.reason.clone(),
			})
		})
		.collect())
}

pub(super) async fn confirmations(
	tx: &mut dyn TransactionExecutor,
	drive: Uuid,
	grant: &db::Grant,
) -> Result<Vec<Request>> {
	let mut query = db::select("drive_index_requests", &grant.tenant);
	query
		.and_where(db::col("drive_id").eq(Expr::value(drive)))
		.and_where(db::col("requester").eq(Expr::value(&grant.person)))
		.and_where(db::col("state").eq(Expr::value("awaiting_confirmation")));
	db::rows(tx, &query).await
}

pub(super) async fn confirm(
	tx: &mut dyn TransactionExecutor,
	drive: Uuid,
	grant: &db::Grant,
	id: Uuid,
) -> Result<()> {
	if !confirmations(tx, drive, grant)
		.await?
		.iter()
		.any(|request| request.id == id)
	{
		return Err(Error::NotFound("index confirmation not found".into()));
	}
	db::update(
		tx,
		"drive_index_requests",
		&grant.tenant,
		id,
		[("state", Expr::value("confirmed").into())],
	)
	.await
}

pub(super) async fn tick(store: &Store) -> Result<()> {
	let queue = Query::select()
		.expr(Expr::cust("*"))
		.from(Alias::new("drive_index_requests"))
		.and_where(db::col("state").is_in(["pending", "confirmed"]))
		// The queue spans Tenants. Requests are served in creation order (time-ordered ids), and
		// one that fails waits out its own backoff, so a Tenant without an embedding model cannot
		// hold back another Tenant's requests.
		.and_where(db::due())
		.order_by(Alias::new("id"), Order::Asc)
		.limit(16)
		.to_owned();
	let requests = store
		.pool
		.atomic(&MAINTENANCE, async |tx| {
			db::rows::<Pending>(tx, &queue).await
		})
		.await?;
	for request in requests {
		if let Err(error) = process(store, &request).await {
			tracing::warn!(request = %request.id, %error, "Drive indexing will retry");
			let deferred = defer(store, &request).await;
			if let Err(error) = deferred {
				tracing::warn!(request = %request.id, %error, "Drive indexing retry not recorded");
			}
		}
	}
	rebuild_pending(store).await
}

async fn defer(store: &Store, request: &Pending) -> Result<()> {
	let scope = TenancyScope::tenant(&request.tenant)?;
	store
		.pool
		.atomic(&scope, async |tx| {
			db::defer(
				tx,
				"drive_index_requests",
				&request.tenant,
				request.id,
				request.attempts,
			)
			.await
		})
		.await
}

/// Lock the request and the Tenant's active embedding generation for one
/// step. `None` when another worker settled the request meanwhile.
async fn lock_request(
	store: &Store,
	pending: &Pending,
) -> Result<Option<crate::database::native::Transaction>> {
	let tenant = &pending.tenant;
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.pool.begin(&scope).await?;
	if lock_request_in(tx.as_mut(), pending).await? {
		Ok(Some(tx))
	} else {
		Ok(None)
	}
}

async fn lock_request_in(tx: &mut dyn TransactionExecutor, pending: &Pending) -> Result<bool> {
	let tenant = &pending.tenant;
	// Serialize the active generation with Tenant embedding promotion.
	let tenant_fence = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("tenants"))
		.and_where(db::col("name").eq(Expr::value(tenant)))
		.lock(LockType::Share)
		.to_owned();
	let (sql, values) = tenant_fence.build(PostgresQueryBuilder);
	tx.fetch_optional(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?;
	let request = db::select("drive_index_requests", tenant)
		.and_where(db::col("id").eq(Expr::value(pending.id)))
		.and_where(db::col("state").eq(Expr::value(&pending.state)))
		.lock(LockType::Update)
		.to_owned();
	if db::rows::<Pending>(tx, &request).await?.is_empty() {
		return Ok(false);
	}
	Ok(true)
}

async fn process(store: &Store, pending: &Pending) -> Result<()> {
	let Some(mut access) = consent::requester(store, pending).await? else {
		return Ok(());
	};
	let held = paid::blocked(
		access.tx.as_mut(),
		&pending.tenant,
		paid::Build::Drive(pending.id),
	)
	.await;
	if access.finish(held).await? {
		// Check authority periodically even while held, without taking a queue
		// slot from independent requests or preparing any document.
		let Some(mut tx) = lock_request(store, pending).await? else {
			return Ok(());
		};
		if paid::blocked(tx.as_mut(), &pending.tenant, paid::Build::Drive(pending.id)).await? {
			db::update(
				tx.as_mut(),
				"drive_index_requests",
				&pending.tenant,
				pending.id,
				[(
					"retry_at",
					Expr::value(chrono::Utc::now() + chrono::Duration::seconds(30)).into(),
				)],
			)
			.await?;
		}
		return tx.commit().await;
	}
	let tenant = &pending.tenant;
	// First find what this version adds that has no passages yet. Documents are
	// then extracted on the Runner with no transaction open, since a book can
	// take minutes (#1168 decision 7); the second step embeds them.
	let Some(mut tx) = lock_request(store, pending).await? else {
		return Ok(());
	};
	let (key, embedding) = config(tx.as_mut(), tenant).await?;
	let query = db::select("drive_entries", tenant)
		.order_by(Alias::new("id"), Order::Asc)
		.and_where(db::col("drive_id").eq(Expr::value(pending.drive_id)))
		.and_where(db::col("added_in_version").eq(Expr::value(pending.version)))
		.and_where(db::col("indexed").eq(true))
		.and_where(db::col("removed_in_version").is_null())
		.to_owned();
	let entries = db::rows::<db::Entry>(tx.as_mut(), &query).await?;
	let mut missing = Vec::new();
	let mut seen = BTreeSet::new();
	for entry in entries {
		if !seen.insert(entry.file.digest.clone()) {
			continue;
		}
		if passages(tx.as_mut(), tenant, &entry.file.digest, &key)
			.await?
			.is_empty()
		{
			missing.push(entry);
		}
	}
	tx.commit().await?;
	let prepared = prepare_all(store, tenant, &key, missing, &embedding).await?;
	let result = index_prepared(store, pending, &key, &embedding, &prepared).await;
	release_all(store, tenant, &prepared).await;
	result
}

/// Embed what [`prepare_all`] found, unless the estimate asks the requester to
/// confirm first. The publication pass can only read durable receipts.
/// Text is streamed in parts, so no document is held whole.
async fn index_prepared(
	store: &Store,
	pending: &Pending,
	key: &str,
	embedding: &EmbeddingConfig,
	prepared: &[Prepared],
) -> Result<()> {
	let tenant = &pending.tenant;
	// Apply the built-in memory rate to what the provider will actually see.
	// Compressed documents can yield far more input tokens than their blob size.
	let estimate = if pending.state == "pending" {
		estimate_indexing(store, tenant, prepared).await?
	} else {
		0
	};
	let Some(mut tx) = lock_request(store, pending).await? else {
		return Ok(());
	};
	if config(tx.as_mut(), tenant).await?.0 != key
		|| paid::blocked(tx.as_mut(), tenant, paid::Build::Drive(pending.id)).await?
	{
		return Ok(());
	}
	if estimate > CONFIRM_MICROS {
		db::update(
			tx.as_mut(),
			"drive_index_requests",
			tenant,
			pending.id,
			[
				("state", Expr::value("awaiting_confirmation").into()),
				(
					"estimated_micros",
					Expr::value(i64::try_from(estimate).unwrap_or(i64::MAX)).into(),
				),
			],
		)
		.await?;
		tx.commit().await?;
		return Ok(());
	}
	tx.commit().await?;
	let work = IndexWork::Personal(pending);
	populate(store, None, tenant, key, embedding, prepared, work).await?;
	// Authority may have changed between the last paid call and publication.
	let Some(mut access) = consent::requester(store, pending).await? else {
		return Ok(());
	};
	let result = async {
		let tx = access.tx.as_mut();
		if !lock_request_in(tx, pending).await? {
			return Ok(());
		}
		if config(tx, tenant).await?.0 != key || paid::blocked(tx, tenant, work.build()).await? {
			return Ok(());
		}
		populate(store, Some(tx), tenant, key, embedding, prepared, work).await?;
		db::update(
			tx,
			"drive_index_requests",
			tenant,
			pending.id,
			[
				("state", Expr::value("ready").into()),
				("attempts", Expr::value(0_i64).into()),
				("retry_at", Expr::cust("NULL").into()),
			],
		)
		.await
	}
	.await;
	access.finish(result).await
}

async fn estimate_indexing(store: &Store, tenant: &str, prepared: &[Prepared]) -> Result<u64> {
	let mut tokens = 0_u64;
	for item in prepared {
		match &item.body {
			Body::Image(bytes) => {
				let input = EmbeddingInput::Image {
					media_type: &item.entry.file.media_type,
					bytes,
				};
				tokens = tokens.saturating_add(input.reservation_amount()? as u64);
			}
			Body::Text(source) => {
				let mut counter = Passages::counting();
				stream(store, tenant, source, &mut counter).await?;
				tokens = tokens.saturating_add(counter.tokens);
			}
			Body::Skip(_) => {}
		}
	}
	let rate = aidash_domain::memory::Rate {
		input_per_million: 1_000_000,
		output_per_million: 0,
	};
	Ok(rate.charge(tokens, 0)?)
}

#[derive(Clone, Copy)]
enum IndexWork<'a> {
	Personal(&'a Pending),
	Switch(i64),
}

impl IndexWork<'_> {
	fn build(self) -> paid::Build {
		match self {
			Self::Personal(request) => paid::Build::Drive(request.id),
			Self::Switch(revision) => paid::Build::Switch(revision),
		}
	}
}

/// The first pass can buy and save vectors. The second can only adopt
/// receipts matching the exact input, model, extraction and passage ordinal.
async fn populate(
	store: &Store,
	mut publication: Option<&mut dyn TransactionExecutor>,
	tenant: &str,
	key: &str,
	embedding: &EmbeddingConfig,
	prepared: &[Prepared],
	work: IndexWork<'_>,
) -> Result<()> {
	let transport = crate::bootstrap::admitted_semantic_transport(
		store,
		None,
		tenant.to_owned(),
		Some(MaintenancePurpose::MemoryIndexing),
	);
	for item in prepared {
		let file = &item.entry.file;
		let mut operation = Embedding {
			store,
			work,
			transport: &transport,
			config: embedding,
			tenant,
			entry: &item.entry,
			key,
			publication: publication
				.as_mut()
				.map(|tx| &mut **tx as &mut dyn TransactionExecutor),
		};
		match &item.body {
			Body::Skip(reason) => {
				if let Some(tx) = operation.publication {
					record(tx, tenant, &file.digest, key, 0, None, vec![]).await?;
					record_state(tx, tenant, &file.digest, key, "not_indexed", Some(reason))
						.await?;
				}
			}
			Body::Image(bytes) => {
				let input = EmbeddingInput::Image {
					media_type: &file.media_type,
					bytes,
				};
				let vector = operation.vector(0, &file.digest, input).await?;
				if let Some(tx) = operation.publication {
					record(tx, tenant, &file.digest, key, 0, None, vector).await?;
					record_state(tx, tenant, &file.digest, key, "indexed", None).await?;
				}
			}
			Body::Text(source) => {
				let mut embedder = Passages {
					embedding: Some(operation),
					..Passages::counting()
				};
				stream(store, tenant, source, &mut embedder).await?;
				if let Some(tx) = embedder.embedding.and_then(|op| op.publication) {
					if embedder.ordinal == 0 {
						record(tx, tenant, &file.digest, key, 0, None, vec![]).await?;
					}
					record_state(tx, tenant, &file.digest, key, "indexed", None).await?;
				}
			}
		}
	}
	Ok(())
}

/// Record why a Drive file's content is or is not indexed under `key`; the
/// Drive shows it on the file (#1168).
async fn record_state(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	digest: &str,
	key: &str,
	state: &str,
	reason: Option<&str>,
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new("drive_index_files"))
		.columns(["id", "tenant", "digest", "embedding_key", "state", "reason"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			Uuid::new_v4().into(),
			tenant.into(),
			digest.into(),
			key.into(),
			state.into(),
			reason.map(str::to_owned).into_value(),
		])
		.on_conflict(
			OnConflict::columns(["tenant", "digest", "embedding_key"].map(Alias::new))
				.update_columns(["state", "reason"].map(Alias::new))
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?;
	Ok(())
}

/// Record `state` for each of `entries` in its own transaction.
async fn record_states(
	store: &Store,
	tenant: &str,
	key: &str,
	entries: &[&db::Entry],
	state: &str,
	reason: &str,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.pool.begin(&scope).await?;
	for entry in entries {
		record_state(
			tx.as_mut(),
			tenant,
			&entry.file.digest,
			key,
			state,
			Some(reason),
		)
		.await?;
	}
	tx.commit().await?;
	Ok(())
}

fn entries_for_pending(tenant: &str, key: &str, limit: u64) -> reinhardt::query::SelectStatement {
	let entry = |name: &str| Expr::col((Alias::new("drive_entries"), Alias::new(name)));
	let ready = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("drive_index_requests"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("drive_id").eq(entry("drive_id")))
		.and_where(db::col("version").eq(entry("added_in_version")))
		.and_where(db::col("state").eq(Expr::value("ready")))
		.to_owned();
	let exists = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("drive_passages"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("digest").eq(entry("digest")))
		.and_where(db::col("embedding_key").eq(Expr::value(key)))
		.to_owned();
	db::select("drive_entries", tenant)
		.and_where(db::col("removed_in_version").is_null())
		.and_where(db::col("indexed").eq(true))
		.and_where(Expr::exists(ready))
		.and_where(Expr::not_exists(exists))
		.distinct_on([Alias::new("digest")])
		.order_by(Alias::new("digest"), Order::Asc)
		.limit(limit)
		.to_owned()
}

/// Whether ready Drive publications have been indexed with the pending Tenant model.
pub(crate) async fn reembedding_ready(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	pending: &EmbeddingRef,
) -> Result<bool> {
	Ok(
		db::rows::<db::Entry>(tx, &entries_for_pending(tenant, &embedding_key(pending), 1))
			.await?
			.is_empty(),
	)
}

async fn rebuild_pending(store: &Store) -> Result<()> {
	#[derive(Deserialize)]
	struct Generation {
		revision: i64,
		tenant: String,
		pending: EmbeddingRef,
	}
	let mut tx = store.pool.begin(&MAINTENANCE).await?;
	let query = Query::select()
		.columns(["tenant", "pending", "revision"].map(Alias::new))
		.from(Alias::new("tenant_embedding_settings"))
		.and_where(db::col("pending").is_not_null())
		.to_owned();
	let generations = db::rows::<Generation>(tx.as_mut(), &query).await?;
	tx.commit().await?;
	for generation in generations {
		let result = rebuild_generation(
			store,
			&generation.tenant,
			&generation.pending,
			generation.revision,
		)
		.await;
		if let Err(error) = result {
			tracing::warn!(tenant = %generation.tenant, %error, "Drive re-embedding will retry");
		}
	}
	Ok(())
}

/// The Tenant's settings row, locked, while `reference` is still the pending
/// generation; `None` once another generation replaced it.
async fn lock_pending(
	store: &Store,
	tenant: &str,
	reference: &EmbeddingRef,
	revision: i64,
) -> Result<Option<crate::database::native::Transaction>> {
	let mut tx = store.pool.begin(&TenancyScope::tenant(tenant)?).await?;
	let settings = db::select("tenant_embedding_settings", tenant)
		.and_where(db::col("revision").eq(revision))
		.lock(LockType::Update)
		.to_owned();
	#[derive(Deserialize)]
	struct PendingSetting {
		pending: Option<EmbeddingRef>,
	}
	let current = db::rows::<PendingSetting>(tx.as_mut(), &settings)
		.await?
		.pop()
		.and_then(|row| row.pending);
	if current.as_ref() != Some(reference)
		|| paid::blocked(tx.as_mut(), tenant, paid::Build::Switch(revision)).await?
	{
		return Ok(None);
	}
	Ok(Some(tx))
}

async fn rebuild_generation(
	store: &Store,
	tenant: &str,
	reference: &EmbeddingRef,
	revision: i64,
) -> Result<()> {
	let Some(mut tx) = lock_pending(store, tenant, reference, revision).await? else {
		return Ok(());
	};
	let (key, embedding) = config_for_reference(tx.as_mut(), tenant, reference).await?;
	let missing =
		db::rows::<db::Entry>(tx.as_mut(), &entries_for_pending(tenant, &key, 16)).await?;
	tx.commit().await?;
	// Documents are extracted on the Runner with no transaction open (#1168).
	let prepared = prepare_all(store, tenant, &key, missing, &embedding).await?;
	let result = async {
		let work = IndexWork::Switch(revision);
		populate(store, None, tenant, &key, &embedding, &prepared, work).await?;
		let Some(mut tx) = lock_pending(store, tenant, reference, revision).await? else {
			return Ok(());
		};
		populate(
			store,
			Some(tx.as_mut()),
			tenant,
			&key,
			&embedding,
			&prepared,
			work,
		)
		.await?;
		tx.commit().await?;
		Ok(())
	}
	.await;
	release_all(store, tenant, &prepared).await;
	result
}

#[derive(Deserialize)]
struct Passage {
	start_line: Option<i64>,
	end_line: Option<i64>,
	body: Option<String>,
	vector: Vec<f32>,
}

async fn passages(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	digest: &str,
	key: &str,
) -> Result<Vec<Passage>> {
	let query = db::select("drive_passages", tenant)
		.and_where(db::col("digest").eq(Expr::value(digest)))
		.and_where(db::col("embedding_key").eq(Expr::value(key)))
		.order_by(Alias::new("ordinal"), Order::Asc)
		.to_owned();
	db::rows(tx, &query).await
}

/// What indexing does with one entry's content.
enum Body {
	/// Text read in parts, never whole.
	Text(TextSource),
	Image(Vec<u8>),
	/// Not indexed; the reason is shown on the Drive file.
	Skip(String),
}

enum TextSource {
	/// A Drive text file in the Tenant's blob store.
	Blob { digest: String, size: u64 },
	/// A document's extracted text, held on the Runner until released.
	Held(Box<aidash_application::capabilities::extraction::Held>),
}

struct Prepared {
	entry: db::Entry,
	body: Body,
}

struct Embedding<'a> {
	store: &'a Store,
	work: IndexWork<'a>,
	publication: Option<&'a mut dyn TransactionExecutor>,
	transport: &'a crate::apps::knowledge::repositories::postgres_vector::Transport,
	config: &'a EmbeddingConfig,
	tenant: &'a str,
	entry: &'a db::Entry,
	key: &'a str,
}

impl Embedding<'_> {
	async fn vector(
		&mut self,
		ordinal: i64,
		digest: &str,
		input: EmbeddingInput<'_>,
	) -> Result<Vec<f32>> {
		let portion =
			paid::Portion::drive(self.key, self.entry.id, &self.entry.file, ordinal, digest);
		if let Some(tx) = &mut self.publication {
			return paid::receipt(&mut **tx, self.tenant, &portion).await;
		}
		let config = self.config;
		let work = self.work;
		let store = self.store;
		let mut transport = self.transport.clone();
		paid::run(
			store,
			self.tenant,
			work.build(),
			portion,
			|dispatch| async move {
				// Keep the policy lease for this send only. Never hold it over
				// the remaining files, a lost reply or a person's decision.
				let access = if let IndexWork::Personal(request) = work {
					let Some(access) = consent::requester(store, request).await? else {
						return Err(aidash_application::Error::Forbidden);
					};
					Some(access)
				} else {
					None
				};
				transport.embedding.dispatch = Some(dispatch);
				let result = transport
					.embed(config, input)
					.await
					.map(|reply| reply.vector);
				match access {
					Some(access) => access
						.finish(result.map_err(Error::from))
						.await
						.map_err(Into::into),
					None => result,
				}
			},
		)
		.await
		.map_err(Into::into)
	}
}

/// Turns text arriving in parts into passages: counts their tokens, or embeds
/// and records each one as it completes.
struct Passages<'a> {
	stream: Option<aidash_application::drive::PassageStream>,
	embedding: Option<Embedding<'a>>,
	tokens: u64,
	ordinal: i64,
}

impl Passages<'_> {
	fn counting() -> Self {
		Self {
			stream: Some(aidash_application::drive::PassageStream::new()),
			embedding: None,
			tokens: 0,
			ordinal: 0,
		}
	}

	async fn take(&mut self, passages: Vec<aidash_application::drive::OwnedPassage>) -> Result<()> {
		for passage in passages {
			if passage.text.trim().is_empty() {
				continue;
			}
			let input = EmbeddingInput::Text(&passage.text);
			match &mut self.embedding {
				None => {
					self.tokens = self
						.tokens
						.saturating_add(input.reservation_amount()? as u64);
				}
				Some(embedding) => {
					let input_digest =
						aidash_domain::semantic::indexing::content_digest(&passage.text);
					let vector = embedding.vector(self.ordinal, &input_digest, input).await?;
					if let Some(tx) = &mut embedding.publication {
						record_passage(
							&mut **tx,
							embedding.tenant,
							&embedding.entry.file.digest,
							embedding.key,
							self.ordinal,
							&passage,
							vector,
						)
						.await?;
					}
				}
			}
			self.ordinal += 1;
		}
		Ok(())
	}

	async fn push(&mut self, part: &[u8]) -> Result<()> {
		let passages = self
			.stream
			.as_mut()
			.ok_or_else(|| Error::Conflict("passages already finished".into()))?
			.push(part);
		self.take(passages).await
	}

	async fn close(&mut self) -> Result<()> {
		let passages = self
			.stream
			.take()
			.map(|stream| stream.finish())
			.unwrap_or_default();
		self.take(passages).await
	}
}

#[async_trait::async_trait]
impl aidash_application::capabilities::extraction::OutputSink for Passages<'_> {
	async fn begin(&mut self, _: u64) -> aidash_application::Result<()> {
		Ok(())
	}
	async fn write(&mut self, bytes: &[u8]) -> aidash_application::Result<()> {
		self.push(bytes).await.map_err(Into::into)
	}
	async fn finish(&mut self, _: &str) -> aidash_application::Result<()> {
		self.close().await.map_err(Into::into)
	}
}

/// Stream `source` into `passages` in parts.
async fn stream(
	store: &Store,
	tenant: &str,
	source: &TextSource,
	passages: &mut Passages<'_>,
) -> Result<()> {
	use crate::apps::execution::capabilities::services::extraction;
	match source {
		TextSource::Held(held) => extraction::stream_text(store, tenant, held, passages).await,
		TextSource::Blob { digest, size } => {
			use aidash_application::capabilities::extraction::OriginalSource as _;
			let mut source = extraction::BlobSource::new(store, tenant, digest, *size).await?;
			let mut offset = 0;
			while offset < *size {
				let part = source.read_part(offset).await?;
				if part.is_empty() {
					return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
				}
				offset += part.len() as u64;
				passages.push(&part).await?;
			}
			passages.close().await
		}
	}
}

async fn record_passage(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	digest: &str,
	key: &str,
	ordinal: i64,
	passage: &aidash_application::drive::OwnedPassage,
	vector: Vec<f32>,
) -> Result<()> {
	record(
		tx,
		tenant,
		digest,
		key,
		ordinal,
		Some((
			passage.start_line as i64,
			passage.end_line as i64,
			passage.text.as_str(),
		)),
		vector,
	)
	.await
}

async fn record(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	digest: &str,
	key: &str,
	ordinal: i64,
	content: Option<(i64, i64, &str)>,
	vector: Vec<f32>,
) -> Result<()> {
	let (start, end, text) = match content {
		Some((start, end, text)) => (Some(start), Some(end), Some(text.to_owned())),
		None => (None, None, None),
	};
	let (sql, values) = Query::insert()
		.into_table(Alias::new("drive_passages"))
		.columns(
			[
				"id",
				"tenant",
				"digest",
				"embedding_key",
				"ordinal",
				"start_line",
				"end_line",
				"body",
				"vector",
			]
			.map(Alias::new),
		)
		.values_panic::<_, reinhardt::query::Value>([
			Uuid::new_v4().into(),
			tenant.into(),
			digest.into(),
			key.into(),
			ordinal.into(),
			start.into_value(),
			end.into_value(),
			text.into_value(),
			serde_json::to_value(vector)?.into(),
		])
		.on_conflict(
			OnConflict::columns(["tenant", "digest", "embedding_key", "ordinal"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?;
	Ok(())
}

fn supported(media: &str, file: &str) -> bool {
	media.starts_with("text/")
		|| media.starts_with("image/")
		|| media == "application/pdf"
		|| matches!(
			file.rsplit('.').next(),
			Some(
				"json"
					| "rs" | "py" | "ts"
					| "tsx" | "js" | "jsx"
					| "toml" | "yaml"
					| "yml" | "sh" | "sql"
					| "xml" | "docx"
					| "xlsx" | "pptx"
			)
		)
}

/// What indexing does with each entry, found with no transaction open
/// (#1168). A batch with documents first checks that an admitted Runner can
/// take them; if not, each document shows that it waits for a Runner and why,
/// and the batch fails and is retried, so nothing is recorded as indexed
/// without its text.
async fn prepare_all(
	store: &Store,
	tenant: &str,
	key: &str,
	missing: Vec<db::Entry>,
	embedding: &EmbeddingConfig,
) -> Result<Vec<Prepared>> {
	let documents: Vec<_> = missing
		.iter()
		.filter(|entry| document(&entry.file.media_type, &entry.file.path))
		.collect();
	if !documents.is_empty()
		&& let Err(error) =
			crate::apps::execution::capabilities::services::extraction::ready(store).await
	{
		let reason = format!("waiting for a Runner to extract it: {error}");
		record_states(store, tenant, key, &documents, "waiting", &reason).await?;
		return Err(error);
	}
	let mut prepared = Vec::with_capacity(missing.len());
	for entry in missing {
		match prepare(store, tenant, &entry, embedding).await {
			Ok(body) => prepared.push(Prepared { entry, body }),
			Err(error) => {
				release_all(store, tenant, &prepared).await;
				if let Some(reason) = waiting(&error) {
					record_states(store, tenant, key, &[&entry], "waiting", &reason).await?;
				}
				return Err(error);
			}
		}
	}
	Ok(prepared)
}

/// A refusal that clears up on its own, such as a full Runner volume; the file
/// shows it and the batch retries.
fn waiting(error: &Error) -> Option<String> {
	let clears_up = |reason: &str| {
		reason.contains("runner_disk_full") || reason.starts_with("RUNTIME_UNAVAILABLE")
	};
	match error {
		Error::Conflict(reason) | Error::Internal(reason) | Error::Unavailable(reason)
			if clears_up(reason) =>
		{
			Some(format!("waiting for a Runner to extract it: {reason}"))
		}
		Error::Upstream(failure) if clears_up(&failure.to_string()) => {
			Some(format!("waiting for a Runner to extract it: {failure}"))
		}
		Error::Runner(refusal)
			if refusal.code
				== aidash_application::ports::capabilities::execution_pod::ExecutionPodErrorCode::RunnerDiskFull =>
		{
			Some(format!("waiting for a Runner to extract it: {refusal}"))
		}
		_ => None,
	}
}

async fn release_all(store: &Store, tenant: &str, prepared: &[Prepared]) {
	for item in prepared {
		if let Body::Text(TextSource::Held(held)) = &item.body {
			crate::apps::execution::capabilities::services::extraction::release(
				store, tenant, held,
			)
			.await;
		}
	}
}

/// Whether the Runner extractor reads this file (#1168 decision 7): PDF and
/// Office documents, which the server never parses itself.
fn document(media: &str, file: &str) -> bool {
	media == "application/pdf" || matches!(file.rsplit('.').next(), Some("docx" | "xlsx" | "pptx"))
}

async fn prepare(
	store: &Store,
	tenant: &str,
	entry: &db::Entry,
	config: &EmbeddingConfig,
) -> Result<Body> {
	let file = &entry.file;
	if !supported(&file.media_type, &file.path) {
		return Ok(Body::Skip("this type of file is not indexed".into()));
	}
	if document(&file.media_type, &file.path) {
		use crate::apps::execution::capabilities::services::extraction;
		let mut source =
			extraction::BlobSource::new(store, tenant, &file.digest, file.size as u64).await?;
		let held = extraction::extract_held(store, tenant, &mut source).await?;
		let state = held.extracted.summary.state.clone();
		return Ok(if held.text_bytes().is_some() {
			Body::Text(TextSource::Held(Box::new(held)))
		} else {
			extraction::release(store, tenant, &held).await;
			Body::Skip(format!("its text could not be extracted: {state}"))
		});
	}
	if file.media_type.starts_with("image/") {
		if !config.inputs.contains(&EmbeddingInputKind::Image) {
			return Ok(Body::Skip(
				"the Tenant's embedding model does not take images".into(),
			));
		}
		// An image is one embedding input, read whole to send it.
		if file.size as u64 > MAX_IMAGE_BYTES {
			return Ok(Body::Skip(format!(
				"an image over {MAX_IMAGE_BYTES} bytes is not indexed: it is sent to the embedding model whole"
			)));
		}
		let digest = file
			.digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let blobs = store.capabilities.blob_store().await?;
		let mut reader = blobs
			.get(tenant, digest, None)
			.await?
			.ok_or_else(|| Error::NotFound("Drive content missing".into()))?;
		let mut bytes = Vec::new();
		reader.read_to_end(&mut bytes).await?;
		return Ok(Body::Image(bytes));
	}
	// Only UTF-8 text is embedded; another encoding would turn into
	// replacement characters, so its file says it is not indexed instead.
	if !utf8_text(store, tenant, file).await? {
		return Ok(Body::Skip(
			"it is not UTF-8 text, so its passages could not be read".into(),
		));
	}
	Ok(Body::Text(TextSource::Blob {
		digest: file.digest.clone(),
		size: file.size as u64,
	}))
}

/// Whether a Drive text file is UTF-8 without NUL, read in parts.
async fn utf8_text(store: &Store, tenant: &str, file: &aidash_domain::drive::File) -> Result<bool> {
	use aidash_application::capabilities::extraction::OriginalSource as _;
	use aidash_domain::capabilities::references::lifecycle::{Readability, ReadabilityCheck};
	let mut source = crate::apps::execution::capabilities::services::extraction::BlobSource::new(
		store,
		tenant,
		&file.digest,
		file.size as u64,
	)
	.await?;
	let mut check = ReadabilityCheck::default();
	let mut offset = 0;
	while offset < file.size as u64 {
		let part = source.read_part(offset).await?;
		if part.is_empty() {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		offset += part.len() as u64;
		if check.feed(&part).is_some() {
			break;
		}
	}
	Ok(check.finish() == Readability::Text)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Search {
	pub query: String,
	pub node: Option<String>,
	pub limit: Option<usize>,
}

#[derive(Serialize)]
struct Hit {
	#[serde(skip)]
	entry: Uuid,
	node: String,
	path: String,
	version: i64,
	digest: String,
	start_line: Option<i64>,
	end_line: Option<i64>,
	text: Option<String>,
	score: f32,
}

pub(super) async fn search(
	store: &Store,
	access: &mut crate::authorization::access::Access,
	run: &aidash_domain::Run,
	input: Search,
) -> Result<serde_json::Value> {
	let limit = input.limit.unwrap_or(20);
	if input.query.len() > 4096 || input.query.trim().is_empty() || !(1..=100).contains(&limit) {
		return Err(Error::Invalid("invalid Drive search query or limit".into()));
	}
	let tenant = access.identity.tenant.clone();
	let mut query = db::select("drives", &tenant);
	if let Some(node) = &input.node {
		let node = store.deployment.parse_tool_node(node)?;
		query.and_where(db::col("node").eq(Expr::value(node.into_string())));
	}
	let drives = db::rows::<db::Drive>(access.tx.as_mut(), &query).await?;
	// Name and path search remains available when semantic search cannot run;
	// the result says why (#1476).
	let (embedding, semantic) = match config(access.tx.as_mut(), &tenant).await {
		Ok((key, config)) => match query_vector(store, access, run, &config, &input.query).await {
			Ok(vector) => (
				Some((key, vector)),
				serde_json::json!({"state": "available"}),
			),
			Err(Error::ProviderUnbound { .. }) => (None, unavailable("embedding_provider_unbound")),
			Err(error) => return Err(error),
		},
		Err(Error::NotFound(_)) => (None, unavailable("embedding_not_configured")),
		Err(error) => return Err(error),
	};
	let query_lower = input.query.to_lowercase();
	let mut hits = Vec::new();
	for drive in drives {
		let node = aidash_domain::nodes::NodeName::parse(&drive.node)?;
		let grant = match db::grant(access, &node).await {
			Ok(grant) if grant.authority().reads(drive.closed, "") => grant,
			Ok(_) | Err(Error::NotFound(_) | Error::Forbidden) => continue,
			Err(error) => return Err(error),
		};
		let mut query = db::snapshot(&drive, &tenant, drive.head)?;
		db::readable(&mut query, &grant);
		{
			let entry = |name: &str| Expr::col((Alias::new("drive_entries"), Alias::new(name)));
			let approved = Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new("drive_index_requests"))
				.and_where(db::col("tenant").eq(Expr::value(&tenant)))
				.and_where(db::col("drive_id").eq(entry("drive_id")))
				.and_where(db::col("version").eq(entry("added_in_version")))
				.and_where(db::col("state").eq(Expr::value("ready")))
				.to_owned();
			query
				.and_where(db::col("indexed").eq(true))
				.and_where(Expr::exists(approved));
		}

		let mut readable = std::collections::BTreeMap::new();
		for entry in db::rows::<db::Entry>(access.tx.as_mut(), &query).await? {
			let file = entry.file;
			let version = file.added_in_version;
			if let std::collections::btree_map::Entry::Vacant(slot) = readable.entry(version) {
				slot.insert(db::producer_readable(access, &tenant, drive.id, version).await?);
			}
			if !readable[&version] {
				continue;
			}
			let hit = |score, start_line, end_line, text| Hit {
				entry: entry.id,
				node: drive.node.clone(),
				path: file.path.clone(),
				version: file.added_in_version,
				digest: file.digest.clone(),
				score,
				start_line,
				end_line,
				text,
			};
			let name_match = file.path.to_lowercase().contains(&query_lower);
			if name_match {
				hits.push(hit(1.0, None, None, None));
			}
			if let Some((key, vector)) = &embedding {
				for passage in passages(access.tx.as_mut(), &tenant, &file.digest, key).await? {
					if let Some(score) =
						cosine(vector, &passage.vector).filter(|score| *score > 0.0)
					{
						hits.push(hit(
							score,
							passage.start_line,
							passage.end_line,
							passage.body,
						));
					}
				}
			}
		}
	}
	hits.sort_by(|left, right| {
		right
			.score
			.total_cmp(&left.score)
			.then_with(|| left.path.cmp(&right.path))
	});
	hits.truncate(limit);
	db::record_reads(access, run, hits.iter().map(|hit| hit.entry)).await?;
	Ok(serde_json::json!({"matches": hits, "semantic": semantic}))
}

async fn query_vector(
	store: &Store,
	access: &mut crate::authorization::access::Access,
	run: &aidash_domain::Run,
	config: &EmbeddingConfig,
	query: &str,
) -> Result<Vec<f32>> {
	use crate::apps::identity::repositories::provider_credentials::pinned_credential_id;

	// Embedding reserves a generated Agent's call allowance before provider I/O.
	if let Some(provider) = &config.provider_credential
		&& pinned_credential_id(
			access.tx.as_mut(),
			&access.identity.tenant,
			run.id,
			provider,
		)
		.await?
		.is_none()
	{
		return Err(Error::ProviderUnbound {
			provider: provider.clone(),
		});
	}
	crate::semantic::service::embed(
		store,
		&mut crate::semantic::service::Lease::Inherited(access),
		run.thread_id,
		config,
		query,
		aidash_domain::generation::embedding::Origin::Query(Some(run.id)),
	)
	.await
}

fn unavailable(reason: &str) -> serde_json::Value {
	serde_json::json!({"state": "unavailable", "reason": reason})
}

fn cosine(left: &[f32], right: &[f32]) -> Option<f32> {
	if left.len() != right.len() || left.is_empty() {
		return None;
	}
	let (dot, l2, r2) = left
		.iter()
		.zip(right)
		.fold((0.0, 0.0, 0.0), |(dot, l2, r2), (l, r)| {
			(dot + l * r, l2 + l * l, r2 + r * r)
		});
	let score: f32 = dot / (l2 * r2).sqrt();
	score.is_finite().then_some(score)
}

/// Read a bounded textual publication after the caller resolved the exact
/// manifest entry. The Drive and Runner adapters verify the bytes in transit.
pub(crate) async fn memory_text(
	store: &Store,
	tenant: &str,
	file: &aidash_domain::drive::File,
	limit: usize,
) -> Result<Option<String>> {
	use crate::apps::execution::capabilities::services::extraction;
	use aidash_application::capabilities::extraction::Collected;

	if !supported(&file.media_type, &file.path) || file.media_type.starts_with("image/") {
		return Ok(None);
	}
	let too_large = || Error::Invalid("memory Drive source exceeds its byte bound".into());
	let size = u64::try_from(file.size).map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
	let bytes = if document(&file.media_type, &file.path) {
		let mut source = extraction::BlobSource::new(store, tenant, &file.digest, size).await?;
		let held = extraction::extract_held(store, tenant, &mut source).await?;
		let result = async {
			let Some(size) = held.text_bytes() else {
				return Ok(None);
			};
			if size > limit as u64 {
				return Err(too_large());
			}
			let mut collected = Collected::default();
			extraction::stream_text(store, tenant, &held, &mut collected).await?;
			Ok(Some(collected.bytes))
		}
		.await;
		extraction::release(store, tenant, &held).await;
		let Some(bytes) = result? else {
			return Ok(None);
		};
		bytes
	} else {
		if size > limit as u64 {
			return Err(too_large());
		}
		let digest = file
			.digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let reader = store
			.capabilities
			.blob_store()
			.await?
			.get(tenant, digest, None)
			.await?
			.ok_or_else(|| Error::Conflict("memory Drive bytes were removed".into()))?;
		let mut bytes = Vec::new();
		reader
			.take(size.saturating_add(1))
			.read_to_end(&mut bytes)
			.await?;
		if bytes.len() as u64 != size
			|| aidash_domain::semantic::indexing::content_digest_bytes(&bytes) != file.digest
		{
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		bytes
	};
	Ok(String::from_utf8(bytes)
		.ok()
		.filter(|text| !text.contains('\0')))
}

#[cfg(test)]
mod tests;
