//! Run-scoped observations of managed Drive inputs.
use super::repository::{self as db, Drive, Entry, Grant};
use crate::{Error, Result, authorization::access::Access};
use aidash_domain::drive::refusal::DriveReason;
use aidash_domain::{Run, nodes::NodeName};
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder, Value,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Revision {
	pub version: i64,
	pub digest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
	ReadChanged,
	PrefixMembershipChanged,
	WriteBaseChanged,
	CsvKeyChanged,
	AncestorDisconnected,
	ContentUnavailable,
	GoalEvidenceRequired,
	#[serde(untagged)]
	Content(aidash_domain::merge::ConflictKind),
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Evidence {
	pub drive_id: Uuid,
	pub path: String,
	pub kind: Reason,
	pub expected_version: Option<i64>,
	pub current_version: i64,
	pub expected_digest: Option<String>,
	pub current_digest: Option<String>,
	pub proposed_digest: Option<String>,
	pub mergeable: bool,
}

impl Evidence {
	pub(super) fn write(
		drive: &Drive,
		path: &str,
		expected_version: Option<i64>,
		[base, ours, theirs]: [Option<&str>; 3],
		kind: Reason,
	) -> Self {
		Self {
			drive_id: drive.id,
			path: path.to_owned(),
			kind,
			expected_version,
			current_version: drive.head,
			expected_digest: base.map(str::to_owned),
			current_digest: theirs.map(str::to_owned),
			proposed_digest: ours.map(str::to_owned),
			mergeable: kind == Reason::GoalEvidenceRequired,
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Dependency {
	drive_id: Uuid,
	version: i64,
	path: String,
	prefix: bool,
	members: BTreeMap<String, Revision>,
}

pub(super) async fn put<const N: usize>(
	tx: &mut dyn TransactionExecutor,
	table: &str,
	columns: [&str; N],
	values: [Value; N],
	on_conflict: OnConflict,
) -> Result<()> {
	let (sql, args) = Query::insert()
		.into_table(Alias::new(table))
		.columns(columns.map(Alias::new))
		.values_panic(values)
		.on_conflict(on_conflict)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(args)).await?;
	Ok(())
}

pub(super) async fn version(
	access: &mut Access,
	run: &Run,
	drive: &Drive,
	grant: &Grant,
	requested: Option<i64>,
	pin: bool,
	file: Option<&str>,
) -> Result<(i64, bool)> {
	let candidate = requested.unwrap_or(drive.head);
	db::snapshot(drive, &grant.tenant, candidate)?;
	if pin {
		put(
			access.tx.as_mut(),
			"drive_snapshot_pins",
			["id", "tenant", "run_id", "drive_id", "version"],
			[
				Uuid::new_v4().into(),
				grant.tenant.clone().into(),
				run.id.into(),
				drive.id.into(),
				candidate.into(),
			],
			OnConflict::columns(["tenant", "run_id", "drive_id"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.await?;
	}
	#[derive(Deserialize)]
	struct Pin {
		version: i64,
	}
	let query = db::select("drive_snapshot_pins", &grant.tenant)
		.and_where(db::col("run_id").eq(Expr::value(run.id)))
		.and_where(db::col("drive_id").eq(Expr::value(drive.id)))
		.to_owned();
	if let Some(pin) = db::rows::<Pin>(access.tx.as_mut(), &query).await?.pop() {
		if let Some(version) = requested.filter(|v| *v != pin.version) {
			// Search reports a file revision. Keep the snapshot pinned and
			// resolve both sides under the same path and producer checks.
			if let Some(path) = file
				&& let Some(requested) =
					db::find_file(access, drive, grant, path, Some(version)).await?
				&& let Some(pinned) =
					db::find_file(access, drive, grant, path, Some(pin.version)).await?
				&& requested.file.added_in_version == pinned.file.added_in_version
				&& requested.file.digest == pinned.file.digest
			{
				return Ok((pin.version, true));
			}
			return Err(super::tools::because(DriveReason::VersionPinned));
		}
		Ok((pin.version, true))
	} else {
		Ok((candidate, false))
	}
}

fn members(entries: &[Entry]) -> BTreeMap<String, Revision> {
	entries
		.iter()
		.map(|entry| {
			(
				entry.file.path.clone(),
				Revision {
					version: entry.file.added_in_version,
					digest: entry.file.digest.clone(),
				},
			)
		})
		.collect()
}

pub(super) async fn record(
	access: &mut Access,
	run: &Run,
	drive: &Drive,
	path: &str,
	version: i64,
	prefix: bool,
	entries: &[Entry],
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let observed = serde_json::to_value(members(entries))?;
	let hash = crate::registry::digest(&serde_json::json!([
		drive.id, path, version, prefix, observed
	]));
	put(
		access.tx.as_mut(),
		"drive_read_dependencies",
		[
			"id",
			"tenant",
			"run_id",
			"drive_id",
			"version",
			"path",
			"prefix",
			"members",
			"observation_hash",
		],
		[
			Uuid::new_v4().into(),
			tenant.into(),
			run.id.into(),
			drive.id.into(),
			version.into(),
			path.to_owned().into(),
			prefix.into(),
			observed.into(),
			hash.into(),
		],
		OnConflict::columns(["tenant", "run_id", "observation_hash"].map(Alias::new))
			.do_nothing()
			.to_owned(),
	)
	.await
}

async fn entries(
	access: &mut Access,
	drive: &Drive,
	grant: &Grant,
	version: i64,
	path: &str,
	prefix: bool,
) -> Result<Vec<Entry>> {
	if !grant.authority().reads(drive.closed, path) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	let mut query = db::snapshot(drive, &grant.tenant, version)?;
	if prefix {
		if !path.is_empty() {
			query.cond_where(
				reinhardt::query::Condition::any()
					.add(db::col("path").eq(Expr::value(path)))
					.add(db::col("path").like(format!("{}/%", db::escape_like(path)))),
			);
		}
		db::readable(&mut query, grant);
	} else {
		query.and_where(db::col("path").eq(Expr::value(path)));
	}
	let mut readable = Vec::new();
	let mut versions = BTreeMap::new();
	for entry in db::rows::<Entry>(access.tx.as_mut(), &query).await? {
		let version = entry.file.added_in_version;
		if let std::collections::btree_map::Entry::Vacant(slot) = versions.entry(version) {
			slot.insert(db::producer_readable(access, &grant.tenant, drive.id, version).await?);
		}
		if versions[&version] {
			readable.push(entry)
		} else if !prefix {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::DriveAccessDenied,
			));
		}
	}
	Ok(readable)
}

pub(super) async fn prefix(
	access: &mut Access,
	run: &Run,
	drive: &Drive,
	grant: &Grant,
	path: &str,
	version: i64,
) -> Result<serde_json::Value> {
	let path = path.trim_matches('/');
	if !path.is_empty() {
		aidash_domain::registry::rules::validate_path(path)?;
	}
	let entries = entries(access, drive, grant, version, path, true).await?;
	record(access, run, drive, path, version, true, &entries).await?;
	db::record_reads(access, run, entries.iter().map(|e| e.id)).await?;
	Ok(serde_json::json!({"version":version,"members":members(&entries)}))
}

pub(super) async fn observations(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
) -> Result<Vec<Uuid>> {
	#[derive(Deserialize)]
	struct Observation {
		id: Uuid,
	}
	let query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("drive_read_dependencies"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("run_id").eq(Expr::value(run)))
		.to_owned();
	Ok(db::rows::<Observation>(tx, &query)
		.await?
		.into_iter()
		.map(|o| o.id)
		.collect())
}

/// Lock every local input Drive and the destination in one stable order; no
/// blob operations take place while publication holds these locks.
pub(super) async fn lock_and_validate(
	access: &mut Access,
	node: &NodeName,
	observation_ids: &[Uuid],
) -> Result<(Drive, Grant, Vec<Evidence>)> {
	let tenant = access.identity.tenant.clone();
	let mut deps = Vec::new();
	for batch in observation_ids.chunks(10_000) {
		let query = db::select("drive_read_dependencies", &tenant)
			.and_where(db::col("id").is_in(batch.iter().copied().map(Expr::value)))
			.to_owned();
		deps.extend(db::rows::<Dependency>(access.tx.as_mut(), &query).await?);
	}
	if deps.len() != observation_ids.len() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let ids: BTreeSet<_> = deps.iter().map(|d| d.drive_id).collect();
	let mut nodes = BTreeSet::from([node.to_string()]);
	if !ids.is_empty() {
		for drive in db::rows::<Drive>(
			access.tx.as_mut(),
			db::select("drives", &tenant)
				.and_where(db::col("id").is_in(ids.into_iter().map(Expr::value))),
		)
		.await?
		{
			nodes.insert(drive.node);
		}
	}
	let mut locked = BTreeMap::new();
	let mut destination = None;
	for name in nodes {
		let (drive, grant) = db::drive(access, &NodeName::parse(&name)?, true).await?;
		if name == node.as_str() {
			destination = Some(drive.id)
		}
		locked.insert(drive.id, (drive, grant));
	}
	let mut evidence = Vec::new();
	for dep in deps {
		let (drive, grant) = locked.get(&dep.drive_id).ok_or(Error::Internal(
			"a locked Drive is missing for a read dependency".into(),
		))?;
		let current =
			members(&entries(access, drive, grant, drive.head, &dep.path, dep.prefix).await?);
		for path in dep
			.members
			.keys()
			.chain(current.keys())
			.collect::<BTreeSet<_>>()
		{
			let expected = dep.members.get(path);
			let actual = current.get(path);
			if actual == expected {
				continue;
			}
			if !grant.authority().reads(drive.closed, path) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::DriveAccessDenied,
				));
			}
			if let Some(prior) = expected
				&& !db::producer_readable(access, &tenant, drive.id, prior.version).await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::DriveAccessDenied,
				));
			}
			evidence.push(Evidence {
				drive_id: drive.id,
				path: path.clone(),
				kind: if dep.prefix && (actual.is_none() || expected.is_none()) {
					Reason::PrefixMembershipChanged
				} else {
					Reason::ReadChanged
				},
				expected_version: Some(expected.map_or(dep.version, |r| r.version)),
				current_version: actual.map_or(drive.head, |r| r.version),
				expected_digest: expected.map(|r| r.digest.clone()),
				current_digest: actual.map(|r| r.digest.clone()),
				proposed_digest: None,
				mergeable: false,
			});
		}
	}
	let (drive, grant) = locked
		.remove(&destination.ok_or(Error::Internal(
			"the destination Drive was not locked".into(),
		))?)
		.ok_or(Error::Internal(
			"the destination Drive was not locked".into(),
		))?;
	Ok((drive, grant, evidence))
}

/// A cached conflict is also a historical read. A later status call must
/// satisfy today's path and producer authority for each disclosed revision.
pub(super) async fn authorize_evidence(access: &mut Access, evidence: &[Evidence]) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	for item in evidence {
		let query = db::select("drives", &tenant)
			.and_where(db::col("id").eq(Expr::value(item.drive_id)))
			.to_owned();
		let drive = db::rows::<Drive>(access.tx.as_mut(), &query)
			.await?
			.pop()
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		let grant = db::grant(access, &NodeName::parse(&drive.node)?).await?;
		if !grant.authority().reads(drive.closed, &item.path) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::DriveAccessDenied,
			));
		}
		for (version, digest) in [
			(item.expected_version, item.expected_digest.as_ref()),
			(Some(item.current_version), item.current_digest.as_ref()),
		] {
			if let (Some(version), Some(digest)) = (version, digest) {
				let entry = db::file(access, &drive, &grant, &item.path, Some(version)).await?;
				if &entry.file.digest != digest {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ReadRecheckFailed,
					));
				}
			}
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
