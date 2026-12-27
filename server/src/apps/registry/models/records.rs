//! Native persistence for immutable registry versions. Every read and write
//! names its Tenant: a Registry identity is `(tenant, id, version)`.
use super::states::DefinitionKind;
use super::{AgentKnowledge, Definition, RegistryRequest};
use crate::apps::registry::serializers::contracts::Entry;
use crate::{Error, Result};
use aidash_domain::tenancy::TenantName;
use reinhardt::db::orm::{Model, OrmExecutor, QueryRow};
use serde_json::Value;
use uuid::Uuid;

pub(crate) async fn definition<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	id: &str,
	version: &str,
) -> Result<Definition> {
	Definition::objects()
		.filter(Definition::field_tenant().eq(tenant.as_str().to_owned()))
		.filter(Definition::field_kind().is_in(DefinitionKind::ALL))
		.filter(Definition::field_id().eq(id.to_owned()))
		.filter(Definition::field_version().eq(version.to_owned()))
		.first_with_db(db)
		.await?
		.ok_or_else(|| Error::NotFound(format!("entity {id}@{version}")))
}

pub(crate) async fn definitions<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	kind: Option<&str>,
	offset: usize,
	limit: Option<usize>,
) -> Result<Vec<Definition>> {
	let mut query = Definition::objects()
		.filter(Definition::field_tenant().eq(tenant.as_str().to_owned()))
		.filter(Definition::field_kind().is_in(DefinitionKind::ALL))
		.order_by(&["id", "version"])
		.offset(offset);
	if let Some(kind) = kind {
		if !aidash_domain::registry::rules::registry_kind(kind) {
			return Ok(Vec::new());
		}
		let Ok(kind) = serde_json::from_value::<DefinitionKind>(Value::String(kind.to_owned()))
		else {
			return Ok(Vec::new());
		};
		query = query.filter(Definition::field_kind().eq(kind));
	}
	if let Some(limit) = limit {
		query = query.limit(limit);
	}
	Ok(query.all_with_db(db).await?)
}

/// A conflicting insert waits for the winning transaction before reading it.
pub(crate) async fn insert_definition<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	entry: &Entry,
) -> Result<bool> {
	let value = serde_json::to_value(entry)?;
	let (sql, values) = Query::insert()
		.into_table(Alias::new("registry"))
		.columns(["tenant", "id", "version", "kind", "metadata"].map(Alias::new))
		.from_subquery(
			reinhardt::query::Query::select()
				.expr(Expr::value(tenant.as_str()))
				.expr(Expr::value(&entry.id))
				.expr(Expr::value(&entry.version))
				.expr(Expr::value(&entry.kind))
				.expr(Expr::value(value.clone()))
				.to_owned(),
		)
		.on_conflict(
			OnConflict::columns(["tenant", "id", "version"])
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	let inserted = db
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1;
	let stored = definition(db, tenant, &entry.id, &entry.version).await?;
	if aidash_domain::registry::bindings::canonical_registration_value(&stored.metadata.0)
		!= aidash_domain::registry::bindings::canonical_registration_value(&value)
	{
		return Err(Error::Conflict(
			"published versions are immutable; choose a new version".into(),
		));
	}
	Ok(inserted)
}

/// Overwrites a system declaration's stored bytes with the running build's.
/// Only startup seeding calls this (ADR 0202); Tenant registration never does.
pub(crate) async fn replace_definition<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	entry: &Entry,
) -> Result<()> {
	let (sql, values) = Query::update()
		.table(Alias::new("registry"))
		.value(Alias::new("kind"), Expr::value(&entry.kind))
		.value(
			Alias::new("metadata"),
			Expr::value(serde_json::to_value(entry)?),
		)
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
		.and_where(Expr::col("id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("version").eq(Expr::value(&entry.version)))
		.build(PostgresQueryBuilder);
	if db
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

/// An idempotency key belongs to one principal in one Tenant.
pub(crate) async fn assign_id<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	principal: &str,
	entry: &mut Entry,
	key: Option<Uuid>,
) -> Result<()> {
	let request = serde_json::to_value(&*entry)?;
	if entry.id.is_empty() {
		entry.id = Uuid::now_v7().to_string();
	}
	let Some(key) = key else {
		return Ok(());
	};
	let draft = RegistryRequest::build()
		.tenant(tenant.as_str())
		.principal(principal)
		.key(key)
		.request(request.clone().into())
		.entity_id(&entry.id)
		.finish();
	RegistryRequest::objects()
		.bulk_create_with_conn(db, vec![draft], None, true, false)
		.await?;
	let stored = RegistryRequest::objects()
		.filter(RegistryRequest::field_tenant().eq(tenant.as_str().to_owned()))
		.filter(RegistryRequest::field_principal().eq(principal.to_owned()))
		.filter(RegistryRequest::field_key().eq(key))
		.get_with_db(db)
		.await?;
	if aidash_domain::registry::bindings::canonical_registration_value(&stored.request.0)
		!= aidash_domain::registry::bindings::canonical_registration_value(&request)
	{
		return Err(Error::Conflict(
			"registration idempotency key reused with different input".into(),
		));
	}
	entry.id = stored.entity_id;
	Ok(())
}

pub(crate) async fn documents<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	entry: &Entry,
) -> Result<Option<Value>> {
	private_column(db, tenant, entry, "documents").await
}

pub(crate) async fn image_index<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	entry: &Entry,
) -> Result<Option<Value>> {
	private_column(db, tenant, entry, "image_index").await
}

async fn private_column<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	entry: &Entry,
	column: &str,
) -> Result<Option<Value>> {
	let (sql, values) = Query::select()
		.column(Alias::new(column))
		.from(Alias::new(AgentKnowledge::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
		.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
		.build(PostgresQueryBuilder);
	Ok(db
		.fetch_optional(&sql, convert_values(values))
		.await?
		.and_then(|row| QueryRow::from_backend_row(row).data.get(column).cloned())
		.filter(|value| !value.is_null()))
}

use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};

/// The stored extracted texts of a knowledge row, by document index.
pub(crate) async fn texts<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	entry: &Entry,
) -> Result<Vec<(usize, String)>> {
	use super::AgentKnowledgeText;
	let (sql, values) = Query::select()
		.column(Alias::new("document_index"))
		.expr_as(
			Expr::cust("convert_from(bytes, 'UTF8')"),
			Alias::new("text"),
		)
		.from(Alias::new(AgentKnowledgeText::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
		.and_where(Expr::col("agent_id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("agent_version").eq(Expr::value(&entry.version)))
		.order_by(Alias::new("document_index"), reinhardt::query::Order::Asc)
		.build(PostgresQueryBuilder);
	db.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| text_row(&QueryRow::from_backend_row(row).data))
		.collect()
}

/// One stored text with its document index.
pub(super) fn text_row(row: &Value) -> Result<(usize, String)> {
	let index = row["document_index"]
		.as_u64()
		.and_then(|index| usize::try_from(index).ok())
		.ok_or_else(|| Error::Invalid("invalid private text index".into()))?;
	let text = row["text"]
		.as_str()
		.ok_or_else(|| Error::Invalid("invalid private text".into()))?;
	Ok((index, text.to_owned()))
}
