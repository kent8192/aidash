use super::*;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use chrono::{DateTime, Utc};
use reinhardt::query::{Alias, Condition, Expr, PostgresQueryBuilder, Query};
use std::time::Duration;
use tokio::time::Instant;
fn a(name: &str) -> Alias {
	Alias::new(name)
}

pub(crate) type RecoveryCursor = Option<(DateTime<Utc>, Uuid)>;
/// Where the shared scan of due Runs stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RecoveryPosition {
	pub cursor: RecoveryCursor,
	/// When the active round began, even if a claim rewound the cursor (#1860).
	pub round: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub(crate) struct RecoveryCursors {
	pub execution: tokio::sync::Mutex<RecoveryPosition>,
	pub delivery: tokio::sync::Mutex<RecoveryCursor>,
	/// Independent PK cursor for the 60-second safety-net full `WAITING` audit scan (ADR 0257 §2.4).
	pub waiting_audit: tokio::sync::Mutex<Option<Uuid>>,
	pub outage: Outage,
}

/// A streak of connection failures observed by this process (ADR 0123).
#[derive(Default)]
pub(crate) struct Outage(std::sync::Mutex<Option<FailureStreak>>);

struct FailureStreak {
	first: Instant,
	last: Instant,
}

impl Outage {
	/// A gap of at least one lease period lets a later failure start a new hold.
	pub fn note(&self, error: &crate::Error, lease_seconds: i32) {
		if !error.is_database_unreachable() {
			return;
		}
		let mut streak = self
			.0
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let now = Instant::now();
		let period = Duration::from_secs(lease_seconds.max(0) as u64);
		let first = streak
			.as_ref()
			.filter(|streak| now.duration_since(streak.last) < period)
			.map_or(now, |streak| streak.first);
		*streak = Some(FailureStreak { first, last: now });
	}
	/// A streak holds recoveries for at most one lease period from its first failure.
	pub fn holds_recoveries(&self, lease_seconds: i32) -> bool {
		self.0
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.as_ref()
			.is_some_and(|streak| {
				streak.first.elapsed() < Duration::from_secs(lease_seconds.max(0) as u64)
			})
	}
}

pub(crate) struct FailureDelivery {
	pub metadata: RunMetadata,
	pub target: FailureTarget,
	pub(in crate::apps::execution::repositories) recovery: RecoveryState,
}

enum FailureResolution {
	Delivered(Result<TaskStatus>),
	CancelledDeclaration(Uuid),
}

/// Cancelled Runs can settle even when no worker covers their requirements.
pub(crate) fn run_unblocked() -> Condition {
	Condition::all().add(Expr::col(a("control")).eq(Expr::value("CANCELLED")))
}

const FAILURE_DELIVERY_SAVEPOINT: &str = "failure_delivery_candidate";
const FAILURE_DELIVERY_LIMIT: u64 = 128;

fn failure_delivery_base() -> reinhardt::query::SelectStatement {
	Query::select()
		.from(a("task_executions"))
		.and_where(Expr::col(a("phase")).eq(reinhardt::query::Expr::value("WAITING")))
		.and_where(Expr::col(a("control")).ne(reinhardt::query::Expr::value("PAUSED")))
		.and_where(Expr::col(a("revision")).lt(reinhardt::query::Expr::value(i64::MAX - 2)))
		.and_where(Expr::cust(
			"pending -> 'data' ->> 'reason' = 'failure_delivery'",
		))
		.and_where(crate::apps::execution::models::RunLease::open(
			"task_executions",
		))
		.to_owned()
}

/// Unlocked page of `failure_delivery` candidates so future `wake_at` rows
/// never hold `FOR UPDATE` locks while decoded and skipped (#2001).
pub(crate) fn failure_delivery_page(cursor: RecoveryCursor) -> reinhardt::query::SelectStatement {
	let mut query = failure_delivery_base();
	query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.order_by(a("updated_at"), reinhardt::query::Order::Asc)
		.order_by(a("id"), reinhardt::query::Order::Asc)
		.limit(FAILURE_DELIVERY_LIMIT);
	if let Some((at, id)) = cursor {
		query.and_where(
			reinhardt::query::Condition::any()
				.add(Expr::col(a("updated_at")).gt(reinhardt::query::Expr::value(at)))
				.add(
					reinhardt::query::Condition::all()
						.add(Expr::col(a("updated_at")).eq(reinhardt::query::Expr::value(at)))
						.add(Expr::col(a("id")).gt(reinhardt::query::Expr::value(id))),
				),
		);
	}
	query
}

