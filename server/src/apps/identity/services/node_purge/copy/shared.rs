//! The home publishes a new revision in the same transaction as a policy
//! change. Polling the durable revision recovers lost notices and restarts.
//! Only a complete, verified snapshot can renew the local five-second lease.
use super::*;
use crate::database::native;
use reinhardt::query::{IntoValue, OnConflict};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) async fn subscribe(home: &Pool, tenant: &str) -> Result<()> {
	let mut tx = home.begin(&TenancyScope::tenant(tenant)?).await?;
	let (sql, values) = Query::insert()
		.into_table(Alias::new("cell_home_revisions"))
		.columns(["tenant", "revision"].map(Alias::new))
		.values_panic([tenant.to_owned().into_value(), Uuid::new_v4().into_value()])
		.on_conflict(OnConflict::column("tenant").do_nothing())
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	tx.commit().await
}

pub(crate) async fn refresh(home: &Pool, local: &Pool, tenant: &str, node: &str) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	// Start the local clock BEFORE contacting home. A stall cannot rejuvenate
	// data that was already stale when the snapshot arrived.
	let mut dst = local.begin_serializable(&scope).await?;
	let claim = || {
		Expr::col("tenant")
			.eq(tenant)
			.and(Expr::col("node").eq(node))
			.and(Expr::col("phase").is_in(["ready", "active"]))
	};
	let receipt = Query::select()
		.column(Alias::new("shared_revision"))
		.from(Alias::new("cell_node_copies"))
		.and_where(claim())
		.to_owned();
	let Some(receipt) = crate::database::lock_order::query_optional(
		&mut *dst,
		crate::database::lock_order::LockResource::CellNodeCopies,
		vec![crate::database::lock_order::LockKey::Text(node.to_owned())],
		crate::database::lock_order::LockMode::Update,
		None,
		receipt,
		None,
	)
	.await?
	else {
		return Err(Error::Unavailable(
			"Node is not ready for a home update".into(),
		));
	};
	let current: Option<Uuid> = receipt.try_get("shared_revision")?;
	let mut src = home.serializable_in_cell(&scope).await?;
	if crate::apps::identity::repositories::tenant_deletions::is_deleted(&mut *src, tenant).await? {
		return Err(Error::TenantDeleted);
	}
	let notice = Query::select()
		.column(Alias::new("revision"))
		.from(Alias::new("cell_home_revisions"))
		.and_where(Expr::col("tenant").eq(tenant))
		.to_string(PostgresQueryBuilder);
	let revision: Uuid = native::query(&notice)
		.fetch_one(&mut *src)
		.await?
		.try_get("revision")?;
	if current != Some(revision) {
		canonical(&mut *src).await?;
		canonical(&mut *dst).await?;
		mirror_tenant_settings(&mut *src, &mut *dst, tenant).await?;
		for table in [
			"authorization_bundles",
			"registry",
			"authorization_catalog",
			"tenant_instructions",
			"identity_tenant_approval_settings",
			"tenant_execution_settings",
		] {
			let mut filter = Expr::col("tenant").eq(tenant);
			if table == "authorization_catalog" {
				filter = filter.and(Expr::col("node").eq(node));
			}
			mirror(&mut *src, &mut *dst, table, filter).await?;
		}
	}
	// Also repair a receipt issued before policy history was recorded locally.
	ensure_policy_revision(&mut *dst, tenant).await?;
	src.commit().await?;
	let (sql, values) = Query::update()
		.table(Alias::new("cell_node_copies"))
		.value("shared_revision", revision)
		.value_expr("home_seen_at", Expr::cust("transaction_timestamp()"))
		.and_where(claim())
		.build(PostgresQueryBuilder);
	dst.execute(&sql, convert_values(values)).await?;
	dst.commit().await
}

