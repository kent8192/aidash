//! Immutable definitions on a caller-owned native transaction. These reads and
//! writes reach only the Registry of the Tenant whose scope the transaction was
//! opened in (`aidash.tenant`), the condition row-level security enforces for
//! Tenant-owned tables (#265); outside a Tenant scope they see nothing.
use super::{AgentKnowledge, AgentKnowledgeImage, AgentKnowledgeText, Definition};
use crate::apps::registry::serializers::contracts::Entry;
use crate::{Error, Result};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, QueryRow};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use serde_json::Value;

/// The Tenant of the transaction's scope; empty outside a Tenant scope.
const SCOPE_TENANT: &str = "current_setting('aidash.tenant', true)";
/// The same Tenant for an insert, absent (and refused) outside a Tenant scope.
const INSERT_TENANT: &str = "NULLIF(current_setting('aidash.tenant', true), '')";

pub(crate) async fn scope_tenant(tx: &mut dyn TransactionExecutor) -> Result<String> {
	let row = tx
		.fetch_one(&format!("SELECT {SCOPE_TENANT} AS tenant"), vec![])
		.await?;
	let value = QueryRow::from_backend_row(row).data;
	Ok(value["tenant"].as_str().unwrap_or_default().to_owned())
}

impl Definition {
	pub(crate) async fn read_of(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		id: &str,
		version: &str,
	) -> Result<Entry> {
		if let Some(definition) =
			aidash_domain::registry::bindings::memory_defaults::definition(id, version)?
		{
			return Ok(definition);
		}
		Ok(serde_json::from_value(
			definition_of(tx, tenant, id, version)
				.await?
				.metadata
				.into_inner(),
		)?)
	}
	pub(crate) async fn read_in(
		tx: &mut dyn TransactionExecutor,
		id: &str,
		version: &str,
	) -> Result<Entry> {
		if let Some(definition) =
			aidash_domain::registry::bindings::memory_defaults::definition(id, version)?
		{
			return Ok(definition);
		}
		Ok(serde_json::from_value(
			definition(tx, id, version).await?.metadata.into_inner(),
		)?)
	}

	/// Lock the exact local pins in the same order as individual gateway
	/// locks. Tenant sessions always use the gateway, including preview.
	pub(crate) async fn pinned_in(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		keys: std::collections::BTreeSet<(String, String)>,
	) -> Result<std::collections::BTreeMap<(String, String), Value>> {
		use crate::database::lock_order::{self, GatewayLock};
		use reinhardt::query::{Condition, Order};

		if keys.is_empty() {
			return Ok(Default::default());
		}
		let mut direct = Query::select();
		if crate::database::gateway_locks::deployment(tx) {
			let mut pairs = Condition::any();
			for (id, version) in &keys {
				pairs = pairs.add(
					Condition::all()
						.add(Expr::col("id").eq(Expr::value(id.as_str())))
						.add(Expr::col("version").eq(Expr::value(version.as_str()))),
				);
			}
			// orm-query-exception: projection with an ordered share lock on exact pairs.
			direct
				.columns(["id", "version", "metadata"].map(Alias::new))
				.from(Alias::new(Definition::table_name()))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(
					Expr::col("kind").is_in(
						aidash_domain::registry::rules::REGISTRY_KINDS
							.iter()
							.copied(),
					),
				)
				.cond_where(pairs)
				.order_by_expr(
					Expr::cust(r#"(id || '@' || version) COLLATE "C""#),
					Order::Asc,
				);
		}
		let rows =
			lock_order::gateway_rows(tx, direct, GatewayLock::Definitions(keys).late(), None)
				.await?;
		let mut found = std::collections::BTreeMap::new();
		for row in rows {
			found.insert(
				(row.try_get("id")?, row.try_get("version")?),
				row.try_get("metadata")?,
			);
		}
		Ok(found)
	}

	/// Reads a stored definition without taking a `Registry` lock so callers
	/// can discover a full binding closure and lock its keys in ascending order.
	pub(crate) async fn read_in_unlocked(
		tx: &mut dyn TransactionExecutor,
		id: &str,
		version: &str,
	) -> Result<Option<Entry>> {
		if let Some(definition) =
			aidash_domain::registry::bindings::memory_defaults::definition(id, version)?
		{
			return Ok(Some(definition));
		}
		let (sql, values) = Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new(Definition::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::cust(SCOPE_TENANT)))
			.and_where(Expr::col("kind").is_in(aidash_domain::registry::rules::stored_kinds()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("version").eq(Expr::value(version)))
			.build(PostgresQueryBuilder);
		let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
			return Err(Error::NotFound(format!("entity {id}@{version}")));
		};
		let row: Definition = serde_json::from_value(QueryRow::from_backend_row(row).data)?;
		Ok(Some(serde_json::from_value(row.metadata.into_inner())?))
	}
}

