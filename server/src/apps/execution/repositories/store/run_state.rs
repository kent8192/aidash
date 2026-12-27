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
									let Ok((RunState::Waiting(wait), _)) =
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
										ref last_delivery_error,
									} = *wait
									else {
										continue;
									};
									let settlement =
										aidash_domain::run_state::contracts::derive_settlement(
											&RunState::Waiting(wait.clone()),
											raw.causes.ended_by(),
										);
									let Ok(delivery_slot) =
										aidash_domain::card_settlement::FailureDeliverySlot::from_settlement(
											settlement,
											raw.id,
											raw.control,
											raw.control_source,
											wake_at,
											last_delivery_error.clone(),
											None,
										)
									else {
										continue;
									};
									if aidash_domain::card_settlement::failure_delivery_next(
										delivery_slot,
										aidash_domain::card_settlement::FailureDeliveryEvent::Claim {
											worker,
											lease_until: now
												+ chrono::Duration::seconds(i64::from(seconds)),
											run_control: raw.control,
										},
										now,
									)
									.is_err()
									{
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
									let locked: Option<Uuid> =
										crate::database::lock_order::scalar_optional(
											tx.as_mut(),
											crate::database::lock_order::LockResource::TaskExecutions,
											vec![crate::database::lock_order::LockKey::Uuid(
												raw.id,
											)],
											crate::database::lock_order::LockMode::Update,
											Some(
												crate::database::lock_order::NonBlocking::SkipLocked,
											),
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
										crate::database::lock_order::execute_update_returning_optional(
											tx.as_mut(),
											crate::database::lock_order::LockResource::TaskExecutions,
											vec![crate::database::lock_order::LockKey::Uuid(
												raw.id,
											)],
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
														Expr::col(a("id")).eq(
															reinhardt::query::Expr::value(raw.id),
														),
													)
													.and_where(Expr::col(a("revision")).eq(
														reinhardt::query::Expr::value(
															raw.revision,
														),
													))
													.and_where(Expr::cust(
														"set_config('aidash.input_ledger_worker','true',true)='true'",
													))
													.returning_all();
											},
										)
										.await?
										.map(|row| crate::database::Record::decode(&row))
										.transpose()?;
									if let Some(metadata) = metadata {
										return Ok(Some(FailureDelivery { metadata, target }));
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
				&crate::bootstrap::peer_admission_records(self),
				run,
			)
			.await?
		{
			return Ok(false);
		}
		let saved = self.run(scope, run.id).await?;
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
		use aidash_domain::run_state::{CurrentWait, TransientError, WaitKind};
		let (result, confirmed_attempt) = match resolution {
			FailureResolution::Delivered(result) => (result, None),
			FailureResolution::CancelledDeclaration(attempt) => {
				(Ok(TaskStatus::Cancelled), Some(attempt))
			}
		};
		let now = Utc::now();
		let delivery_slot = aidash_domain::card_settlement::FailureDeliverySlot {
			run_id: delivery.metadata.id,
			state: aidash_domain::card_settlement::FailureDeliveryState::Claimed {
				target: delivery.target,
				worker,
				lease_until: now + chrono::Duration::seconds(30),
				last_delivery_error: None,
			},
		};
		let (state, error, kind, causes, cancel_subnodes) = match result {
			Ok(status) => {
				let transitioned = aidash_domain::card_settlement::failure_delivery_next(
					delivery_slot,
					aidash_domain::card_settlement::FailureDeliveryEvent::Complete {
						worker,
						status,
					},
					now,
				)?;
				let (state, kind) = match transitioned.effects.delivered {
					Some(aidash_domain::run_state::TerminalOutcome::Completed) => (
						RunState::Completed(TerminalState {}),
						aidash_domain::run_state::RunEventKind::Completed,
					),
					Some(aidash_domain::run_state::TerminalOutcome::Failed) => (
						RunState::Failed(TerminalState {}),
						aidash_domain::run_state::RunEventKind::Failed,
					),
					Some(aidash_domain::run_state::TerminalOutcome::Cancelled) => (
						RunState::Cancelled(TerminalState {}),
						aidash_domain::run_state::RunEventKind::Cancelled,
					),
					None => {
						return Err(Error::Invalid(
							"terminal delivery returned no outcome".into(),
						));
					}
				};
				let error = if status == TaskStatus::Failed {
					delivery.target.reason().map(str::to_owned)
				} else {
					None
				};
				// Home may have completed the Task before failure delivery.
				// Retain retries and unsafe call warnings in either case.
				let causes = if status == TaskStatus::Completed {
					Expr::cust("causes - 'current_wait' - 'terminal_cause'")
				} else {
					Expr::cust("causes - 'current_wait'")
				};
				(
					state,
					error,
					kind,
					causes,
					transitioned.effects.cancel_subnodes,
				)
			}
			Err(error) => {
				let transitioned = aidash_domain::card_settlement::failure_delivery_next(
					delivery_slot,
					aidash_domain::card_settlement::FailureDeliveryEvent::Fail {
						worker,
						error: error.to_string(),
						retry_delay_secs: aidash_domain::card_settlement::FAILURE_RETRY_SECONDS,
					},
					now,
				)?;
				let text = aidash_domain::card_settlement::truncate_error(&error.to_string());
				let wake_at = transitioned.effects.retry_at.unwrap_or_else(|| {
					now + chrono::Duration::seconds(
						aidash_domain::card_settlement::FAILURE_RETRY_SECONDS,
					)
				});
				(
					RunState::Waiting(Box::new(WaitingState::FailureDelivery {
						target: delivery.target,
						wake_at,
						last_delivery_error: Some(text.clone()),
					})),
					Some(text.clone()),
					aidash_domain::run_state::RunEventKind::FailurePending,
					// Patch only the delivery diagnostics. The saved outcome and
					// any unsafe invocation warnings belong to the Run.
					Expr::cust_with_values(
						"causes || ?::jsonb",
						[Expr::value(json!({
							"current_wait": CurrentWait { kind: WaitKind::Delivery, detail: text },
							"last_transient_error": TransientError::Delivery,
						}))],
					),
					false,
				)
			}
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
								Expr::value(crate::domain::run_state::encode(
									&state,
									&RecoveryState::default(),
								)?),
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
						if cancel_subnodes || state.phase() == aidash_domain::RunPhase::Cancelled {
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
	pub async fn inspect_run(&self, scope: &TenancyScope, id: Uuid) -> Result<RunInspection> {
		let raw: RawRun = aidash_server::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(a("task_executions"))
				.and_where(Expr::col(a("id")).eq(reinhardt::query::Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(self.pool.in_scope(scope))
		.await?
		.ok_or_else(|| Error::NotFound("run".into()))?;
		Ok(raw.inspect())
	}
	pub async fn inspect_runs(&self, scope: &TenancyScope) -> Result<Vec<RunInspection>> {
		let rows: Vec<RawRun> = aidash_server::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(a("task_executions"))
				.order_by(a("updated_at"), reinhardt::query::Order::Desc)
				.limit(500)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(self.pool.in_scope(scope))
		.await?;
		Ok(rows.into_iter().map(RawRun::inspect).collect())
	}

	/// Authorized gateway pause entry point for Budget Hard Limit exhaustion
	/// (ADR 0226 §3). Runs the canonical `RunSlot` transition, increments
	/// `control_revision`, sets `control_source = 'system'`, opens a
	/// `budget_stop` Intervention, detaches outages, and emits the event.
	pub(crate) async fn pause_for_budget_in(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		run: Uuid,
		tenant: &str,
		detail: &str,
		source_label: &str,
	) -> Result<Option<RunMetadata>> {
		// orm-query-exception: lock_order row lock for canonical Run budget transition
		let mut select = Query::select();
		select
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(a("task_executions"))
			.and_where(Expr::col(a("id")).eq(Expr::value(run)))
			.and_where(Expr::col(a("tenant")).eq(Expr::value(tenant)))
			.and_where(
				Expr::col(a("phase"))
					.is_not_in(["COMPLETED", "FAILED", "CANCELLED"].map(Expr::value)),
			)
			.and_where(Expr::col(a("control")).eq("ACTIVE"));
		let behavior = crate::database::lock_order::late_in(
			tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			&[crate::database::lock_order::LockKey::Uuid(run)],
		)
		.await?;
		let raw: Option<RawRun> = crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			behavior,
			select,
			None,
		)
		.await?
		.map(|row| crate::database::Record::decode(&row))
		.transpose()?;
		let Some(raw) = raw else {
			return Ok(None);
		};
		let (state, recovery, tenant_deletion) =
			aidash_domain::run_state::decode_with_deletion(raw.metadata.phase, raw.pending)?;
		let slot = aidash_domain::run_state::RunSlot {
			state,
			recovery,
			control: raw.metadata.control,
			control_revision: raw.metadata.control_revision,
			control_source: raw.metadata.control_source,
			causes: raw.metadata.causes.clone(),
			tenant_deletion,
			active_intervention: None,
			step: raw.metadata.step,
			observed_input_seq: raw.metadata.observed_input_seq,
			lease_owner: raw.metadata.lease_owner,
		};
		let mut transition = aidash_domain::run_state::machine::next(
			slot,
			aidash_domain::run_state::RunEvent::ControlApplied {
				action: aidash_domain::RunControlAction::Pause,
				source: aidash_domain::ControlSource::System,
				detail: Some(detail.to_owned()),
			},
			Utc::now(),
		)?;
		transition
			.slot
			.causes
			.wait(aidash_domain::run_state::WaitKind::Budget, detail, None);
		crate::apps::execution::models::Run::worker_context(tx).await?;
		let causes = serde_json::to_value(&transition.slot.causes)?;
		let control_str = transition.slot.control.as_str();
		let source_str = transition.slot.control_source.as_str();
		let next_control_rev = transition.slot.control_revision;
		let updated: Option<RawRun> =
			crate::database::lock_order::execute_update_returning_optional(
				tx,
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(run)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				|update| {
					update
						.value(a("control"), control_str)
						.value(a("control_source"), source_str)
						.value(a("control_revision"), next_control_rev)
						.value(a("causes"), causes)
						.value_expr(
							a("pending"),
							Expr::cust(
								"jsonb_set(pending, '{recovery,egress_budget_paused}', 'true'::jsonb, true)",
							),
						)
						.value_expr(
							a("revision"),
							Expr::col(a("revision")).add(Expr::value(1_i64)),
						)
						.value_expr(a("updated_at"), Expr::current_timestamp())
						.and_where(Expr::col(a("id")).eq(Expr::value(run)))
						.and_where(Expr::col(a("tenant")).eq(Expr::value(tenant)))
						.and_where(Expr::col(a("control")).eq("ACTIVE"))
						.returning_all();
				},
			)
			.await?
			.map(|row| crate::database::Record::decode(&row))
			.transpose()?;
		let Some(updated) = updated else {
			return Ok(None);
		};
		// Gateway has no Card Writer privileges. The durable request is swept.
		super::super::interventions::apply_effect(tx, run, &transition.effects.intervention)
			.await?
			.defer_to_sweep();
		super::super::outages::detach(tx, run).await?;
		event_records::append_run(
			tx,
			run,
			updated
				.metadata
				.is_local(self.deployment.as_str())
				.then_some(updated.metadata.thread_id),
			"execution.budget_exhausted",
			json!({
				"run_id": run,
				"task_id": updated.metadata.task_id,
				"message": detail,
				"source": source_label,
			}),
		)
		.await?;
		Ok(Some(updated.metadata))
	}
}

/// Authorized bulk Tenant Deletion pause transition (ADR 0060, ADR 0226 §3, ADR 0227 §3).
/// Sets `control_source = 'system'` and increments `control_revision` explicitly
/// without walking `card_heads` or opening `run_interventions`.
pub(crate) async fn pause_runs_for_tenant_deletion(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	deletion_id: Uuid,
	tenant: &str,
	run_filter: &str,
	reason: &str,
) -> Result<()> {
	crate::apps::execution::models::Run::worker_context(tx).await?;
	// orm-query-exception: lock_order bulk lock of Tenant's unfinished Runs for deletion
	let ids: Vec<Uuid> = crate::database::lock_order::locked_ids(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(a("id"))
			.from(a("task_executions"))
			.and_where(SimpleExpr::CustomWithExpr(
				format!("({run_filter})"),
				vec![Expr::value(tenant).into(), Expr::value(tenant).into()],
			))
			.order_by(a("id"), reinhardt::query::Order::Asc)
			.to_owned(),
		"id",
	)
	.await?;
	if !ids.is_empty() {
		let wait = serde_json::to_value(aidash_domain::run_state::CurrentWait::paused(reason))?;
		crate::database::lock_order::execute_update_for_mode(
			tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			ids.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(a("control"), Expr::value("PAUSED"))
					.value_expr(
						a("control_source"),
						Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
					)
					.value_expr(
						a("control_revision"),
						Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.value_expr(
						a("pending"),
						SimpleExpr::CustomWithExpr(
							"jsonb_set(pending, '{tenant_deletion}', to_jsonb(?::uuid))".into(),
							vec![Expr::value(deletion_id).into()],
						),
					)
					.value_expr(
						a("causes"),
						SimpleExpr::CustomWithExpr(
							"jsonb_set(causes, '{current_wait}', ?::jsonb, true)".into(),
							vec![Expr::value(wait).into()],
						),
					)
					.value_expr(a("revision"), Expr::cust("revision + 1"))
					.value_expr(a("updated_at"), Expr::cust("CURRENT_TIMESTAMP"))
					.and_where(Expr::col(a("id")).is_in(ids.into_iter().map(Expr::value)));
			},
		)
		.await?;
	}
	Ok(())
}

/// Authorized bulk Tenant Deletion restore cancellation transition (ADR 0060, ADR 0226 §3).
/// Explicitly sets `control_source = 'system'` and increments `control_revision`,
/// matching the typed `pending->'tenant_deletion'` marker rather than `causes`.
pub(crate) async fn cancel_runs_for_tenant_deletion(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	deletion_id: Uuid,
	tenant: &str,
	run_filter: &str,
) -> Result<Vec<Uuid>> {
	crate::apps::execution::models::Run::worker_context(tx).await?;
	// orm-query-exception: lock_order bulk lock of Tenant's paused deletion Runs for restore
	let runs: Vec<Uuid> = crate::database::lock_order::locked_ids(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(a("id"))
			.from(a("task_executions"))
			.and_where(SimpleExpr::CustomWithExpr(
				// Deletion stopped this entire set. A missing marker is possible
				// for deletions recorded before the typed marker existed.
				format!(
					"({run_filter}) AND control = 'PAUSED' AND (pending->'tenant_deletion' IS NULL OR pending->'tenant_deletion' = to_jsonb(?::uuid))"
				),
				vec![
					Expr::value(tenant).into(),
					Expr::value(tenant).into(),
					Expr::value(deletion_id).into(),
				],
			))
			.order_by(a("id"), reinhardt::query::Order::Asc)
			.to_owned(),
		"id",
	)
	.await?;
	if !runs.is_empty() {
		crate::database::lock_order::execute_update_for_mode(
			tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			runs.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(a("control"), Expr::value("CANCELLED"))
					.value_expr(a("control_source"), Expr::value("system"))
					.value_expr(a("control_revision"), Expr::cust("control_revision + 1"))
					.value_expr(a("revision"), Expr::cust("revision + 1"))
					.value_expr(a("updated_at"), Expr::cust("CURRENT_TIMESTAMP"))
					.and_where(Expr::col(a("id")).is_in(runs.iter().copied().map(Expr::value)));
			},
		)
		.await?;
	}
	Ok(runs)
}

/// Authorized pause transition for disabled External Identities (ADR 0132, ADR 0226 §3).
pub(crate) async fn pause_runs_for_disabled_identity(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	saved: reinhardt::query::SelectStatement,
	legacy: reinhardt::query::SelectStatement,
) -> Result<Vec<Uuid>> {
	crate::apps::execution::models::Run::worker_context(tx).await?;
	let current_wait = serde_json::to_value(aidash_domain::run_state::CurrentWait {
		kind: aidash_domain::run_state::WaitKind::Person,
		detail: "external identity disabled".to_owned(),
	})?;
	crate::database::lock_order::execute_ordered_update_ids(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		crate::database::lock_order::LockMode::Update,
		|runs| {
			runs.and_where(
				Condition::any()
					.add(Expr::col(a("id")).in_subquery(saved))
					.add(Expr::col(a("id")).in_subquery(legacy)),
			)
			.and_where(Expr::col(a("phase")).is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col(a("control")).eq("ACTIVE"));
		},
		|update| {
			update
				.value(a("control"), "PAUSED")
				.value(
					a("control_source"),
					aidash_domain::ControlSource::System.as_str(),
				)
				.value_expr(
					a("control_revision"),
					Expr::col(a("control_revision")).add(Expr::value(1_i64)),
				)
				.value_expr(
					a("causes"),
					SimpleExpr::CustomWithExpr(
						"jsonb_set(causes, '{current_wait}', ?::jsonb, true)".to_owned(),
						vec![Expr::value(current_wait).into()],
					),
				)
				.value_expr(
					a("revision"),
					Expr::col(a("revision")).add(Expr::value(1_i64)),
				)
				.value_expr(a("updated_at"), Expr::current_timestamp());
		},
	)
	.await
}

/// Authorized transition restarting a completed Root Task's Run on goal continuation.
pub(crate) async fn restart_run_for_goal(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &Run,
) -> Result<()> {
	let next = run.step.saturating_add(1);
	let pending = run.stored_pending()?;
	let context = serde_json::to_value(&run.context)?;
	let causes = serde_json::to_value(&run.causes)?;
	let changed = crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run.id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(a("phase"), Expr::value("THINKING"))
				.value_expr(a("step"), Expr::value(next))
				.value_expr(a("pending"), Expr::value(pending))
				.value_expr(a("context"), Expr::value(context))
				.value_expr(a("control"), Expr::value("ACTIVE"))
				.value_expr(
					a("control_source"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN 'tenant' ELSE control_source END"),
				)
				.value_expr(
					a("control_revision"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN control_revision + 1 ELSE control_revision END"),
				)
				.value_expr(a("causes"), Expr::value(causes))
				.value_expr(a("revision"), Expr::col(a("revision")).add(Expr::value(1_i64)))
				.and_where(Expr::col(a("id")).eq(Expr::value(run.id)))
				.and_where(Expr::col(a("revision")).eq(run.revision));
		},
	)
	.await?;
	if changed != 1 {
		return Err(Error::Conflict("Execution changed".into()));
	}
	Ok(())
}

/// Authorized cancellation transition for unsettled Duty script Runs (#1011).
pub(crate) async fn cancel_duty_script_runs(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<Vec<Uuid>> {
	// orm-query-exception: subquery over duty_script_runs in bulk run cancellation
	let unsettled_tasks = Query::select()
		.column(a("task_id"))
		.from(a("duty_script_runs"))
		.and_where(Expr::col(a("tenant")).eq(tenant.to_owned()))
		.and_where(Expr::col(a("duty_id")).eq(Expr::value(duty)))
		.and_where(Expr::col(a("settled_at")).is_null())
		.to_owned();
	crate::database::lock_order::execute_ordered_update_ids(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		crate::database::lock_order::LockMode::Update,
		|runs| {
			runs.and_where(Expr::col(a("tenant")).eq(tenant.to_owned()))
				.and_where(Expr::col(a("task_id")).in_subquery(unsettled_tasks))
				.and_where(Expr::col(a("phase")).is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
				.and_where(Expr::col(a("control")).ne("CANCELLED"));
		},
		|update| {
			update
				.value(a("control"), "CANCELLED")
				.value(
					a("control_source"),
					aidash_domain::entities::ControlSource::System.as_str(),
				)
				.value_expr(
					a("control_revision"),
					Expr::col(a("control_revision")).add(Expr::value(1_i64)),
				)
				.value_expr(a("updated_at"), Expr::current_timestamp());
		},
	)
	.await
}

/// Authorized transition parking a Duty Run in `WAITING`.
pub(crate) async fn park_duty_wait(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &Run,
) -> Result<()> {
	let pending = run.stored_pending()?;
	let changed = crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run.id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(a("phase"), "WAITING")
				.value(a("pending"), pending)
				.value_expr(
					a("revision"),
					Expr::col(a("revision")).add(Expr::value(1_i64)),
				)
				.and_where(Expr::col(a("id")).eq(Expr::value(run.id)))
				.and_where(Expr::col(a("revision")).eq(run.revision));
		},
	)
	.await?;
	if changed != 1 {
		return Err(Error::Conflict("Duty Run changed".into()));
	}
	Ok(())
}

/// Authorized transition parking a team member Run in `WAITING`.
pub(crate) async fn park_team_wait(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &Run,
	observed_input_seq: i64,
) -> Result<()> {
	let pending = run.stored_pending()?;
	let context = serde_json::to_value(&run.context)?;
	crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(a("phase"), "WAITING")
				.value(a("observed_input_seq"), observed_input_seq)
				.value(a("pending"), pending)
				.value(a("context"), context)
				.and_where(Expr::col(a("id")).eq(Expr::value(run.id)));
		},
	)
	.await?;
	Ok(())
}

/// Authorized transition yielding a worker lease while recording a placement wait.
pub(crate) async fn yield_placement_wait(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &Run,
	token: Uuid,
) -> Result<bool> {
	crate::apps::execution::models::Run::worker_context(tx).await?;
	let pending = run.stored_pending()?;
	let changed = crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(a("pending"), pending)
				.value_expr(a("lease_owner"), Expr::null())
				.value_expr(
					a("revision"),
					Expr::col(a("revision")).add(Expr::value(1_i64)),
				)
				.value_expr(a("updated_at"), Expr::current_timestamp())
				.and_where(Expr::col(a("id")).eq(Expr::value(run.id)))
				.and_where(Expr::col(a("revision")).eq(Expr::value(run.revision)))
				.and_where(Expr::col(a("lease_owner")).eq(Expr::value(token)))
				.and_where(crate::apps::execution::models::RunLease::live(
					"task_executions",
				))
				.and_where(Expr::col(a("control")).eq("ACTIVE"));
		},
	)
	.await?;
	Ok(changed == 1)
}
