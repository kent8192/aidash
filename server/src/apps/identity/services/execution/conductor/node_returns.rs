//! The source Completion Message and the Node's child Task commit together.
//! Remote Grant admission follows commit and can be replayed with the same Task.
use super::*;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::TaskStatus;
use chrono::{DateTime, Utc};
use reinhardt::query::{IntoIden, LockType, SimpleExpr};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Dispatch {
	pub task_id: Uuid,
	pub node: String,
	pub model: TaskModel,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Pending {
	dispatch: Dispatch,
	retry_at: DateTime<Utc>,
}

impl Pending {
	pub(super) fn new(dispatch: Dispatch) -> Self {
		Self {
			dispatch,
			retry_at: Utc::now(),
		}
	}
}

fn pending() -> SimpleExpr {
	SimpleExpr::FunctionCall(
		"jsonb_extract_path".into_iden(),
		vec![
			Expr::col("topology").into(),
			Expr::value("runtime").into(),
			Expr::value("host_dispatches").into(),
		],
	)
}

/// Recover a crash before, during or just after remote admission. The Card
/// claim keeps replicas apart and the Home reuses the same Task's grant.
pub(crate) async fn reconcile(f: &Federation) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile);
	let rows = native::query(
		&Query::select()
			.columns(["id", "tenant"].map(Alias::new))
			.from("threads")
			.and_where(Expr::col("deleted_at").is_null())
			.and_where(Expr::col("topology").is_not_null())
			.and_where(pending().is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(f.store.pool.in_scope(&scope))
	.await?;
	for row in rows {
		let card: Uuid = row.try_get("id")?;
		let tenant: String = row.try_get("tenant")?;
		if let Err(error) = dispatch_due(f, &TenancyScope::tenant(&tenant)?, card).await {
			tracing::warn!(%card, %error, "Host Return to Node remains queued");
		}
	}
	Ok(())
}

/// A receiver can be activated before its first claim. Check the original
/// revision under the Task lock, including when a dispatch reports failure.
async fn started(tx: &mut native::Transaction, task: &aidash_domain::Task) -> Result<bool> {
	if task.status != TaskStatus::Open {
		return Ok(true);
	}
	let activations: Vec<Option<DateTime<Utc>>> = native::query_scalar(
		&Query::select()
			.column(Alias::new("activated_at"))
			.from("authorization_remote_execution")
			.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
			.and_where(Expr::col("task_revision").eq(Expr::value(task.revision)))
			.lock(LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	Ok(activations.iter().any(Option::is_some))
}

pub(super) async fn dispatch_due(f: &Federation, scope: &TenancyScope, card: Uuid) -> Result<()> {
	let mut tx = f.store.pool.begin(scope).await?;
	let value: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("topology"))
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.and_where(Expr::col("deleted_at").is_null())
			.and_where(Expr::col("topology").is_not_null())
			.and_where(pending().is_not_null())
			.lock(LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(value) = value else {
		tx.commit().await?;
		return Ok(());
	};
	let mut team: Saved = serde_json::from_value(value)?;
	let conductor = team.runtime.conductor.ok_or(Error::Forbidden)?;
	let now = Utc::now();
	let mut jobs = Vec::new();
	let mut completed = Vec::new();
	for (child, pending) in &mut team.runtime.host_dispatches {
		if pending.retry_at > now {
			continue;
		}
		let task = goals::locked_task(&mut *tx, *child).await?;
		if started(&mut tx, &task).await? {
			completed.push(*child);
			continue;
		}
		pending.retry_at = now + chrono::Duration::seconds(30);
		jobs.push(pending.clone());
	}
	if !jobs.is_empty() || !completed.is_empty() {
		for child in completed {
			team.runtime.host_dispatches.remove(&child);
		}
		teams::persist_in(&mut *tx, card, &team).await?;
	}
	tx.commit().await?;
	for job in jobs {
		let result = Box::pin(delegate(f, scope, conductor, &job.dispatch)).await;
		let mut tx = f.store.pool.begin(scope).await?;
		let child = job.dispatch.task_id;
		let Some(mut locked) = settlement::lock_card(&mut *tx, child).await? else {
			continue;
		};
		if locked.card != card
			|| locked
				.team
				.runtime
				.host_dispatches
				.get(&child)
				.is_none_or(|pending| pending.retry_at != job.retry_at)
		{
			continue;
		}
		let task = goals::locked_task(&mut *tx, child).await?;
		if let Err(error) = &result
			&& !started(&mut tx, &task).await?
		{
			if matches!(
				error,
				Error::NodeUnreachable {
					after_effect: true,
					..
				} | Error::TransactionPending
			) {
				tracing::warn!(%child, %error, "Node admission needs reconciliation");
				continue;
			}
			// No Node claimed this Task. Fail the held piece and stop the
			// team, even if the Conductor went to sleep before this dispatch.
			let mut task = f
				.store
				.transition_in(
					&mut tx,
					task.id,
					task.revision,
					&task.created_by,
					TaskStatus::Failed,
				)
				.await?;
			settlement::failed(
				&f.store,
				&mut tx,
				Some(locked),
				&mut task,
				None,
				Some("node_dispatch_failed"),
			)
			.await?;
		} else {
			locked.team.runtime.host_dispatches.remove(&child);
			teams::persist_in(&mut *tx, card, &locked.team).await?;
		}
		tx.commit().await?;
	}
	Ok(())
}

async fn delegate(
	f: &Federation,
	scope: &TenancyScope,
	conductor: Uuid,
	dispatch: &Dispatch,
) -> Result<()> {
	let run = f.store.run(scope, conductor).await?;
	if crate::apps::execution::services::input_ledger::closing(&run) {
		return Err(Error::Forbidden);
	}
	let guard = super::super::Guard::begin(f, &run).await?;
	let result = guard.authority().delegate_node(f, &run, dispatch).await;
	guard.suspend().await?;
	result
}
