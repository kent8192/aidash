//! Persistence reads for `run_package_events` (ADR 0295).
//!
//! Writes happen atomically inside `tasks_db::steps::save` whenever
//! `WorkspaceState::record_packages` commits in a Task transaction (strictly
//! respecting lock rank 648 after `TaskRuns` 420 and `RunActivities` 640).

use super::*;
use crate::database::native::Row;
use aidash_domain::OsPackageChange;
use reinhardt::query::ExprTrait;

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
			.map(|row| {
				Ok(OsPackageChange {
					change: row.change.parse()?,
					manager: row.manager.parse()?,
					name: row.package_name,
					previous: row.previous_version,
					version: row.version,
					source: row.source,
					at: row.recorded_at,
				})
			})
			.collect::<app::Result<Vec<_>>>()?;
		Ok((changes, omitted))
	}
}
