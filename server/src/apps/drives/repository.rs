//! Tenant-scoped Drive manifests. Mutations hold the Drive row through commit.
use crate::database::lock_order::{self, LockKey, LockResource};
use crate::{
	Error, Result, apps::workspaces::repositories::lineage, authorization::access::Access,
};
use aidash_application::drive::{Change, PathState};
use aidash_domain::{
	drive::{self, Authority, File, PublishBase, Version, VersionRef},
	identity::tenant_administration::{NODE_ADMINISTER, NODE_USE},
	nodes::NodeName,
};
use chrono::{Duration, Utc};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{QueryRow, execution::convert_values},
};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, IntoIden, IntoValue, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SelectStatement, SimpleExpr, Value,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) fn col(name: &str) -> Expr {
	Expr::col(Alias::new(name))
}

pub(crate) async fn rows<T: DeserializeOwned>(
	tx: &mut dyn TransactionExecutor,
	query: &SelectStatement,
) -> Result<Vec<T>> {
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| serde_json::from_value(QueryRow::from_backend_row(row).data).map_err(Into::into))
		.collect()
}

pub(super) async fn insert<const N: usize>(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	columns: [&str; N],
	values: [Value; N],
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new(table))
		.columns(columns.map(Alias::new))
		.values_panic(values)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

pub(super) fn select(table: &str, tenant: &str) -> SelectStatement {
	Query::select()
		.expr(Expr::cust("*"))
		.from(Alias::new(table))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.to_owned()
}

