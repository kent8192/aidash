//! Watch a busy advisory key without joining its lock queue. A successful
//! nonblocking probe ends its own transaction *before* signalling the waiter.
//! This observes rollback, remote holders and process death as well as commit.
//! Lost edges (including a restart) are covered by the persisted deadline.
use super::{
	RunRecord,
	candidates::{Candidate, eligible_read_only},
};
use crate::{
	Result,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native::ReadOnlyTx,
	},
	store::Store,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::capabilities::operations::OperationState;
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use std::{
	collections::{HashMap, HashSet},
	sync::Arc,
	time::Duration,
};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

pub(super) static CHANGED: Notify = Notify::const_new();
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);

#[derive(Default)]
pub(crate) struct Observer {
	// Process-local and disposable. A ticket is never reused across attempts.
	busy: HashSet<Uuid>,
	/// Raised after a release committed, so that this process looks for the
	/// waiting Run at once. The broker message may be late or lost.
	commits: Arc<Notify>,
}

async fn clock_read_only(tx: &mut ReadOnlyTx) -> Result<DateTime<Utc>> {
	let sql = Query::select()
		.expr_as(Expr::current_timestamp(), Alias::new("now"))
		.to_string(PostgresQueryBuilder);
	Ok(tx
		.fetch_one(&sql, vec![])
		.await?
		.get("now")
		.map_err(FrameworkError::from)?)
}

impl Observer {
	pub(crate) fn new(commits: Arc<Notify>) -> Self {
		Self {
			busy: HashSet::new(),
			commits,
		}
	}
	pub(crate) async fn scan(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
	) -> Result<()> {
		// Discovery runs inside a PostgreSQL READ ONLY snapshot so monitoring
		// can never acquire row or advisory locks on candidate rows (ADR 0257).
		let (now, candidates) = store
			.pool
			.read_only_with(outside, &MAINTENANCE, async |ro| {
				Ok((
					clock_read_only(ro).await?,
					eligible_read_only(ro, None).await?,
				))
			})
			.await?;
		metrics::gauge!("aidash_placement_oldest_eligible_seconds").set(
			candidates
				.iter()
				.find(|c| c.wait.due() <= now)
				.map_or(0.0, |first| {
					(now - first.wait.since).num_milliseconds().max(0) as f64 / 1000.0
				}),
		);
		let mut spaces = HashMap::new();
		let mut next = HashSet::new();
		for candidate in candidates {
			let wait = &candidate.wait;
			let mut release = false;
			if wait.parked() && wait.due() > now && wait.released_at.is_none() {
				let key = (candidate.tenant.clone(), wait.space);
				let free = if let Some(free) = spaces.get(&key) {
					*free
				} else {
					let free = store
						.pool
						.scoped_with(
							outside,
							&TenancyScope::tenant(&candidate.tenant)?,
							async |tx| {
								super::super::task_pods::try_lock_space(
									tx.as_mut(),
									&candidate.tenant,
									wait.space,
								)
								.await
							},
						)
						.await?;
					spaces.insert(key, free);
					free
				};
				if !free {
					next.insert(wait.ticket);
				} else {
					release = self.busy.contains(&wait.ticket);
				}
			}
			if release || wait.warning_due(now) {
				let committed = signal(outside, store, &candidate, now, release).await?;
				// A warning alone wakes nobody.
				if committed && release {
					self.commits.notify_waiters();
				}
			}
		}
		self.busy = next;
		Ok(())
	}
}

