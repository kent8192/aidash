//! Transactional primitives for authorized document scopes. Callers supply
//! an admitted scope and commit provenance in the same Tenant transaction.
//! During shadow coexistence, no Hindsight path reads or writes these rows.
use crate::apps::knowledge::models::memory_documents::{
	MemoryDocument as Document, MemoryDocumentVersion as Version,
};
use crate::{Error, Result};
use aidash_domain::memory::documents::{DocumentKind, DocumentPath, MemoryScope, PersonalOwner};
use chrono::Utc;
use reinhardt::db::{
	associations::ForeignKeyField,
	orm::{AtomicTransaction, Model, query::FieldAssignment},
};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{backends::TransactionExecutor, orm::execution::convert_values},
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use uuid::Uuid;

pub(crate) struct Address<'a> {
	pub tenant: &'a str,
	pub scope: &'a MemoryScope,
	pub path: &'a DocumentPath,
}

impl Address<'_> {
	/// All dimensions of the active path key, including Home and Duty generation.
	pub async fn load(&self, tx: &mut dyn TransactionExecutor) -> Result<Option<Document>> {
		self.find(tx, false).await
	}
	pub async fn find(
		&self,
		tx: &mut dyn TransactionExecutor,
		lock: bool,
	) -> Result<Option<Document>> {
		let query = Document::objects()
			.filter(Document::field_tenant().eq(self.tenant))
			.filter(Document::field_virtual_path().eq(self.path.as_str()))
			.filter(Document::field_revoked().eq(false));
		let query = match self.scope {
			MemoryScope::Tenant => query.filter(Document::field_scope_kind().eq("tenant")),
			MemoryScope::Node(node) => query
				.filter(Document::field_scope_kind().eq("node"))
				.filter(Document::field_node().eq(Some(node.as_str().to_owned()))),
			MemoryScope::Personal(owner) => {
				let personal = query.filter(Document::field_scope_kind().eq("personal"));
				match owner {
					PersonalOwner::Subject(id) => personal
						.filter(Document::field_owner_kind().eq(Some("subject".to_owned())))
						.filter(Document::field_owner_id().eq(Some(id.clone()))),
					PersonalOwner::Duty {
						duty_id,
						thread_generation,
					} => personal
						.filter(Document::field_owner_kind().eq(Some("duty".to_owned())))
						.filter(Document::field_owner_id().eq(Some(duty_id.to_string())))
						.filter(Document::field_thread_generation().eq(Some(*thread_generation))),
					PersonalOwner::RemoteParticipant {
						home_node,
						participant,
					} => personal
						.filter(
							Document::field_owner_kind().eq(Some("remote_participant".to_owned())),
						)
						.filter(Document::field_home_node().eq(Some(home_node.clone())))
						.filter(Document::field_owner_id().eq(Some(participant.clone()))),
				}
			}
		};
		let rows = if lock {
			query.select_for_update().all_with_executor(tx).await
		} else {
			query.all_with_executor(tx).await
		};
		Ok(rows.map_err(FrameworkError::from)?.pop())
	}

	/// Start unverified. Confirmation belongs to the separate amendment path.
	pub async fn create(
		&self,
		tx: &mut dyn TransactionExecutor,
		kind: DocumentKind,
		title: &str,
		body: &str,
		audit: Audit<'_>,
	) -> Result<Document> {
		let row = self.new_document(kind, title, body);
		Document::objects()
			.insert_with_executor(tx, &row)
			.await
			.map_err(FrameworkError::from)?;
		snapshot(tx, &row, audit).await?;
		Ok(row)
	}
	pub(crate) fn row(&self, kind: DocumentKind, title: &str, body: &str) -> Document {
		self.new_document(kind, title, body)
	}
	pub fn new_document(&self, kind: DocumentKind, title: &str, body: &str) -> Document {
		let now = Utc::now();
		let mut row = Document {
			id: Uuid::new_v4(),
			tenant: self.tenant.into(),
			scope_kind: "tenant".into(),
			node: None,
			owner_kind: None,
			owner_id: None,
			thread_generation: None,
			home_node: None,
			virtual_path: self.path.as_str().into(),
			doc_kind: match kind {
				DocumentKind::Index => "index",
				DocumentKind::Topic => "topic",
				DocumentKind::Episode => "episode",
			}
			.into(),
			title: title.into(),
			body: body.into(),
			categories: None,
			time_from: None,
			time_through: None,
			maturity: "episode".into(),
			verification: "unverified".into(),
			revision: 1,
			revoked: false,
			metadata: serde_json::json!({}).into(),
			created_at: now,
			updated_at: now,
		};
		match self.scope {
			MemoryScope::Tenant => {}
			MemoryScope::Node(node) => {
				row.scope_kind = "node".into();
				row.node = Some(node.as_str().into());
			}
			MemoryScope::Personal(owner) => {
				row.scope_kind = "personal".into();
				let (kind, id) = match owner {
					PersonalOwner::Subject(id) => ("subject", id.clone()),
					PersonalOwner::Duty {
						duty_id,
						thread_generation,
					} => {
						row.thread_generation = Some(*thread_generation);
						("duty", duty_id.to_string())
					}
					PersonalOwner::RemoteParticipant {
						home_node,
						participant,
					} => {
						row.home_node = Some(home_node.clone());
						("remote_participant", participant.clone())
					}
				};
				row.owner_kind = Some(kind.into());
				row.owner_id = Some(id);
			}
		}
		row
	}
}

#[derive(Clone, Copy)]
pub(crate) struct Audit<'a> {
	pub editor_kind: &'a str,
	pub reason: &'a str,
	pub idempotency_key: &'a str,
}