/// Local decisions reference the exact policy revision in this Cell. Keep
/// prior audit history, and never attach a decision to a different document.
async fn ensure_policy_revision(dst: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	let bundle = "authorization_bundles";
	let revisions = "authorization_revisions";
	let verified = Query::select()
		.expr_as(
			Expr::col((bundle, "document")).equals((revisions, "document")),
			Alias::new("matches"),
		)
		.from(bundle)
		.left_join(
			revisions,
			Expr::col((revisions, "tenant"))
				.equals((bundle, "tenant"))
				.and(Expr::col((revisions, "revision")).equals((bundle, "revision"))),
		)
		.and_where(Expr::col((bundle, "tenant")).eq(tenant))
		.to_string(PostgresQueryBuilder);
	let row = native::query(&verified).fetch_one(&mut *dst).await?;
	match row.try_get::<Option<bool>>("matches")? {
		Some(true) => return Ok(()),
		Some(false) => {
			return Err(Error::Conflict(
				"Cell policy revision differs from home".into(),
			));
		}
		None => {}
	}
	let (sql, values) = Query::insert()
		.into_table(revisions)
		.columns(["tenant", "revision", "document", "actor"])
		.from_subquery(
			Query::select()
				.columns(["tenant", "revision", "document"])
				.expr(Expr::value("cell:home-policy-refresh"))
				.from(bundle)
				.and_where(Expr::col("tenant").eq(tenant))
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	dst.execute(&sql, convert_values(values)).await?;
	Ok(())
}

fn key(payload: &str, keys: &[String]) -> Result<Vec<String>> {
	let row: serde_json::Value = serde_json::from_str(payload)?;
	keys.iter()
		.map(|k| {
			row[k]
				.as_str()
				.map(str::to_owned)
				.ok_or_else(|| Error::Conflict("expected a text key in shared Tenant data".into()))
		})
		.collect()
}

/// Copy only changed records. Never overwrite a row from another Tenant or
/// another Node's approval. Registry reference indexes use normal triggers.
async fn mirror(
	src: &mut dyn TransactionExecutor,
	dst: &mut dyn TransactionExecutor,
	table: &'static str,
	filter: SimpleExpr,
) -> Result<()> {
	let mut rows = page::Pages::new(src, table, filter.clone()).await?;
	let mut old = page::Pages::new(dst, table, filter.clone()).await?;
	if rows.keys != old.keys || !rows.keys.iter().any(|k| k == "tenant") {
		return Err(Error::Conflict(format!(
			"incompatible shared keys for {table}"
		)));
	}
	let mut remaining = BTreeMap::new();
	loop {
		let page = old.next(dst).await?;
		if page.is_empty() {
			break;
		}
		for payload in page {
			remaining.insert(
				key(&payload, &old.keys)?,
				Sha256::digest(payload.as_bytes()),
			);
		}
	}
	let sql = Query::select()
		.expr_as(Expr::cust("attname::text"), Alias::new("name"))
		.from(Alias::new("pg_attribute"))
		.and_where(Expr::cust_with_values(
			"attrelid = ?::regclass",
			[Expr::value(format!("public.{table}"))],
		))
		.and_where(Expr::col("attnum").gt(0))
		.and_where(Expr::col("attisdropped").eq(false))
		.and_where(Expr::col("attgenerated").eq(""))
		.to_string(PostgresQueryBuilder);
	let mut columns = Vec::new();
	for row in native::query(&sql).fetch_all(&mut *dst).await? {
		columns.push(row.try_get::<String>("name")?);
	}
	let mut count = 0;
	loop {
		let page = rows.next(src).await?;
		if page.is_empty() {
			break;
		}
		count += page.len();
		for payload in page {
			if remaining.remove(&key(&payload, &rows.keys)?)
				== Some(Sha256::digest(payload.as_bytes()))
			{
				continue;
			}
			let decoded = Query::select()
				.expr_as(
					Expr::cust_with_values(
						format!("jsonb_populate_record(NULL::public.{table}, ?::jsonb)"),
						[Expr::value(payload)],
					),
					Alias::new("item"),
				)
				.to_owned();
			let mut projected = Query::select();
			for col in &columns {
				projected.expr(Expr::cust(format!("(item).{}", stage::identifier(col))));
			}
			projected.from_subquery(decoded, Alias::new("decoded"));
			let (sql, values) = Query::insert()
				.into_table(Alias::new(table))
				.columns(columns.iter().map(Alias::new))
				.from_subquery(projected)
				.on_conflict(
					OnConflict::columns(rows.keys.iter().map(Alias::new)).update_columns(
						columns
							.iter()
							.filter(|c| !rows.keys.contains(c))
							.map(Alias::new),
					),
				)
				.build(PostgresQueryBuilder);
			dst.execute(&sql, convert_values(values)).await?;
		}
	}
	if table == "authorization_bundles" && count != 1 {
		return Err(Error::Unavailable(
			"Tenant policy is missing at home".into(),
		));
	}
	for values in remaining.into_keys() {
		let mut remove = Query::delete();
		remove
			.from_table(Alias::new(table))
			.and_where(filter.clone());
		for (name, value) in rows.keys.iter().zip(values) {
			remove.and_where(Expr::col(Alias::new(name)).eq(value));
		}
		let (sql, values) = remove.build(PostgresQueryBuilder);
		dst.execute(&sql, convert_values(values)).await?;
	}
	if digest(src, table, filter.clone()).await? != digest(dst, table, filter).await? {
		return Err(Error::Conflict(format!(
			"shared snapshot differs for {table}"
		)));
	}
	Ok(())
}

/// Mirror only the five replicated Tenant-wide setting columns from home into
/// the destination Cell's `tenants` row. Placement (`home_cell`) and creation
/// metadata stay untouched (ADR 0198, #2285).
async fn mirror_tenant_settings(
	src: &mut dyn TransactionExecutor,
	dst: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<()> {
	let cols = [
		"label",
		"credential_max_seconds",
		"conductor_model",
		"goal_judge_model",
		"default_time_zone",
	];
	// orm-query-exception: settings-only projection excludes server-only home_cell.
	let select = Query::select()
		.columns(cols.map(Alias::new))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant))
		.to_string(PostgresQueryBuilder);
	let home_row = native::query(&select)
		.fetch_optional(&mut *src)
		.await?
		.ok_or_else(|| Error::Unavailable("Tenant row is missing at home".into()))?;
	let label: Option<String> = home_row.try_get("label")?;
	let credential_max_seconds: Option<i64> = home_row.try_get("credential_max_seconds")?;
	let conductor_model: Option<serde_json::Value> = home_row.try_get("conductor_model")?;
	let goal_judge_model: Option<serde_json::Value> = home_row.try_get("goal_judge_model")?;
	let default_time_zone: Option<String> = home_row.try_get("default_time_zone")?;
	let dst_row = native::query(&select)
		.fetch_optional(&mut *dst)
		.await?
		.ok_or_else(|| Error::Conflict("Tenant row is missing in destination Cell".into()))?;
	let same = dst_row.try_get::<Option<String>>("label")? == label
		&& dst_row.try_get::<Option<i64>>("credential_max_seconds")? == credential_max_seconds
		&& dst_row.try_get::<Option<serde_json::Value>>("conductor_model")? == conductor_model
		&& dst_row.try_get::<Option<serde_json::Value>>("goal_judge_model")? == goal_judge_model
		&& dst_row.try_get::<Option<String>>("default_time_zone")? == default_time_zone;
	if !same {
		// orm-query-exception: settings-only projection excludes server-only home_cell.
		let update = Query::update()
			.table(Alias::new("tenants"))
			.value_expr(Alias::new("label"), Expr::value(label.clone()))
			.value_expr(
				Alias::new("credential_max_seconds"),
				Expr::value(credential_max_seconds),
			)
			.value_expr(
				Alias::new("conductor_model"),
				Expr::value(conductor_model.clone()),
			)
			.value_expr(
				Alias::new("goal_judge_model"),
				Expr::value(goal_judge_model.clone()),
			)
			.value_expr(
				Alias::new("default_time_zone"),
				Expr::value(default_time_zone.clone()),
			)
			.and_where(Expr::col("name").eq(tenant))
			.to_string(PostgresQueryBuilder);
		if native::query(&update)
			.execute(&mut *dst)
			.await?
			.rows_affected()
			!= 1
		{
			return Err(Error::Conflict(
				"shared snapshot differs for tenants settings".into(),
			));
		}
	}
	let verified = native::query(&select).fetch_one(&mut *dst).await?;
	if verified.try_get::<Option<String>>("label")? != label
		|| verified.try_get::<Option<i64>>("credential_max_seconds")? != credential_max_seconds
		|| verified.try_get::<Option<serde_json::Value>>("conductor_model")? != conductor_model
		|| verified.try_get::<Option<serde_json::Value>>("goal_judge_model")? != goal_judge_model
		|| verified.try_get::<Option<String>>("default_time_zone")? != default_time_zone
	{
		return Err(Error::Conflict(
			"shared snapshot differs for tenants settings".into(),
		));
	}
	Ok(())
}