/// The gateway checks the scoped Tenant, ID, version and Registry kind under
/// FOR SHARE. System declarations only need this proof of registration (ADR 0202).
pub(crate) async fn require_definition(
	tx: &mut dyn TransactionExecutor,
	id: &str,
	version: &str,
) -> Result<()> {
	if !crate::database::lock_order::gateway_found_late(
		tx,
		crate::database::lock_order::GatewayLock::Definition {
			id: id.to_owned(),
			version: version.to_owned(),
		},
	)
	.await?
	{
		return Err(Error::NotFound(format!("entity {id}@{version}")));
	}
	Ok(())
}

pub(crate) async fn definition(
	tx: &mut dyn TransactionExecutor,
	id: &str,
	version: &str,
) -> Result<Definition> {
	require_definition(tx, id, version).await?;
	definition_where(tx, Expr::cust(SCOPE_TENANT).into(), id, version, false).await
}

/// A definition of a named Tenant, for work in a Deployment Scope that acts
/// for one Tenant at a time, such as memory maintenance.
pub(crate) async fn definition_of(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: &str,
	version: &str,
) -> Result<Definition> {
	definition_where(tx, Expr::value(tenant).into(), id, version, true).await
}

async fn definition_where(
	tx: &mut dyn TransactionExecutor,
	tenant: SimpleExpr,
	id: &str,
	version: &str,
	direct_lock: bool,
) -> Result<Definition> {
	// orm-query-exception: the Tenant may be the scope's SQL expression, and the caller may take a row lock.
	let mut selection = Query::select();
	selection
		.column(ColumnRef::Asterisk)
		.from(Alias::new(Definition::table_name()))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("kind").is_in(aidash_domain::registry::rules::stored_kinds()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("version").eq(Expr::value(version)));
	let row = if direct_lock {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		let keys = vec![LockKey::Text(format!("{id}@{version}"))];
		let behavior = lock_order::late_in(tx, LockResource::Registry, &keys).await?;
		lock_order::query_optional(
			tx,
			LockResource::Registry,
			keys,
			LockMode::Share,
			behavior,
			selection,
			None,
		)
		.await?
		.map(crate::database::native::Row::into_inner)
	} else {
		let (sql, values) = selection.build(PostgresQueryBuilder);
		tx.fetch_optional(&sql, convert_values(values)).await?
	}
	.ok_or_else(|| Error::NotFound(format!("entity {id}@{version}")))?;
	Ok(serde_json::from_value(
		QueryRow::from_backend_row(row).data,
	)?)
}

