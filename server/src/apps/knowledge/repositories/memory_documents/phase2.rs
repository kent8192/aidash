//! Differential maintenance. The dirty marker belongs to the input revision,
//! so rollback, worker loss and concurrent discovery cannot lose rebuild work.
use super::{Address, Audit, Document, Version, version};
use crate::{
	Error, Result,
	apps::knowledge::models::memory_documents::{
		MemoryAmendment as Amendment, MemoryDocumentSource as Link, MemoryRevocationFence as Fence,
		MemorySharingGrant as Grant, MemorySource as Source,
	},
	database::native::{self, Pool, Transaction as Tx},
};
use aidash_application::{
	memory::synthesis::{Attempt, parallel},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{
	memory::{
		documents::{
			DocumentKind, DocumentPath, MemoryScope, PersonalOwner, ProvenanceRef,
			SourceRevocationKind as Kind,
		},
		synthesis::{self, Direction, Entry, Fact, Signal, Sources},
	},
	nodes::NodeName,
};
use chrono::Utc;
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
	let name = meta["domain"][0]
		.as_str()
		.or_else(|| meta["domain"].as_str())
		.or_else(|| meta["action"].as_str())
		.unwrap_or("general");

	let digest = aidash_domain::semantic::indexing::content_digest(name);
	format!("topics/{}.md", &digest[..24])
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
		for doc in documents(&mut tx, &tenant, ids).await? {
			let scope = scope(&doc)?;
			let path = if doc.doc_kind == "index" && doc.metadata.0["topic"].is_null() {
				String::new()
			} else {
				root(&doc)
			};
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
	parallel(jobs.into_values().collect(), |job| Box::pin(run(pool, job))).await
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
	let tenant = TenancyScope::tenant(&job.tenant)?;
	let mut tx = pool.begin(&tenant).await?;
	let mut input = gather(&mut tx, &job).await?;
	tx.commit().await?;
	let signal = std::mem::take(&mut input.signal);
	let pages = tokio::task::spawn_blocking(move || signal.consolidate())
		.await
		.map_err(|_| Error::SemanticUnavailable)?;
	let mut tx = pool.begin(&tenant).await?;
	let result = publish::commit(&mut tx, &job, input, pages).await?;
	if matches!(result, Attempt::Published) {
		tx.commit().await?
	}
	Ok(result)
}

#[derive(Default)]
struct Input {
	docs: Vec<Document>,
	read: Sources,
	signal: Signal,
	title: String,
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
async fn gather(tx: &mut Tx, job: &Job) -> Result<Input> {
	let mut input = Input::default();
	if job.path.is_empty() {
		return Ok(input);
	}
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
				if a.erased_at.is_some() || a.superseded_by.is_some() {
					continue;
				}
				let refs: Sources = a.inherited_provenance.0.into_iter().collect();
				if !admit(tx, &job.tenant, &refs, subject(&job.scope), false).await? {
					continue;
				}
				input.read.extend(&refs);
				input.signal.confirmed.push(Direction {
					wording: a.exact_wording,
					applicability: a.applicability,
					sources: refs,
				});
			}
		}
		if doc.doc_kind == "index" && doc.metadata.0["rebuild"] == true {
			// A replaced edited index is an immutable input. Only unkeyed edit
			// provenance belongs to the notes; topic links stay separate.
			let refs: Sources = links(tx, &doc, doc.revision)
				.await?
				.iter()
				.filter(|l| l.index_entry_key.is_none())
				.map(reference)
				.collect();
			if admit(tx, &job.tenant, &refs, subject(&job.scope), false).await? {
				input.read.extend(&refs);
				input.title = "Index notes".into();
				let text = doc
					.body
					.lines()
					.filter(|line| !line.starts_with("- [") && !line.starts_with("[More]("))
					.collect::<Vec<_>>()
					.join("\n");
				input
					.signal
					.edits
					.push((doc.updated_at.date_naive().to_string(), text, refs));
			}
		}
		if !doc.revoked {
			let refs = sources(tx, &doc).await?;
			input.read.extend(&refs);
			if doc.doc_kind == "episode" {
				input.title = meta["domain"][0]
					.as_str()
					.or_else(|| meta["action"].as_str())
					.unwrap_or(&doc.title)
					.into();
				let case = serde_json::from_value(meta["origin_case_id"].clone()).unwrap_or(doc.id);
				let run = serde_json::from_value(meta["origin_run_id"].clone())?;
				if let Some(facts) = meta["facts"].as_array() {
					for fact in facts {
						input.signal.episodes.push(Fact {
							text: fact["text"].as_str().ok_or(Error::Forbidden)?.into(),
							case,
							run,
							contradicted: fact["verification"] == "contradicted",
							sources: refs.clone(),
						});
					}
				} else {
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
					input.title = doc.title.clone()
				}
				if meta["processed"] != doc.revision {
					input.signal.edits.push((
						doc.updated_at.date_naive().to_string(),
						doc.body.clone(),
						refs,
					));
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
	Ok(input)
}
#[cfg(test)]
pub(crate) async fn run_with_midflight_hook<F, Fut>(
	pool: &Pool,
	tenant: &str,
	scope: MemoryScope,
	path: &str,
	on_gathered: F,
) -> Result<Attempt>
where
	F: FnOnce() -> Fut,
	Fut: std::future::Future<Output = Result<()>>,
{
	let job = Job {
		tenant: tenant.into(),
		scope,
		path: path.into(),
	};
	let tenancy = TenancyScope::tenant(tenant)?;
	let mut tx = pool.begin(&tenancy).await?;
	let mut input = gather(&mut tx, &job).await?;
	tx.commit().await?;
	let signal = std::mem::take(&mut input.signal);
	let pages = tokio::task::spawn_blocking(move || signal.consolidate())
		.await
		.map_err(|_| Error::SemanticUnavailable)?;
	on_gathered().await?;
	let mut tx = pool.begin(&tenancy).await?;
	let result = publish::commit(&mut tx, &job, input, pages).await?;
	if matches!(result, Attempt::Published) {
		tx.commit().await?;
	}
	Ok(result)
}

#[cfg(test)]
mod tests;