/// Compare the complete wait (including its ticket). No notification can
/// change a leased, cancelled, already resumed or superseded operation. Returns
/// whether the change was committed.
async fn signal(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	candidate: &Candidate,
	now: DateTime<Utc>,
	release: bool,
) -> Result<bool> {
	let mut wait = candidate.wait.clone();
	let warn = wait.warning_due(now);
	if warn {
		wait.warned_at = Some(now);
	}
	if release {
		wait.released_at = Some(now);
	}
	let (table, field, path, current) = if candidate.generation.is_some() {
		(
			"core_operations",
			"result",
			"jsonb_set(result, '{placement_wait}', ?::jsonb, false)",
			"result->'placement_wait'",
		)
	} else {
		(
			"task_executions",
			"pending",
			"jsonb_set(pending, '{recovery,placement}', ?::jsonb, false)",
			"pending #> '{recovery,placement}'",
		)
	};
	let mut matches = Condition::all()
		.add(Expr::col("tenant").eq(candidate.tenant.clone()))
		.add(Expr::col("id").eq(Expr::value(candidate.id)))
		.add(Expr::cust(current).eq(Expr::value(serde_json::to_value(&candidate.wait)?)));
	if let Some(generation) = candidate.generation {
		matches = matches
			.add(Expr::col("generation").eq(Expr::value(generation)))
			.add(Expr::col("state").eq(OperationState::Prepared.as_str()))
			.add(
				Expr::col("run_id").in_subquery(
					Query::select()
						.column("id")
						.from("task_executions")
						.and_where(Expr::col("control").eq("ACTIVE"))
						.and_where(Expr::col("phase").is_not_in([
							"FAILED",
							"CANCELLED",
							"COMPLETED",
						]))
						.to_owned(),
				),
			);
	} else {
		matches = matches
			.add(Expr::col("control").eq("ACTIVE"))
			.add(Expr::col("lease_owner").is_null())
			.add(Expr::col("phase").is_in(["READY", "THINKING", "TOOL_CALL"]));
	}
	let changed = store
		.pool
		.scoped_with(
			outside,
			&TenancyScope::tenant(&candidate.tenant)?,
			async |tx| {
				let resource = if candidate.generation.is_some() {
					LockResource::CoreOperations
				} else {
					LockResource::TaskExecutions
				};
				let locked = lock_order::query_optional(
					&mut **tx,
					resource,
					vec![LockKey::Uuid(candidate.id)],
					LockMode::NoKeyUpdate,
					Some(NonBlocking::SkipLocked),
					Query::select()
						.column("id")
						.from(table)
						.cond_where(matches.clone())
						.to_owned(),
					None,
				)
				.await?;
				if locked.is_none() {
					return Ok(false);
				}
				if candidate.generation.is_none() {
					// The ordinary activation trigger publishes this transition. No
					// separate notification transaction or execution event is needed.
					RunRecord::worker_context(tx.as_mut()).await?;
				}
				let value = serde_json::to_value(&wait)?;
				let changed = lock_order::execute_update_for_mode(
					&mut **tx,
					resource,
					vec![LockKey::Uuid(candidate.id)],
					LockMode::NoKeyUpdate,
					true,
					|update| {
						update
							.value_expr(
								Alias::new(field),
								SimpleExpr::CustomWithExpr(
									path.into(),
									vec![Expr::value(value).into()],
								),
							)
							.cond_where(matches.clone());
						if candidate.generation.is_none() {
							update.value_expr(
								Alias::new("revision"),
								Expr::col("revision").add(Expr::value(1_i64)),
							);
						}
					},
				)
				.await?;
				Ok(changed == 1)
			},
		)
		.await?;
	if changed && warn {
		tracing::warn!(operation = %wait.operation, space = %wait.space, skips = wait.collisions,
			seconds = (now - wait.since).num_seconds(), "Task Pod placement is still blocked");
		metrics::counter!("aidash_placement_warnings_total").increment(1);
	}
	if changed && release {
		metrics::counter!("aidash_placement_releases_total").increment(1);
	}
	Ok(changed)
}

pub(crate) async fn watch_releases(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	commits: Arc<Notify>,
	mut stopping: watch::Receiver<bool>,
) -> aidash_application::Result<()> {
	let mut observer = Observer::new(commits);
	let mut repeats = aidash_application::repeats::Repeats::new();
	while !*stopping.borrow() {
		match observer.scan(outside, store).await {
			Ok(()) => repeats.recover("placement"),
			Err(error) => repeats.warn(
				"placement",
				&error.repeat_key(),
				&error,
				"Task Pod placement observation failed",
			),
		}
		outside.require_disposed("the next pass")?;
		let interval = if observer.busy.is_empty() {
			Duration::from_secs(5)
		} else {
			Duration::from_millis(500)
		};
		// allow-same-task-mux: pure stop/Notify/sleep wakeup wait between placement observation passes; no DB tx, provider, or Runner work
		tokio::select! {
			_ = stopping.changed() => break,
			_ = CHANGED.notified() => {},
			_ = tokio::time::sleep(interval) => {},
		}
	}
	Ok(())
}