pub(crate) async fn insert_definition(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
) -> Result<bool> {
	let value = serde_json::to_value(entry)?;
	let (sql, values) = Query::insert()
		.into_table(Alias::new(Definition::table_name()))
		.columns(["tenant", "id", "version", "kind", "metadata"].map(Alias::new))
		.from_subquery(
			Query::select()
				.expr(Expr::cust(INSERT_TENANT))
				.expr(Expr::value(&entry.id))
				.expr(Expr::value(&entry.version))
				.expr(Expr::value(&entry.kind))
				.expr(Expr::value(value.clone()))
				.to_owned(),
		)
		.on_conflict(
			OnConflict::columns([
				Alias::new("tenant"),
				Alias::new("id"),
				Alias::new("version"),
			])
			.do_nothing()
			.to_owned(),
		)
		.returning([Alias::new("id")])
		.build(PostgresQueryBuilder);
	let inserted = tx
		.fetch_optional(&sql, convert_values(values))
		.await?
		.is_some();
	// Only check an existing row on conflict; a freshly inserted row already
	// matches `value` and re-locking it after a sorted pre-lock pass inverts
	// Registry's key order.
	if !inserted
		&& aidash_domain::registry::bindings::canonical_registration_value(
			&definition(tx, &entry.id, &entry.version)
				.await?
				.metadata
				.into_inner(),
		) != aidash_domain::registry::bindings::canonical_registration_value(&value)
	{
		return Err(Error::Conflict(
			"published versions are immutable; choose a new version".into(),
		));
	}
	Ok(inserted)
}