pub(super) async fn update(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	tenant: &str,
	id: Uuid,
	values: impl IntoIterator<Item = (&'static str, SimpleExpr)>,
) -> Result<()> {
	let mut query = Query::update();
	query
		.table(Alias::new(table))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(col("id").eq(Expr::value(id)));
	for (key, value) in values {
		query.value_expr(Alias::new(key), value);
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// How long a failed background item waits before its next try: 30 seconds doubling with each
/// failed attempt, at most an hour. One item that keeps failing cannot hold back the rest.
pub(crate) fn retry_delay(attempts: i64) -> chrono::Duration {
	let doublings = attempts.clamp(0, 7) as u32;
	chrono::Duration::seconds((30_i64 << doublings).min(3600))
}

/// Rows of a background queue whose next try is due.
pub(super) fn due() -> SimpleExpr {
	col("retry_at")
		.is_null()
		.or(col("retry_at").lte(Expr::cust("now()")))
}

/// Count a failed attempt on a background queue row and schedule its next try.
pub(super) async fn defer(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	tenant: &str,
	id: Uuid,
	attempts: i64,
) -> Result<()> {
	let attempts = attempts.saturating_add(1);
	update(
		tx,
		table,
		tenant,
		id,
		[
			("attempts", Expr::value(attempts).into()),
			(
				"retry_at",
				Expr::value(chrono::Utc::now() + retry_delay(attempts)).into(),
			),
		],
	)
	.await
}

pub(super) async fn delete(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	tenant: &str,
	condition: SimpleExpr,
) -> Result<()> {
	let (sql, values) = Query::delete()
		.from_table(Alias::new(table))
		.and_where(col("tenant").eq(Expr::value(tenant)))
		.and_where(condition)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "NodeDrive")]
pub struct Drive {
	pub id: Uuid,
	pub node: String,
	pub closed: bool,
	pub head: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct Grant {
	pub tenant: String,
	pub person: String,
	pub administrator: bool,
	pub may_request_work: bool,
}

impl Grant {
	pub fn authority(&self) -> Authority<'_> {
		Authority {
			person: &self.person,
			administrator: self.administrator,
			may_request_work: self.may_request_work,
		}
	}
}

pub(super) async fn grant(access: &mut Access, node: &NodeName) -> Result<Grant> {
	let resource = access.node_resource(node).await?;
	let administrator = access.decide(&resource, NODE_ADMINISTER).await?;
	let may_request_work = access.decide(&resource, NODE_USE).await?;
	Ok(Grant {
		tenant: access.identity.tenant.clone(),
		person: access.identity.subject.clone(),
		administrator,
		may_request_work,
	})
}

pub(crate) async fn drive(
	access: &mut Access,
	node: &NodeName,
	write: bool,
) -> Result<(Drive, Grant)> {
	let grant = grant(access, node).await?;
	let drive = by_node(access.tx.as_mut(), &grant.tenant, node, write).await?;
	if !grant.authority().reads(drive.closed, "") {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	Ok((drive, grant))
}

/// Whether an entry is still in the newest version of its Drive.
pub(crate) async fn is_live_entry(access: &mut Access, id: Uuid) -> Result<bool> {
	use super::models::DriveEntriesRow;
	use reinhardt::db::orm::Model;
	let tenant = access.identity.tenant.clone();
	Ok(DriveEntriesRow::objects()
		.filter(DriveEntriesRow::field_tenant().eq(tenant))
		.filter(DriveEntriesRow::field_id().eq(id))
		.all_with_executor(access.tx.as_mut())
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.iter()
		.any(|entry| entry.removed_in_version.is_none()))
}

pub(super) async fn by_node(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &NodeName,
	lock: bool,
) -> Result<Drive> {
	use super::models::DrivesRow;
	use crate::database::lock_order::LockMode;
	use reinhardt::db::orm::Model;
	let row = if lock {
		let query = Query::select()
			.expr(Expr::asterisk())
			.from(Alias::new(DrivesRow::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("node").eq(Expr::value(node.as_str())))
			.to_owned();
		lock_order::queries::query_optional_model::<DrivesRow>(
			tx,
			LockResource::Drives,
			vec![LockKey::Text(format!("{tenant}:{node}"))],
			LockMode::Update,
			None,
			query,
		)
		.await?
	} else {
		DrivesRow::objects()
			.filter(DrivesRow::field_tenant().eq(tenant.to_owned()))
			.filter(DrivesRow::field_node().eq(node.as_str().to_owned()))
			.all_with_executor(tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
	}
	.ok_or_else(|| Error::NotFound("Drive not found".into()))?;
	Ok(Drive {
		id: row.id,
		node: row.node,
		closed: row.closed,
		head: row.head,
	})
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Entry {
	pub id: Uuid,
	#[serde(flatten)]
	pub file: File,
	pub removed_in_version: Option<i64>,
	pub indexed: bool,
}

pub(crate) fn snapshot(drive: &Drive, tenant: &str, version: i64) -> Result<SelectStatement> {
	if !(0..=drive.head).contains(&version) {
		return Err(Error::NotFound("Drive version not found".into()));
	}
	let mut query = select("drive_entries", tenant);
	query
		.and_where(col("drive_id").eq(Expr::value(drive.id)))
		.and_where(col("added_in_version").lte(Expr::value(version)))
		.cond_where(
			Condition::any()
				.add(col("removed_in_version").is_null())
				.add(col("removed_in_version").gt(Expr::value(version))),
		);
	Ok(query)
}

pub(crate) fn readable(query: &mut SelectStatement, grant: &Grant) {
	if !grant.administrator {
		query.cond_where(Condition::any().add(col("path").not_like("private/%")).add(
			col("path").like(format!(
				"{}/%",
				escape_like(&format!("private/{}", grant.person))
			)),
		));
	}
}

pub(crate) fn escape_like(path: &str) -> String {
	path.replace('\\', "\\\\")
		.replace('%', "\\%")
		.replace('_', "\\_")
}

pub(crate) async fn file(
	access: &mut Access,
	drive: &Drive,
	grant: &Grant,
	path: &str,
	version: Option<i64>,
) -> Result<Entry> {
	find_file(access, drive, grant, path, version)
		.await?
		.ok_or_else(|| Error::NotFound("Drive file not found".into()))
}

pub(super) async fn find_file(
	access: &mut Access,
	drive: &Drive,
	grant: &Grant,
	path: &str,
	version: Option<i64>,
) -> Result<Option<Entry>> {
	match named_file(access, drive, grant, path, version).await? {
		Named::Absent => Ok(None),
		Named::Hidden => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		)),
		Named::Found(entry) => Ok(Some(*entry)),
	}
}

/// What a file's name leads to for this caller.
pub(super) enum Named {
	Absent,
	/// The caller cannot read what the file's producer read. Listings and searches leave the
	/// file out, so a Run that asks for it by name is answered as for an absent one, without
	/// learning that it is there (ADR 0258).
	Hidden,
	Found(Box<Entry>),
}

pub(super) async fn named_file(
	access: &mut Access,
	drive: &Drive,
	grant: &Grant,
	path: &str,
	version: Option<i64>,
) -> Result<Named> {
	let path = drive::path(path)?;
	if !grant.authority().reads(drive.closed, path) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	let mut query = snapshot(drive, &grant.tenant, version.unwrap_or(drive.head))?;
	query.and_where(col("path").eq(Expr::value(path)));
	let Some(entry) = rows::<Entry>(access.tx.as_mut(), &query).await?.pop() else {
		return Ok(Named::Absent);
	};
	if !producer_readable(access, &grant.tenant, drive.id, entry.file.added_in_version).await? {
		return Ok(Named::Hidden);
	}
	Ok(Named::Found(Box::new(entry)))
}

/// Authorize reading a specific Drive file under the caller's live `Access`
/// scope and return its content digest without holding a DB transaction across
/// BlobStore I/O (ADR 0253 Section 4).
pub(crate) async fn authorize_drive_file_digest(
	access: &mut Access,
	node: &NodeName,
	path: &str,
	version: Option<i64>,
) -> Result<Option<String>> {
	let (drive, grant) = drive(access, node, false).await?;
	Ok(find_file(access, &drive, &grant, path, version)
		.await?
		.map(|entry| entry.file.digest))
}

pub(crate) async fn readable_version_counts(
	tx: &mut dyn TransactionExecutor,
	drive: &Drive,
	grant: &Grant,
) -> Result<Option<BTreeMap<i64, i64>>> {
	if grant.administrator {
		return Ok(None);
	}

	// Joining through readable paths keeps private-only publications and
	// their author and Task identifiers out of this person's history.
	let mut entries = entries_query(drive, &grant.tenant);
	readable(&mut entries, grant);
	let entries = rows::<Entry>(tx, &entries).await?;
	let mut counts = BTreeMap::new();
	for entry in entries {
		*counts.entry(entry.file.added_in_version).or_insert(0_i64) += 1;
		if let Some(version) = entry.removed_in_version {
			*counts.entry(version).or_insert(0_i64) += 1;
		}
	}
	Ok(Some(counts))
}

pub(crate) async fn versions(
	tx: &mut dyn TransactionExecutor,
	drive: &Drive,
	grant: &Grant,
	limit: u64,
) -> Result<Vec<Version>> {
	if let Some(counts) = readable_version_counts(tx, drive, grant).await? {
		if counts.is_empty() {
			return Ok(vec![]);
		}
		let mut query = versions_query(drive, &grant.tenant, limit);
		query.and_where(col("version").is_in(counts.keys().rev().take(limit as usize).copied()));
		let mut versions = rows::<Version>(tx, &query).await?;
		for version in &mut versions {
			version.change_count = counts[&version.version];
		}
		return Ok(versions);
	}
	rows(tx, &versions_query(drive, &grant.tenant, limit)).await
}

fn versions_query(drive: &Drive, tenant: &str, limit: u64) -> SelectStatement {
	select("drive_versions", tenant)
		.and_where(col("drive_id").eq(Expr::value(drive.id)))
		.order_by(Alias::new("version"), Order::Desc)
		.limit(limit)
		.to_owned()
}

fn entries_query(drive: &Drive, tenant: &str) -> SelectStatement {
	select("drive_entries", tenant)
		.and_where(col("drive_id").eq(Expr::value(drive.id)))
		.to_owned()
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
#[schemars(rename = "DrivePublication")]
pub enum Publication {
	Published {
		version: VersionRef,
	},
	Conflict {
		paths: Vec<String>,
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		evidence: Vec<super::dependencies::Evidence>,
	},
}

#[derive(Clone, Copy)]
pub(super) struct Provenance<'a> {
	pub author: &'a str,
	pub requester: &'a str,
	pub task_id: Option<Uuid>,
	pub run_id: Option<Uuid>,
	pub operation_id: Option<Uuid>,
	/// The file each published path was read from, where the publisher took it
	/// from one that has its own Deliverable.
	pub sources: Option<&'a BTreeMap<String, lineage::outputs::Source>>,
}

struct ManifestDelta {
	changes: Vec<Change>,
	current: BTreeMap<String, PathState>,
}

/// Look up the result without falling through to a new publication. The
/// caller checks the current grant and binds the operation to its input.
pub(super) async fn publication_receipt(
	tx: &mut dyn TransactionExecutor,
	drive: &Drive,
	tenant: &str,
	operation: Uuid,
) -> Result<Option<Publication>> {
	#[derive(Deserialize)]
	struct Receipt {
		version: i64,
	}
	let mut query = select("drive_versions", tenant);
	query
		.and_where(col("drive_id").eq(Expr::value(drive.id)))
		.and_where(col("operation_id").eq(Expr::value(operation)));
	let Some(receipt) = rows::<Receipt>(tx, &query).await?.pop() else {
		return Ok(None);
	};
	Ok(Some(Publication::Published {
		version: version_ref(tx, tenant, drive.id, receipt.version).await?,
	}))
}

pub(super) async fn publish(
	tx: &mut crate::database::native::Transaction,
	drive: &Drive,
	grant: &Grant,
	base: &PublishBase,
	changes: Vec<Change>,
	provenance: Provenance<'_>,
) -> Result<Publication> {
	publish_checked(tx, drive, grant, base, changes, provenance, Vec::new()).await
}

pub(super) async fn publish_checked(
	tx: &mut crate::database::native::Transaction,
	drive: &Drive,
	grant: &Grant,
	base: &PublishBase,
	changes: Vec<Change>,
	provenance: Provenance<'_>,
	evidence: Vec<super::dependencies::Evidence>,
) -> Result<Publication> {
	let mut paths = BTreeSet::new();
	for change in &changes {
		let path = change.path();
		if drive::path(path)? != path || !paths.insert(path) {
			return Err(Error::Invalid(
				"duplicate or noncanonical Drive path".into(),
			));
		}
		if !grant.authority().writes(path) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::DriveAccessDenied,
			));
		}
	}
	let tenant = &grant.tenant;
	if let Some(operation) = provenance.operation_id
		&& let Some(receipt) = publication_receipt(&mut **tx, drive, tenant, operation).await?
	{
		return Ok(receipt);
	}
	let current = path_states(&mut **tx, drive, tenant, &changes).await?;
	let conflicts = aidash_application::drive::conflicts(drive.head, base, &current, &changes);
	if !conflicts.is_empty() || !evidence.is_empty() {
		let paths = conflicts
			.into_iter()
			.chain(evidence.iter().map(|e| e.path.clone()))
			.collect::<BTreeSet<_>>()
			.into_iter()
			.collect();
		return Ok(Publication::Conflict { paths, evidence });
	}
	let trash = changes
		.iter()
		.filter_map(|c| match c {
			Change::Trash { path } => Some(path.as_str()),
			_ => None,
		})
		.collect::<Vec<_>>();
	if !trash.is_empty() {
		// A Memory Edit keeps the files that its Run read until it commits. Wait
		// for it here, so that its source is among those withdrawn below.
		close_to_edits(&mut **tx, drive.id).await?;
		let query = entries_query(drive, tenant)
			.and_where(col("path").is_in(trash))
			.to_owned();
		let ids = rows::<Entry>(&mut **tx, &query)
			.await?
			.into_iter()
			.map(|e| e.id)
			.collect::<Vec<_>>();
		crate::apps::knowledge::repositories::memory_documents::phase2::delete_inputs(
			tx, tenant, &ids, true,
		)
		.await?;
	}
	let delta = ManifestDelta { changes, current };
	let version = write_manifest(&mut **tx, drive, tenant, delta, provenance).await?;
	Ok(Publication::Published { version })
}

pub(super) async fn path_states(
	tx: &mut dyn TransactionExecutor,
	drive: &Drive,
	tenant: &str,
	changes: &[Change],
) -> Result<BTreeMap<String, PathState>> {
	let mut current = BTreeMap::new();
	let paths: Vec<_> = changes.iter().map(Change::path).collect();
	for batch in paths.chunks(10_000) {
		let mut query = entries_query(drive, tenant);
		query
			.distinct_on([Alias::new("path")])
			.and_where(col("path").is_in(batch.iter().copied()))
			.order_by(Alias::new("path"), Order::Asc)
			.order_by(Alias::new("added_in_version"), Order::Desc);
		for entry in rows::<Entry>(tx, &query).await? {
			current.insert(
				entry.file.path.clone(),
				PathState {
					last_change: entry
						.removed_in_version
						.unwrap_or(entry.file.added_in_version),
					current: entry.removed_in_version.is_none().then_some(entry.file),
				},
			);
		}
	}
	Ok(current)
}

async fn write_manifest(
	tx: &mut dyn TransactionExecutor,
	drive: &Drive,
	tenant: &str,
	delta: ManifestDelta,
	provenance: Provenance<'_>,
) -> Result<VersionRef> {
	let ManifestDelta { changes, current } = delta;
	let version = drive
		.head
		.checked_add(1)
		.ok_or_else(|| Error::Conflict("Drive version exhausted".into()))?;
	let mut removed = Vec::new();
	let mut changed = Vec::new();
	let mut puts = Vec::new();
	let mut outputs = Vec::new();
	let mut trash = Vec::new();
	let mut needs_index = false;
	let now = Utc::now();
	for change in changes {
		let prior = current
			.get(change.path())
			.and_then(|state| state.current.as_ref());
		match change {
			Change::Put {
				path,
				digest,
				size,
				media_type,
				index,
			} => {
				// Leave the temporal entry in place for unchanged files unless
				// the requester explicitly asks for indexing in this publication.
				if !index
					&& prior
						.is_some_and(|file| file.digest == digest && file.media_type == media_type)
				{
					continue;
				}
				needs_index |= index;
				let id = Uuid::new_v4();
				changed.push(path.clone());
				if prior.is_some() {
					removed.push(path.clone());
				}
				outputs.push(lineage::outputs::Output {
					place: lineage::outputs::Place::Drive {
						drive_id: drive.id,
						version,
						path: path.clone(),
						source: provenance
							.sources
							.and_then(|sources| sources.get(&path))
							.cloned(),
					},
					digest: Some(digest.clone()),
					bytes: u64::try_from(size).ok(),
				});
				puts.push([
					id.into(),
					tenant.to_owned().into(),
					drive.id.into(),
					path.into(),
					digest.into(),
					size.into(),
					media_type.into(),
					version.into(),
					index.into(),
				]);
			}
			Change::Trash { path } => {
				if prior.is_some() {
					removed.push(path.clone());
					changed.push(path.clone());
					trash.push(path);
				}
			}
		}
	}
	for batch in removed.chunks(10_000) {
		let (sql, values) = Query::update()
			.table(Alias::new("drive_entries"))
			.value(Alias::new("removed_in_version"), version)
			.and_where(col("tenant").eq(Expr::value(tenant)))
			.and_where(col("drive_id").eq(Expr::value(drive.id)))
			.and_where(col("removed_in_version").is_null())
			.and_where(col("path").is_in(batch.iter().map(String::as_str)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	let mut trash_rows = Vec::new();
	for batch in trash.chunks(10_000) {
		// A later file created at this path needs its own Agent-declared key.
		delete(
			tx,
			"drive_csv_keys",
			tenant,
			col("drive_id")
				.eq(Expr::value(drive.id))
				.and(col("path").is_in(batch.iter().map(String::as_str))),
		)
		.await?;
		let mut query = entries_query(drive, tenant);
		query
			.and_where(col("removed_in_version").eq(Expr::value(version)))
			.and_where(col("path").is_in(batch.iter().map(String::as_str)));
		for entry in rows::<Entry>(tx, &query).await? {
			trash_rows.push([
				Uuid::new_v4().into(),
				tenant.to_owned().into(),
				drive.id.into(),
				entry.file.path.into(),
				entry.id.into(),
				version.into(),
				(now + Duration::days(drive::TRASH_DAYS)).into(),
			]);
		}
	}
	insert_batch(
		tx,
		"drive_entries",
		[
			"id",
			"tenant",
			"drive_id",
			"path",
			"digest",
			"size",
			"media_type",
			"added_in_version",
			"indexed",
		],
		puts,
	)
	.await?;
	insert_batch(
		tx,
		"drive_trash",
		[
			"id",
			"tenant",
			"drive_id",
			"path",
			"entry_id",
			"removed_in_version",
			"expires_at",
		],
		trash_rows,
	)
	.await?;
	insert(
		tx,
		"drive_versions",
		[
			"id",
			"tenant",
			"drive_id",
			"version",
			"author",
			"created_at",
			"change_count",
			"task_id",
			"run_id",
			"operation_id",
		],
		[
			Uuid::new_v4().into(),
			tenant.to_owned().into(),
			drive.id.into(),
			version.into(),
			provenance.author.to_owned().into(),
			now.into(),
			(changed.len() as i64).into(),
			provenance.task_id.into_value(),
			provenance.run_id.into_value(),
			provenance.operation_id.into_value(),
		],
	)
	.await?;
	if needs_index {
		insert(
			tx,
			"drive_index_requests",
			["id", "tenant", "drive_id", "version", "requester", "state"],
			[
				// Time-ordered, so the indexing queue serves requests in creation order.
				Uuid::now_v7().into(),
				tenant.to_owned().into(),
				drive.id.into(),
				version.into(),
				provenance.requester.to_owned().into(),
				aidash_domain::drive::pipeline::IndexState::Pending
					.as_str()
					.into(),
			],
		)
		.await?;
	}
	update(
		&mut *tx,
		"drives",
		tenant,
		drive.id,
		[("head", Expr::value(version).into())],
	)
	.await?;
	if let Some(task) = provenance.task_id {
		lineage::outputs::record_in(tx, tenant, task, provenance.run_id, &outputs).await?;
	}
	Ok(VersionRef {
		drive_id: drive.id,
		version,
		paths: changed,
	})
}

pub(super) async fn insert_batch<const N: usize>(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	columns: [&str; N],
	rows: Vec<[Value; N]>,
) -> Result<()> {
	let mut rows = rows.into_iter().peekable();
	while rows.peek().is_some() {
		// PostgreSQL extended protocol has at most 65,535 parameters.
		let mut query = Query::insert();
		query
			.into_table(Alias::new(table))
			.columns(columns.map(Alias::new));
		for row in rows.by_ref().take(60_000 / N) {
			query.values_panic(row);
		}
		let (sql, values) = query.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

async fn version_ref(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	version: i64,
) -> Result<VersionRef> {
	let mut query = select("drive_entries", tenant);
	query
		.and_where(col("drive_id").eq(Expr::value(id)))
		.cond_where(
			Condition::any()
				.add(col("added_in_version").eq(Expr::value(version)))
				.add(col("removed_in_version").eq(Expr::value(version))),
		);
	let paths = rows::<Entry>(tx, &query)
		.await?
		.into_iter()
		.map(|entry| entry.file.path)
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();
	Ok(VersionRef {
		drive_id: id,
		version,
		paths,
	})
}

/// Read publications inside an existing Tenant transaction when completing a Task.
pub(crate) async fn published_versions(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<Vec<VersionRef>> {
	#[derive(Deserialize)]
	struct Published {
		drive_id: Uuid,
		version: i64,
	}
	let mut query = select("drive_versions", tenant);
	query
		.and_where(col("task_id").eq(Expr::value(task)))
		.order_by(Alias::new("created_at"), Order::Asc)
		.order_by(Alias::new("version"), Order::Asc);
	let mut publications = Vec::new();
	for row in rows::<Published>(tx, &query).await? {
		publications.push(version_ref(tx, tenant, row.drive_id, row.version).await?);
	}
	Ok(publications)
}

pub(crate) async fn correction_files_for_versions(
	access: &mut Access,
	drive_versions: &[aidash_domain::deliverable::DriveVersionRef],
	run: Option<&aidash_domain::Run>,
) -> Result<Vec<aidash_domain::deliverable::CorrectionFile>> {
	use aidash_domain::deliverable::CorrectionFile;
	let tenant = access.identity.tenant.clone();
	let mut files = Vec::new();
	for selected in drive_versions {
		let query = select("drives", &tenant)
			.and_where(col("id").eq(Expr::value(selected.drive_id)))
			.to_owned();
		let drive = rows::<Drive>(access.tx.as_mut(), &query)
			.await?
			.pop()
			.ok_or_else(|| Error::NotFound("Correction Drive unavailable".into()))?;
		let grant = grant(access, &NodeName::parse(&drive.node)?).await?;
		let producer =
			producer_run(access.tx.as_mut(), &tenant, drive.id, selected.version).await?;
		for path in &selected.paths {
			let entry = file(access, &drive, &grant, path, Some(selected.version)).await?;
			if let Some(run) = run {
				super::dependencies::record(
					access,
					run,
					&drive,
					path,
					selected.version,
					false,
					std::slice::from_ref(&entry),
				)
				.await?;
			}
			files.push(CorrectionFile {
				drive_id: drive.id,
				node: drive.node.clone(),
				version: selected.version,
				path: entry.file.path,
				digest: entry.file.digest,
				producer_run: producer,
			});
		}
	}
	Ok(files)
}

pub(super) async fn producer_run(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	drive: Uuid,
	version: i64,
) -> Result<Option<Uuid>> {
	#[derive(Deserialize)]
	struct Producer {
		run_id: Option<Uuid>,
	}
	let query = select("drive_versions", tenant)
		.and_where(col("drive_id").eq(Expr::value(drive)))
		.and_where(col("version").eq(Expr::value(version)))
		.to_owned();
	Ok(rows::<Producer>(tx, &query)
		.await?
		.pop()
		.and_then(|row| row.run_id))
}

pub(crate) fn producer_readable<'a>(
	access: &'a mut Access,
	tenant: &'a str,
	drive: Uuid,
	version: i64,
) -> futures_util::future::BoxFuture<'a, Result<bool>> {
	Box::pin(async move {
		match producer_run(access.tx.as_mut(), tenant, drive, version).await? {
			Some(run) => access.run_reads_visible(run).await,
			None => Ok(true),
		}
	})
}

/// Provenance of the publication that introduced this exact file, independently of
/// the snapshot that was selected to read it.
#[derive(Deserialize)]
pub(crate) struct MemoryFileOrigin {
	pub run_id: Option<Uuid>,
}

/// Resolve a retained snapshot member and recheck the original producer's sources.
pub(crate) async fn memory_file(
	access: &mut Access,
	node: &NodeName,
	proof: &drive::FileEvidence,
) -> Result<(MemoryFileOrigin, File)> {
	let gone = || Error::Conflict("memory Drive file source removed or changed".into());
	let (drive, grant) = match drive(access, node, false).await {
		Err(Error::NotFound(_)) => return Err(gone()),
		result => result?,
	};
	if proof.drive_id != drive.id || !proof.valid() || proof.version > drive.head {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let version = |number: i64| {
		select("drive_versions", &grant.tenant)
			.and_where(col("drive_id").eq(Expr::value(drive.id)))
			.and_where(col("version").eq(Expr::value(number)))
			.to_owned()
	};
	let mut entry_query = snapshot(&drive, &grant.tenant, proof.version)?;
	entry_query
		.and_where(col("id").eq(Expr::value(proof.entry_id)))
		.and_where(col("digest").eq(Expr::value(proof.digest.as_str())));
	// Discover the entry's originating version first so all DriveVersions
	// are locked in ascending order before DriveEntries (ADR 0256).
	let discovered = rows::<Entry>(access.tx.as_mut(), &entry_query)
		.await?
		.pop()
		.ok_or_else(gone)?;
	let added = discovered.file.added_in_version;
	let mut versions = vec![proof.version, added];
	versions.sort_unstable();
	versions.dedup();
	let mut locked_versions = BTreeMap::new();
	for number in versions {
		let row = crate::database::lock_order::queries::gateway_select_optional(
			&mut access.tx,
			version(number),
			crate::database::lock_order::GatewayLock::DriveVersion {
				drive: drive.id,
				version: number,
			}
			.late(),
		)
		.await?
		.ok_or_else(gone)?;
		let origin: MemoryFileOrigin = serde_json::from_value(
			reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
		)?;
		locked_versions.insert(number, origin);
	}
	let entry_row = crate::database::lock_order::queries::gateway_select_optional(
		&mut access.tx,
		entry_query,
		crate::database::lock_order::GatewayLock::DriveEntry {
			drive: drive.id,
			version: proof.version,
			id: proof.entry_id,
			digest: proof.digest.clone(),
		}
		.late(),
	)
	.await?
	.ok_or_else(gone)?;
	let entry: Entry = serde_json::from_value(
		reinhardt::db::orm::QueryRow::from_backend_row(entry_row.into_inner()).data,
	)?;
	if entry.file.added_in_version != added {
		return Err(gone());
	}
	if !grant.authority().reads(drive.closed, &entry.file.path) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	if let Some(removed) = entry.removed_in_version {
		// Replacing a file keeps its earlier revisions. A deletion closes the
		// path without adding a replacement, even if the trash row later expires.
		let replacement = entries_query(&drive, &grant.tenant)
			.and_where(col("path").eq(Expr::value(entry.file.path.as_str())))
			.and_where(col("added_in_version").eq(Expr::value(removed)))
			.limit(1)
			.to_owned();
		if rows::<Entry>(access.tx.as_mut(), &replacement)
			.await?
			.is_empty()
		{
			return Err(gone());
		}
	}
	let origin = locked_versions.remove(&added).ok_or_else(gone)?;
	if let Some(run) = origin.run_id
		&& !Box::pin(access.run_reads_visible(run)).await?
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed,
		));
	}
	Ok((origin, entry.file))
}

/// The manifest and the exact publication that introduced a recorded file.
/// A missing publication must not look like a publication with no producer.
#[derive(Clone, Deserialize)]
pub(crate) struct DriveSource {
	pub(crate) id: Uuid,
	path: String,
	node: String,
	closed: bool,
	label: String,
	is_default: bool,
	run_id: Option<Uuid>,
}

pub(crate) async fn load_sources(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	files: &[Uuid],
) -> Result<Vec<DriveSource>> {
	let entry = |name: &str| (Alias::new("drive_entries"), Alias::new(name));
	let drive = |name: &str| (Alias::new("drives"), Alias::new(name));
	let version = |name: &str| (Alias::new("drive_versions"), Alias::new(name));
	let node = |name: &str| (Alias::new("nodes"), Alias::new(name));
	let query = Query::select()
		.columns([
			entry("id"),
			entry("path"),
			drive("node"),
			drive("closed"),
			node("label"),
			node("is_default"),
			version("run_id"),
		])
		.from(Alias::new("drive_entries"))
		.inner_join(
			Alias::new("drives"),
			Condition::all()
				.add(Expr::col(entry("tenant")).equals(drive("tenant")))
				.add(Expr::col(entry("drive_id")).equals(drive("id"))),
		)
		.inner_join(
			Alias::new("drive_versions"),
			Condition::all()
				.add(Expr::col(entry("tenant")).equals(version("tenant")))
				.add(Expr::col(entry("drive_id")).equals(version("drive_id")))
				.add(Expr::col(entry("added_in_version")).equals(version("version"))),
		)
		.inner_join(
			Alias::new("nodes"),
			Condition::all()
				.add(Expr::col(drive("tenant")).equals(node("tenant")))
				.add(Expr::col(drive("node")).equals(node("name"))),
		)
		.and_where(crate::apps::identity::repositories::nodes::live_condition())
		.and_where(Expr::col(entry("tenant")).eq(tenant))
		.and_where(Expr::col(entry("id")).is_in(files.iter().copied().map(Expr::value)))
		.to_owned();
	rows(tx, &query).await
}

impl DriveSource {
	/// The Run that wrote this file, if a Run did.
	pub(crate) fn producer(&self) -> Option<Uuid> {
		self.run_id
	}
}

/// Keeps a deletion in a Drive and the Memory Edits that rest on its files apart.
/// An edit shares it, a deletion takes it alone. It is no row lock because an edit
/// must be able to give up instead of waiting, also where it may not lock Drive
/// rows at all.
fn deletion_gate(drive: Uuid) -> Vec<SimpleExpr> {
	vec![SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(format!("drive-deletion:{drive}")).into(),
			Expr::value(0_i64).into(),
		],
	)]
}

/// Wait for the edits that rest on files of a Drive, and keep new ones out until
/// the transaction ends.
pub(crate) async fn close_to_edits(tx: &mut dyn TransactionExecutor, drive: Uuid) -> Result<()> {
	lock_order::advisory_xact(
		tx,
		LockResource::AdvisoryDriveDeletion,
		LockKey::Uuid(drive),
		deletion_gate(drive),
	)
	.await
}

/// The outcome of [`hold_files`].
pub(crate) enum Hold {
	Held,
	Deleted,
	/// A deletion is under way in one of the Drives.
	Busy,
}

/// Keep recorded files from being deleted until the transaction ends. This never
/// waits. A replaced file counts as existing while its path does.
pub(crate) async fn hold_files(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	files: &BTreeSet<Uuid>,
) -> Result<Hold> {
	#[derive(Deserialize)]
	struct Held {
		drive_id: Uuid,
		path: String,
		added_in_version: i64,
		removed_in_version: Option<i64>,
	}
	if files.is_empty() {
		return Ok(Hold::Held);
	}
	let query = select("drive_entries", tenant)
		.and_where(col("id").is_in(files.iter().copied().map(Expr::value)))
		.to_owned();
	let drives: BTreeSet<Uuid> = rows::<Held>(&mut **tx, &query)
		.await?
		.into_iter()
		.map(|entry| entry.drive_id)
		.collect();
	for drive in drives {
		if !lock_order::try_advisory_xact_shared(
			&mut **tx,
			LockResource::AdvisoryDriveDeletion,
			LockKey::Uuid(drive),
			deletion_gate(drive),
		)
		.await?
		{
			return Ok(Hold::Busy);
		}
	}
	// Read again. A deletion can have finished before the gate was taken.
	let entries = rows::<Held>(&mut **tx, &query).await?;
	if entries.len() != files.len() {
		return Ok(Hold::Deleted);
	}
	for entry in entries {
		// A deletion closes the path without a replacement in the same version.
		let mut removed = entry.removed_in_version;
		if removed.is_none() {
			continue;
		}
		let revisions: BTreeMap<i64, Option<i64>> = rows::<Held>(
			&mut **tx,
			&select("drive_entries", tenant)
				.and_where(col("drive_id").eq(Expr::value(entry.drive_id)))
				.and_where(col("path").eq(Expr::value(entry.path.as_str())))
				.to_owned(),
		)
		.await?
		.into_iter()
		.map(|entry| (entry.added_in_version, entry.removed_in_version))
		.collect();
		while let Some(version) = removed {
			let Some(next) = revisions.get(&version) else {
				return Ok(Hold::Deleted);
			};
			removed = *next;
		}
	}
	Ok(Hold::Held)
}

pub(crate) async fn source_visible(access: &mut Access, file: Uuid) -> Result<bool> {
	let entry = match access.walk_drive_source(file).or_else(|| {
		access
			.plan_sources()
			.and_then(|plan| plan.files.get(&file).cloned())
			.map(Some)
	}) {
		Some(loaded) => loaded,
		None => load_sources(access.tx.as_mut(), &access.identity.tenant, &[file])
			.await?
			.pop(),
	};
	let Some(entry) = entry else { return Ok(false) };
	let node = NodeName::parse(&entry.node)?;
	let resource = access.resource(
		"node",
		node.as_str(),
		crate::apps::identity::repositories::nodes::policy_attributes(
			&entry.label,
			entry.is_default,
		),
	);
	match access
		.drive_source_readable(&resource, entry.closed, &entry.path)
		.await
	{
		Ok(true) => match entry.run_id {
			Some(run) => Box::pin(access.run_reads_visible(run)).await,
			None => Ok(true),
		},
		Ok(false) | Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

pub(crate) async fn record_reads(
	access: &mut Access,
	run: &aidash_domain::Run,
	entries: impl IntoIterator<Item = Uuid>,
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	record_entry_reads(access.tx.as_mut(), &tenant, run.thread_id, run.id, entries).await
}

/// Deliver the entries to `run` as Run Inputs and record that it read them.
/// A read without its Run Input hides the Run from everyone (ADR 0221).
pub(crate) async fn record_entry_reads(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	run: Uuid,
	entries: impl IntoIterator<Item = Uuid>,
) -> Result<()> {
	use reinhardt::query::OnConflict;
	let entries: Vec<_> = entries
		.into_iter()
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();
	crate::apps::identity::services::run_inputs::publish_drive_files(
		&mut *tx, tenant, thread, run, &entries,
	)
	.await?;
	for chunk in entries.chunks(1000) {
		let mut query = Query::insert();
		query
			.into_table(Alias::new("drive_run_reads"))
			.columns(["id", "tenant", "thread_id", "run_id", "entry_id"].map(Alias::new))
			.on_conflict(
				OnConflict::columns(["tenant", "run_id", "entry_id"].map(Alias::new))
					.do_nothing()
					.to_owned(),
			);
		for &entry in chunk {
			query.values_panic::<_, Value>([
				Uuid::new_v4().into(),
				tenant.into(),
				thread.into(),
				run.into(),
				entry.into(),
			]);
		}
		let (sql, values) = query.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

/// Construct with the caller's already admitted Tenant. Each read additionally
/// filters by that Tenant and the exact Task ID.
pub(crate) struct Deliverables<'a> {
	pub store: &'a crate::store::Store,
	pub tenant: &'a str,
}

#[async_trait::async_trait]
impl aidash_application::deliverables::DeliverablePort for Deliverables<'_> {
	async fn published_versions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: Uuid,
	) -> aidash_application::Result<Vec<aidash_application::deliverables::DriveVersionRef>> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(self.tenant)?;
		Ok(self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				published_versions(tx, self.tenant, task).await
			})
			.await?
			.into_iter()
			.map(
				|version| aidash_application::deliverables::DriveVersionRef {
					drive_id: version.drive_id,
					version: version.version,
					paths: version.paths,
				},
			)
			.collect())
	}
}

