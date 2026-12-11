//! Deployment-owned Playbook Recalls: read, recorded once, and the Duties a
//! Recall must stop. A Recall belongs to the Deployment, not to a Tenant, so
//! it carries no Tenant column (contract section 8).
use crate::{Error, Result};
use aidash_application::ports::marketplace::{PlaybookRecall, PublishedPlaybook, RecalledDuty};
use aidash_domain::registry::{EntityRef, Entry};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;

/// The Recall of one exact Playbook version, if one was recorded.
pub(crate) async fn read(
	tx: &mut crate::database::native::Transaction,
	package_id: &str,
	version: &str,
) -> Result<Option<PlaybookRecall>> {
	let row = crate::database::native::query(
		&Query::select()
			.columns(["reason", "recalled_at"].map(Alias::new))
			.from(Alias::new("marketplace_playbook_recalls"))
			.and_where(Expr::col("package_id").eq(package_id))
			.and_where(Expr::col("version").eq(version))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	Ok(Some(PlaybookRecall {
		package_id: package_id.to_owned(),
		version: version.to_owned(),
		reason: row.try_get("reason")?,
		recalled_at: row.try_get("recalled_at")?,
	}))
}

/// Record a Recall once. Returns the stored Recall (the first one, when it
/// existed already) and whether this call recorded it.
pub(crate) async fn record(
	tx: &mut crate::database::native::Transaction,
	recall: &PlaybookRecall,
	recalled_by: &str,
) -> Result<(PlaybookRecall, bool)> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new("marketplace_playbook_recalls"))
		.columns(
			[
				"package_id",
				"version",
				"reason",
				"recalled_by",
				"recalled_at",
			]
			.map(Alias::new),
		)
		.values_panic::<_, reinhardt::query::Value>([
			recall.package_id.clone().into(),
			recall.version.clone().into(),
			recall.reason.clone().into(),
			recalled_by.into(),
			recall.recalled_at.into(),
		])
		.on_conflict(
			OnConflict::columns(["package_id", "version"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	let inserted = tx
		.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?
		.rows_affected
		== 1;
	let stored = read(tx, &recall.package_id, &recall.version)
		.await?
		.ok_or_else(|| Error::Internal("a Playbook Recall did not persist".into()))?;
	Ok((stored, inserted))
}

/// The published Playbook version a package key names, with the publisher's
/// source reference.
pub(crate) async fn published_playbook(
	tx: &mut crate::database::native::Transaction,
	key: &str,
) -> Result<Option<PublishedPlaybook>> {
	let row = crate::database::native::query(
		&Query::select()
			.columns(
				[
					"package_id",
					"version",
					"kind",
					"source_id",
					"source_version",
				]
				.map(Alias::new),
			)
			.from(Alias::new("marketplace_versions"))
			.and_where(Expr::col("key").eq(key))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let kind: String = row.try_get("kind")?;
	if kind != aidash_domain::playbook::KIND {
		return Ok(None);
	}
	Ok(Some(PublishedPlaybook {
		package_id: row.try_get("package_id")?,
		version: row.try_get("version")?,
		reference: EntityRef {
			id: row.try_get("source_id")?,
			version: row.try_get("source_version")?,
		},
	}))
}

/// The Marketplace versions a Registry reference of `tenant` came from: the
/// installed copy's source (through the Tenant's own installation record, which
/// must belong to that Tenant), or every publication the Tenant itself made
/// from that source entry. A reference that never went through the Marketplace
/// resolves to nothing, so another Tenant's publication of the same id and
/// version never reaches it.
pub(crate) async fn versions_of(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	reference: &EntityRef,
) -> Result<Vec<(String, String)>> {
	let metadata: Option<Value> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("metadata"))
			.from(Alias::new("registry"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(reference.id.as_str()))
			.and_where(Expr::col("version").eq(reference.version.as_str()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(metadata) = metadata else {
		return Ok(Vec::new());
	};
	let entry: Entry = serde_json::from_value(metadata)?;
	if let Some(projection) = &entry.installation {
		let revision =
			super::installations::revision(&mut *tx, &projection.installation, projection.revision)
				.await?;
		if revision.tenant != tenant {
			return Ok(Vec::new());
		}
		return Ok(vec![(revision.source.package_id, revision.source.version)]);
	}
	let rows = crate::database::native::query(
		&Query::select()
			.columns(["package_id", "version"].map(Alias::new))
			.from(Alias::new("marketplace_versions"))
			.and_where(Expr::col("owner").eq(tenant))
			.and_where(Expr::col("source_id").eq(reference.id.as_str()))
			.and_where(Expr::col("source_version").eq(reference.version.as_str()))
			.and_where(Expr::col("kind").eq(aidash_domain::playbook::KIND))
			.order_by(Alias::new("key"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	rows.into_iter()
		.map(|row| Ok((row.try_get("package_id")?, row.try_get("version")?)))
		.collect()
}

/// Every Duty in every Tenant whose next start resolves to `recall`.
pub(crate) async fn duties_starting(
	tx: &mut crate::database::native::Transaction,
	recall: &PlaybookRecall,
) -> Result<Vec<RecalledDuty>> {
	let rows = crate::database::native::query(
		&Query::select()
			.columns(["id", "tenant", "requester", "playbook"].map(Alias::new))
			.from(Alias::new("duties"))
			.and_where(Expr::col("playbook").is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	let mut found = Vec::new();
	for row in rows {
		let reference: EntityRef = serde_json::from_value(row.try_get("playbook")?)?;
		let tenant: String = row.try_get("tenant")?;
		if !versions_of(&mut *tx, &tenant, &reference)
			.await?
			.contains(&(recall.package_id.clone(), recall.version.clone()))
		{
			continue;
		}
		found.push(RecalledDuty {
			id: row.try_get("id")?,
			tenant,
			requester: row.try_get("requester")?,
			reference,
		});
	}
	Ok(found)
}