/// Overwrites a system declaration's stored bytes with the running build's.
/// Only startup seeding calls this (ADR 0202); Tenant registration never does.
pub(crate) async fn replace_definition(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
) -> Result<()> {
	let (sql, values) = Query::update()
		.table(Alias::new(Definition::table_name()))
		.value(Alias::new("kind"), Expr::value(&entry.kind))
		.value(
			Alias::new("metadata"),
			Expr::value(serde_json::to_value(entry)?),
		)
		.and_where(Expr::col("tenant").eq(Expr::cust(SCOPE_TENANT)))
		.and_where(Expr::col("id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("version").eq(Expr::value(&entry.version)))
		.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		!= 1
	{
		return Err(Error::NotFound(format!(
			"entity {}@{}",
			entry.id, entry.version
		)));
	}
	Ok(())
}

pub(crate) async fn documents(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
) -> Result<Option<Value>> {
	private_column(tx, entry, "documents").await
}

pub(crate) async fn image_index(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
) -> Result<Option<Value>> {
	private_column(tx, entry, "image_index").await
}

async fn private_column(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	column: &str,
) -> Result<Option<Value>> {
	let (sql, values) = Query::select()
		.column(Alias::new(column))
		.from(Alias::new(AgentKnowledge::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::cust(SCOPE_TENANT)))
		.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
		.build(PostgresQueryBuilder);
	Ok(tx
		.fetch_optional(&sql, convert_values(values))
		.await?
		.and_then(|row| QueryRow::from_backend_row(row).data.get(column).cloned())
		.filter(|value| !value.is_null()))
}

pub(crate) async fn insert_image_data(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	data: Value,
) -> Result<()> {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let tenant = scope_tenant(tx).await?;
	let images = data
		.as_array()
		.ok_or_else(|| Error::Invalid("invalid private images".into()))?;
	let mut seen = std::collections::HashSet::new();
	for image in images {
		let index = image["document_index"]
			.as_u64()
			.and_then(|index| i32::try_from(index).ok())
			.ok_or_else(|| Error::Invalid("invalid private image index".into()))?;
		if !seen.insert(index) {
			return Err(Error::Invalid("duplicate private image index".into()));
		}
		let encoded = image["data_base64"]
			.as_str()
			.ok_or_else(|| Error::Invalid("invalid private image data".into()))?;
		let bytes = STANDARD
			.decode(encoded)
			.map_err(|_| Error::Invalid("invalid private image data".into()))?;
		let media_type = image["media_type"]
			.as_str()
			.filter(|value| value.starts_with("image/"))
			.ok_or_else(|| Error::Invalid("invalid private image media type".into()))?;
		let size = i64::try_from(bytes.len())
			.map_err(|_| Error::Invalid("invalid private image size".into()))?;
		let digest = aidash_domain::semantic::indexing::content_digest_bytes(&bytes);
		if image["size"].as_i64() != Some(size) || image["sha256"].as_str() != Some(digest.as_str())
		{
			return Err(Error::Invalid(
				"private image metadata does not match bytes".into(),
			));
		}
		let (sql, values) = Query::insert()
			.into_table(Alias::new(AgentKnowledgeImage::table_name()))
			.columns(
				[
					"tenant",
					"agent_id",
					"agent_version",
					"document_index",
					"media_type",
					"size",
					"sha256",
					"bytes",
				]
				.map(Alias::new),
			)
			.values_panic([
				reinhardt::query::IntoValue::into_value(tenant.clone()),
				reinhardt::query::IntoValue::into_value(entry.id.clone()),
				reinhardt::query::IntoValue::into_value(entry.version.clone()),
				reinhardt::query::IntoValue::into_value(index),
				reinhardt::query::IntoValue::into_value(media_type.to_owned()),
				reinhardt::query::IntoValue::into_value(size),
				reinhardt::query::IntoValue::into_value(digest.clone()),
				reinhardt::query::IntoValue::into_value(bytes.clone()),
			])
			.on_conflict(
				OnConflict::columns(
					["tenant", "agent_id", "agent_version", "document_index"].map(Alias::new),
				)
				.do_nothing()
				.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		let (sql, values) = Query::select()
			.columns(["media_type", "size", "sha256"].map(Alias::new))
			.expr_as(Expr::cust("encode(bytes, 'hex')"), Alias::new("image_hex"))
			.from(Alias::new(AgentKnowledgeImage::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(&tenant)))
			.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
			.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
			.and_where(Expr::col("document_index").eq(index))
			.build(PostgresQueryBuilder);
		let stored = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.map(|row| QueryRow::from_backend_row(row).data);
		let expected: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
		if !stored.as_ref().is_some_and(|row| {
			row["image_hex"].as_str() == Some(&expected)
				&& row["media_type"].as_str() == Some(media_type)
				&& row["size"].as_i64() == Some(size)
				&& row["sha256"].as_str() == Some(&digest)
		}) {
			return Err(Error::Conflict(
				"private image data is immutable; choose a new version".into(),
			));
		}
	}

	Ok(())
}

/// Store the extracted texts of a knowledge row exactly once. A replay must
/// carry the same bytes, as the row's documents must.
pub(crate) async fn insert_texts(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	texts: Vec<aidash_domain::registry::knowledge::StoredText>,
) -> Result<()> {
	let tenant = scope_tenant(tx).await?;
	for text in texts {
		let index = i32::try_from(text.document_index)
			.map_err(|_| Error::Invalid("invalid private text index".into()))?;
		let size = i64::try_from(text.size)
			.map_err(|_| Error::Invalid("invalid private text size".into()))?;
		let bytes = text.text.into_bytes();
		if bytes.len() as u64 != text.size
			|| aidash_domain::semantic::indexing::content_digest_bytes(&bytes) != text.sha256
		{
			return Err(Error::Invalid(
				"private text metadata does not match its bytes".into(),
			));
		}
		let (sql, values) = Query::insert()
			.into_table(Alias::new(AgentKnowledgeText::table_name()))
			.columns(
				[
					"tenant",
					"agent_id",
					"agent_version",
					"document_index",
					"size",
					"sha256",
					"bytes",
				]
				.map(Alias::new),
			)
			.values_panic([
				reinhardt::query::IntoValue::into_value(tenant.clone()),
				reinhardt::query::IntoValue::into_value(entry.id.clone()),
				reinhardt::query::IntoValue::into_value(entry.version.clone()),
				reinhardt::query::IntoValue::into_value(index),
				reinhardt::query::IntoValue::into_value(size),
				reinhardt::query::IntoValue::into_value(text.sha256.clone()),
				reinhardt::query::IntoValue::into_value(bytes),
			])
			.on_conflict(
				OnConflict::columns(
					["tenant", "agent_id", "agent_version", "document_index"].map(Alias::new),
				)
				.do_nothing()
				.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		let (sql, values) = Query::select()
			.columns(["size", "sha256"].map(Alias::new))
			.from(Alias::new(AgentKnowledgeText::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(&tenant)))
			.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
			.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
			.and_where(Expr::col("document_index").eq(index))
			.build(PostgresQueryBuilder);
		let stored = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.map(|row| QueryRow::from_backend_row(row).data);
		// The digest covers the bytes, and the table checks size and digest shape.
		if !stored.as_ref().is_some_and(|row| {
			row["size"].as_i64() == Some(size) && row["sha256"].as_str() == Some(&text.sha256)
		}) {
			return Err(Error::Conflict(
				"private document text is immutable; choose a new version".into(),
			));
		}
	}
	Ok(())
}

/// The stored extracted texts of a knowledge row, by document index.
pub(crate) async fn texts(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
) -> Result<Vec<(usize, String)>> {
	let (sql, values) = Query::select()
		.column(Alias::new("document_index"))
		.expr_as(
			Expr::cust("convert_from(bytes, 'UTF8')"),
			Alias::new("text"),
		)
		.from(Alias::new(AgentKnowledgeText::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::cust(SCOPE_TENANT)))
		.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
		.order_by(Alias::new("document_index"), reinhardt::query::Order::Asc)
		.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| super::records::text_row(&QueryRow::from_backend_row(row).data))
		.collect()
}

/// Up to `limit` bytes of one stored Reference Document text from `offset`,
/// without loading the rest of it. `None` when the knowledge row has no such
/// text.
pub(crate) async fn text_range(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	index: usize,
	offset: u64,
	limit: u64,
) -> Result<Option<Vec<u8>>> {
	let index =
		i32::try_from(index).map_err(|_| Error::Invalid("invalid private text index".into()))?;
	// PostgreSQL's bytea substring counts from 1 and takes integer bounds; a
	// bytea value is at most 1 GiB, so a larger offset is past every text.
	let from = i32::try_from(offset.saturating_add(1))
		.map_err(|_| Error::Invalid("INVALID_READ_RANGE".into()))?;
	let count = i32::try_from(limit).unwrap_or(i32::MAX);
	let (sql, values) = Query::select()
		.expr_as(
			SimpleExpr::CustomWithExpr(
				"encode(substring(bytes from ? for ?), 'hex')".to_owned(),
				vec![Expr::value(from).into(), Expr::value(count).into()],
			),
			Alias::new("chunk"),
		)
		.from(Alias::new(AgentKnowledgeText::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::cust(SCOPE_TENANT)))
		.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
		.and_where(Expr::col("document_index").eq(index))
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(None);
	};
	let row = QueryRow::from_backend_row(row).data;
	let hex = row["chunk"]
		.as_str()
		.ok_or_else(|| Error::Invalid("invalid private text".into()))?;
	if hex.len() % 2 != 0 {
		return Err(Error::Invalid("invalid private text".into()));
	}
	(0..hex.len())
		.step_by(2)
		.map(|at| {
			u8::from_str_radix(&hex[at..at + 2], 16)
				.map_err(|_| Error::Invalid("invalid private text".into()))
		})
		.collect::<Result<Vec<_>>>()
		.map(Some)
}

/// Attach vectors exactly once to the private row inside its caller's transaction.
pub(crate) async fn insert_image_index(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	index: Value,
) -> Result<()> {
	let tenant = scope_tenant(tx).await?;
	let (sql, values) = Query::update()
		.table(Alias::new(AgentKnowledge::table_name()))
		.value(Alias::new("image_index"), Expr::value(index.clone()))
		.and_where(Expr::col("tenant").eq(Expr::value(&tenant)))
		.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
		.and_where(Expr::col("image_index").is_null())
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	if image_index(tx, entry).await? != Some(index) {
		return Err(Error::Conflict(
			"private image index is immutable; choose a new version".into(),
		));
	}
	Ok(())
}

pub(crate) async fn insert_documents(
	tx: &mut dyn TransactionExecutor,
	entry: &Entry,
	documents: Value,
) -> Result<()> {
	let _definition = definition(tx, &entry.id, &entry.version).await?;
	let (sql, values) = Query::insert()
		.into_table(Alias::new(AgentKnowledge::table_name()))
		.columns(["tenant", "agent_id", "agent_version", "documents"].map(Alias::new))
		.from_subquery(
			Query::select()
				.expr(Expr::cust(INSERT_TENANT))
				.expr(Expr::value(&entry.id))
				.expr(Expr::value(&entry.version))
				.expr(Expr::value(documents.clone()))
				.to_owned(),
		)
		.on_conflict(
			OnConflict::columns([
				Alias::new("tenant"),
				Alias::new("agent_id"),
				Alias::new("agent_version"),
			])
			.do_nothing()
			.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	let stored = self::documents(tx, entry)
		.await?
		.ok_or_else(|| Error::NotFound("agent knowledge".into()))?;
	if stored != documents {
		return Err(Error::Conflict(
			"private documents are immutable; choose a new version".into(),
		));
	}
	Ok(())
}

#[cfg(test)]
mod image_storage_tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use rstest::rstest;

	#[rstest]
	#[tokio::test]
	async fn image_data_is_binary_and_idempotent(#[future] database: DatabaseFixture) {
		let database = database.await;
		let mut tx = database.begin_fixture().await;
		// A temporary row exercises the actual adapter without manufacturing a Registry identity.
		tx.execute("CREATE TEMP TABLE agent_knowledge (tenant text, agent_id text, agent_version text, PRIMARY KEY (tenant, agent_id, agent_version))", vec![]).await.unwrap();
		tx.execute("CREATE TEMP TABLE agent_knowledge_images (tenant text, agent_id text, agent_version text, document_index integer, media_type text, size bigint, sha256 text, bytes bytea, PRIMARY KEY (tenant, agent_id, agent_version, document_index), FOREIGN KEY (tenant, agent_id, agent_version) REFERENCES agent_knowledge (tenant, agent_id, agent_version) ON DELETE CASCADE)", vec![]).await.unwrap();
		let tenant = scope_tenant(&mut *tx).await.unwrap();
		let entry: Entry = serde_json::from_value(serde_json::json!({"id":"source", "version":"1.0.0", "kind":"source", "name":{"en":"Source"}, "description":{"en":"Source"}, "config":{}})).unwrap();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("agent_knowledge"))
			.columns(["tenant", "agent_id", "agent_version"].map(Alias::new))
			.values_panic([
				reinhardt::query::IntoValue::into_value(tenant),
				reinhardt::query::IntoValue::into_value(entry.id.clone()),
				reinhardt::query::IntoValue::into_value(entry.version.clone()),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await.unwrap();
		let bytes = b"\x89PNG\r\n\x1a\n\x00binary";
		let data = serde_json::json!([{"document_index":2,"media_type":"image/png","size":bytes.len(),"sha256":aidash_domain::semantic::indexing::content_digest_bytes(bytes),"data_base64":STANDARD.encode(bytes)}]);
		insert_image_data(&mut *tx, &entry, data.clone())
			.await
			.unwrap();
		insert_image_data(&mut *tx, &entry, data).await.unwrap();
		let row = tx.fetch_one("SELECT encode(bytes, 'hex') AS bytes, pg_typeof(bytes)::text AS storage FROM agent_knowledge_images WHERE document_index = 2", vec![]).await.unwrap();
		let row = QueryRow::from_backend_row(row).data;
		assert_eq!(row["storage"], "bytea");
		assert_eq!(
			row["bytes"],
			bytes
				.iter()
				.map(|byte| format!("{byte:02x}"))
				.collect::<String>()
		);
		let changed = serde_json::json!([{"document_index":2,"media_type":"image/png","size":9,"sha256":aidash_domain::semantic::indexing::content_digest_bytes(b"different"),"data_base64":STANDARD.encode(b"different")}]);
		assert!(matches!(
			insert_image_data(&mut *tx, &entry, changed).await,
			Err(Error::Conflict(_))
		));
		tx.execute("DELETE FROM agent_knowledge", vec![])
			.await
			.unwrap();
		let row = tx
			.fetch_one(
				"SELECT count(*) AS count FROM agent_knowledge_images",
				vec![],
			)
			.await
			.unwrap();
		assert_eq!(QueryRow::from_backend_row(row).data["count"], 0);
	}

	#[rstest]
	#[tokio::test]
	async fn reference_texts_are_immutable_and_read_in_byte_ranges(
		#[future] database: DatabaseFixture,
	) {
		use aidash_domain::registry::knowledge::StoredText;
		let database = database.await;
		let mut tx = database.begin_fixture().await;
		tx.execute("CREATE TEMP TABLE agent_knowledge (tenant text, agent_id text, agent_version text, PRIMARY KEY (tenant, agent_id, agent_version))", vec![]).await.unwrap();
		tx.execute("CREATE TEMP TABLE agent_knowledge_texts (tenant text, agent_id text, agent_version text, document_index integer, size bigint, sha256 text, bytes bytea, PRIMARY KEY (tenant, agent_id, agent_version, document_index), FOREIGN KEY (tenant, agent_id, agent_version) REFERENCES agent_knowledge (tenant, agent_id, agent_version) ON DELETE CASCADE)", vec![]).await.unwrap();
		let tenant = scope_tenant(&mut *tx).await.unwrap();
		let entry: Entry = serde_json::from_value(serde_json::json!({"id":"source", "version":"1.0.0", "kind":"source", "name":{"en":"Source"}, "description":{"en":"Source"}, "config":{}})).unwrap();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("agent_knowledge"))
			.columns(["tenant", "agent_id", "agent_version"].map(Alias::new))
			.values_panic([
				reinhardt::query::IntoValue::into_value(tenant),
				reinhardt::query::IntoValue::into_value(entry.id.clone()),
				reinhardt::query::IntoValue::into_value(entry.version.clone()),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await.unwrap();
		let text = "第1章 strategy\x0cpage two";
		let stored = |text: &str| StoredText {
			document_index: 1,
			size: text.len() as u64,
			sha256: aidash_domain::semantic::indexing::content_digest_bytes(text.as_bytes()),
			text: text.into(),
		};
		insert_texts(&mut *tx, &entry, vec![stored(text)])
			.await
			.unwrap();
		// A replay with the same bytes is accepted; different bytes are not.
		insert_texts(&mut *tx, &entry, vec![stored(text)])
			.await
			.unwrap();
		assert!(matches!(
			insert_texts(&mut *tx, &entry, vec![stored("different")]).await,
			Err(Error::Conflict(_))
		));
		let mut wrong = stored(text);
		wrong.size += 1;
		assert!(matches!(
			insert_texts(&mut *tx, &entry, vec![wrong]).await,
			Err(Error::Invalid(_))
		));
		assert_eq!(
			text_range(&mut *tx, &entry, 1, 0, 4)
				.await
				.unwrap()
				.unwrap(),
			&text.as_bytes()[..4]
		);
		assert_eq!(
			text_range(&mut *tx, &entry, 1, 4, 1024)
				.await
				.unwrap()
				.unwrap(),
			&text.as_bytes()[4..]
		);
		assert!(
			text_range(&mut *tx, &entry, 0, 0, 4)
				.await
				.unwrap()
				.is_none()
		);
		assert_eq!(
			texts(&mut *tx, &entry).await.unwrap(),
			[(1, text.to_owned())]
		);
	}
}
