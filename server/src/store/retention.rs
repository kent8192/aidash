//! The texts of a step are kept for some time after its Task has ended (ADR 0291). The step itself
//! stays with the Task, as does each delivery outcome after its diagnostics expire (ADR 0294).
use super::*;
use crate::database::scope::SystemScan;
use aidash_domain::run_activity::RunActivityDetail;
use reinhardt::query::ExprTrait;
use uuid::Uuid;

/// The Tasks whose time is over at `now`.
fn ended_long_ago(now: DateTime<Utc>) -> Expr {
	Expr::cust_with_values(
		"tasks.ended_at <= ?",
		[Expr::value(now - RunActivityDetail::retention())],
	)
}

fn has_diagnostics() -> Expr {
	Expr::cust("(run_notices.payload <> '{}'::jsonb OR run_notices.reason IS NOT NULL)")
}

impl Store {
	/// The Workspaces that still have texts whose time is over. Nothing else may be left to do in
	/// them.
	pub(crate) async fn with_expired_texts(
		&self,
		outside: &mut OutsideTx,
	) -> app::Result<Vec<WorkspaceId>> {
		let scope = DatabaseScope::System(SystemScan::DuePurges);
		let found = self
			.pool
			.atomic_with(outside, &scope, async |tx| {
				let now = clock(tx).await?;
				// orm-query-exception: correlated EXISTS for diagnostics, without loading payloads.
				let notices = Query::select()
					.expr(Expr::cust("1"))
					.from(Alias::new("run_notices"))
					.and_where(Expr::cust("run_notices.workspace_id = tasks.workspace_id"))
					.and_where(Expr::cust("run_notices.task_id = tasks.id"))
					.and_where(has_diagnostics())
					.to_owned();
				let texts = Query::select()
					.expr(Expr::cust("1"))
					.from(Alias::new("run_activity_contents"))
					.and_where(Expr::cust(
						"run_activity_contents.workspace_id = tasks.workspace_id",
					))
					.and_where(Expr::cust("run_activity_contents.task_id = tasks.id"))
					.to_owned();
				// orm-query-exception: DISTINCT scheduler keys with a correlated subquery. No content leaves System scope.
				let (sql, args) = Query::select()
					.distinct()
					.column(Alias::new("workspace_id"))
					.from(Alias::new("tasks"))
					.and_where(ended_long_ago(now))
					.and_where(Expr::exists(texts).or(Expr::exists(notices)))
					.build(PostgresQueryBuilder);
				TransactionExecutor::fetch_all(tx, &sql, convert_values(args))
					.await?
					.iter()
					.map(|row| Ok(WorkspaceId::from(row.get::<Uuid>("workspace_id")?)))
					.collect::<Result<Vec<_>>>()
			})
			.await?;
		Ok(found)
	}

	pub(crate) async fn forget_expired_texts(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
	) -> app::Result<()> {
		self.workspace_tx(outside, workspace, async |tx| {
			let now = clock(tx).await?;
			// orm-query-exception: a subquery shared by the two set-based purges below.
			let tasks = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(workspace.get())))
				.and_where(ended_long_ago(now))
				.to_owned();
			// orm-query-exception: the subquery saves naming every Task that ever ended.
			let (sql, args) = Query::delete()
				.from_table(Alias::new("run_activity_contents"))
				.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(workspace.get())))
				.and_where(Expr::col(Alias::new("task_id")).in_subquery(tasks.clone()))
				.build(PostgresQueryBuilder);
			TransactionExecutor::execute(tx, &sql, convert_values(args)).await?;
			// orm-query-exception: scrub only expired Tasks through the correlated Task selection.
			let (sql, args) = Query::update()
				.table(Alias::new("run_notices"))
				.value_expr(Alias::new("payload"), Expr::cust("'{}'::jsonb"))
				.value_expr(Alias::new("reason"), Expr::cust("NULL"))
				.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(workspace.get())))
				.and_where(Expr::col(Alias::new("task_id")).in_subquery(tasks))
				.and_where(has_diagnostics())
				.build(PostgresQueryBuilder);
			TransactionExecutor::execute(tx, &sql, convert_values(args)).await?;
			Ok(())
		})
		.await?;
		Ok(())
	}
}