pub(crate) async fn published_files(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<(
	Vec<aidash_domain::goal::evidence::PublishedFile>,
	Vec<aidash_domain::goal::evidence::VerifiedPublicationDigest>,
)> {
	use aidash_domain::goal::evidence::{PublishedFile, VerifiedPublicationDigest};
	let mut query = Query::select();
	let entries = Alias::new("drive_entries");
	let versions = Alias::new("drive_versions");
	query
		.columns(
			["path", "size", "digest", "added_in_version"]
				.map(|name| (entries.clone(), Alias::new(name))),
		)
		.from(entries.clone())
		.inner_join(
			versions.clone(),
			Condition::all()
				.add(
					Expr::col((entries.clone(), Alias::new("tenant")))
						.equals((versions.clone(), Alias::new("tenant"))),
				)
				.add(
					Expr::col((entries.clone(), Alias::new("drive_id")))
						.equals((versions.clone(), Alias::new("drive_id"))),
				)
				.add(
					Expr::col((entries.clone(), Alias::new("added_in_version")))
						.equals((versions.clone(), Alias::new("version"))),
				),
		)
		.and_where(Expr::col((versions.clone(), Alias::new("tenant"))).eq(tenant))
		.and_where(Expr::col((versions.clone(), Alias::new("task_id"))).eq(Expr::value(task)))
		.order_by((versions.clone(), Alias::new("created_at")), Order::Desc)
		.order_by((versions, Alias::new("version")), Order::Desc)
		.order_by((entries, Alias::new("path")), Order::Asc);
	#[derive(Deserialize)]
	struct Published {
		path: String,
		size: u64,
		digest: String,
		added_in_version: i64,
	}
	let mut files = Vec::new();
	let mut publications = Vec::new();
	for entry in rows::<Published>(tx, &query).await? {
		publications.push(VerifiedPublicationDigest {
			destination: entry.path.clone(),
			content_digest: entry.digest.clone(),
		});
		files.push(PublishedFile {
			path: entry.path,
			bytes: entry.size,
			version: entry.added_in_version,
			digest: entry.digest.chars().take(12).collect(),
		});
	}
	Ok((files, publications))
}

#[cfg(test)]
pub(crate) async fn publish_test_file(access: &mut Access) -> drive::FileEvidence {
	let digest = "a".repeat(64);
	let path = "rotation.txt";
	let version = publish_test_files(access, None, &[(path, 'a')]).await;
	let node = NodeName::derived(&access.identity.tenant);
	let (drive, grant) = drive(access, &node, false).await.unwrap();
	let entry = file(access, &drive, &grant, path, None).await.unwrap();
	drive::FileEvidence {
		drive_id: drive.id,
		version: version.version,
		entry_id: entry.id,
		digest,
	}
}

/// Publish new one-byte files in one version, as the work of `producer`, a Task
/// and its Run. Each digest repeats the given character. Each file is published
/// from the same path in the sandbox of its producer.
#[cfg(test)]
pub(crate) async fn publish_test_files(
	access: &mut Access,
	producer: Option<(Uuid, Uuid)>,
	files: &[(&str, char)],
) -> aidash_domain::deliverable::DriveVersionRef {
	publish_test_files_of(access, producer, files, None).await
}

/// As [`publish_test_files`], of files that the producer left as `unchanged_in` has
/// them.
#[cfg(test)]
pub(crate) async fn publish_test_files_of(
	access: &mut Access,
	producer: Option<(Uuid, Uuid)>,
	files: &[(&str, char)],
	unchanged_in: Option<lineage::outputs::SpaceBaseAt>,
) -> aidash_domain::deliverable::DriveVersionRef {
	let node = NodeName::derived(&access.identity.tenant);
	let (drive, grant) = drive(access, &node, true).await.unwrap();
	let mut changes = Vec::with_capacity(files.len());
	for (path, content) in files {
		let digest = content.to_string().repeat(64);
		insert(
			access.tx.as_mut(),
			"core_blobs",
			["tenant", "digest", "size", "storage_generation"],
			[
				grant.tenant.clone().into(),
				digest.clone().into(),
				1_i64.into(),
				1_i64.into(),
			],
		)
		.await
		.unwrap();
		changes.push(Change::Put {
			path: (*path).into(),
			digest,
			size: 1,
			media_type: "text/plain".into(),
			index: false,
		});
	}
	let sources: BTreeMap<String, lineage::outputs::Source> = files
		.iter()
		.map(|(path, content)| {
			let source = lineage::outputs::Source::Sandbox {
				path: (*path).into(),
				digest: content.to_string().repeat(64),
				bytes: Some(1),
				unchanged_in,
			};
			((*path).into(), source)
		})
		.collect();
	let publication = publish(
		access.tx.native_mut(),
		&drive,
		&grant,
		&PublishBase::New(drive::NewFile::New),
		changes,
		Provenance {
			author: &grant.person,
			requester: &grant.person,
			task_id: producer.map(|(task, _)| task),
			run_id: producer.map(|(_, run)| run),
			operation_id: None,
			sources: producer.is_some().then_some(&sources),
		},
	)
	.await
	.unwrap();
	let Publication::Published { version } = publication else {
		panic!("unexpected publication conflict: {publication:?}");
	};
	aidash_domain::deliverable::DriveVersionRef {
		drive_id: version.drive_id,
		version: version.version,
		paths: version.paths,
	}
}
