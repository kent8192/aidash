//! Scope and generation are applied before search, including to metadata.
//! The immutable journal deliberately has no FK to a purgeable snapshot.
use crate::{Error, Result, database::native};
use aidash_domain::memory::{
	documents::{MemoryScope, PersonalOwner, ProvenanceRef},
	lookup::{Lookup, SCAN},
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, IntoValue, LockType, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, SelectStatement,
};
use serde_json::{Value, json};
use uuid::Uuid;

type Tx = dyn TransactionExecutor;

#[derive(Clone, Copy)]
pub(crate) enum Reader {
	Run(Uuid),
	Grant(Uuid),
}
impl Reader {
	fn key(self) -> (&'static str, &'static str, Uuid) {
		match self {
			Self::Run(id) => ("memory_document_reads", "run_id", id),
			Self::Grant(id) => ("memory_remote_document_reads", "grant_id", id),
		}
	}
}

fn scoped_all(tenant: &str, scope: &MemoryScope) -> SelectStatement {
	let mut q = Query::select();
	q.from(Alias::new("memory_documents"))
		.and_where(Expr::col("tenant").eq(tenant));
	let kind = match scope {
		MemoryScope::Tenant => "tenant",
		MemoryScope::Node(node) => {
			q.and_where(Expr::col("node").eq(node.as_str()));
			"node"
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
			q.and_where(Expr::col("owner_kind").eq(kind))
				.and_where(Expr::col("owner_id").eq(id));
			"personal"
		}
	};
	q.and_where(Expr::col("scope_kind").eq(kind));
	q
}

fn scoped(tenant: &str, scope: &MemoryScope) -> SelectStatement {
	let mut q = scoped_all(tenant, scope);
	q.and_where(Expr::col("revoked").eq(false));
	q
}

