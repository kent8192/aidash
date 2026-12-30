//! The home publishes a new revision in the same transaction as a policy
//! change. Polling the durable revision recovers lost notices and restarts.
//! Only a complete, verified snapshot can renew the local five-second lease.
use super::*;
use crate::database::native;
use reinhardt::query::{IntoValue, OnConflict};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Commits in the home Cell while the copy holds transactions in others.
pub(super) async fn subscribe(home: &Pool, tenant: &str) -> Result<()> {
	let mut tx = home.begin_in_cell(&TenancyScope::tenant(tenant)?).await?;
	let (sql, values) = Query::insert()
		.into_table(Alias::new("cell_home_revisions"))
		.columns(["tenant", "revision"].map(Alias::new))
		.values_panic([tenant.to_owned().into_value(), Uuid::new_v4().into_value()])
		.on_conflict(OnConflict::column("tenant").do_nothing())
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	tx.commit().await
}

const TENANT_SETTING_COLUMNS: [&str; 6] = [
	"label",
	"credential_max_seconds",
	"conductor_model",
	"goal_judge_model",
	"judgment_settings",
	"default_time_zone",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TenantRow {
	/// Mirror replicated `tenants` settings directly in `refresh`'s destination
	/// transaction at rank 160 before locking `cell_node_copies` (rank 230).
	Local,
	/// Leave `public.tenants` untouched so a caller that already holds
	/// `Tenants` (`FOR NO KEY UPDATE`) on the same physical database (Directory
	/// `claim` during `move-node` to `default`) can apply the returned
	/// [`TenantSettings`] inside that held transaction without waiting on itself
	/// or inverting ADR 0256 lock order.
	Deferred,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TenantSettings {
	label: Option<String>,
	credential_max_seconds: Option<i64>,
	conductor_model: Option<serde_json::Value>,
	goal_judge_model: Option<serde_json::Value>,
	judgment_settings: Option<serde_json::Value>,
	default_time_zone: Option<String>,
}

pub(crate) async fn refresh(
	outside: &mut aidash_application::OutsideTx,
	home: &Pool,
	local: &Pool,
	tenant: &str,
	node: &str,
	tenant_row: TenantRow,
) -> Result<TenantSettings> {
	let scope = TenancyScope::tenant(tenant)?;
	// Start the local clock BEFORE contacting home. A stall cannot rejuvenate
	// data that was already stale when the snapshot arrived.
	let mut dst = local.begin_serializable_with(outside, &scope).await?;
	let settings = refresh_in(home, &mut dst, tenant, node, tenant_row).await?;
	dst.commit().await?;
	Ok(settings)
}

/// [`refresh`] for a move that holds the Directory claim. The claim is in
/// another Cell, so the token cannot open the destination beside it (ADR 0234).
pub(super) async fn refresh_under_claim(
	home: &Pool,
	local: &Pool,
	tenant: &str,
	node: &str,
	tenant_row: TenantRow,
) -> Result<TenantSettings> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut dst = local.serializable_in_cell(&scope).await?;
	let settings = refresh_in(home, &mut dst, tenant, node, tenant_row).await?;
	dst.commit().await?;
	Ok(settings)
}

async fn refresh_in(
	home: &Pool,
	dst: &mut native::Transaction,
	tenant: &str,
	node: &str,
	tenant_row: TenantRow,
) -> Result<TenantSettings> {
	let scope = TenancyScope::tenant(tenant)?;
	let claim = || {
		Expr::col("tenant")
			.eq(tenant)
			.and(Expr::col("node").eq(node))
			.and(Expr::col("phase").is_in(["ready", "active"]))
	};
	let receipt_query = Query::select()
		.column(Alias::new("shared_revision"))
		.from(Alias::new("cell_node_copies"))
		.and_where(claim())
		.to_owned();
	// Peek unlocked first so any required AuthorizationBundles (140) and
	// Tenants (160) writes run before locking CellNodeCopies (230) (ADR 0256).
	let Some(peek) = native::query(&receipt_query.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **dst)
		.await?
	else {
		return Err(Error::Unavailable(
			"Node is not ready for a home update".into(),
		));
	};
	let current: Option<Uuid> = peek.try_get("shared_revision")?;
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
	let home_settings = read_tenant_settings(
		&mut *src,
		tenant,
		Error::Unavailable("Tenant row is missing at home".into()),
	)
	.await?;
	let needs_tables = current != Some(revision);
	if needs_tables {
		canonical(&mut *src).await?;
		canonical(&mut **dst).await?;
		// Rank 140: mirror authorization_bundles before Tenants (160) and
		// CellNodeCopies (230).
		mirror(
			&mut *src,
			&mut **dst,
			tenant,
			"authorization_bundles",
			Expr::col("tenant").eq(tenant),
		)
		.await?;
	}
	if tenant_row == TenantRow::Local {
		// Rank 160: mirror replicated Tenant settings before locking
		// CellNodeCopies (230). Checking even when `current == Some(revision)`
		// heals any interrupted move where `claim` rolled back after `dst`.
		apply_tenant_settings(&mut **dst, tenant, &home_settings).await?;
	}
	// Rank 230: lock the local receipt after lower-ranked Tenant updates.
	let Some(locked_receipt) = crate::database::lock_order::query_optional(
		&mut **dst,
		crate::database::lock_order::LockResource::CellNodeCopies,
		vec![crate::database::lock_order::LockKey::Text(node.to_owned())],
		crate::database::lock_order::LockMode::Update,
		None,
		receipt_query,
		None,
	)
	.await?
	else {
		return Err(Error::Unavailable(
			"Node is not ready for a home update".into(),
		));
	};
	if locked_receipt.try_get::<Option<Uuid>>("shared_revision")? != current {
		return Err(Error::Conflict(
			"Cell receipt changed during home refresh".into(),
		));
	}
	if needs_tables {
		// Mirror remaining shared tables in ascending ADR 0256 rank order:
		// TenantExecutionSettings (250), TenantInstructions (290),
		// AuthorizationCatalog (920).
		for table in [
			"tenant_execution_settings",
			"tenant_instructions",
			"authorization_catalog",
		] {
			let mut filter = Expr::col("tenant").eq(tenant);
			if table == "authorization_catalog" {
				filter = filter.and(Expr::col("node").eq(node));
			}
			mirror(&mut *src, &mut **dst, tenant, table, filter).await?;
		}
	}
	// Rank 1040: also repair a receipt issued before policy history was
	// recorded locally.
	ensure_policy_revision(&mut **dst, tenant).await?;
	if needs_tables {
		// IdentityTenantApprovalSettings (1140), Registry (1300).
		for table in ["identity_tenant_approval_settings", "registry"] {
			mirror(
				&mut *src,
				&mut **dst,
				tenant,
				table,
				Expr::col("tenant").eq(tenant),
			)
			.await?;
		}
	}
	src.commit().await?;
	let (sql, values) = Query::update()
		.table(Alias::new("cell_node_copies"))
		.value("shared_revision", revision)
		.value_expr("home_seen_at", Expr::cust("transaction_timestamp()"))
		.and_where(claim())
		.build(PostgresQueryBuilder);
	dst.execute(&sql, convert_values(values)).await?;
	Ok(home_settings)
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
	tenant: &str,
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
	let mut locked_bundle = false;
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
			if table == "authorization_bundles" && !locked_bundle {
				// orm-query-exception: explicit lock_order row lock before generic mirror upsert.
				let lock_query = Query::select()
					.column(Alias::new("tenant"))
					.from(Alias::new("authorization_bundles"))
					.and_where(filter.clone())
					.to_owned();
				let _ = crate::database::lock_order::query_optional(
					dst,
					crate::database::lock_order::LockResource::AuthorizationBundles,
					vec![crate::database::lock_order::LockKey::Text(
						tenant.to_owned(),
					)],
					crate::database::lock_order::LockMode::Update,
					None,
					lock_query,
					None,
				)
				.await?;
				locked_bundle = true;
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

async fn read_tenant_settings(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	missing: Error,
) -> Result<TenantSettings> {
	// orm-query-exception: settings-only projection excludes server-only home_cell.
	let select = Query::select()
		.columns(TENANT_SETTING_COLUMNS.map(Alias::new))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant))
		.to_string(PostgresQueryBuilder);
	let row = native::query(&select)
		.fetch_optional(&mut *tx)
		.await?
		.ok_or(missing)?;
	Ok(TenantSettings {
		label: row.try_get("label")?,
		credential_max_seconds: row.try_get("credential_max_seconds")?,
		conductor_model: row.try_get("conductor_model")?,
		goal_judge_model: row.try_get("goal_judge_model")?,
		judgment_settings: row.try_get("judgment_settings")?,
		default_time_zone: row.try_get("default_time_zone")?,
	})
}

/// Mirror only the five replicated Tenant-wide setting columns from home into
/// the destination Cell's `tenants` row. Placement (`home_cell`) and creation
/// metadata stay untouched (ADR 0198, #2285).
///
/// Caller must obey ADR 0256 lock order: either `dst` holds no lock above
/// `Tenants` (rank 160), or `dst` already holds `LockResource::Tenants` at
/// `LockMode::NoKeyUpdate` (or stronger), such as `copy.rs`'s Directory claim.
pub(super) async fn apply_tenant_settings(
	dst: &mut dyn TransactionExecutor,
	tenant: &str,
	expected: &TenantSettings,
) -> Result<()> {
	let current = read_tenant_settings(
		&mut *dst,
		tenant,
		Error::Conflict("Tenant row is missing in destination Cell".into()),
	)
	.await?;
	if current != *expected {
		let affected = crate::database::lock_order::execute_update_for_mode(
			&mut *dst,
			crate::database::lock_order::LockResource::Tenants,
			vec![crate::database::lock_order::LockKey::Text(
				tenant.to_owned(),
			)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value_expr(Alias::new("label"), Expr::value(expected.label.clone()))
					.value_expr(
						Alias::new("credential_max_seconds"),
						Expr::value(expected.credential_max_seconds),
					)
					.value_expr(
						Alias::new("conductor_model"),
						Expr::value(expected.conductor_model.clone()),
					)
					.value_expr(
						Alias::new("goal_judge_model"),
						Expr::value(expected.goal_judge_model.clone()),
					)
					.value_expr(
						Alias::new("judgment_settings"),
						Expr::value(expected.judgment_settings.clone()),
					)
					.value_expr(
						Alias::new("default_time_zone"),
						Expr::value(expected.default_time_zone.clone()),
					)
					.and_where(Expr::col("name").eq(tenant));
			},
		)
		.await?;
		if affected != 1 {
			return Err(Error::Conflict(
				"shared snapshot differs for tenants settings".into(),
			));
		}
	}
	let verified = read_tenant_settings(
		&mut *dst,
		tenant,
		Error::Conflict("Tenant row is missing in destination Cell".into()),
	)
	.await?;
	if verified != *expected {
		return Err(Error::Conflict(
			"shared snapshot differs for tenants settings".into(),
		));
	}
	Ok(())
}
