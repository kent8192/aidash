//! Persistence reads for `run_package_events` (ADR 0295).
//!
//! OS package changes are written atomically inside `tasks_db::steps::save` whenever
//! `WorkspaceState::record_packages` commits in a Task transaction (strictly
//! respecting lock rank 648 after `TaskRuns` 420 and `RunActivities` 640).
//! Download and refusal records are inserted by `server/src/egress/packages.rs`
//! directly without holding the Workspace lock.

use super::*;
use crate::database::native::Row;
use aidash_application::packages::{PackageEvent, PackageHistory};
use aidash_domain::{OsPackageChange, package_download::deb_version_without_epoch};
use async_trait::async_trait;
use reinhardt::query::ExprTrait;
use std::collections::BTreeMap;

const OS_PACKAGE_CHANGES: [&str; 3] = ["installed", "upgraded", "removed"];

fn decode_os_change(row: RunPackageEvents) -> app::Result<OsPackageChange> {
	Ok(OsPackageChange {
		change: row.change.parse()?,
		manager: row.manager.parse()?,
		name: row.package_name,
		previous: row.previous_version,
		version: row.version,
		source: row.source,
		at: row.recorded_at,
	})
}

fn decode_package_event(row: RunPackageEvents) -> app::Result<PackageEvent> {
	let findings = serde_json::from_value(row.findings).unwrap_or_default();
	Ok(PackageEvent {
		id: row.id,
		workspace_id: row.workspace_id.into(),
		task_id: row.task_id.into(),
		run_id: row.run_id.into(),
		execution_generation: row.execution_generation,
		kind: row.change,
		ecosystem: row.ecosystem.unwrap_or(row.manager),
		name: row.package_name,
		version: row.version,
		previous_version: row.previous_version,
		source_url: row.source_url.or(row.source),
		query_dropped: row.query_dropped,
		sha256: row.sha256,
		size_bytes: row.size_bytes,
		cache_hit: row.cache_hit,
		verified: row.verified,
		decision: row.decision,
		findings,
		operation_id: row.operation_id,
		occurred_at: row.recorded_at,
	})
}

impl Store {
	/// Read at most `limit` most recent chronological OS package history rows of one Run
	/// for `recovery_details`, returning `(changes, omitted_older_count)` without loading
	/// the entire table into memory (ADR 0295 L2).
	pub(crate) async fn list_package_events(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		limit: usize,
	) -> app::Result<(Vec<OsPackageChange>, u32)> {
		let ws = auth.workspace_id;
		let (rows, omitted) = self
			.workspace_tx(outside, ws, async |tx| {
				// orm-query-exception: aggregate COUNT(*) for bounded recovery_details package history.
				let (sql, args) = Query::select()
					.expr_as(Expr::cust("COUNT(*)"), Alias::new("total"))
					.from(Alias::new("run_package_events"))
					.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
					.and_where(Expr::col(Alias::new("task_id")).eq(Expr::value(auth.task_id.get())))
					.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(auth.run_id.get())))
					.and_where(Expr::col(Alias::new("change")).is_in(OS_PACKAGE_CHANGES))
					.build(PostgresQueryBuilder);
				let count_row = Row::from_backend(
					TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?,
				);
				let total = u64::try_from(count_row.try_get::<i64>("total")?).unwrap_or(0);
				let mut rows = if limit == 0 {
					Vec::new()
				} else {
					RunPackageEvents::objects()
						.filter(RunPackageEvents::field_workspace_id().eq(ws.get()))
						.filter(RunPackageEvents::field_task_id().eq(auth.task_id.get()))
						.filter(RunPackageEvents::field_run_id().eq(auth.run_id.get()))
						.filter(
							RunPackageEvents::field_change()
								.is_in(OS_PACKAGE_CHANGES.map(str::to_owned)),
						)
						.order_by(&["-recorded_at", "-id"])
						.limit(limit)
						.all_with_executor(tx)
						.await
						.map_err(Error::from)?
				};
				rows.reverse();
				let omitted =
					u32::try_from(total.saturating_sub(rows.len() as u64)).unwrap_or(u32::MAX);
				Ok((rows, omitted))
			})
			.await?;
		let changes = rows
			.into_iter()
			.map(decode_os_change)
			.collect::<app::Result<Vec<_>>>()?;
		Ok((changes, omitted))
	}

	/// Map `(package_name, version_without_epoch)` -> newest recorded `.deb` download `source_url`
	/// for a Run, so OS package events can join their verified download URL (EG19).
	pub(crate) async fn deb_download_sources(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> app::Result<BTreeMap<(String, String), String>> {
		let ws = auth.workspace_id;
		let rows = self
			.workspace_tx(outside, ws, async |tx| {
				RunPackageEvents::objects()
					.filter(RunPackageEvents::field_workspace_id().eq(ws.get()))
					.filter(RunPackageEvents::field_run_id().eq(auth.run_id.get()))
					.filter(RunPackageEvents::field_change().eq("downloaded"))
					.filter(RunPackageEvents::field_ecosystem().eq("deb"))
					.order_by(&["-recorded_at", "-id"])
					.limit(2000)
					.all_with_executor(tx)
					.await
					.map_err(Error::from)
			})
			.await?;
		let mut sources = BTreeMap::new();
		for row in rows {
			let Some(url) = row.source_url else {
				continue;
			};
			let Some(version) = row.version else {
				continue;
			};
			let key = (
				row.package_name,
				deb_version_without_epoch(&version).to_owned(),
			);
			sources.entry(key).or_insert(url);
		}
		Ok(sources)
	}
}

#[async_trait]
impl PackageHistory for Store {
	async fn os_packages(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		run: RunId,
	) -> app::Result<Vec<OsPackageChange>> {
		let rows = self
			.workspace_tx(outside, ws, async |tx| {
				RunPackageEvents::objects()
					.filter(RunPackageEvents::field_workspace_id().eq(ws.get()))
					.filter(RunPackageEvents::field_run_id().eq(run.get()))
					.filter(
						RunPackageEvents::field_change()
							.is_in(OS_PACKAGE_CHANGES.map(str::to_owned)),
					)
					.order_by(&["recorded_at", "id"])
					.all_with_executor(tx)
					.await
					.map_err(Error::from)
			})
			.await?;
		rows.into_iter().map(decode_os_change).collect()
	}

	async fn downloads(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		run: RunId,
		after: Option<DateTime<Utc>>,
		limit: usize,
	) -> app::Result<Vec<PackageEvent>> {
		if limit == 0 {
			return Ok(Vec::new());
		}
		let rows = self
			.workspace_tx(outside, ws, async |tx| {
				let mut query = RunPackageEvents::objects()
					.filter(RunPackageEvents::field_workspace_id().eq(ws.get()))
					.filter(RunPackageEvents::field_run_id().eq(run.get()))
					.filter(
						RunPackageEvents::field_change()
							.is_in(["downloaded".to_owned(), "refused".to_owned()]),
					);
				if let Some(after) = after {
					query = query.filter(RunPackageEvents::field_recorded_at().gt(after));
				}
				query
					.order_by(&["recorded_at", "id"])
					.limit(limit)
					.all_with_executor(tx)
					.await
					.map_err(Error::from)
			})
			.await?;
		rows.into_iter().map(decode_package_event).collect()
	}
}