/// Keep at most the latest 32 consecutive revisions. Retention never touches
/// provenance or confirmed amendments, which have independent lifetimes.
pub(crate) async fn snapshot(
	tx: &mut dyn TransactionExecutor,
	row: &Document,
	audit: Audit<'_>,
) -> Result<()> {
	const SNAPSHOTS: i64 = 32;
	let version = version(row, audit);
	Version::objects()
		.insert_with_executor(tx, &version)
		.await
		.map_err(FrameworkError::from)?;
	if row.revision > SNAPSHOTS {
		let (sql, values) = Query::delete()
			.from_table(Alias::new(Version::table_name()))
			.and_where(Expr::col("tenant").eq(row.tenant.as_str()))
			.and_where(Expr::col("document_id").eq(Expr::value(row.id)))
			.and_where(Expr::col("revision").lte(row.revision - SNAPSHOTS))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

/// Hide a loaded document without deleting its history or affecting a new
/// document at the same path. A concurrent revision change requires a retry.
pub(crate) async fn revoke(tx: &mut AtomicTransaction, row: &Document) -> Result<()> {
	let changed = Document::objects()
		.filter(Document::field_tenant().eq(&row.tenant))
		.filter(Document::field_id().eq(row.id))
		.filter(Document::field_revision().eq(row.revision))
		.filter(Document::field_revoked().eq(false))
		.update_fields_with_conn::<_, _, FieldAssignment>(
			tx,
			vec![
				(Document::field_revoked(), true).into(),
				(Document::field_updated_at(), Utc::now()).into(),
			],
		)
		.await?;
	if changed != 1 {
		return Err(Error::Conflict("memory revision unavailable".into()));
	}
	Ok(())
}

#[cfg(test)]
mod tests;

pub(crate) fn version(row: &Document, audit: Audit<'_>) -> Version {
	Version {
		id: Uuid::new_v4(),
		tenant: row.tenant.clone(),
		document: ForeignKeyField::new(),
		document_id: row.id,
		revision: row.revision,
		body: row.body.clone(),
		metadata: row.metadata.clone(),
		editor_kind: audit.editor_kind.into(),
		reason: audit.reason.into(),
		idempotency_key: audit.idempotency_key.into(),
		created_at: row.updated_at,
	}
}
pub(crate) mod phase2;

/// Journal sources are identified by the Run UUID, across all grants and
/// document revisions. Retain the source identity as a do-not-relearn fence.
pub(crate) async fn erase_journal(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	run: Uuid,
) -> Result<()> {
	use crate::database::native;
	use reinhardt::query::{
		BinOper, Expr, ExprTrait, IntoIden as _, LockType, PostgresQueryBuilder, Query,
		QueryStatementBuilder, SimpleExpr, types::PgBinOper,
	};
	use serde_json::json;
	let rows = native::query(
		&Query::select()
			.columns(["id", "source_revision", "fence_epoch"])
			.from("memory_sources")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("source_kind").is_in(["run", "context_journal"]))
			.and_where(
				SimpleExpr::FunctionCall("lower".into_iden(), vec![Expr::col("source_key").into()])
					.eq(run.to_string()),
			)
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **tx)
	.await?;
	for row in rows {
		let source: Uuid = row.try_get("id")?;
		let revision: i64 = row.try_get("source_revision")?;
		let epoch = row
			.try_get::<i64>("fence_epoch")?
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("memory fence overflow".into()))?;
		native::query(
			&Query::update()
				.table("memory_sources")
				.value("status", "revoked")
				.value("revocation_kind", "erasure")
				.value("do_not_relearn", true)
				.value("metadata", json!({}))
				.value("fence_epoch", epoch)
				.and_where(Expr::col("id").eq(Expr::value(source)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		native::query(
			&Query::insert()
				.into_table("memory_revocation_fences")
				.columns([
					"id",
					"tenant",
					"source_id",
					"source_revision",
					"revocation_kind",
					"fence_epoch",
					"created_at",
				])
				.values_panic([
					Expr::value(Uuid::new_v4()),
					Expr::value(tenant),
					Expr::value(source),
					Expr::value(revision),
					Expr::value("erasure"),
					Expr::value(epoch),
					Expr::value(Utc::now()),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		native::query(
			&Query::update()
				.table("memory_sharing_grants")
				.value("revoked_at", Utc::now())
				.and_where(Expr::col("source_id").eq(Expr::value(source)))
				.and_where(Expr::col("revoked_at").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		let mut docs: Vec<Uuid> = native::query_scalar(
			&Query::select()
				.column("document_id")
				.from("memory_document_sources")
				.and_where(Expr::col("source_id").eq(Expr::value(source)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **tx)
		.await?;
		let inherited: Vec<Uuid> = native::query_scalar(
			&Query::update()
				.table("memory_amendments")
				.value("exact_wording", "")
				.value("applicability", "")
				.value("erased_at", Utc::now())
				.and_where(Expr::col("inherited_provenance").binary(
					BinOper::PgOperator(PgBinOper::Contains),
					Expr::value(json!([{"source_id":source}])),
				))
				.returning(["document_id"])
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **tx)
		.await?;
		docs.extend(inherited);
		if !docs.is_empty() {
			native::query(
				&Query::update()
					.table("memory_documents")
					.value("revoked", true)
					.value("body", "")
					.value("title", "")
					.value("categories", Option::<serde_json::Value>::None)
					.value("metadata", json!({}))
					.value("updated_at", Utc::now())
					.and_where(Expr::col("id").is_in(docs.iter().copied().map(Expr::value)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			native::query(
				&Query::delete()
					.from_table("memory_document_versions")
					.and_where(Expr::col("document_id").is_in(docs.into_iter().map(Expr::value)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
	}
	Ok(())
}
