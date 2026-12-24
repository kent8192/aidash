//! Differential maintenance. The dirty marker belongs to the input revision,
//! so rollback, worker loss and concurrent discovery cannot lose rebuild work.
use super::{Address, Audit, Document, Version, version};
use crate::{
	Error, Result,
	apps::knowledge::models::memory_documents::{
		MemoryAmendment as Amendment, MemoryDocumentSource as Link, MemoryRevocationFence as Fence,
		MemorySharingGrant as Grant, MemorySource as Source,
	},
	apps::knowledge::repositories::memory_lookup::{self, Authority},
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native::{self, Pool, Transaction as Tx},
	},
};
use aidash_application::{
	memory::synthesis::{Attempt, parallel},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{
	memory::{
		documents::{
			DocumentKind, DocumentPath, INDEX_PATH, KnowledgeMaturity, MemoryScope, PersonalOwner,
			ProvenanceRef, SourceRevocationKind as Kind,
		},
		dreaming::{
			MAX_TOPIC_HINTS, TopicHint, excerpt_from_body, index_hints, normalize_slug,
			sanitize_summary, sanitize_title,
		},
		edit::{block, statements},
		l0::{entry_provenance, parse_index_entries},
		synthesis::{self, Direction, Edit, Entry, Fact, Signal, Sources},
	},
	nodes::NodeName,
};
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{associations::ForeignKeyField, orm::Model},
	query::{
		Alias, BinOper, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
		types::PgBinOper,
	},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
pub(crate) mod candidates;
pub(crate) mod fences;
mod publish;
pub(crate) mod reconciliation_store;
use fences::Admission;
pub(crate) use fences::{admit, delete_inputs, delivered, erase_run};
pub(crate) use publish::record;

fn scope(d: &Document) -> Result<MemoryScope> {
	reconciliation_store::parse_scope_cols(
		&d.scope_kind,
		d.node.as_deref(),
		d.owner_kind.as_deref(),
		d.owner_id.as_deref(),
		d.home_node.as_deref(),
		d.thread_generation,
	)
}
fn subject(scope: &MemoryScope) -> Option<&str> {
	match scope {
		MemoryScope::Personal(PersonalOwner::Subject(s)) => Some(s),
		_ => None,
	}
}

pub(crate) fn topic(meta: &Value) -> String {
	let slug = meta["topic_slug"]
		.as_str()
		.and_then(normalize_slug)
		.or_else(|| meta["domain"][0].as_str().and_then(normalize_slug))
		.or_else(|| meta["domain"].as_str().and_then(normalize_slug))
		.or_else(|| meta["action"].as_str().and_then(normalize_slug))
		.unwrap_or_else(|| "general".into());
	format!("topics/{slug}.md")
}

/// Everyone who has to be able to read a source before its text may reach a
/// request made for `scope`: the subjects on whose authority the request runs,
/// and the owner of a personal scope.
#[derive(Clone)]
pub(crate) struct Audience {
	scope: MemoryScope,
	readers: Vec<String>,
}
impl Audience {
	pub(crate) fn new(scope: &MemoryScope, subjects: &[String]) -> Self {
		Self {
			scope: scope.clone(),
			readers: subjects
				.iter()
				.cloned()
				.chain(subject(scope).map(str::to_owned))
				.collect(),
		}
	}
	pub(crate) fn may_read(&self, authority: &Authority, refs: &[ProvenanceRef]) -> bool {
		authority.permits(&self.readers, Some(&self.scope), refs)
	}
}

/// Topic hints and the sources of the index rows that they repeat.
#[derive(Default)]
pub(crate) struct Hints {
	pub topics: Vec<TopicHint>,
	pub sources: Sources,
}

/// Read up to [`MAX_TOPIC_HINTS`] `(slug, title)` hints from the target scope's
/// active `INDEX.md` for Phase 1 extraction (ADR 0242). Hints are grouping keys
/// only and carry no provenance across episodes. They still leave the host in a
/// model request, so a row counts only while the [`Audience`] may read all of its
/// sources, and an answer that saw it counts only as long. `lost` are sources from
/// a Thread that the reader can no longer open.
pub(crate) async fn scope_topic_hints(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	subjects: &[String],
	lost: &BTreeSet<Uuid>,
) -> Result<Hints> {
	let job = Job {
		tenant: tenant.to_owned(),
		scope: scope.clone(),
		path: String::new(),
	};
	let mut q = scoped_query(&job);
	q.clear_selects()
		.columns(["id", "revision", "body"])
		.and_where(Expr::col("revoked").eq(false))
		.and_where(Expr::col("doc_kind").eq("index"))
		.and_where(Expr::col("virtual_path").eq(INDEX_PATH))
		.limit(1);
	let Some(row) = native::query(&q.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **tx)
		.await?
	else {
		return Ok(Hints::default());
	};
	let body: String = row.try_get("body")?;
	let index = (row.try_get("id")?, row.try_get("revision")?);
	let rows = memory_lookup::provenance_entries(tx, tenant, &[index])
		.await?
		.remove(&index)
		.unwrap_or_default();
	let refs: Vec<ProvenanceRef> = rows.iter().map(|(_, r)| *r).collect();
	let mut authority = Authority::load(tx, tenant, &refs, false).await?;
	authority.lose(lost);
	let audience = Audience::new(scope, subjects);
	let entries: Vec<_> = parse_index_entries(&body)
		.into_iter()
		.map(|entry| {
			let refs = entry_provenance(&entry, &rows);
			(entry, refs)
		})
		.filter(|(_, refs)| audience.may_read(&authority, refs))
		.collect();
	// Only the rows that become hints reach the model.
	let (topics, sources): (Vec<_>, Vec<_>) = index_hints(
		entries
			.iter()
			.map(|(entry, refs)| (entry.text.as_str(), refs)),
		MAX_TOPIC_HINTS,
	)
	.into_iter()
	.unzip();
	Ok(Hints {
		topics,
		sources: sources.into_iter().flatten().copied().collect(),
	})
}

/// The amendments that confirm a section of this document, with its ID. Every
/// writer of a topic keeps this mapping. A rebuild can move a section to another
/// part or give it a new ID, and two sections can have the same wording.
pub(crate) fn confirmed_sections(doc: &Document) -> BTreeMap<Uuid, String> {
	serde_json::from_value(doc.metadata.0["confirmed"].clone()).unwrap_or_default()
}

/// The edits written by hand that a topic document holds, each with the sources
/// of its own text. `refs` are the sources of the whole document.
fn stored_edits(doc: &Document, refs: &Sources) -> Result<Vec<Edit>> {
	let meta = &doc.metadata.0;
	let processed = meta["processed"] == doc.revision;
	let listed = meta["edits"].is_array();
	if doc.revoked {
		// The body can hold withdrawn text. Only what the withdrawal left in the
		// list, with sources of its own, may be used again.
		if !listed || !processed {
			return Ok(vec![]);
		}
		let mut edits: Vec<Edit> = serde_json::from_value(meta["edits"].clone())?;
		edits.retain(|(_, _, from)| !from.is_empty());
		return Ok(edits);
	}
	let date = doc.updated_at.date_naive().to_string();
	Ok(
		match (listed, processed || meta["edited"] == doc.revision) {
			(true, true) => serde_json::from_value(meta["edits"].clone())?,
			// The rest of this body was rendered from other inputs.
			(true, false) => {
				let prior = serde_json::from_value(meta["edits"].clone())?;
				synthesis::amended(prior, &date, &doc.body, refs)
			}
			(false, true) => vec![],
			(false, false) => vec![(date, doc.body.clone(), refs.clone())],
		},
	)
}

/// The edits of a topic document before `memory_amend` changes it, each section
/// and line on its own.
pub(crate) async fn edits(tx: &mut Tx, doc: &Document) -> Result<Vec<Edit>> {
	let refs = sources(tx, doc).await?;
	Ok(synthesis::separate(stored_edits(doc, &refs)?))
}

/// Store the edits with the new body. What this change left alone keeps its own
/// sources, so a later withdrawal takes away only what rests on it. `refs` are
/// the sources of the change.
pub(crate) fn keep_edits(doc: &mut Document, prior: Vec<Edit>, refs: &Sources) {
	let date = Utc::now().date_naive().to_string();
	let edits = synthesis::amended(prior, &date, &doc.body, refs);
	doc.metadata.0["edits"] = json!(edits);
	doc.metadata.0["edited"] = json!(doc.revision);
}

/// Whether a withdrawal revoked this topic document and left the edits on it
/// that do not rest on the withdrawn source. See [`fences::withdraw`].
fn awaits_rebuild(doc: &Document) -> bool {
	doc.revoked && doc.doc_kind == "topic" && doc.metadata.0["rebuild"] == true
}

/// Whether the index lists the topic by this document.
pub(crate) fn is_canonical(doc: &Document) -> bool {
	doc.virtual_path == root(doc)
}

/// Keep other writers of the topic out, and with `index` also the writers of the
/// scope's index. The caller already holds the sources that it read. Taking
/// sources, topic, index and rows in this order is what publication and
/// withdrawal do as well, so none of them can wait for each other in a circle.
pub(crate) async fn lock_topic(tx: &mut Tx, doc: &Document, index: bool) -> Result<()> {
	let job = Job {
		tenant: doc.tenant.clone(),
		scope: scope(doc)?,
		path: String::new(),
	};
	publish::lock(tx, &job, &root(doc)).await?;
	if index {
		publish::lock(tx, &job, "").await?;
	}
	Ok(())
}

/// The live parts of the topic that `doc` belongs to.
pub(crate) async fn topic_parts(tx: &mut Tx, doc: &Document) -> Result<Vec<Document>> {
	let path = root(doc);
	let mut q = scoped_query(&Job {
		tenant: doc.tenant.clone(),
		scope: scope(doc)?,
		path: String::new(),
	});
	q.and_where(Expr::col("doc_kind").eq("topic"))
		.and_where(Expr::col("revoked").eq(false))
		.and_where(
			metadata("topic")
				.eq(path.as_str())
				.or(Expr::col("virtual_path").eq(path.as_str())),
		);
	let ids = native::query_scalar(&q.to_string(PostgresQueryBuilder))
		.scalar_all(&mut **tx)
		.await?;
	documents(tx, &doc.tenant, ids).await
}

/// Bring the first part of a topic in line with every direction in force, on any
/// of its parts. The index shows only that part, so without this a confirmation
/// on a later part would stay invisible, and a cleared one would stay listed,
/// until the next sweep. Without any direction the summary comes from the newest
/// episode again, then from `proposed` with the sources of that text, then from
/// the text of the part itself. The caller holds the sources of `proposed` and the
/// locks of [`lock_topic`] with the index, so this never waits for a source.
pub(crate) async fn refresh_canonical(
	tx: &mut Tx,
	doc: &Document,
	proposed: Option<(&str, &Sources)>,
) -> Result<()> {
	let parts = topic_parts(tx, doc).await?;
	let confirmed: Vec<Uuid> = parts
		.iter()
		.flat_map(|part| confirmed_sections(part).into_keys())
		.collect();
	let newest = if confirmed.is_empty() {
		None
	} else {
		Amendment::objects()
			.filter(Amendment::field_tenant().eq(&doc.tenant))
			.filter(Amendment::field_id().is_in(confirmed))
			.order_by(&["confirmed_at", "id"])
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.rfind(in_force)
	};
	let Some(mut first) = parts.into_iter().find(is_canonical) else {
		return Ok(());
	};
	let known = sources(tx, &first).await?;
	let (summary, from) = if let Some(newest) = newest {
		first.verification = "verified".into();
		let from = newest.inherited_provenance.0.into_iter().collect();
		(sanitize_summary(&newest.exact_wording), from)
	} else {
		if first.verification == "verified" {
			first.verification = "unverified".into();
		}
		// The stored summary is the wording that nobody confirms any more.
		if let Some(meta) = first.metadata.0.as_object_mut() {
			meta.remove("summary");
		}
		let job = Job {
			tenant: first.tenant.clone(),
			scope: scope(&first)?,
			path: root(&first),
		};
		let proposed = proposed
			.and_then(|(text, from)| sanitize_summary(text).map(|text| (text, from.clone())));
		match episode_summary(tx, &job).await?.or(proposed) {
			Some((summary, from)) => (Some(summary), from),
			// The part already has the sources of its own text.
			None => (excerpt_from_body(&first.body), Sources::new()),
		}
	};
	if let Some(summary) = summary {
		first.metadata.0["summary"] = json!(summary);
		// The row now repeats this text, so it follows its sources too. A
		// withdrawal of one of them that is under way still finds it, because
		// it looks for documents again once it has the lock of the index.
		record(tx, &first, None, &(&from - &known)).await?;
	}
	first.metadata.0["verification"] = json!(first.verification);
	first.updated_at = Utc::now();
	publish::save_locked(tx, &first).await
}

/// The summary of the newest episode of a topic whose sources can be held right
/// now. A source that is withdrawn, or being withdrawn, passes its episode over.
/// The next sweep looks at the topic again, so a withdrawal that rolls back does
/// not lose the summary.
async fn episode_summary(tx: &mut Tx, job: &Job) -> Result<Option<(String, Sources)>> {
	let audience = Audience::new(&job.scope, &[]);
	let gathered = gather(tx, job).await?;
	// A Tenant also learns from the episodes that its Nodes may share.
	let mut episodes: Vec<&Document> = gathered
		.docs
		.iter()
		.chain(&gathered.external_docs)
		.filter(|doc| {
			doc.doc_kind == "episode"
				&& !doc.revoked
				&& !gathered.retired_episodes.contains(&doc.id)
		})
		.collect();
	episodes.sort_by_key(|episode| std::cmp::Reverse(age(episode)));
	for episode in episodes {
		let Some(summary) = episode.metadata.0["summary"]
			.as_str()
			.and_then(sanitize_summary)
		else {
			continue;
		};
		let from = sources(tx, episode).await?;
		let refs: Vec<ProvenanceRef> = from.iter().copied().collect();
		let authority = Authority::try_hold(tx, &job.tenant, &refs).await?;
		if !refs.is_empty() && audience.may_read(&authority, &refs) {
			return Ok(Some((summary, from)));
		}
	}
	Ok(None)
}

pub(crate) fn in_force(a: &Amendment) -> bool {
	a.erased_at.is_none() && a.cleared_at.is_none() && a.superseded_by.is_none()
}

/// The number of a part that an earlier release wrote to `parts/<hash>-<n>.md`,
/// without a first part at the topic's own path. A topic that somebody created
/// under `parts/` never has this form.
fn legacy_part(path: &str) -> Option<&str> {
	let (hash, number) = path
		.strip_prefix("parts/")?
		.strip_suffix(".md")?
		.split_once('-')?;
	(hash.len() == 32
		&& hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
		&& !number.is_empty()
		&& number.bytes().all(|b| b.is_ascii_digit()))
	.then_some(number)
}
/// The same rule as [`legacy_part`] for a query.
const LEGACY_PART: &str = "virtual_path ~ '^parts/[0-9a-f]{32}-[0-9]+[.]md$'";

/// Synchronously regenerate the scope's deterministic `INDEX.md` inside an
/// existing tenant-scoped transaction (used by Phase 2 and `memory_amend`).
pub(crate) async fn rebuild_index(tx: &mut Tx, tenant: &str, scope: &MemoryScope) -> Result<()> {
	let job = Job {
		tenant: tenant.to_owned(),
		scope: scope.clone(),
		path: String::new(),
	};
	publish::index(tx, &job).await
}
fn root(doc: &Document) -> String {
	if let Some(path) = doc.metadata.0["topic"].as_str() {
		return path.into();
	}
	if doc.doc_kind == "episode" {
		return topic(&doc.metadata.0);
	}
	doc.virtual_path.clone()
}
async fn documents(tx: &mut Tx, tenant: &str, ids: Vec<Uuid>) -> Result<Vec<Document>> {
	if ids.is_empty() {
		return Ok(vec![]);
	}
	Ok(Document::objects()
		.filter(Document::field_tenant().eq(tenant))
		.filter(Document::field_id().is_in(ids))
		.order_by(&["created_at", "id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?)
}
async fn links(tx: &mut Tx, doc: &Document, revision: i64) -> Result<Vec<Link>> {
	Ok(Link::objects()
		.filter(Link::field_tenant().eq(&doc.tenant))
		.filter(Link::field_document_id().eq(doc.id))
		.filter(Link::field_document_revision().eq(revision))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?)
}
fn reference(l: &Link) -> ProvenanceRef {
	ProvenanceRef {
		source_id: l.source_id,
		source_revision: l.source_revision,
		grant_id: l.grant_id,
	}
}
async fn sources(tx: &mut Tx, d: &Document) -> Result<Sources> {
	Ok(links(tx, d, d.revision)
		.await?
		.iter()
		.map(reference)
		.collect())
}

#[derive(Clone)]
struct Job {
	tenant: String,
	scope: MemoryScope,
	path: String,
}
fn metadata(key: &'static str) -> reinhardt::query::SimpleExpr {
	Expr::col("metadata").binary(
		BinOper::PgOperator(PgBinOper::JsonGetAsText),
		Expr::value(key),
	)
}
fn dirty_query() -> reinhardt::query::SelectStatement {
	Query::select()
		.columns(["id", "tenant"])
		.from("memory_documents")
		.and_where(
			metadata("rebuild")
				.eq("true")
				.or(Expr::col("revoked").eq(false).and(
					metadata("processed")
						.is_null()
						.or(metadata("processed").ne(Expr::col("revision").cast_as("text")))
						// Parts of an earlier release move to the topic's own path.
						.or(Expr::col("doc_kind")
							.eq("topic")
							.and(Expr::cust(LEGACY_PART))
							.and(metadata("topic").ne(Expr::col("virtual_path"))))
						.or(Expr::col("doc_kind")
							.eq("index")
							.and(Expr::col("virtual_path").eq("INDEX.md"))
							.and(
								Expr::col("updated_at")
									.lt(Expr::value(Utc::now() - chrono::Duration::days(7))),
							)),
				)),
		)
		.order_by("updated_at", Order::Asc)
		.limit(128)
		.to_owned()
}
async fn run_dirty(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	rows: Vec<native::Row>,
) -> Result<usize> {
	let mut by_tenant = BTreeMap::<String, Vec<Uuid>>::new();
	for row in rows {
		by_tenant
			.entry(row.try_get("tenant")?)
			.or_default()
			.push(row.try_get("id")?);
	}
	let mut jobs = BTreeMap::new();
	for (tenant, ids) in by_tenant {
		let mut tx = pool
			.begin_with(outside, &TenancyScope::tenant(&tenant)?)
			.await?;
		let tenant_enabled = candidates::tenant_dreaming_enabled(&mut tx, &tenant).await?;
		for doc in documents(&mut tx, &tenant, ids).await? {
			let scope = scope(&doc)?;
			let path = if doc.doc_kind == "index" && doc.metadata.0["topic"].is_null() {
				String::new()
			} else {
				root(&doc)
			};
			if tenant_enabled
				&& matches!(scope, MemoryScope::Node(_))
				&& !path.is_empty()
				&& (!doc.revoked || doc.metadata.0["rebuild"] == true)
			{
				jobs.insert(
					(
						tenant.clone(),
						serde_json::to_string(&MemoryScope::Tenant)?,
						path.clone(),
					),
					Job {
						tenant: tenant.clone(),
						scope: MemoryScope::Tenant,
						path: path.clone(),
					},
				);
			}
			jobs.insert(
				(tenant.clone(), serde_json::to_string(&scope)?, path.clone()),
				Job {
					tenant: tenant.clone(),
					scope,
					path,
				},
			);
		}
		tx.commit().await?;
	}
	let pool = pool.clone();
	parallel(jobs.into_values().collect(), move |job| {
		let pool = pool.clone();
		Box::pin(async move {
			crate::database::provider_io::try_isolated_root(move |outside| {
				Box::pin(async move { run(outside, &pool, job).await })
			})
			.await
			.map_err(|error| Error::Conflict(error.to_string()))?
		})
	})
	.await
}
/// Orient using only changed inputs. The marker is written with the derived
/// revision, never as an acknowledgement before processing.
pub(crate) async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
) -> Result<usize> {
	let maintenance = TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
	let rows = native::query(&dirty_query().to_string(PostgresQueryBuilder))
		.fetch_all(pool.in_scope_with(outside, &maintenance))
		.await?;
	run_dirty(outside, pool, rows).await
}
/// Run differential synthesis/rebuilds strictly within one Tenant (used after
/// opt-in Episode Promotion and deterministic Unshare so unaffected Tenants are
/// not touched).
pub(crate) async fn sweep_tenant(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	tenant: &str,
) -> Result<usize> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut query = dirty_query();
	query.and_where(Expr::col("tenant").eq(tenant));
	let rows = native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(pool.in_scope_with(outside, &scope))
		.await?;
	run_dirty(outside, pool, rows).await
}
async fn run(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	job: Job,
) -> Result<Attempt> {
	run_job(outside, pool, job)
		.await
		.map(|(attempt, _)| attempt)
}
async fn run_job(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	job: Job,
) -> Result<(Attempt, candidates::DraftStatus)> {
	let tenant = TenancyScope::tenant(&job.tenant)?;
	let mut tx = pool.begin_with(outside, &tenant).await?;
	let mut input = gather(&mut tx, &job).await?;
	tx.commit().await?;
	if input.undecided {
		// Nothing was written, so a topic that waits for its rebuild still waits.
		return Ok((Attempt::Withdrawn, candidates::DraftStatus::Skipped));
	}
	let signal = std::mem::take(&mut input.signal);
	let pages = tokio::task::spawn_blocking(move || signal.consolidate())
		.await
		.map_err(|_| Error::SemanticUnavailable)?;
	let mut tx = pool.begin_with(outside, &tenant).await?;
	// Even while sibling publishers wait on topic locks, this task must
	// own exactly its own write transaction.
	#[cfg(all(test, debug_assertions))]
	assert_eq!(crate::database::provider_io::open(), 1);
	let result = publish::commit(&mut tx, &job, input, pages).await?;
	if matches!(result.0, Attempt::Published) {
		tx.commit().await?
	}
	Ok(result)
}

#[derive(Default)]
struct Input {
	docs: Vec<Document>,
	external_docs: Vec<Document>,
	read: Sources,
	// Whether an input was left out that can turn out to be valid.
	undecided: bool,
	signal: Signal,
	// Titles and summaries are copied to every part and to the index, so each
	// one carries the sources of the document it came from.
	title: String,
	title_sources: Sources,
	// The summary of each episode with its age and ID. The newest one that no
	// verdict retired counts, and otherwise the one that the topic had before.
	summaries: Vec<((DateTime<Utc>, Uuid), String, Sources)>,
	summary: Option<(String, Sources)>,
	topic_summary: Option<(String, Sources)>,
	verified_summary: Option<(DateTime<Utc>, String, Sources)>,
	tenant_dreaming_active: bool,
	// Every fact of an episode is retired, so nothing else on it counts either.
	retired_episodes: BTreeSet<Uuid>,
	// The verdicts that the rebuild rests on, and what they can be about.
	reconciliation: String,
	facts: BTreeSet<Uuid>,
	confirmed: BTreeSet<Uuid>,
}
fn scoped_query(job: &Job) -> reinhardt::query::SelectStatement {
	let mut q = Query::select();
	q.column("id")
		.from("memory_documents")
		.and_where(Expr::col("tenant").eq(job.tenant.as_str()));
	match &job.scope {
		MemoryScope::Tenant => {
			q.and_where(Expr::col("scope_kind").eq("tenant"));
		}
		MemoryScope::Node(n) => {
			q.and_where(Expr::col("scope_kind").eq("node"))
				.and_where(Expr::col("node").eq(n.as_str()));
		}
		MemoryScope::Personal(owner) => {
			let (kind, id) = match owner {
				PersonalOwner::Subject(id) => ("subject", id.clone()),
				PersonalOwner::Duty {
					duty_id,
					thread_generation,
				} => {
					q.and_where(Expr::col("thread_generation").eq(*thread_generation));
					("duty", duty_id.to_string())
				}
				PersonalOwner::RemoteParticipant {
					home_node,
					participant,
				} => {
					q.and_where(Expr::col("home_node").eq(home_node.as_str()));
					("remote_participant", participant.clone())
				}
			};
			q.and_where(Expr::col("scope_kind").eq("personal"))
				.and_where(Expr::col("owner_kind").eq(kind))
				.and_where(Expr::col("owner_id").eq(id));
		}
	}
	q
}
/// The order in which episodes were learned, whatever scope they belong to.
fn age(episode: &Document) -> (DateTime<Utc>, Uuid) {
	(episode.created_at, episode.id)
}
impl Input {
	/// Whether the rebuild may use an input. One that cannot be decided now stops
	/// the rebuild, because a topic that is built without it loses it.
	fn admits(&mut self, admission: Admission) -> bool {
		self.undecided |= admission == Admission::Undecided;
		admission == Admission::Granted
	}
	fn retitle(&mut self, title: String, sources: &Sources) {
		self.title = title;
		self.title_sources = sources.clone();
	}
	fn summarize(&mut self, episode: &Document, sources: &Sources) {
		if let Some(summary) = episode.metadata.0["summary"]
			.as_str()
			.and_then(sanitize_summary)
		{
			self.summaries
				.push((age(episode), summary, sources.clone()));
		}
	}
	/// Every part repeats the summary, but only the first one is kept current.
	fn summarize_topic(&mut self, doc: &Document, sources: &Sources) {
		if (self.topic_summary.is_none() || is_canonical(doc))
			&& let Some(summary) = doc.metadata.0["summary"]
				.as_str()
				.and_then(sanitize_summary)
		{
			self.topic_summary = Some((summary, sources.clone()));
		}
	}
	/// The latest confirmed wording across every document of the topic.
	fn confirm(&mut self, at: DateTime<Utc>, wording: &str, sources: &Sources) {
		if self
			.verified_summary
			.as_ref()
			.is_none_or(|(latest, ..)| *latest <= at)
			&& let Some(wording) = sanitize_summary(wording)
		{
			self.verified_summary = Some((at, wording, sources.clone()));
		}
	}
}
/// One statement with the marks that the maturity rules of a Tenant read.
fn statement(text: String, learning: Option<&str>, nodes: &BTreeSet<String>) -> Fact {
	Fact {
		procedure_like: learning == Some("procedure")
			|| aidash_domain::memory::tacit::is_procedure_text(&text),
		multi_task_like: aidash_domain::memory::tacit::is_multi_task_text(&text),
		text,
		nodes: nodes.clone(),
		..Default::default()
	}
}

/// The Nodes that an episode of the Tenant itself came from.
fn origin_nodes(meta: &Value) -> BTreeSet<String> {
	meta["origin_node"]
		.as_str()
		.into_iter()
		.chain(
			(meta["contributing_nodes"].as_array().into_iter())
				.flatten()
				.filter_map(Value::as_str),
		)
		.filter(|node| !node.is_empty())
		.map(str::to_owned)
		.collect()
}

/// What an episode states. Only its structured facts have an ID that a verdict
/// can name.
fn episode_facts(doc: &Document, refs: &Sources, nodes: &BTreeSet<String>) -> Result<Vec<Fact>> {
	let meta = &doc.metadata.0;
	let case = serde_json::from_value(meta["origin_case_id"].clone()).unwrap_or(doc.id);
	let run = serde_json::from_value(meta["origin_run_id"].clone())?;
	let complete = |fact: Fact| Fact {
		case,
		run,
		sources: refs.clone(),
		..fact
	};
	let Some(facts) = meta["facts"].as_array() else {
		return Ok(vec![complete(statement(
			doc.body.clone(),
			meta["learning"].as_str(),
			nodes,
		))]);
	};
	facts
		.iter()
		.enumerate()
		.map(|(i, fact)| {
			let text = fact["text"]
				.as_str()
				.ok_or_else(|| Error::Internal("stored memory fact has no text".into()))?;
			Ok(Fact {
				id: serde_json::from_value(meta["fact_ids"][i].clone()).unwrap_or_default(),
				contradicted: fact["verification"] == "contradicted",
				..complete(statement(text.into(), fact["learning"].as_str(), nodes))
			})
		})
		.collect()
}

async fn gather(tx: &mut Tx, job: &Job) -> Result<Input> {
	let mut input = Input::default();
	if job.path.is_empty() {
		return Ok(input);
	}
	let tenant_dreaming = matches!(job.scope, MemoryScope::Tenant)
		&& candidates::tenant_dreaming_enabled(tx, &job.tenant).await?;
	input.tenant_dreaming_active = tenant_dreaming;
	let mut q = scoped_query(job);
	q.and_where(Expr::col("doc_kind").is_in(["topic", "episode", "index"]))
		.and_where(
			metadata("topic")
				.eq(job.path.as_str())
				.or(Expr::col("virtual_path").eq(job.path.as_str()))
				.or(Expr::col("doc_kind")
					.eq("episode")
					.and(metadata("topic").is_null())
					.and(Expr::col("revoked").eq(false))),
		);
	let ids = native::query_scalar(&q.to_string(PostgresQueryBuilder))
		.scalar_all(&mut **tx)
		.await?;
	let mut topics = Vec::<Uuid>::new();
	let mut edits = Vec::<(Uuid, Vec<Edit>)>::new();
	// The document whose edits hold each confirmed section now, if any does.
	let mut held = BTreeMap::<Uuid, (Option<Uuid>, String)>::new();
	for doc in documents(tx, &job.tenant, ids).await? {
		if root(&doc) != job.path {
			continue;
		}
		// Retired legacy `index-notes/` rows are never synthesized into topics,
		// but clear any lingering `rebuild` marker on revoked rows cleanly.
		if doc.doc_kind == "index" {
			if doc.revoked && doc.metadata.0["rebuild"] == true {
				input.docs.push(doc);
			}
			continue;
		}
		let meta = &doc.metadata.0;
		if doc.doc_kind != "episode" {
			topics.push(doc.id);
			let holds = !doc.revoked || awaits_rebuild(&doc);
			for (amendment, section) in confirmed_sections(&doc) {
				if holds || !held.contains_key(&amendment) {
					held.insert(amendment, (holds.then_some(doc.id), section));
				}
			}
		}
		if awaits_rebuild(&doc) {
			// Another source of these edits can be withdrawn by now.
			let mut kept = vec![];
			for edit in stored_edits(&doc, &Sources::new())? {
				let admission = if tenant_dreaming {
					candidates::sources_shareable(tx, &job.tenant, &edit.2).await?
				} else {
					fences::decide(tx, &job.tenant, &edit.2, subject(&job.scope), false).await?
				};
				if input.admits(admission) {
					kept.push(edit);
				}
			}
			input.read.extend(kept.iter().flat_map(|(_, _, refs)| refs));
			edits.push((doc.id, kept));
		}
		if !doc.revoked {
			let refs = sources(tx, &doc).await?;
			if tenant_dreaming
				&& !input.admits(candidates::tenant_shareable(tx, &job.tenant, &doc, &refs).await?)
			{
				// Never leak unshared personal, Node-only grant, or restricted
				// documents into Tenant Dreaming outputs or candidates.
				continue;
			}
			input.read.extend(&refs);
			if doc.doc_kind == "episode" {
				let title = meta["title"]
					.as_str()
					.and_then(sanitize_title)
					.or_else(|| meta["domain"][0].as_str().and_then(sanitize_title))
					.or_else(|| meta["action"].as_str().and_then(sanitize_title))
					.unwrap_or_else(|| doc.title.clone());
				input.retitle(title, &refs);
				input.summarize(&doc, &refs);
				let facts = episode_facts(&doc, &refs, &origin_nodes(meta))?;
				input.signal.episodes.extend(facts);
			} else {
				if input.title.is_empty() {
					input.retitle(doc.title.clone(), &refs);
				}
				input.summarize_topic(&doc, &refs);
				edits.push((doc.id, stored_edits(&doc, &refs)?));
			}
		}
		input.docs.push(doc);
	}
	confirm(tx, job, &mut input, topics, held, &mut edits).await?;
	input.signal.edits = edits.into_iter().flat_map(|(_, edits)| edits).collect();
	if tenant_dreaming {
		gather_node_inputs(tx, job, &mut input).await?;
	}
	apply_verdicts(tx, job, &mut input).await?;
	if input.title.is_empty() {
		// Every document that named the topic is gone. Its path is still known.
		input.title = job.path.clone();
	}
	Ok(input)
}

/// The verdicts in force on this topic. What only a retired episode said must not
/// come back as the summary of the topic.
async fn apply_verdicts(tx: &mut Tx, job: &Job, input: &mut Input) -> Result<()> {
	input.facts = (input.signal.episodes.iter())
		.filter_map(|f| f.id)
		.collect();
	input.confirmed = input.signal.confirmed.iter().map(|d| d.id).collect();
	let active = reconciliation_store::load_active(
		tx,
		&job.tenant,
		&job.scope,
		&input.facts,
		&input.confirmed,
	)
	.await?;
	input.undecided |= active.undecided;
	input.read.extend(&active.read);
	input.reconciliation = active.generation();
	let verdicts = synthesis::Verdicts::new(&active.supersessions);
	for doc in input.docs.iter().chain(&input.external_docs) {
		if doc.doc_kind == "episode"
			&& let Some(ids) = doc.metadata.0["fact_ids"].as_array()
			&& !ids.is_empty()
			&& (ids.iter())
				.all(|id| verdicts.retires(serde_json::from_value(id.clone()).unwrap_or_default()))
		{
			input.retired_episodes.insert(doc.id);
		}
	}
	let known = input.summaries.len();
	input
		.summaries
		.retain(|((_, episode), ..)| !input.retired_episodes.contains(episode));
	if input.summaries.len() < known {
		// The topic's own summary can repeat one that was just left out.
		input.topic_summary = None;
	}
	input.summary = (input.summaries.iter())
		.max_by_key(|(age, ..)| *age)
		.map(|(_, summary, sources)| (summary.clone(), sources.clone()));
	input.signal.supersessions = active.supersessions;
	input.signal.counter_evidence = active.counter_evidence;
	Ok(())
}

/// Collect the directions in force, and move the section that each one confirms
/// out of the edits, so that the topic holds it once.
async fn confirm(
	tx: &mut Tx,
	job: &Job,
	input: &mut Input,
	topics: Vec<Uuid>,
	mut held: BTreeMap<Uuid, (Option<Uuid>, String)>,
	edits: &mut [(Uuid, Vec<Edit>)],
) -> Result<()> {
	if topics.is_empty() {
		return Ok(());
	}
	for a in Amendment::objects()
		.filter(Amendment::field_tenant().eq(&job.tenant))
		.filter(Amendment::field_document_id().is_in(topics))
		.order_by(&["confirmed_at", "id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
	{
		if !in_force(&a) {
			continue;
		}
		let refs: Sources = a.inherited_provenance.0.iter().copied().collect();
		let admission = fences::decide(tx, &job.tenant, &refs, subject(&job.scope), false).await?;
		if !input.admits(admission) {
			continue;
		}
		input.read.extend(&refs);
		input.confirm(a.confirmed_at, &a.exact_wording, &refs);
		// Without a mapping, the section is where it was confirmed.
		let (holder, section) = held
			.remove(&a.id)
			.unwrap_or((Some(a.document_id), a.stable_section_id));
		let mut confirmed_on = a.confirmed_at.date_naive().to_string();
		let mut text_sources = refs.clone();
		if let Some((_, edits)) = edits.iter_mut().find(|(id, _)| Some(*id) == holder)
			&& let Some((date, content, from)) = synthesis::take_section(edits, &section)
		{
			if content == a.exact_wording {
				confirmed_on = date;
				text_sources = from;
			} else {
				// Not what the person confirmed, so it stays an ordinary edit.
				edits.push((date, block(&section, &content), from));
			}
		}
		input.signal.confirmed.push(Direction {
			id: a.id,
			section,
			confirmed_on,
			wording: a.exact_wording,
			applicability: a.applicability,
			sources: refs,
			text_sources,
		});
	}
	Ok(())
}

async fn gather_node_inputs(tx: &mut Tx, job: &Job, input: &mut Input) -> Result<()> {
	let live_nodes = candidates::live_node_names(tx, &job.tenant).await?;
	if live_nodes.is_empty() {
		return Ok(());
	}
	let node_ids = native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("memory_documents")
			.and_where(Expr::col("tenant").eq(job.tenant.as_str()))
			.and_where(Expr::col("scope_kind").eq("node"))
			.and_where(
				Expr::col("revoked").eq(false).or(Expr::col("doc_kind")
					.eq("topic")
					.and(metadata("rebuild").eq("true"))),
			)
			.and_where(Expr::col("doc_kind").is_in(["episode", "topic"]))
			.and_where(
				metadata("topic")
					.eq(job.path.as_str())
					.or(Expr::col("virtual_path").eq(job.path.as_str()))
					.or(Expr::col("doc_kind")
						.eq("episode")
						.and(metadata("topic").is_null())),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	let node_docs = documents(tx, &job.tenant, node_ids).await?;
	let mut covered_nodes = BTreeSet::new();
	let mut deferred_topics = Vec::new();
	for doc in node_docs {
		if root(&doc) != job.path {
			continue;
		}
		let Some(node_name) = doc.node.clone().filter(|n| live_nodes.contains(n)) else {
			continue;
		};
		if doc.doc_kind == "topic" {
			deferred_topics.push((node_name, doc));
			continue;
		}
		let refs = sources(tx, &doc).await?;
		if !input.admits(candidates::tenant_shareable(tx, &job.tenant, &doc, &refs).await?) {
			continue;
		}
		let meta = &doc.metadata.0;
		if input.title.is_empty() {
			let title = meta["title"]
				.as_str()
				.and_then(sanitize_title)
				.or_else(|| meta["domain"][0].as_str().and_then(sanitize_title))
				.or_else(|| meta["action"].as_str().and_then(sanitize_title))
				.unwrap_or_else(|| doc.title.clone());
			input.retitle(title, &refs);
		}
		input.summarize(&doc, &refs);
		covered_nodes.insert(node_name.clone());
		input.read.extend(&refs);
		let facts = episode_facts(&doc, &refs, &BTreeSet::from([node_name]))?;
		input.signal.episodes.extend(facts);
		input.external_docs.push(doc);
	}
	for (node_name, doc) in deferred_topics {
		let nodes = BTreeSet::from([node_name.clone()]);
		let refs = sources(tx, &doc).await?;
		// The Node may not have rebuilt this topic yet. Only its edits are left,
		// and the Tenant would miss them until the topic changes again.
		let waiting = awaits_rebuild(&doc);
		if !waiting
			&& !input.admits(candidates::tenant_shareable(tx, &job.tenant, &doc, &refs).await?)
		{
			continue;
		}
		let meta = &doc.metadata.0;
		if waiting || covered_nodes.contains(&node_name) {
			let mut edits = vec![];
			if meta["edits"].is_array() {
				for edit in stored_edits(&doc, &refs)? {
					if input.admits(candidates::sources_shareable(tx, &job.tenant, &edit.2).await?)
					{
						edits.push(edit);
					}
				}
			}
			if !edits.is_empty() {
				if !waiting {
					input.read.extend(&refs);
				}
				for (_, text, edit_refs) in edits {
					input.read.extend(&edit_refs);
					for text in statements(&text) {
						input.signal.episodes.push(Fact {
							case: doc.id,
							sources: edit_refs.clone(),
							..statement(text.to_owned(), None, &nodes)
						});
					}
				}
				input.external_docs.push(doc);
			}
			continue;
		}
		if input.title.is_empty() {
			input.retitle(doc.title.clone(), &refs);
		}
		if input.topic_summary.is_none() {
			input.summarize_topic(&doc, &refs);
		}
		let case = serde_json::from_value(meta["origin_case_id"].clone()).unwrap_or(doc.id);
		let run = serde_json::from_value(meta["origin_run_id"].clone())?;
		let mut pushed = false;
		// Standalone Node topics contribute unverified extractive facts only;
		// Node-level Verified amendments never auto-verify Tenant scope.
		for trimmed in statements(&doc.body) {
			if trimmed.starts_with("Applies when:")
				|| trimmed.starts_with("[Next part](")
				|| synthesis::is_counter_evidence(trimmed)
			{
				continue;
			}
			let stripped_verified = trimmed.strip_prefix("[Verified] ").map(str::trim);
			let (clean, contradicted) = match stripped_verified {
				Some(text) => (text.to_owned(), false),
				None => aidash_domain::memory::tacit::strip_synthesis_prefix(trimmed),
			};
			if clean.is_empty() {
				continue;
			}
			input.signal.episodes.push(Fact {
				case,
				run,
				contradicted,
				sources: refs.clone(),
				..statement(clean, meta["learning"].as_str(), &nodes)
			});
			pushed = true;
		}
		if pushed {
			input.read.extend(&refs);
			input.external_docs.push(doc);
		}
	}
	Ok(())
}
#[cfg(test)]
mod tests;