impl Store {
	pub(crate) async fn claim_failure_delivery(
		&self,
		worker: Uuid,
		seconds: i32,
	) -> Result<Option<FailureDelivery>> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
		let store = self.clone();
		let mut cursor_guard = self.recovery_cursors.delivery.lock().await;
		let initial_cursor = *cursor_guard;
		let (new_cursor, claimed) =
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					let _pass = crate::database::sweep::Pass::start("activation_failure_delivery");
					let mut cursor = initial_cursor;
					let claimed = crate::database::sweep::bounded(store.pool.scoped_with(
						outside,
						&scope,
						async |tx| {
							let now: DateTime<Utc> = crate::database::native::query_scalar(
								&Query::select()
									.expr(Expr::cust("CURRENT_TIMESTAMP"))
									.to_string(PostgresQueryBuilder),
							)
							.scalar_one(&mut **tx)
							.await?;
							let mut seen = std::collections::HashSet::new();
							loop {
								let rows: Vec<RawRun> = aidash_server::database::query_as(
									&failure_delivery_page(cursor).to_string(PostgresQueryBuilder),
								)
								.fetch_all(&mut **tx)
								.await?;
								if rows.is_empty() {
									cursor = None;
									break;
								}
								let more = rows.len() == FAILURE_DELIVERY_LIMIT as usize;
								let mut fresh = false;
								let mut skipped = 0usize;
								for raw in rows {
									if !seen.insert(raw.id) {
										continue;
									}
									fresh = true;
									cursor = Some((raw.updated_at, raw.id));
									let Ok((RunState::Waiting(wait), recovery)) =
										crate::domain::run_state::decode(
											raw.phase,
											raw.pending.clone(),
										)
									else {
										continue;
									};
									let WaitingState::FailureDelivery {
										target,
										wake_at,
										last_delivery_error,
									} = *wait
									else {
										continue;
									};
									let first_stop =
										aidash_domain::run_state::failure_delivery_immediate(
											raw.control,
											last_delivery_error.as_deref(),
										);
									if wake_at > now && !first_stop {
										continue;
									}
									// Lock only the single due candidate and re-check its eligibility and
									// revision; wrap in a savepoint so a lost `RunLease::take` releases the
									// row lock immediately before scanning subsequent candidates.
									tx.savepoint(FAILURE_DELIVERY_SAVEPOINT).await?;
									let mut candidate_query = failure_delivery_base();
									candidate_query
										.column(a("id"))
										.and_where(
											Expr::col(a("id"))
												.eq(reinhardt::query::Expr::value(raw.id)),
										)
										.and_where(
											Expr::col(a("revision"))
												.eq(reinhardt::query::Expr::value(raw.revision)),
										);
									let locked: Option<Uuid> = crate::database::lock_order::scalar_optional
(tx.as_mut(),
					crate::database::lock_order::LockResource::TaskExecutions,
					vec![crate::database::lock_order::LockKey::Uuid(raw.id)],
					crate::database::lock_order::LockMode::Update,
					Some(
													crate::database::lock_order::NonBlocking::SkipLocked,
												)
												,
candidate_query,

)
										.await?;
									if locked.is_none() {
										tx.rollback_to_savepoint(FAILURE_DELIVERY_SAVEPOINT)
											.await?;
										tx.release_savepoint(FAILURE_DELIVERY_SAVEPOINT).await?;
										skipped += 1;
										continue;
									}
									// The lease row first: a renewal that won since the scan keeps the
									// Run, and nothing is written (#1847).
									if !crate::apps::execution::models::RunLease::take(
										tx.as_mut(),
										raw.id,
										worker,
										seconds,
									)
									.await?
									{
										tx.rollback_to_savepoint(FAILURE_DELIVERY_SAVEPOINT)
											.await?;
										tx.release_savepoint(FAILURE_DELIVERY_SAVEPOINT).await?;
										skipped += 1;
										continue;
									}
									tx.release_savepoint(FAILURE_DELIVERY_SAVEPOINT).await?;
									// A saved disposition precedes later control changes. Cancellation
									// stops new execution; it cannot replace an undelivered failure.
									let metadata: Option<RunMetadata> =
										crate::database::lock_order::execute_update_returning_optional(tx.as_mut(),
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(raw.id)
												],
						crate::database::lock_order::LockMode::NoKeyUpdate,
						|update| {
							update
								.value(a("lease_owner"), worker)
												.value_expr(
													a("revision"),
													Expr::col(a("revision"))
														.add(reinhardt::query::Expr::value(1)),
												)
												.value(a("ledger_worker_ready"), true)
												.and_where(
													Expr::col(a("id"))
														.eq(reinhardt::query::Expr::value(raw.id)),
												)
												.and_where(Expr::col(a("revision")).eq(
													reinhardt::query::Expr::value(raw.revision),
												))
												.and_where(Expr::cust(
													"set_config('aidash.input_ledger_worker','true',true)='true'",
												))
												.returning_all()
												;
						},
										)
										.await?
					.map(|row| crate::database::Record::decode(&
row)
)
										.transpose()?;
									if let Some(metadata) = metadata {
										return Ok(Some(FailureDelivery {
											metadata,
											target,
											recovery,
										}));
									}
									// The lock above holds this Run's row at `raw.revision`, so its revision
									// cannot have moved. Roll back rather than delete the lease row just
									// taken: it held the previous worker's expired lease, which that worker
									// may still renew (#786).
									return Err(Error::Conflict(format!(
										"failure delivery claim lost Run {} under its row lock",
										raw.id
									)));
								}
								if !fresh || !more {
									cursor = None;
									break;
								}
								if skipped == 0 {
									break;
								}
							}
							Ok(None)
						},
					))
					.await;
					(cursor, claimed)
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value;
		// As in `lease_run`, a rolled back pass still moves on.
		*cursor_guard = new_cursor;
		claimed
	}
	pub(crate) async fn finish_failure_delivery(
		&self,
		scope: &TenancyScope,
		delivery: &FailureDelivery,
		worker: Uuid,
		result: Result<TaskStatus>,
	) -> Result<()> {
		self.resolve_failure_delivery(
			scope,
			delivery,
			worker,
			FailureResolution::Delivered(result),
		)
		.await?;
		Ok(())
	}

	/// Local Node deletion also stops the receiver. Only a committed Home
	/// cancellation for this exact attempt can replace failure delivery.
	pub(crate) async fn finish_cancelled_declaration(
		&self,
		outside: &mut aidash_application::OutsideTx,
		federation: &crate::federation::Federation,
		scope: &TenancyScope,
		delivery: &FailureDelivery,
		worker: Uuid,
	) -> Result<bool> {
		let run = &delivery.metadata;
		if run.control != aidash_domain::RunControl::Cancelled
			|| delivery.target != FailureTarget::Failed
			|| run.causes.ended_by() != Some(aidash_domain::run_state::TerminalKind::CouldNot)
			|| run.is_local(self.deployment.as_str())
			|| !aidash_application::authorization::peer::admission::run_cancelled(
				outside,
				&crate::bootstrap::peer_admission_records(self),
				run,
			)
			.await?
		{
			return Ok(false);
		}
		let saved = self.run(outside, scope, run.id).await?;
		if saved.context.final_completion.is_some() || saved.context.final_settlement.is_some() {
			return Ok(false);
		}
		let attempt =
			aidash_domain::settlement::AttemptId::for_run(run.id, saved.context.completion_attempt)
				.as_uuid();
		let home = crate::federation::Home::for_delivery(federation.clone(), run.clone());
		// A negative reply, an older Home or an unavailable peer leaves the
		// existing delivery owner responsible for sending or persisting a retry.
		if !matches!(
			home.command::<bool>(
				"run_message_cancelled_attempt",
				json!({"attempt_id":attempt})
			)
			.await,
			Ok(true)
		) {
			return Ok(false);
		}
		self.resolve_failure_delivery(
			scope,
			delivery,
			worker,
			FailureResolution::CancelledDeclaration(attempt),
		)
		.await
	}

	async fn resolve_failure_delivery(
		&self,
		scope: &TenancyScope,
		delivery: &FailureDelivery,
		worker: Uuid,
		resolution: FailureResolution,
	) -> Result<bool> {
		use aidash_domain::run_state::{RunEvent, RunSlot, next};
		let (result, confirmed_attempt) = match resolution {
			FailureResolution::Delivered(result) => (result, None),
			FailureResolution::CancelledDeclaration(attempt) => {
				(Ok(TaskStatus::Cancelled), Some(attempt))
			}
		};
		let now = Utc::now();
		let metadata = &delivery.metadata;
		let mut recovery = delivery.recovery.clone();
		recovery.failure_delivery_budget.get_or_insert_with(|| {
			Box::new(
				aidash_domain::run_state::host_retry::Budget::failure_delivery(
					aidash_domain::settlement::AttemptId::for_run(metadata.id, 0),
					now,
				),
			)
		});
		let slot = RunSlot {
			state: RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: delivery.target,
				wake_at: now,
				last_delivery_error: None,
			})),
			recovery,
			control: metadata.control,
			control_source: metadata.control_source,
			control_revision: metadata.control_revision,
			observed_input_seq: metadata.observed_input_seq,
			step: metadata.step,
			lease_owner: metadata.lease_owner,
			causes: metadata.causes.clone(),
			active_intervention: None,
			tenant_deletion: None,
		};

		let outcome = result
			.map_err(|error| super::super::worker::classify_failure(&error).delivery_failure());
		let transition = next(slot, RunEvent::FinishFailureDelivery(outcome), now)?;
		let slot = transition.slot;
		let state = slot.state;
		let kind = transition.effects.event_kind;
		let pause = (slot.control == aidash_domain::RunControl::Paused)
			.then_some(transition.effects.intervention);
		let recovery = if state.phase().is_terminal() {
			RecoveryState::default()
		} else {
			slot.recovery
		};
		let error = if state.phase() == aidash_domain::RunPhase::Failed {
			delivery.target.reason().map(str::to_owned)
		} else {
			slot.causes.wait_detail().map(str::to_owned)
		};
		// Patch only delivery diagnostics. Unsafe call warnings and the original
		// disposition belong to the Run. A completed Home clears the failure.
		let causes = if state.phase() == aidash_domain::RunPhase::Completed {
			Expr::cust("causes - 'current_wait' - 'terminal_cause'")
		} else if state.phase().is_terminal() {
			Expr::cust("causes - 'current_wait'")
		} else {
			Expr::cust_with_values(
				"causes || ?::jsonb",
				[Expr::value(json!({
					"current_wait":slot.causes.current_wait,
					"last_transient_error":slot.causes.last_transient_error,
				}))],
			)
		};
		let store = self.clone();
		let scope = scope.clone();
		let m = delivery.metadata.clone();
		let resolved = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let end = if state.phase().is_terminal() {
							let end =
								terminal_port::run_end_in(tx.as_mut(), m.id, state.phase()).await?;
							if let Some(attempt) = confirmed_attempt
								&& !end.can_reconcile_cancellation(attempt)
							{
								return Ok(None);
							}
							Some(end)
						} else {
							None
						};
						let state = match &end {
							Some(end) => terminal_port::ended_state(end.phase())?,
							None => state,
						};
						let mut query = Query::update();
						query
							.value_expr(
								a("pending"),
								Expr::value(crate::domain::run_state::encode(&state, &recovery)?),
							)
							.value_expr(a("revision"), Expr::col(a("revision")).add(Expr::value(1)))
							.value_expr(a("updated_at"), Expr::current_timestamp())
							.value_expr(a("lease_owner"), Expr::cust("NULL"))
							.value_expr(a("causes"), causes)
							.and_where(Expr::col(a("id")).eq(Expr::value(m.id)))
							.and_where(Expr::col(a("revision")).eq(Expr::value(m.revision)))
							.and_where(Expr::col(a("lease_owner")).eq(Expr::value(worker)))
							.and_where(crate::apps::execution::models::RunLease::live(
								"task_executions",
							))
							.and_where(Expr::cust(
								"phase='WAITING' AND set_config('aidash.input_ledger_worker','true',true)='true'",
							));
						if pause.is_some() {
							query
								.value("control", "PAUSED")
								.value("control_source", "system")
								.value_expr(
									a("control_revision"),
									Expr::col(a("control_revision")).add(Expr::value(1)),
								)
								.and_where(Expr::col("control").eq("ACTIVE"))
								.and_where(
									Expr::col("control_revision")
										.eq(Expr::value(m.control_revision)),
								);
						}
						let updated = match end {
							Some(end) => {
								// The Run saved why it failed before it told its Home.
								end.commit_in(tx.as_mut(), &Ending::default(), &mut query)
									.await?
									.is_some()
							}
							None => {
								query.value(a("phase"), state.phase().as_str());
								let saved: Option<aidash_domain::run_state::RawRun> =
									crate::database::lock_order::execute_built_row_update(
										tx.as_mut(),
										crate::database::lock_order::LockResource::TaskExecutions,
										m.id,
										&mut query,
									)
									.await?;
								saved.is_some()
							}
						};
						if !updated {
							return Err(Error::Conflict(
								"failure delivery lease or revision lost".into(),
							));
						}
						crate::apps::execution::models::RunLease::release(
							tx.as_mut(),
							m.id,
							worker,
						)
						.await?;
						let mut wakes = super::super::interventions::PostCommitWakes::empty();
						if let Some(effect) = pause {
							wakes.extend(
								super::super::interventions::apply_effect(&mut **tx, m.id, &effect)
									.await?,
							);
						}
						if state.phase().is_terminal() {
							wakes.extend(
								super::super::interventions::transition(
									&mut *tx,
									m.id,
									aidash_domain::intervention::Recovery::Automatic,
									"",
								)
								.await?,
							);
							// Before the first event; see `lock_end`.
							crate::apps::execution::repositories::subnodes::lock_for_end(tx, m.id)
								.await?;
							crate::apps::execution::models::HumanRequest::close_for_run(
								tx.as_mut(),
								m.id,
							)
							.await?;
							crate::authorization::execution::conductor::journal::record_run_ended_in(
								&mut **tx,
								m.id,
								m.task_id,
								state.phase(),
							)
							.await?;
						}
						store
							.run_event(
								tx,
								m.id,
								m.is_local(store.deployment.as_str()).then_some(m.thread_id),
								kind.as_str(),
								json!({"run_id":m.id,"task_id":m.task_id,"phase":state.phase(),"delivery_error":error}),
							)
							.await?;
						// Failure delivery can itself be the terminal transition.
						// Only a cancellation ends what the creator built (#1012).
						if state.phase() == aidash_domain::RunPhase::Cancelled {
							store
								.subnode_control_in(
									tx,
									m.id,
									aidash_domain::RunControlAction::Cancel,
									aidash_domain::ControlSource::System,
									Some("creator_cancelled"),
								)
								.await?;
						}
						// The failed worker's lease expired; its attempt cannot be finished by it.
						let closed = if state.phase().is_terminal() {
							crate::apps::execution::repositories::inference::close_pending(
								tx.as_mut(),
								store.deployment.as_str(),
								m.id,
								None,
							)
							.await?
						} else {
							Vec::new()
						};
						Ok(Some((closed, wakes)))
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		let Some((closed, wakes)) = resolved else {
			return Ok(false);
		};
		wakes.deliver(self);
		crate::apps::execution::repositories::inference::record_interruptions(&closed);
		Ok(true)
	}
	pub async fn inspect_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		id: Uuid,
	) -> Result<RunInspection> {
		let raw: RawRun = aidash_server::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(a("task_executions"))
				.and_where(Expr::col(a("id")).eq(reinhardt::query::Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(self.pool.in_scope_with(outside, scope))
		.await?
		.ok_or_else(|| Error::NotFound("run".into()))?;
		Ok(raw.inspect())
	}
	pub async fn inspect_runs(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
	) -> Result<Vec<RunInspection>> {
		let rows: Vec<RawRun> = aidash_server::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(a("task_executions"))
				.order_by(a("updated_at"), reinhardt::query::Order::Desc)
				.limit(500)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(self.pool.in_scope_with(outside, scope))
		.await?;
		Ok(rows.into_iter().map(RawRun::inspect).collect())
	}
}
