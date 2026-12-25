//! The files of published app versions, kept beside their Listings (#1658 d35).
use crate::{Error, Result, apps::marketplace::models::PublishedVersion};
use aidash_domain::apps::REGISTRY_KIND;
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use std::collections::BTreeMap;

const TABLE: &str = "marketplace_app_packages";

/// Keeps the files of the version `key`. A version is immutable, so files
/// already kept stay as they are.
pub(crate) async fn insert(
	tx: &mut crate::database::native::Transaction,
	key: &str,
	files: &BTreeMap<String, String>,
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new(TABLE))
		.columns(["key", "files"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			key.into(),
			serde_json::to_value(files)?.into(),
		])
		.on_conflict(
			OnConflict::columns([Alias::new("key")])
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

pub(crate) async fn read(
	tx: &mut crate::database::native::Transaction,
	key: &str,
) -> Result<BTreeMap<String, String>> {
	let files: Option<Value> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("files"))
			.from(Alias::new(TABLE))
			.and_where(Expr::col("key").eq(key))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let files = files.ok_or_else(|| Error::Internal("a published app has no files".into()))?;
	Ok(serde_json::from_value(files)?)
}

/// A published app version, as its publisher's Registry names it.
pub(crate) struct PublishedApp {
	pub owner: String,
	pub app_id: String,
	pub version: String,
}

/// The app version `key` publishes, if it publishes one.
pub(crate) async fn published(
	tx: &mut crate::database::native::Transaction,
	key: &str,
) -> Result<Option<PublishedApp>> {
	let row = PublishedVersion::objects()
		.filter(PublishedVersion::field_key().eq(key.to_owned()))
		.filter(PublishedVersion::field_kind().eq(REGISTRY_KIND.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop();
	Ok(row.map(|row| PublishedApp {
		owner: row.owner,
		app_id: row.source_id,
		version: row.source_version,
	}))
}
