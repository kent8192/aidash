//! Scope and generation are applied before search, including to metadata.
//! The immutable journal deliberately has no FK to a purgeable snapshot.
use crate::{Error, Result, database::native};
use aidash_domain::memory::{
	documents::{MemoryScope, PersonalOwner, ProvenanceRef},
	l0::{NODE_INDEX_PATH, PERSONAL_INDEX_FALLBACK_PATH, PERSONAL_INDEX_PATH, TENANT_INDEX_PATH},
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
	recovery: Option<&dyn aidash_application::ports::memory::MemoryRecovery>,
) -> Result<bool> {
	if let Some(recovery) = recovery {
		recovery.require_serving()?;
	}
	for source in sources {
		let row = native::query(
			&Query::select()
				.columns(
					[
						"do_not_relearn",
						"status",
						"revocation_kind",
						"grant_id",
						"fence_epoch",
					]
					.map(Alias::new),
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
		let fence_epoch = row.try_get::<i64>("fence_epoch")?;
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
				.columns(["revocation_kind", "grant_id", "subject", "fence_epoch"].map(Alias::new))
				.from(Alias::new("memory_revocation_fences"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("source_id").eq(Expr::value(source.source_id)))
				.order_by(Alias::new("fence_epoch"), Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		let mut logged = Vec::with_capacity(fences.len());
		for (index, fence) in fences.into_iter().enumerate() {
			let epoch = fence.try_get::<i64>("fence_epoch")?;
			if epoch != index as i64 + 1 {
				return Ok(false);
			}
			let revocation_kind = fence.try_get::<String>("revocation_kind")?;
			let grant_id = fence.try_get::<Option<Uuid>>("grant_id")?;
			let subject = fence.try_get::<Option<String>>("subject")?;
			let decoded = super::memory_documents::phase2::fences::decode_kind(
				&revocation_kind,
				grant_id,
				subject.as_deref(),
			)?;
			if super::memory_documents::phase2::fences::denies_any(&decoded, source, subjects) {
				return Ok(false);
			}
			logged.push(decoded);
		}
		if let Some(recovery) = recovery {
			let external = recovery.withdrawals(source.source_id)?;
			if fence_epoch != logged.len() as i64
				|| logged != external
				|| external.iter().any(|entry| {
					super::memory_documents::phase2::fences::denies_any(entry, source, subjects)
				}) {
				return Ok(false);
			}
		}
	}
	Ok(true)
}

pub(crate) struct IndexDocument {
	pub id: Uuid,
	pub revision: i64,
	pub path: String,
	pub body: String,
}

pub(crate) struct ThreadL0Meta {
	pub created_by: String,
	pub node_readable: bool,
	pub card_thread_id: Option<Uuid>,
	pub incoming_admission: Option<Uuid>,
	pub conducted: bool,
}

pub(crate) async fn duty_thread_id(
	tx: &mut Tx,
	tenant: &str,
	duty_id: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("duties"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(duty_id)))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

pub(crate) async fn thread_l0_meta(
	tx: &mut Tx,
	tenant: &str,
	thread_id: Uuid,
) -> Result<Option<ThreadL0Meta>> {
	let row = native::query(
		&Query::select()
			.columns([
				"created_by",
				"node_readable",
				"card_thread_id",
				"incoming_admission",
				"conducted",
			])
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(thread_id)))
			.and_where(Expr::col("deleted_at").is_null())
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	row.map(|r| {
		Ok(ThreadL0Meta {
			created_by: r.try_get("created_by")?,
			node_readable: r.try_get("node_readable")?,
			card_thread_id: r.try_get("card_thread_id")?,
			incoming_admission: r.try_get("incoming_admission")?,
			conducted: r.try_get("conducted")?,
		})
	})
	.transpose()
}

/// Fetch the single top-level active `Memory Index` document for `scope`.
/// Personal prefers `MEMORY.md` per ADR 0217 and falls back to `INDEX.md`.
pub(crate) async fn index_document(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
) -> Result<Option<IndexDocument>> {
	let mut q = scoped(tenant, scope);
	q.columns(["id", "revision", "virtual_path", "body"].map(Alias::new))
		.and_where(Expr::col("doc_kind").eq("index"));
	match scope {
		MemoryScope::Tenant => {
			q.and_where(Expr::col("virtual_path").eq(TENANT_INDEX_PATH));
		}
		MemoryScope::Node(_) => {
			q.and_where(Expr::col("virtual_path").eq(NODE_INDEX_PATH));
		}
		MemoryScope::Personal(_) => {
			q.and_where(
				Expr::col("virtual_path")
					.is_in([PERSONAL_INDEX_PATH, PERSONAL_INDEX_FALLBACK_PATH]),
			)
			.order_by_expr(
				Expr::cust_with_values(
					"CASE WHEN virtual_path = ? THEN 0 ELSE 1 END",
					[Expr::value(PERSONAL_INDEX_PATH)],
				),
				Order::Asc,
			);
		}
	}
	let row = native::query(
		&q.order_by(Alias::new("id"), Order::Asc)
			.limit(1)
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	row.map(|r| {
		Ok(IndexDocument {
			id: r.try_get("id")?,
			revision: r.try_get("revision")?,
			path: r.try_get("virtual_path")?,
			body: r.try_get("body")?,
		})
	})
	.transpose()
}

/// Read the body of an active document at the exact recorded `revision`
/// without substituting a newer un-rechecked revision.
pub(crate) async fn document_body_at_revision(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	id: Uuid,
	revision: i64,
) -> Result<Option<String>> {
	let row = native::query(
		&scoped(tenant, scope)
			.columns(["revision", "body"].map(Alias::new))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").gte(revision))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let current: i64 = row.try_get("revision")?;
	if current == revision {
		return Ok(Some(row.try_get("body")?));
	}
	native::query_scalar(
		&Query::select()
			.column(Alias::new("body"))
			.from(Alias::new("memory_document_versions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("document_id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(revision))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

pub(crate) async fn provenance_entries(
	tx: &mut Tx,
	tenant: &str,
	id: Uuid,
	revision: i64,
) -> Result<Vec<(Option<String>, ProvenanceRef)>> {
	native::query(
		&Query::select()
			.columns(
				[
					"index_entry_key",
					"source_id",
					"source_revision",
					"grant_id",
				]
				.map(Alias::new),
			)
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
		Ok((
			row.try_get("index_entry_key")?,
			ProvenanceRef {
				source_id: row.try_get("source_id")?,
				source_revision: row.try_get("source_revision")?,
				grant_id: row.try_get("grant_id")?,
			},
		))
	})
	.collect()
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
	let inserted = native::query(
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
	.execute(&mut *tx)
	.await?;
	if inserted.rows_affected() > 0 || sources.is_empty() {
		return Ok(());
	}
	// Union newly delivered entries' provenance with any earlier read of this
	// exact `(document_id, revision)` (e.g. L0 delivered Entry A, then
	// `memory_read` delivered Entry B).
	let existing: Value = native::query_scalar(
		&Query::select()
			.column(Alias::new("provenance"))
			.from(Alias::new(table))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col(key).eq(Expr::value(reader)))
			.and_where(Expr::col("document_id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(revision))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	let mut merged: Vec<ProvenanceRef> = serde_json::from_value(existing)?;
	let before = merged.len();
	for source in sources {
		if !merged.contains(source) {
			merged.push(*source);
		}
	}
	if merged.len() == before {
		return Ok(());
	}
	native::query(
		&Query::update()
			.table(Alias::new(table))
			.value(Alias::new("provenance"), json!(merged))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col(key).eq(Expr::value(reader)))
			.and_where(Expr::col("document_id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(revision))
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
