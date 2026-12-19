//! Multi-Cell replication and watermark propagation (ADR 0198, ADR 0218).
//!
//! `refresh_sources` pulls authoritative source state, revocation fences and
//! sharing grants from each source Cell into the Tenant Home Cell.
//! `pull` replicates canonical Tenant/Personal INDEX and Topic documents from
//! the Tenant Home Cell into a member Node Cell as read-only copies while
//! preserving each remote source watermark's exact elapsed age so a healthy
//! Home heartbeat can never mask a disconnected source Cell.
use super::{
	Tx, advance, advance_projected, clock, max_fence_epoch, select, stale, watermark, window,
};
use crate::apps::identity::repositories::tenant_deletions;
use crate::{Error, Result, database::native, database::native::Pool};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::memory::replication::{Fence, Watermark};
use chrono::{DateTime, Duration, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockType, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

struct SourceRow {
	id: Uuid,
	source_kind: String,
	source_key: String,
	source_revision: i64,
	scope_kind: String,
	status: String,
	revocation_kind: Option<String>,
	grant_id: Option<Uuid>,
	do_not_relearn: bool,
	fence_epoch: i64,
	source_cell: Option<String>,
	metadata: Value,
}

impl SourceRow {
	fn from_row(r: &native::Row) -> Result<Self> {
		Ok(Self {
			id: r.try_get("id")?,
			source_kind: r.try_get("source_kind")?,
			source_key: r.try_get("source_key")?,
			source_revision: r.try_get("source_revision")?,
			scope_kind: r.try_get("scope_kind")?,
			status: r.try_get("status")?,
			revocation_kind: r.try_get("revocation_kind")?,
			grant_id: r.try_get("grant_id")?,
			do_not_relearn: r.try_get("do_not_relearn")?,
			fence_epoch: r.try_get("fence_epoch")?,
			source_cell: r.try_get("source_cell")?,
			metadata: r.try_get("metadata")?,
		})
	}
}

const SOURCE_COLUMNS: [&str; 12] = [
	"id",
	"source_kind",
	"source_key",
	"source_revision",
	"scope_kind",
	"status",
	"revocation_kind",
	"grant_id",
	"do_not_relearn",
	"fence_epoch",
	"source_cell",
	"metadata",
];

struct FenceRow {
	id: Uuid,
	source_id: Uuid,
	source_revision: i64,
	revocation_kind: String,
	grant_id: Option<Uuid>,
	subject: Option<String>,
	fence_epoch: i64,
	created_at: DateTime<Utc>,
}

impl FenceRow {
	fn from_row(r: &native::Row) -> Result<Self> {
		Ok(Self {
			id: r.try_get("id")?,
			source_id: r.try_get("source_id")?,
			source_revision: r.try_get("source_revision")?,
			revocation_kind: r.try_get("revocation_kind")?,
			grant_id: r.try_get("grant_id")?,
			subject: r.try_get("subject")?,
			fence_epoch: r.try_get("fence_epoch")?,
			created_at: r.try_get("created_at")?,
		})
	}
}

const FENCE_COLUMNS: [&str; 8] = [
	"id",
	"source_id",
	"source_revision",
	"revocation_kind",
	"grant_id",
	"subject",
	"fence_epoch",
	"created_at",
];

struct GrantRow {
	id: Uuid,
	source_id: Uuid,
	source_revision: i64,
	scope_kind: String,
	node: Option<String>,
	granted_by: String,
	granted_at: DateTime<Utc>,
	revoked_at: Option<DateTime<Utc>>,
}

impl GrantRow {
	fn from_row(r: &native::Row) -> Result<Self> {
		Ok(Self {
			id: r.try_get("id")?,
			source_id: r.try_get("source_id")?,
			source_revision: r.try_get("source_revision")?,
			scope_kind: r.try_get("scope_kind")?,
			node: r.try_get("node")?,
			granted_by: r.try_get("granted_by")?,
			granted_at: r.try_get("granted_at")?,
			revoked_at: r.try_get("revoked_at")?,
		})
	}
}

const GRANT_COLUMNS: [&str; 8] = [
	"id",
	"source_id",
	"source_revision",
	"scope_kind",
	"node",
	"granted_by",
	"granted_at",
	"revoked_at",
];

struct DocRow {
	id: Uuid,
	node: Option<String>,
	scope_kind: String,
	owner_kind: Option<String>,
	owner_id: Option<String>,
	home_node: Option<String>,
	thread_generation: Option<i64>,
	virtual_path: String,
	doc_kind: String,
	title: String,
	body: String,
	categories: Option<Value>,
	time_from: Option<DateTime<Utc>>,
	time_through: Option<DateTime<Utc>>,
	maturity: String,
	verification: String,
	revision: i64,
	revoked: bool,
	metadata: Value,
	created_at: DateTime<Utc>,
	updated_at: DateTime<Utc>,
}

impl DocRow {
	fn from_row(r: &native::Row) -> Result<Self> {
		Ok(Self {
			id: r.try_get("id")?,
			node: r.try_get("node")?,
			scope_kind: r.try_get("scope_kind")?,
			owner_kind: r.try_get("owner_kind")?,
			owner_id: r.try_get("owner_id")?,
			home_node: r.try_get("home_node")?,
			thread_generation: r.try_get("thread_generation")?,
			virtual_path: r.try_get("virtual_path")?,
			doc_kind: r.try_get("doc_kind")?,
			title: r.try_get("title")?,
			body: r.try_get("body")?,
			categories: r.try_get("categories")?,
			time_from: r.try_get("time_from")?,
			time_through: r.try_get("time_through")?,
			maturity: r.try_get("maturity")?,
			verification: r.try_get("verification")?,
			revision: r.try_get("revision")?,
			revoked: r.try_get("revoked")?,
			metadata: r.try_get("metadata")?,
			created_at: r.try_get("created_at")?,
			updated_at: r.try_get("updated_at")?,
		})
	}
}

const DOC_COLUMNS: [&str; 21] = [
	"id",
	"node",
	"scope_kind",
	"owner_kind",
	"owner_id",
	"home_node",
	"thread_generation",
	"virtual_path",
	"doc_kind",
	"title",
	"body",
	"categories",
	"time_from",
	"time_through",
	"maturity",
	"verification",
	"revision",
	"revoked",
	"metadata",
	"created_at",
	"updated_at",
];

struct DocSourceRow {
	id: Uuid,
	document_id: Uuid,
	document_revision: i64,
	index_entry_key: Option<String>,
	source_id: Uuid,
	source_revision: i64,
	grant_id: Option<Uuid>,
}

impl DocSourceRow {
	fn from_row(r: &native::Row) -> Result<Self> {
		Ok(Self {
			id: r.try_get("id")?,
			document_id: r.try_get("document_id")?,
			document_revision: r.try_get("document_revision")?,
			index_entry_key: r.try_get("index_entry_key")?,
			source_id: r.try_get("source_id")?,
			source_revision: r.try_get("source_revision")?,
			grant_id: r.try_get("grant_id")?,
		})
	}
}

struct VersionRow {
	id: Uuid,
	document_id: Uuid,
	revision: i64,
	body: String,
	metadata: Value,
	editor_kind: String,
	reason: String,
	idempotency_key: String,
	created_at: DateTime<Utc>,
}

impl VersionRow {
	fn from_row(r: &native::Row) -> Result<Self> {
		Ok(Self {
			id: r.try_get("id")?,
			document_id: r.try_get("document_id")?,
			revision: r.try_get("revision")?,
			body: r.try_get("body")?,
			metadata: r.try_get("metadata")?,
			editor_kind: r.try_get("editor_kind")?,
			reason: r.try_get("reason")?,
			idempotency_key: r.try_get("idempotency_key")?,
			created_at: r.try_get("created_at")?,
		})
	}
}

struct SourceBundle {
	source: SourceRow,
	fences: Vec<FenceRow>,
	grants: Vec<GrantRow>,
	authoritative_fence: Option<Fence>,
	/// Elapsed age observed on the upstream Cell so clock skew cannot extend or
	/// falsely shorten freshness, and a healthy Home cannot mask a dead source.
	age: Option<Duration>,
}

struct DocBundle {
	doc: DocRow,
	sources: Vec<DocSourceRow>,
	version: Option<VersionRow>,
}

/// Distinct authoritative source Cells referenced by `tenant` on its Home Cell.
pub(crate) async fn source_cells(home: &Pool, tenant: &str) -> Result<Vec<String>> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = home.begin(&scope).await?;
	let rows: Vec<String> = native::query_scalar(
		&select("memory_sources", tenant)
			.distinct()
			.column(Alias::new("source_cell"))
			.and_where(Expr::col("source_cell").is_not_null())
			.order_by(Alias::new("source_cell"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	tx.commit().await?;
	Ok(rows)
}

async fn load_fences(tx: &mut Tx, tenant: &str, source_id: Uuid) -> Result<Vec<FenceRow>> {
	native::query(
		&select("memory_revocation_fences", tenant)
			.columns(FENCE_COLUMNS.map(Alias::new))
			.and_where(Expr::col("source_id").eq(Expr::value(source_id)))
			.order_by(Alias::new("fence_epoch"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.iter()
	.map(FenceRow::from_row)
	.collect()
}

async fn load_grants(tx: &mut Tx, tenant: &str, source_id: Uuid) -> Result<Vec<GrantRow>> {
	native::query(
		&select("memory_sharing_grants", tenant)
			.columns(GRANT_COLUMNS.map(Alias::new))
			.and_where(Expr::col("source_id").eq(Expr::value(source_id)))
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.iter()
	.map(GrantRow::from_row)
	.collect()
}

async fn import_source_monotone(
	tx: &mut Tx,
	tenant: &str,
	incoming: &SourceRow,
	fences: &[FenceRow],
	grants: &[GrantRow],
	expected_cell: Option<&str>,
) -> Result<(i64, bool, Vec<Uuid>)> {
	let existing = native::query(
		&select("memory_sources", tenant)
			.columns(SOURCE_COLUMNS.map(Alias::new))
			.and_where(Expr::col("id").eq(Expr::value(incoming.id)))
			.lock_exclusive()
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.as_ref()
	.map(SourceRow::from_row)
	.transpose()?;

	let dst_fence_high = max_fence_epoch(tx, tenant, incoming.id).await?;
	let incoming_fence_high = fences.iter().map(|f| f.fence_epoch).max().unwrap_or(0);
	let effective_epoch = incoming.fence_epoch.max(incoming_fence_high);

	if let Some(local) = &existing {
		if let Some(cell) = expected_cell
			&& local.source_cell.as_deref() != Some(cell)
		{
			return Err(stale());
		}
		if incoming.fence_epoch < local.fence_epoch
			|| incoming.fence_epoch < dst_fence_high
			|| (local.do_not_relearn && !incoming.do_not_relearn)
			|| (local.status == "revoked" && incoming.status != "revoked")
		{
			return Err(stale());
		}
	} else if incoming.fence_epoch < dst_fence_high {
		return Err(stale());
	}

	let prev_do_not_relearn = existing.as_ref().is_some_and(|s| s.do_not_relearn);
	let prev_revoked_global = existing.as_ref().is_some_and(|s| {
		matches!(
			s.revocation_kind.as_deref(),
			Some("deletion") | Some("erasure")
		)
	});
	let global_revocation = prev_do_not_relearn
		|| incoming.do_not_relearn
		|| prev_revoked_global
		|| matches!(
			incoming.revocation_kind.as_deref(),
			Some("deletion") | Some("erasure")
		) || fences
		.iter()
		.any(|f| matches!(f.revocation_kind.as_str(), "deletion" | "erasure"));
	let do_not_relearn = prev_do_not_relearn || incoming.do_not_relearn || global_revocation;
	let status = if existing.as_ref().is_some_and(|s| s.status == "revoked")
		|| incoming.status == "revoked"
		|| global_revocation
	{
		"revoked"
	} else {
		incoming.status.as_str()
	};
	let source_revision = existing.as_ref().map_or(incoming.source_revision, |s| {
		s.source_revision.max(incoming.source_revision)
	});
	let revocation_kind = if prev_revoked_global {
		existing.as_ref().and_then(|s| s.revocation_kind.clone())
	} else {
		incoming
			.revocation_kind
			.clone()
			.or_else(|| existing.as_ref().and_then(|s| s.revocation_kind.clone()))
	};
	let grant_id = incoming
		.grant_id
		.or_else(|| existing.as_ref().and_then(|s| s.grant_id));
	let source_cell = expected_cell
		.map(str::to_owned)
		.or_else(|| incoming.source_cell.clone())
		.or_else(|| existing.as_ref().and_then(|s| s.source_cell.clone()));

	let cols = [
		"tenant",
		"id",
		"source_kind",
		"source_key",
		"source_revision",
		"scope_kind",
		"status",
		"revocation_kind",
		"grant_id",
		"do_not_relearn",
		"fence_epoch",
		"source_cell",
		"metadata",
	];
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_sources"))
			.columns(cols.map(Alias::new))
			.values_panic([
				Expr::value(tenant),
				Expr::value(incoming.id),
				Expr::value(incoming.source_kind.clone()),
				Expr::value(incoming.source_key.clone()),
				Expr::value(source_revision),
				Expr::value(incoming.scope_kind.clone()),
				Expr::value(status),
				Expr::value(revocation_kind),
				Expr::value(grant_id),
				Expr::value(do_not_relearn),
				Expr::value(effective_epoch),
				Expr::value(source_cell),
				Expr::value(incoming.metadata.clone()),
			])
			.on_conflict(
				OnConflict::columns(["id"].map(Alias::new))
					.update_columns(
						[
							"source_revision",
							"status",
							"revocation_kind",
							"grant_id",
							"do_not_relearn",
							"fence_epoch",
							"source_cell",
							"metadata",
						]
						.map(Alias::new),
					)
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;

	// Verify and import revocation fences monotonically.
	for fence in fences {
		let current = native::query(
			&select("memory_revocation_fences", tenant)
				.columns(FENCE_COLUMNS.map(Alias::new))
				.and_where(Expr::col("source_id").eq(Expr::value(fence.source_id)))
				.and_where(Expr::col("fence_epoch").eq(fence.fence_epoch))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		.as_ref()
		.map(FenceRow::from_row)
		.transpose()?;
		if let Some(local_fence) = current {
			if local_fence.source_revision != fence.source_revision
				|| local_fence.revocation_kind != fence.revocation_kind
				|| local_fence.grant_id != fence.grant_id
				|| local_fence.subject != fence.subject
			{
				return Err(stale());
			}
			continue;
		}
		let fence_cols = [
			"tenant",
			"id",
			"source_id",
			"source_revision",
			"revocation_kind",
			"grant_id",
			"subject",
			"fence_epoch",
			"created_at",
		];
		native::query(
			&Query::insert()
				.into_table(Alias::new("memory_revocation_fences"))
				.columns(fence_cols.map(Alias::new))
				.values_panic([
					Expr::value(tenant),
					Expr::value(fence.id),
					Expr::value(fence.source_id),
					Expr::value(fence.source_revision),
					Expr::value(fence.revocation_kind.clone()),
					Expr::value(fence.grant_id),
					Expr::value(fence.subject.clone()),
					Expr::value(fence.fence_epoch),
					Expr::value(fence.created_at),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
	}

	// Import sharing grants without ever un-revoking a revoked grant.
	let mut revoked_grants = Vec::new();
	for grant in grants {
		let current = native::query(
			&select("memory_sharing_grants", tenant)
				.columns(GRANT_COLUMNS.map(Alias::new))
				.and_where(Expr::col("id").eq(Expr::value(grant.id)))
				.lock_exclusive()
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		.as_ref()
		.map(GrantRow::from_row)
		.transpose()?;
		if let Some(local_grant) = current {
			if local_grant.source_id != grant.source_id
				|| local_grant.source_revision != grant.source_revision
			{
				return Err(stale());
			}
			if local_grant.revoked_at.is_some() && grant.revoked_at.is_none() {
				return Err(stale());
			}
			if local_grant.revoked_at.is_none()
				&& let Some(revoked_at) = grant.revoked_at
			{
				native::query(
					&Query::update()
						.table(Alias::new("memory_sharing_grants"))
						.value("revoked_at", revoked_at)
						.and_where(Expr::col("tenant").eq(tenant))
						.and_where(Expr::col("id").eq(Expr::value(grant.id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?;
				revoked_grants.push(grant.id);
			}
			continue;
		}
		if grant.revoked_at.is_some() {
			revoked_grants.push(grant.id);
		}
		let grant_cols = [
			"tenant",
			"id",
			"source_id",
			"source_revision",
			"scope_kind",
			"node",
			"granted_by",
			"granted_at",
			"revoked_at",
		];
		native::query(
			&Query::insert()
				.into_table(Alias::new("memory_sharing_grants"))
				.columns(grant_cols.map(Alias::new))
				.values_panic([
					Expr::value(tenant),
					Expr::value(grant.id),
					Expr::value(grant.source_id),
					Expr::value(grant.source_revision),
					Expr::value(grant.scope_kind.clone()),
					Expr::value(grant.node.clone()),
					Expr::value(grant.granted_by.clone()),
					Expr::value(grant.granted_at),
					Expr::value(grant.revoked_at),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
	}
	for fence in fences {
		if fence.revocation_kind == "unshare"
			&& let Some(id) = fence.grant_id
			&& !revoked_grants.contains(&id)
		{
			revoked_grants.push(id);
		}
	}
	if incoming.revocation_kind.as_deref() == Some("unshare")
		&& let Some(id) = incoming.grant_id
		&& !revoked_grants.contains(&id)
	{
		revoked_grants.push(id);
	}

	Ok((effective_epoch, global_revocation, revoked_grants))
}

async fn revoke_affected_documents(
	tx: &mut Tx,
	tenant: &str,
	source_id: Uuid,
	global_revocation: bool,
	revoked_grants: &[Uuid],
) -> Result<()> {
	let mut ids = BTreeSet::new();
	if global_revocation {
		let rows: Vec<Uuid> = native::query_scalar(
			&select("memory_document_sources", tenant)
				.distinct()
				.column(Alias::new("document_id"))
				.and_where(Expr::col("source_id").eq(Expr::value(source_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?;
		ids.extend(rows);
	}
	for grant_id in revoked_grants {
		let rows: Vec<Uuid> = native::query_scalar(
			&select("memory_document_sources", tenant)
				.distinct()
				.column(Alias::new("document_id"))
				.and_where(Expr::col("source_id").eq(Expr::value(source_id)))
				.and_where(Expr::col("grant_id").eq(Expr::value(*grant_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?;
		ids.extend(rows);
	}
	if ids.is_empty() {
		return Ok(());
	}
	let id_values: Vec<_> = ids.into_iter().map(Expr::value).collect();
	native::query(
		&Query::update()
			.table(Alias::new("memory_documents"))
			.value("revoked", true)
			.value_expr("updated_at", Expr::cust("clock_timestamp()"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").is_in(id_values.clone()))
			.and_where(Expr::col("revoked").eq(false))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	native::query(
		&Query::update()
			.table(Alias::new("memory_replica_states"))
			.value_expr("invalidated_at", Expr::cust("clock_timestamp()"))
			.value_expr(
				"replica_generation",
				Expr::col("replica_generation").add(1_i64),
			)
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("document_id").is_in(id_values))
			.and_where(Expr::col("invalidated_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// Pull authoritative source status, revocation fences and sharing grants from
/// `source_cell` into `home`. Uses a clock captured on `home` before contacting
/// `source_cell` so stalls never rejuvenate stale watermarks.
pub(crate) async fn refresh_sources(
	home: &Pool,
	home_cell: &str,
	tenant: &str,
	source_cell: &str,
	source: &Pool,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	if source_cell == home_cell {
		let mut tx = home.begin(&scope).await?;
		let local = clock(&mut *tx).await?;
		let rows = native::query(
			&select("memory_sources", tenant)
				.columns(["id", "fence_epoch"].map(Alias::new))
				.and_where(Expr::col("source_cell").eq(source_cell))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		let mut failed = false;
		for row in rows {
			let source_id: Uuid = row.try_get("id")?;
			let source_epoch: i64 = row.try_get("fence_epoch")?;
			let fence_high = max_fence_epoch(&mut *tx, tenant, source_id).await?;
			if source_epoch < fence_high {
				failed = true;
				continue;
			}
			let mark = Watermark {
				applied: Fence {
					source_id,
					cell: source_cell.to_owned(),
					generation: local.generation,
					epoch: source_epoch,
				},
				verified_at: local.now,
			};
			match advance(&mut *tx, tenant, local.generation, &mark).await {
				Ok(()) => {}
				Err(Error::Unavailable(_)) => failed = true,
				Err(error) => return Err(error),
			}
		}
		tx.commit().await?;
		return if failed { Err(stale()) } else { Ok(()) };
	}

	let mut dst = home.begin(&scope).await?;
	// Start the local clock before contacting the authoritative source Cell.
	let local = clock(&mut *dst).await?;
	let tracked: Vec<Uuid> = native::query_scalar(
		&select("memory_sources", tenant)
			.column(Alias::new("id"))
			.and_where(Expr::col("source_cell").eq(source_cell))
			.order_by(Alias::new("id"), Order::Asc)
			.lock_exclusive()
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *dst)
	.await?;
	if tracked.is_empty() {
		dst.commit().await?;
		return Ok(());
	}

	let mut src = source.begin(&scope).await?;
	if tenant_deletions::is_deleted(&mut *src, tenant).await? {
		return Err(Error::TenantDeleted);
	}
	let src_clock = clock(&mut *src).await?;
	let mut snapshots = Vec::with_capacity(tracked.len());
	let mut missing = false;
	for source_id in tracked {
		let row = native::query(
			&select("memory_sources", tenant)
				.columns(SOURCE_COLUMNS.map(Alias::new))
				.and_where(Expr::col("id").eq(Expr::value(source_id)))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *src)
		.await?;
		let Some(row) = row else {
			missing = true;
			continue;
		};
		let source_row = SourceRow::from_row(&row)?;
		let fences = load_fences(&mut *src, tenant, source_id).await?;
		let grants = load_grants(&mut *src, tenant, source_id).await?;
		snapshots.push((source_row, fences, grants));
	}
	src.commit().await?;

	let mut failed = missing;
	for (source_row, fences, grants) in snapshots {
		let sp = format!("mem_src_{}", Uuid::new_v4().simple());
		dst.savepoint(&sp).await?;
		let result = async {
			let (effective_epoch, global_revocation, revoked_grants) = import_source_monotone(
				&mut *dst,
				tenant,
				&source_row,
				&fences,
				&grants,
				Some(source_cell),
			)
			.await?;
			revoke_affected_documents(
				&mut *dst,
				tenant,
				source_row.id,
				global_revocation,
				&revoked_grants,
			)
			.await?;
			let mark = Watermark {
				applied: Fence {
					source_id: source_row.id,
					cell: source_cell.to_owned(),
					generation: src_clock.generation,
					epoch: effective_epoch,
				},
				verified_at: local.now,
			};
			advance(&mut *dst, tenant, local.generation, &mark).await
		}
		.await;
		if result.is_err() {
			dst.rollback_to_savepoint(&sp).await?;
			failed = true;
		}
		dst.release_savepoint(&sp).await?;
	}
	dst.commit().await?;
	if failed { Err(stale()) } else { Ok(()) }
}

/// Replicate canonical Tenant and Personal INDEX/Topic documents from `home`
/// to member Node Cell `local` as read-only copies (`replica_generation IS NOT NULL`).
pub(crate) async fn pull(
	home: &Pool,
	home_cell: &str,
	local: &Pool,
	local_cell: &str,
	tenant: &str,
) -> Result<()> {
	if home_cell == local_cell {
		return Ok(());
	}
	let win = window()?;
	let scope = TenancyScope::tenant(tenant)?;
	let mut dst = local.begin(&scope).await?;
	// Start the local clock before contacting the Tenant Home Cell.
	let local_clock = clock(&mut *dst).await?;

	let mut src = home.begin(&scope).await?;
	if tenant_deletions::is_deleted(&mut *src, tenant).await? {
		return Err(Error::TenantDeleted);
	}
	let home_clock = clock(&mut *src).await?;
	let docs: Vec<DocRow> = native::query(
		&select("memory_documents", tenant)
			.columns(DOC_COLUMNS.map(Alias::new))
			.and_where(Expr::col("scope_kind").is_in(["tenant", "personal"]))
			.and_where(Expr::col("doc_kind").is_in(["index", "topic"]))
			.and_where(Expr::col("replica_generation").is_null())
			.order_by(Alias::new("id"), Order::Asc)
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *src)
	.await?
	.iter()
	.map(DocRow::from_row)
	.collect::<Result<Vec<_>>>()?;

	let mut doc_bundles = Vec::with_capacity(docs.len());
	let mut source_ids = BTreeSet::new();
	for doc in docs {
		let sources: Vec<DocSourceRow> = native::query(
			&select("memory_document_sources", tenant)
				.columns(
					[
						"id",
						"document_id",
						"document_revision",
						"index_entry_key",
						"source_id",
						"source_revision",
						"grant_id",
					]
					.map(Alias::new),
				)
				.and_where(Expr::col("document_id").eq(Expr::value(doc.id)))
				.and_where(Expr::col("document_revision").eq(doc.revision))
				.order_by(Alias::new("id"), Order::Asc)
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *src)
		.await?
		.iter()
		.map(DocSourceRow::from_row)
		.collect::<Result<Vec<_>>>()?;
		for s in &sources {
			source_ids.insert(s.source_id);
		}
		let version = native::query(
			&select("memory_document_versions", tenant)
				.columns(
					[
						"id",
						"document_id",
						"revision",
						"body",
						"metadata",
						"editor_kind",
						"reason",
						"idempotency_key",
						"created_at",
					]
					.map(Alias::new),
				)
				.and_where(Expr::col("document_id").eq(Expr::value(doc.id)))
				.and_where(Expr::col("revision").eq(doc.revision))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *src)
		.await?
		.as_ref()
		.map(VersionRow::from_row)
		.transpose()?;
		doc_bundles.push(DocBundle {
			doc,
			sources,
			version,
		});
	}

	let mut source_bundles = BTreeMap::new();
	for source_id in source_ids {
		let Some(row) = native::query(
			&select("memory_sources", tenant)
				.columns(SOURCE_COLUMNS.map(Alias::new))
				.and_where(Expr::col("id").eq(Expr::value(source_id)))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *src)
		.await?
		else {
			continue;
		};
		let source_row = SourceRow::from_row(&row)?;
		let fences = load_fences(&mut *src, tenant, source_id).await?;
		let grants = load_grants(&mut *src, tenant, source_id).await?;
		let fence_high = fences.iter().map(|f| f.fence_epoch).max().unwrap_or(0);
		let effective_epoch = source_row.fence_epoch.max(fence_high);
		let auth_cell = source_row.source_cell.as_deref().unwrap_or(home_cell);
		let (authoritative_fence, age) = if source_row.fence_epoch < fence_high {
			(None, None)
		} else if auth_cell == home_cell {
			(
				Some(Fence {
					source_id,
					cell: home_cell.to_owned(),
					generation: home_clock.generation,
					epoch: effective_epoch,
				}),
				Some(Duration::zero()),
			)
		} else {
			match watermark(&mut *src, tenant, source_id, home_clock.generation).await? {
				Some(mark)
					if mark.applied.cell == auth_cell
						&& mark.applied.epoch == effective_epoch
						&& win.covers(home_clock.now, mark.verified_at) =>
				{
					(Some(mark.applied), Some(home_clock.now - mark.verified_at))
				}
				_ => (None, None),
			}
		};
		source_bundles.insert(
			source_id,
			SourceBundle {
				source: source_row,
				fences,
				grants,
				authoritative_fence,
				age,
			},
		);
	}
	src.commit().await?;

	// Lock existing local replica rows and revoke any that vanished from Home.
	let home_ids: BTreeSet<Uuid> = doc_bundles.iter().map(|b| b.doc.id).collect();
	let existing_docs = native::query(
		&select("memory_documents", tenant)
			.columns(["id", "revision", "revoked", "replica_generation"].map(Alias::new))
			.and_where(Expr::col("replica_generation").is_not_null())
			.lock_exclusive()
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *dst)
	.await?;
	let mut vanished = Vec::new();
	for row in existing_docs {
		let id: Uuid = row.try_get("id")?;
		if !home_ids.contains(&id) {
			vanished.push(Expr::value(id));
		}
	}
	if !vanished.is_empty() {
		native::query(
			&Query::update()
				.table(Alias::new("memory_documents"))
				.value("revoked", true)
				.value_expr("updated_at", Expr::cust("clock_timestamp()"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").is_in(vanished.clone()))
				.and_where(Expr::col("replica_generation").is_not_null())
				.and_where(Expr::col("revoked").eq(false))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *dst)
		.await?;
		native::query(
			&Query::update()
				.table(Alias::new("memory_replica_states"))
				.value_expr("invalidated_at", Expr::cust("clock_timestamp()"))
				.value_expr(
					"replica_generation",
					Expr::col("replica_generation").add(1_i64),
				)
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("document_id").is_in(vanished))
				.and_where(Expr::col("invalidated_at").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *dst)
		.await?;
	}

	let mut had_stale = false;
	let mut imported_sources = BTreeSet::<Uuid>::new();
	let mut fresh_fences = BTreeMap::<Uuid, Fence>::new();
	for (source_id, bundle) in &source_bundles {
		let auth_cell = bundle.source.source_cell.as_deref().unwrap_or(home_cell);
		let sp = format!("mem_rep_src_{}", Uuid::new_v4().simple());
		dst.savepoint(&sp).await?;
		let result = async {
			let (_, global_revocation, revoked_grants) = import_source_monotone(
				&mut *dst,
				tenant,
				&bundle.source,
				&bundle.fences,
				&bundle.grants,
				Some(auth_cell),
			)
			.await?;
			revoke_affected_documents(
				&mut *dst,
				tenant,
				*source_id,
				global_revocation,
				&revoked_grants,
			)
			.await?;
			if let (Some(fence), Some(age)) = (&bundle.authoritative_fence, bundle.age) {
				let mark = Watermark {
					applied: fence.clone(),
					verified_at: local_clock.now - age,
				};
				advance_projected(&mut *dst, tenant, local_clock.generation, &mark).await?;
				Ok::<Option<Fence>, Error>(Some(fence.clone()))
			} else {
				Ok(None)
			}
		}
		.await;
		match result {
			Ok(Some(fence)) => {
				dst.release_savepoint(&sp).await?;
				imported_sources.insert(*source_id);
				fresh_fences.insert(*source_id, fence);
			}
			Ok(None) => {
				dst.release_savepoint(&sp).await?;
				imported_sources.insert(*source_id);
				had_stale = true;
			}
			Err(_) => {
				dst.rollback_to_savepoint(&sp).await?;
				had_stale = true;
			}
		}
	}

	// Process revoked documents first so replacements release the active-path
	// partial unique index before active documents are upserted.
	doc_bundles.sort_by_key(|b| (!b.doc.revoked, b.doc.id));
	for bundle in doc_bundles {
		let doc = &bundle.doc;
		if doc.node.is_some() {
			had_stale = true;
			continue;
		}
		let local_doc = native::query(
			&select("memory_documents", tenant)
				.columns(["revision", "revoked", "replica_generation"].map(Alias::new))
				.and_where(Expr::col("id").eq(Expr::value(doc.id)))
				.lock_exclusive()
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *dst)
		.await?;
		if let Some(row) = &local_doc {
			if row.try_get::<Option<i64>>("replica_generation")?.is_none() {
				return Err(Error::Conflict(
					"replica conflicts with canonical local document".into(),
				));
			}
			let local_rev: i64 = row.try_get("revision")?;
			let local_revoked: bool = row.try_get("revoked")?;
			if doc.revision < local_rev || (local_revoked && !doc.revoked) {
				invalidate_document(&mut *dst, tenant, doc.id).await?;
				had_stale = true;
				continue;
			}
		}

		let mut doc_fresh = !doc.revoked;
		let mut required = Vec::new();
		let mut seen_req = BTreeSet::new();
		for s in &bundle.sources {
			if !seen_req.insert(s.source_id) {
				continue;
			}
			if let Some(fence) = fresh_fences.get(&s.source_id) {
				required.push(fence.clone());
			} else {
				doc_fresh = false;
			}
		}

		let doc_cols = [
			"tenant",
			"id",
			"node",
			"scope_kind",
			"owner_kind",
			"owner_id",
			"home_node",
			"thread_generation",
			"virtual_path",
			"doc_kind",
			"title",
			"body",
			"categories",
			"time_from",
			"time_through",
			"maturity",
			"verification",
			"revision",
			"revoked",
			"replica_generation",
			"metadata",
			"created_at",
			"updated_at",
		];
		native::query(
			&Query::insert()
				.into_table(Alias::new("memory_documents"))
				.columns(doc_cols.map(Alias::new))
				.values_panic([
					Expr::value(tenant),
					Expr::value(doc.id),
					Expr::value(doc.node.clone()),
					Expr::value(doc.scope_kind.clone()),
					Expr::value(doc.owner_kind.clone()),
					Expr::value(doc.owner_id.clone()),
					Expr::value(doc.home_node.clone()),
					Expr::value(doc.thread_generation),
					Expr::value(doc.virtual_path.clone()),
					Expr::value(doc.doc_kind.clone()),
					Expr::value(doc.title.clone()),
					Expr::value(doc.body.clone()),
					Expr::value(doc.categories.clone()),
					Expr::value(doc.time_from),
					Expr::value(doc.time_through),
					Expr::value(doc.maturity.clone()),
					Expr::value(doc.verification.clone()),
					Expr::value(doc.revision),
					Expr::value(doc.revoked),
					Expr::value(local_clock.generation),
					Expr::value(doc.metadata.clone()),
					Expr::value(doc.created_at),
					Expr::value(doc.updated_at),
				])
				.on_conflict(
					OnConflict::columns(["id"].map(Alias::new))
						.update_columns(
							[
								"node",
								"scope_kind",
								"owner_kind",
								"owner_id",
								"home_node",
								"thread_generation",
								"virtual_path",
								"doc_kind",
								"title",
								"body",
								"categories",
								"time_from",
								"time_through",
								"maturity",
								"verification",
								"revision",
								"revoked",
								"replica_generation",
								"metadata",
								"updated_at",
							]
							.map(Alias::new),
						)
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *dst)
		.await?;

		if let Some(version) = &bundle.version {
			let ver_cols = [
				"tenant",
				"id",
				"document_id",
				"revision",
				"body",
				"metadata",
				"editor_kind",
				"reason",
				"idempotency_key",
				"created_at",
			];
			native::query(
				&Query::insert()
					.into_table(Alias::new("memory_document_versions"))
					.columns(ver_cols.map(Alias::new))
					.values_panic([
						Expr::value(tenant),
						Expr::value(version.id),
						Expr::value(version.document_id),
						Expr::value(version.revision),
						Expr::value(version.body.clone()),
						Expr::value(version.metadata.clone()),
						Expr::value(version.editor_kind.clone()),
						Expr::value(version.reason.clone()),
						Expr::value(version.idempotency_key.clone()),
						Expr::value(version.created_at),
					])
					.on_conflict(
						OnConflict::columns(["tenant", "document_id", "revision"].map(Alias::new))
							.do_nothing()
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *dst)
			.await?;
		}

		// Replace provenance rows for this revision only when every referenced
		// source row was imported cleanly.
		if bundle
			.sources
			.iter()
			.all(|s| imported_sources.contains(&s.source_id))
		{
			native::query(
				&Query::delete()
					.from_table(Alias::new("memory_document_sources"))
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("document_id").eq(Expr::value(doc.id)))
					.and_where(Expr::col("document_revision").eq(doc.revision))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *dst)
			.await?;
			let ds_cols = [
				"tenant",
				"id",
				"document_id",
				"document_revision",
				"index_entry_key",
				"source_id",
				"source_revision",
				"grant_id",
			];
			for s in &bundle.sources {
				native::query(
					&Query::insert()
						.into_table(Alias::new("memory_document_sources"))
						.columns(ds_cols.map(Alias::new))
						.values_panic([
							Expr::value(tenant),
							Expr::value(s.id),
							Expr::value(s.document_id),
							Expr::value(s.document_revision),
							Expr::value(s.index_entry_key.clone()),
							Expr::value(s.source_id),
							Expr::value(s.source_revision),
							Expr::value(s.grant_id),
						])
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *dst)
				.await?;
			}
		} else {
			doc_fresh = false;
		}

		if doc.revoked {
			invalidate_document(&mut *dst, tenant, doc.id).await?;
		} else if doc_fresh {
			let rep_cols = [
				"tenant",
				"document_id",
				"replica_generation",
				"home_cell",
				"home_generation",
				"synced_revision",
				"verified_at",
				"required",
				"invalidated_at",
			];
			native::query(
				&Query::insert()
					.into_table(Alias::new("memory_replica_states"))
					.columns(rep_cols.map(Alias::new))
					.values_panic([
						Expr::value(tenant),
						Expr::value(doc.id),
						Expr::value(local_clock.generation),
						Expr::value(home_cell),
						Expr::value(home_clock.generation),
						Expr::value(doc.revision),
						Expr::value(local_clock.now),
						Expr::value(serde_json::to_value(&required)?),
						Expr::value(Option::<DateTime<Utc>>::None),
					])
					.on_conflict(
						OnConflict::columns(["tenant", "document_id"].map(Alias::new))
							.update_columns(rep_cols[2..].iter().copied().map(Alias::new))
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *dst)
			.await?;
		} else {
			had_stale = true;
		}
	}

	dst.commit().await?;
	if had_stale { Err(stale()) } else { Ok(()) }
}

async fn invalidate_document(tx: &mut Tx, tenant: &str, document_id: Uuid) -> Result<()> {
	native::query(
		&Query::update()
			.table(Alias::new("memory_replica_states"))
			.value_expr("invalidated_at", Expr::cust("clock_timestamp()"))
			.value_expr(
				"replica_generation",
				Expr::col("replica_generation").add(1_i64),
			)
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("document_id").eq(Expr::value(document_id)))
			.and_where(Expr::col("invalidated_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}