/// A glossary key is a single query-safe token, namespaced even inside
/// PGroonga's expansion function. The original literal remains a candidate.
pub(crate) async fn glossary(
	tx: &mut Tx,
	tenant: &str,
	term: &str,
) -> Result<(Vec<String>, Option<String>)> {
	let key = aidash_domain::registry::rules::digest(&json!([tenant, term]))[7..].to_owned();
	let row = native::query(
		&Query::select()
			.column(Alias::new("synonyms"))
			.expr_as(
				Expr::cust_with_values(
					"pgroonga_query_expand('memory_synonyms','term','synonyms',?)",
					[Expr::value(key.clone())],
				),
				Alias::new("expanded"),
			)
			.from(Alias::new("memory_synonyms"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("term").eq(key))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	match row {
		Some(r) => Ok((r.try_get("synonyms")?, Some(r.try_get("expanded")?))),
		None => Ok((vec![], None)),
	}
}

pub(crate) struct Document {
	pub id: Uuid,
	pub revision: i64,
	pub path: String,
	pub title: String,
	pub bytes: usize,
}

pub(crate) async fn candidates(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	request: &Lookup,
	generation: DateTime<Utc>,
	after: Option<Uuid>,
	expanded: Option<&str>,
) -> Result<Vec<Document>> {
	let mut q = scoped(tenant, scope);
	q.columns(["id", "revision", "virtual_path"].map(Alias::new))
		.expr_as(Expr::cust("left(title, 256)"), Alias::new("title"))
		.expr_as(Expr::cust("octet_length(body)"), Alias::new("bytes"));
	let prefix = match request {
		Lookup::List(p) => p.path_prefix.as_deref(),
		Lookup::Read(p) => {
			q.and_where(Expr::col("virtual_path").eq(p.path.as_str()));
			None
		}
		Lookup::Grep(p) => {
			if let Some(category) = &p.category {
				q.and_where(Expr::cust_with_values(
					"categories @> ?",
					[Expr::value(json!([category]))],
				));
			}
			if let Some(lower) = p.after {
				q.cond_where(
					Condition::any()
						.add(Expr::col("time_through").is_null())
						.add(Expr::col("time_through").gt(Expr::value(lower))),
				);
			}
			if let Some(upper) = p.before {
				q.cond_where(
					Condition::any()
						.add(Expr::col("time_from").is_null())
						.add(Expr::col("time_from").lt(Expr::value(upper))),
				);
			}
			if !p.regex {
				let mut matches = Condition::any().add(Expr::cust_with_values(
					"body &@ ?",
					[Expr::value(p.query.as_str())],
				));
				if let Some(expanded) = expanded {
					matches = matches.add(Expr::cust_with_values(
						"body &@~ ?",
						[Expr::value(expanded)],
					));
				}
				q.cond_where(matches);
			}
			p.path_prefix.as_deref()
		}
	};
	if let Some(prefix) = prefix {
		q.and_where(Expr::cust_with_values(
			"starts_with(virtual_path, ?)",
			[Expr::value(prefix)],
		));
	}
	if let Some(id) = after {
		q.and_where(Expr::col("id").gt(Expr::value(id)));
	}
	if !matches!(request, Lookup::Read(_)) {
		q.and_where(Expr::col("updated_at").lte(Expr::value(generation)));
	}
	let rows = native::query(
		&q.order_by(Alias::new("id"), Order::Asc)
			.limit((SCAN.max_documents + 1) as u64)
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	rows.into_iter()
		.map(|row| {
			Ok(Document {
				id: row.try_get("id")?,
				revision: row.try_get("revision")?,
				path: row.try_get("virtual_path")?,
				title: row.try_get("title")?,
				bytes: row.try_get::<i32>("bytes")? as usize,
			})
		})
		.collect()
}

pub(crate) async fn body(
	tx: &mut Tx,
	tenant: &str,
	doc: &Document,
	revision: i64,
) -> Result<String> {
	let (table, id) = if revision == doc.revision {
		("memory_documents", "id")
	} else {
		("memory_document_versions", "document_id")
	};
	native::query_scalar(
		&Query::select()
			.column(Alias::new("body"))
			.from(Alias::new(table))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col(id).eq(Expr::value(doc.id)))
			.and_where(Expr::col("revision").eq(revision))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?
	.ok_or(Error::Forbidden)
}

pub(crate) async fn provenance(
	tx: &mut Tx,
	tenant: &str,
	id: Uuid,
	revision: i64,
) -> Result<Vec<ProvenanceRef>> {
	native::query(
		&Query::select()
			.columns(["source_id", "source_revision", "grant_id"].map(Alias::new))
			.from(Alias::new("memory_document_sources"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("document_id").eq(Expr::value(id)))
			.and_where(Expr::col("document_revision").eq(revision))
			.order_by(Alias::new("id"), Order::Asc)
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|row| {
		Ok(ProvenanceRef {
			source_id: row.try_get("source_id")?,
			source_revision: row.try_get("source_revision")?,
			grant_id: row.try_get("grant_id")?,
		})
	})
	.collect()
}

pub(crate) async fn authorized(
	tx: &mut Tx,
	tenant: &str,
	subjects: &[String],
	scope: &MemoryScope,
	sources: &[ProvenanceRef],
) -> Result<bool> {
	for source in sources {
		let row = native::query(
			&Query::select()
				.columns(
					["do_not_relearn", "status", "revocation_kind", "grant_id"].map(Alias::new),
				)
				.from(Alias::new("memory_sources"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").eq(Expr::value(source.source_id)))
				.and_where(Expr::col("source_revision").eq(source.source_revision))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?;
		let Some(row) = row else { return Ok(false) };
		let kind = row.try_get::<Option<String>>("revocation_kind")?;
		let revoked = row.try_get::<String>("status")? == "revoked";
		if row.try_get::<bool>("do_not_relearn")?
			|| match kind.as_deref() {
				Some("unshare") => source.grant_id == row.try_get::<Option<Uuid>>("grant_id")?,
				Some("access_loss") => false, // subject-specific fences below
				Some(_) => true,
				None => revoked,
			} {
			return Ok(false);
		}
		if let Some(grant) = source.grant_id {
			let mut q = Query::select();
			q.column(Alias::new("id"))
				.from(Alias::new("memory_sharing_grants"))
				.and_where(Expr::col("id").eq(Expr::value(grant)))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("source_id").eq(Expr::value(source.source_id)))
				.and_where(Expr::col("source_revision").eq(source.source_revision))
				.and_where(Expr::col("revoked_at").is_null());
			if let MemoryScope::Node(node) = scope {
				q.cond_where(
					Condition::any()
						.add(Expr::col("scope_kind").eq("tenant"))
						.add(Expr::col("node").eq(node.as_str())),
				);
			} else if matches!(scope, MemoryScope::Tenant) {
				q.and_where(Expr::col("scope_kind").eq("tenant"));
			}
			if native::query(&q.lock(LockType::Share).to_string(PostgresQueryBuilder))
				.fetch_optional(&mut *tx)
				.await?
				.is_none()
			{
				return Ok(false);
			}
		}
		let fences = native::query(
			&Query::select()
				.columns(["revocation_kind", "grant_id", "subject"].map(Alias::new))
				.from(Alias::new("memory_revocation_fences"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("source_id").eq(Expr::value(source.source_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		for fence in fences {
			match fence.try_get::<String>("revocation_kind")?.as_str() {
				"access_loss" if !subjects.contains(&fence.try_get("subject")?) => {}
				"unshare" if Some(fence.try_get("grant_id")?) != source.grant_id => {}
				_ => return Ok(false),
			}
		}
	}
	Ok(true)
}

pub(crate) async fn record(
	tx: &mut Tx,
	tenant: &str,
	reader: Reader,
	id: Uuid,
	revision: i64,
	scope: &MemoryScope,
	sources: &[ProvenanceRef],
) -> Result<()> {
	let (table, key, reader) = reader.key();
	native::query(
		&Query::insert()
			.into_table(Alias::new(table))
			.columns(
				[
					"tenant",
					key,
					"document_id",
					"revision",
					"scope",
					"provenance",
				]
				.map(Alias::new),
			)
			.values_panic([
				tenant.into_value(),
				reader.into_value(),
				id.into_value(),
				revision.into_value(),
				json!(scope).into_value(),
				json!(sources).into_value(),
			])
			.on_conflict(
				OnConflict::columns(["tenant", key, "document_id", "revision"].map(Alias::new))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

pub(crate) async fn reads(
	tx: &mut Tx,
	tenant: &str,
	reader: Reader,
) -> Result<Vec<(MemoryScope, Uuid, i64, Vec<ProvenanceRef>)>> {
	let (table, key, id) = reader.key();
	native::query(
		&Query::select()
			.columns(["scope", "document_id", "revision", "provenance"].map(Alias::new))
			.from(Alias::new(table))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col(key).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|r| {
		Ok((
			serde_json::from_value(r.try_get::<Value>("scope")?)?,
			r.try_get("document_id")?,
			r.try_get("revision")?,
			serde_json::from_value(r.try_get("provenance")?)?,
		))
	})
	.collect()
}
pub(crate) async fn active(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	id: Uuid,
	revision: i64,
	per_entry_provenance: bool,
) -> Result<bool> {
	let Some(row) = native::query(
		&scoped_all(tenant, scope)
			.columns(["doc_kind", "revoked"].map(Alias::new))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").gte(revision))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	else {
		return Ok(false);
	};
	let revoked: bool = row.try_get("revoked")?;
	if !revoked {
		return Ok(true);
	}
	// An L0 INDEX document carries per-delivered-entry provenance (checked by
	// `authorized` immediately after). Rotating or revoking the shared INDEX
	// container when an unrelated entry is withdrawn must not poison Runs whose
	// delivered entries remain authorized (ADR 0217 / ADR 0218).
	let doc_kind: String = row.try_get("doc_kind")?;
	Ok(doc_kind == "index" && per_entry_provenance)
}

pub(crate) async fn run_thread(tx: &mut Tx, tenant: &str, run: Uuid) -> Result<Uuid> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
}
