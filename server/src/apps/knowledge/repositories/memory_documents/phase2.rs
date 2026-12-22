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
	database::native::{self, Pool, Transaction as Tx},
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
			MAX_TOPIC_HINTS, TopicHint, excerpt_from_body, normalize_slug, parse_index_hints,
			sanitize_summary, sanitize_title,
		},
		edit::statements,
		l0::{entry_provenance, parse_index_entries},
		synthesis::{self, Direction, Entry, Fact, Signal, Sources},
	},
	nodes::NodeName,
};
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{associations::ForeignKeyField, orm::Model},
	query::{
		Alias, BinOper, Expr, ExprTrait, LockType, Order, PostgresQueryBuilder, Query,
		QueryStatementBuilder, types::PgBinOper,
	},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
pub(crate) mod candidates;
pub(crate) mod fences;
mod publish;
pub(crate) use fences::{admit, delete_inputs, delivered};
pub(crate) use publish::record;

fn scope(d: &Document) -> Result<MemoryScope> {
	let required = |s: &Option<String>| s.clone().ok_or(Error::Forbidden);
	Ok(match d.scope_kind.as_str() {
		"node" => MemoryScope::Node(NodeName::parse(&required(&d.node)?)?),
		"personal" => MemoryScope::Personal(match d.owner_kind.as_deref() {
			Some("subject") => PersonalOwner::Subject(required(&d.owner_id)?),
			Some("remote_participant") => PersonalOwner::RemoteParticipant {
				home_node: required(&d.home_node)?,
				participant: required(&d.owner_id)?,
			},
			Some("duty") => PersonalOwner::Duty {
				duty_id: required(&d.owner_id)?
					.parse()
					.map_err(|_| Error::Forbidden)?,
				thread_generation: d.thread_generation.ok_or(Error::Forbidden)?,
			},
			_ => return Err(Error::Forbidden),
		}),
		"tenant" => MemoryScope::Tenant,
		_ => return Err(Error::Forbidden),
	})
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

/// Read up to [`MAX_TOPIC_HINTS`] `(slug, title)` hints from the target scope's
/// active `INDEX.md` for Phase 1 extraction (ADR 0242). Hints are grouping keys
/// only and carry no provenance across episodes. They still leave the host in a
/// model request, so a row counts only while all of its sources are readable.
pub(crate) async fn scope_topic_hints(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
) -> Result<Vec<TopicHint>> {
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
		return Ok(vec![]);
	};
	let body: String = row.try_get("body")?;
	let index = (row.try_get("id")?, row.try_get("revision")?);
	let rows = memory_lookup::provenance_entries(tx, tenant, &[index])
		.await?
		.remove(&index)
		.unwrap_or_default();
	let refs: Vec<ProvenanceRef> = rows.iter().map(|(_, r)| *r).collect();
	let authority = Authority::load(tx, tenant, &refs, false).await?;
	let readers: Vec<String> = subject(scope).map(str::to_owned).into_iter().collect();
	let mut readable = String::new();
	for entry in parse_index_entries(&body) {
		if authority.permits(&readers, Some(scope), &entry_provenance(&entry, &rows)) {
			readable.push_str(&entry.text);
			readable.push('\n');
		}
	}
	Ok(parse_index_hints(&readable, MAX_TOPIC_HINTS))
}

/// Every document of the topic that `doc` belongs to, revoked ones included.
/// A rebuild can move a confirmed section to another of these documents.
pub(crate) async fn topic_documents(tx: &mut Tx, doc: &Document) -> Result<Vec<Uuid>> {
	let path = root(doc);
	let mut q = scoped_query(&Job {
		tenant: doc.tenant.clone(),
		scope: scope(doc)?,
		path: String::new(),
	});
	q.and_where(Expr::col("doc_kind").eq("topic")).and_where(
		metadata("topic")
			.eq(path.as_str())
			.or(Expr::col("virtual_path").eq(path.as_str())),
	);
	native::query_scalar(&q.to_string(PostgresQueryBuilder))
		.scalar_all(&mut **tx)
		.await
}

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
						// Earlier releases split a topic into `parts/` only, without
						// a first part at the topic's own path.
						.or(Expr::col("doc_kind")
							.eq("topic")
							.and(Expr::col("virtual_path").like("parts/%"))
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
async fn run_dirty(pool: &Pool, rows: Vec<native::Row>) -> Result<usize> {
	let mut by_tenant = BTreeMap::<String, Vec<Uuid>>::new();
	for row in rows {
		by_tenant
			.entry(row.try_get("tenant")?)
			.or_default()
			.push(row.try_get("id")?);
	}
	let mut jobs = BTreeMap::new();
	for (tenant, ids) in by_tenant {
		let mut tx = pool.begin(&TenancyScope::tenant(&tenant)?).await?;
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
		Box::pin(async move { run(&pool, job).await })
	})
	.await
}
/// Orient using only changed inputs. The marker is written with the derived
/// revision, never as an acknowledgement before processing.
pub(crate) async fn sweep(pool: &Pool) -> Result<usize> {
	let maintenance = TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
	let rows = native::query(&dirty_query().to_string(PostgresQueryBuilder))
		.fetch_all(pool.in_scope(&maintenance))
		.await?;
	run_dirty(pool, rows).await
}
/// Run differential synthesis/rebuilds strictly within one Tenant (used after
/// opt-in Episode Promotion and deterministic Unshare so unaffected Tenants are
/// not touched).
pub(crate) async fn sweep_tenant(pool: &Pool, tenant: &str) -> Result<usize> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut query = dirty_query();
	query.and_where(Expr::col("tenant").eq(tenant));
	let rows = native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(pool.in_scope(&scope))
		.await?;
	run_dirty(pool, rows).await
}
async fn run(pool: &Pool, job: Job) -> Result<Attempt> {
	run_job(pool, job).await.map(|(attempt, _)| attempt)
}
async fn run_job(pool: &Pool, job: Job) -> Result<(Attempt, candidates::DraftStatus)> {
	let tenant = TenancyScope::tenant(&job.tenant)?;
	let mut tx = pool.begin(&tenant).await?;
	let mut input = gather(&mut tx, &job).await?;
	tx.commit().await?;
	let signal = std::mem::take(&mut input.signal);
	let pages = tokio::task::spawn_blocking(move || signal.consolidate())
		.await
		.map_err(|_| Error::SemanticUnavailable)?;
	let mut tx = pool.begin(&tenant).await?;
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
	signal: Signal,
	// Titles and summaries are copied to every part and to the index, so each
	// one carries the sources of the document it came from.
	title: String,
	title_sources: Sources,
	summary: Option<(String, Sources)>,
	verified_summary: Option<(DateTime<Utc>, String, Sources)>,
	contributing_nodes: BTreeSet<String>,
	procedure_like: bool,
	multi_task_like: bool,
	tenant_dreaming_active: bool,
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
impl Input {
	fn retitle(&mut self, title: String, sources: &Sources) {
		self.title = title;
		self.title_sources = sources.clone();
	}
	fn summarize(&mut self, meta: &Value, sources: &Sources) {
		if let Some(summary) = meta["summary"].as_str().and_then(sanitize_summary) {
			self.summary = Some((summary, sources.clone()));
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
fn note_text_signals(input: &mut Input, learning: Option<&str>, text: &str) {
	if learning == Some("procedure") || aidash_domain::memory::tacit::is_procedure_text(text) {
		input.procedure_like = true;
	}
	if aidash_domain::memory::tacit::is_multi_task_text(text) {
		input.multi_task_like = true;
	}
}

fn note_origin_nodes(input: &mut Input, meta: &Value) {
	if let Some(node) = meta["origin_node"].as_str().filter(|s| !s.is_empty()) {
		input.contributing_nodes.insert(node.to_owned());
	}
	if let Some(nodes) = meta["contributing_nodes"].as_array() {
		for node in nodes.iter().filter_map(Value::as_str) {
			if !node.is_empty() {
				input.contributing_nodes.insert(node.to_owned());
			}
		}
	}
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
			for a in Amendment::objects()
				.filter(Amendment::field_document_id().eq(doc.id))
				.filter(Amendment::field_tenant().eq(&job.tenant))
				.order_by(&["confirmed_at", "id"])
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
			{
				if a.erased_at.is_some() || a.cleared_at.is_some() || a.superseded_by.is_some() {
					continue;
				}
				let refs: Sources = a.inherited_provenance.0.into_iter().collect();
				if !admit(tx, &job.tenant, &refs, subject(&job.scope), false).await? {
					continue;
				}
				input.read.extend(&refs);
				input.confirm(a.confirmed_at, &a.exact_wording, &refs);
				input.signal.confirmed.push(Direction {
					section: a.stable_section_id,
					confirmed_on: a.confirmed_at.date_naive().to_string(),
					wording: a.exact_wording,
					applicability: a.applicability,
					sources: refs,
				});
			}
		}
		if !doc.revoked {
			let refs = sources(tx, &doc).await?;
			if tenant_dreaming
				&& !candidates::tenant_shareable(tx, &job.tenant, &doc, &refs).await?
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
				input.summarize(meta, &refs);
				note_origin_nodes(&mut input, meta);
				let case = serde_json::from_value(meta["origin_case_id"].clone()).unwrap_or(doc.id);
				let run = serde_json::from_value(meta["origin_run_id"].clone())?;
				if let Some(facts) = meta["facts"].as_array() {
					for fact in facts {
						let text = fact["text"].as_str().ok_or(Error::Forbidden)?;
						note_text_signals(&mut input, fact["learning"].as_str(), text);
						input.signal.episodes.push(Fact {
							text: text.into(),
							case,
							run,
							contradicted: fact["verification"] == "contradicted",
							sources: refs.clone(),
						});
					}
				} else {
					note_text_signals(&mut input, meta["learning"].as_str(), &doc.body);
					input.signal.episodes.push(Fact {
						text: doc.body.clone(),
						case,
						run,
						contradicted: false,
						sources: refs,
					})
				}
			} else {
				if input.title.is_empty() {
					input.retitle(doc.title.clone(), &refs);
				}
				if input.summary.is_none() {
					input.summarize(meta, &refs);
				}
				if meta["processed"] != doc.revision {
					let date = doc.updated_at.date_naive().to_string();
					if meta["edits"].is_array() {
						// The rest of this body was rendered from other inputs.
						let prior = serde_json::from_value(meta["edits"].clone())?;
						input
							.signal
							.edits
							.extend(synthesis::amended(prior, &date, &doc.body, &refs));
					} else {
						input.signal.edits.push((date, doc.body.clone(), refs));
					}
				} else if let Some(edits) = meta["edits"].as_array() {
					for edit in edits {
						input
							.signal
							.edits
							.push(serde_json::from_value(edit.clone())?)
					}
				}
			}
		}
		input.docs.push(doc);
	}
	if tenant_dreaming {
		gather_node_inputs(tx, job, &mut input).await?;
	}
	Ok(input)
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
			.and_where(Expr::col("revoked").eq(false))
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
		if !candidates::tenant_shareable(tx, &job.tenant, &doc, &refs).await? {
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
		input.summarize(meta, &refs);
		covered_nodes.insert(node_name.clone());
		input.contributing_nodes.insert(node_name);
		input.read.extend(&refs);
		let case = serde_json::from_value(meta["origin_case_id"].clone()).unwrap_or(doc.id);
		let run = serde_json::from_value(meta["origin_run_id"].clone())?;
		if let Some(facts) = meta["facts"].as_array() {
			for fact in facts {
				let text = fact["text"].as_str().ok_or(Error::Forbidden)?;
				note_text_signals(input, fact["learning"].as_str(), text);
				input.signal.episodes.push(Fact {
					text: text.into(),
					case,
					run,
					contradicted: fact["verification"] == "contradicted",
					sources: refs.clone(),
				});
			}
		} else {
			note_text_signals(input, meta["learning"].as_str(), &doc.body);
			input.signal.episodes.push(Fact {
				text: doc.body.clone(),
				case,
				run,
				contradicted: false,
				sources: refs,
			});
		}
		input.external_docs.push(doc);
	}
	for (node_name, doc) in deferred_topics {
		let refs = sources(tx, &doc).await?;
		if !candidates::tenant_shareable(tx, &job.tenant, &doc, &refs).await? {
			continue;
		}
		let meta = &doc.metadata.0;
		if covered_nodes.contains(&node_name) {
			if let Some(edits) = meta["edits"].as_array()
				&& !edits.is_empty()
			{
				input.contributing_nodes.insert(node_name);
				input.read.extend(&refs);
				for edit in edits {
					let (_, text, edit_refs): (String, String, Sources) =
						serde_json::from_value(edit.clone())?;
					if !candidates::tenant_shareable(tx, &job.tenant, &doc, &edit_refs).await? {
						continue;
					}
					input.read.extend(&edit_refs);
					for text in statements(&text) {
						note_text_signals(input, None, text);
						input.signal.episodes.push(Fact {
							text: text.to_owned(),
							case: doc.id,
							run: None,
							contradicted: false,
							sources: edit_refs.clone(),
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
		if input.summary.is_none() {
			input.summarize(meta, &refs);
		}
		let case = serde_json::from_value(meta["origin_case_id"].clone()).unwrap_or(doc.id);
		let run = serde_json::from_value(meta["origin_run_id"].clone())?;
		let mut pushed = false;
		// Standalone Node topics contribute unverified extractive facts only;
		// Node-level Verified amendments never auto-verify Tenant scope.
		for trimmed in statements(&doc.body) {
			if trimmed.starts_with("Applies when:") || trimmed.starts_with("[Next part](") {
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
			note_text_signals(input, meta["learning"].as_str(), &clean);
			input.signal.episodes.push(Fact {
				text: clean,
				case,
				run,
				contradicted,
				sources: refs.clone(),
			});
			pushed = true;
		}
		if pushed {
			input.contributing_nodes.insert(node_name);
			input.read.extend(&refs);
			input.external_docs.push(doc);
		}
	}
	Ok(())
}
#[cfg(test)]
mod tests;
