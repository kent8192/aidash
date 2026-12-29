//! Owned native worker boundaries preserve authority, visibility and lease fencing.
use super::{RecoveryRepository, store::run_state::FailureDelivery};
use crate::{
	Error as NativeError,
	authorization::execution::{self, DeliveryGuard, Guard},
	database::visibility::VisibilityEpoch,
	federation::{Federation, Home},
	store::Store,
};
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodErrorCode as PodCode, ExecutionPodErrorRecovery as _,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Error, Result,
	ports::{
		ExecutionRecoveryStore,
		execution::{
			terminal::{FailureScope, TerminalRepository},
			worker::{WorkerLeases, WorkerStep},
		},
	},
	recovery::{AuthorityFailure, DependencyWait, ExecutionFailure},
};
use aidash_domain::{
	Run, RunMetadata, Task, TaskStatus,
	settlement::{BoundaryFailure, ContextFailureCode, PlacementFailureCode},
};
use async_trait::async_trait;
use uuid::Uuid;

/// The worker's lease bookkeeping for a Run it claimed, before or outside the
/// step's authority, reaches the Run whichever Tenant owns it.
pub(crate) fn claimed() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim)
}

pub(crate) struct Leases {
	pub(crate) store: Store,
}
pub(crate) fn recovery_sqlstate(error: &Error) -> Option<String> {
	let (Error::TemporaryDatabase(source) | Error::Port(source)) = error else {
		return None;
	};
	let code = match source.downcast_ref::<NativeError>()? {
		NativeError::Database(error) => error.as_database_error()?.code()?.into_owned(),
		NativeError::Framework(error) => error.database_error()?.code()?.to_owned(),
		_ => return None,
	};
	// Exclude transaction wrapper markers and never render driver messages.
	(code.len() == 5
		&& code
			.bytes()
			.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
	.then_some(code)
}

#[async_trait]
impl WorkerLeases for Leases {
	fn database_sqlstate(&self, error: &Error) -> Option<String> {
		recovery_sqlstate(error)
	}
	async fn current_id(
		&self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
	) -> Result<Uuid> {
		self.store
			.pool
			.atomic_with(outside, &claimed(), async |tx| {
				super::super::models::Run::leased_id(tx, token).await
			})
			.await?
			.ok_or_else(|| Error::Conflict("worker lease lost".into()))
	}
	async fn try_claim_run(
		&self,
		run: Uuid,
		claim_revision: i64,
		claim_token: Uuid,
	) -> Option<aidash_application::task_group::AdmittedRun> {
		self.store
			.run_drains
			.try_claim_run(run, claim_revision, claim_token)
			.await
	}
	fn service_drain(
		&self,
		name: &'static str,
	) -> std::sync::Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>> {
		self.store.run_drains.service_slot(name)
	}
	fn worker_slot_drain(
		&self,
		slot: usize,
	) -> std::sync::Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>> {
		self.store.run_drains.worker_slot_for(slot)
	}
	async fn renew(&self, run: Uuid, token: Uuid, seconds: i32) -> Result<bool> {
		let store = self.store.clone();
		crate::database::provider_io::try_isolated_task(async move {
			store
				.renew_lease(&claimed(), run, token, seconds)
				.await
				.map_err(|error| {
					store.recovery_cursors.outage.note(&error, seconds);
					error.into()
				})
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?
	}
	fn transient(&self, error: &Error) -> bool {
		matches!(
			error,
			Error::TransactionPending | Error::TemporaryDatabase(_)
		)
	}
}

pub(crate) struct Step {
	// Authority rolls back before ordinary visibility and the active-step guard drop.
	pub(crate) guard: Option<Guard>,
	pub(crate) run: Run,
	pub(crate) federation: Federation,
	pub(crate) recovery: RecoveryRepository,
	pub(crate) _active: crate::http::ActiveExecution,
	pub(crate) visibility: VisibilityEpoch,
	/// The Run's Tenant, known once the step is admitted.
	pub(crate) tenant: Option<String>,
	pub(crate) offloaded: Vec<aidash_application::context::offload::JournalRange>,
	pub(crate) receipt_due: bool,
}
impl Step {
	/// A lease is only a scheduling claim. Open the Stint after entry
	/// authorizes a runnable phase and confirms its turn in the Working Area,
	/// and start the Task Layer with it.
	pub(super) async fn open_stint(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
	) -> Result<()> {
		if !matches!(
			self.run.phase(),
			aidash_domain::RunPhase::Ready
				| aidash_domain::RunPhase::Thinking
				| aidash_domain::RunPhase::ToolCall
		) {
			return Ok(());
		}
		// Most steps go on in a Stint that already started.
		if let (Some(started), Some(guard)) =
			(self.run.recovery.task_layer_stint, self.guard.as_ref())
			&& guard.open_stint(outside).await? == Some(started)
		{
			return Ok(());
		}
		// The Stint is recorded in a transaction of its own, and its mounts
		// and start place the Task Pod, call the Runner and read saved trees:
		// none of it holds the Run's lease (ADR 0255 §4), which comes back
		// checked once they are done.
		let held = match &self.guard {
			Some(guard) => guard.release().await?,
			None => false,
		};
		let started = start_stint(
			outside,
			&self.federation,
			self.guard.as_ref(),
			&self.run,
			self.tenant.as_deref(),
			token,
		)
		.await;
		if held && let Some(guard) = &self.guard {
			guard.rejoin(outside).await?;
		}
		if let Some((stint, notices)) = started? {
			for notice in notices {
				use aidash_domain::context::ContextEvent;
				self.run
					.context
					.push(ContextEvent::TaskLayerNotice { stint, notice });
			}
			self.run.recovery.task_layer_stint = Some(stint);
		}
		Ok(())
	}
}

/// Record the Run's Stint unless one is open, then mount and rebase its Task
/// Layer unless that Stint did. Returns the Stint it started the Layer for
/// and what the Agent must be told. The caller holds no lease.
async fn start_stint(
	outside: &mut aidash_application::OutsideTx,
	federation: &Federation,
	guard: Option<&Guard>,
	run: &Run,
	tenant: Option<&str>,
	token: Uuid,
) -> Result<Option<(Uuid, Vec<aidash_domain::agent_result::PodNotice>)>> {
	use super::task_pods::stint;
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, OnConflict, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
	};

	let open = Query::select()
		.expr(Expr::val(1))
		.from(Alias::new("stints"))
		.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
		.and_where(Expr::col("ended_at").is_null())
		.to_owned();
	let execution = Query::select()
		.columns(["tenant", "id", "agent_id", "agent_version", "node"].map(Alias::new))
		.column(Alias::new("lease_owner"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run.id)))
		.and_where(Expr::col("lease_owner").eq(Expr::value(token)))
		.and_where(crate::apps::execution::models::RunLease::live(
			"task_executions",
		))
		.and_where(Expr::col("control").eq("ACTIVE"))
		.and_where(Expr::exists(open).not())
		.to_owned();
	let store = &federation.store;
	let opened = store
		.pool
		.atomic_with(outside, &claimed(), async |tx| {
			let locked = lock_order::query_optional(
				&mut *tx,
				LockResource::TaskExecutions,
				vec![LockKey::Uuid(run.id)],
				LockMode::NoKeyUpdate,
				None,
				execution,
				None,
			)
			.await?;
			if let Some(row) = locked {
				// orm-query-exception: Return the new Stint ID only when ON CONFLICT inserts the row.
				let insert = Query::insert()
					.into_table(Alias::new("stints"))
					.columns(
						[
							"id",
							"tenant",
							"run_id",
							"agent_id",
							"agent_version",
							"node",
							"started_at",
							"lease_owner",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(Uuid::new_v4()))
							.expr(Expr::value(row.try_get::<String>("tenant")?))
							.expr(Expr::value(row.try_get::<Uuid>("id")?))
							.expr(Expr::value(row.try_get::<String>("agent_id")?))
							.expr(Expr::value(row.try_get::<String>("agent_version")?))
							.expr(Expr::value(row.try_get::<String>("node")?))
							.expr(Expr::current_timestamp())
							.expr(Expr::value(row.try_get::<Uuid>("lease_owner")?))
							.to_owned(),
					)
					.on_conflict(OnConflict::new().do_nothing().to_owned())
					.returning_col("id")
					.to_string(PostgresQueryBuilder);
				if let Some(id) = crate::database::native::query_scalar::<Uuid>(&insert)
					.scalar_optional(&mut *tx)
					.await?
				{
					return Ok(Some(id));
				}
			}
			// A concurrent opener can win the insert. Read its Stint in a fresh statement.
			super::operations::pods::open_stint(&mut *tx, run.id).await
		})
		.await?;
	let (Some(opened), Some(tenant), Some(guard)) = (opened, tenant, guard) else {
		return Ok(None);
	};
	if run.recovery.task_layer_stint == Some(opened) {
		return Ok(None);
	}
	let claim = stint::Claim::new(guard.run_authority().await, token, opened);
	mount_with_capacity_release(
		outside,
		guard,
		federation,
		run.task_id,
		tenant,
		true,
		&claim,
	)
	.await?;
	let instructions = stint::start(outside, store, run.task_id, tenant, &claim).await?;
	mount_with_capacity_release(
		outside,
		guard,
		federation,
		run.task_id,
		tenant,
		false,
		&claim,
	)
	.await?;
	Ok(Some((opened, instructions)))
}

async fn mount_with_capacity_release(
	outside: &mut aidash_application::OutsideTx,
	guard: &Guard,
	federation: &Federation,
	task_id: Uuid,
	tenant: &str,
	first: bool,
	claim: &super::task_pods::stint::Claim,
) -> Result<()> {
	use aidash_application::ports::capabilities::execution_pod::ExecutionPodErrorCode;
	match guard
		.mount_task_layer(outside, federation, tenant, first, claim)
		.await
	{
		Ok(()) => Ok(()),
		Err(error)
			if matches!(
				error,
				NativeError::Runner(ref refusal)
					if matches!(
						refusal.code,
						ExecutionPodErrorCode::PodUnavailable
							| ExecutionPodErrorCode::VolumeUnprovisionable
							| ExecutionPodErrorCode::StartupTimeout
					)
			) && super::task_pods::wait_release::release_for_task_outage(
				outside,
				&federation.store,
				tenant,
				task_id,
			)
			.await? =>
		{
			guard
				.mount_task_layer(outside, federation, tenant, first, claim)
				.await
				.map_err(Into::into)
		}
		Err(error) => Err(error.into()),
	}
}
#[async_trait]
impl WorkerStep for Step {
	fn metadata(&self) -> RunMetadata {
		self.run.metadata()
	}
	fn lease_recoveries(&self) -> u32 {
		self.run.recovery.lease_recoveries
	}
	async fn charge_isolated_step(&mut self, token: Uuid) -> Result<()> {
		let id = self.run.id;
		let charged = self.run.recovery.lease_recoveries.saturating_add(1);
		let held = self
			.federation
			.store
			.charge_lease_recovery(&claimed(), id, token, charged)
			.await?;
		if !held {
			return Err(Error::Conflict("worker lease lost".into()));
		}
		// Later same-step checkpoints save the whole recovery state.
		self.run.recovery.lease_recoveries = charged;
		Ok(())
	}
	async fn tenant(&mut self, outside: &mut aidash_application::OutsideTx) -> Option<String> {
		self.federation
			.store
			.run_tenant(outside, self.run.id)
			.await
			.ok()
			.map(|tenant| tenant.as_str().to_owned())
	}
	fn recovery_store(&self) -> &dyn ExecutionRecoveryStore {
		&self.recovery
	}
	fn classify_failure(&self, error: Error) -> ExecutionFailure {
		use aidash_application::ports::execution::media::RemoteAttachmentChanged;
		if matches!(&error, Error::Port(source) if source.is::<RemoteAttachmentChanged>()) {
			return ExecutionFailure::Deferred;
		}
		classify_failure(&NativeError::from(error))
	}
	async fn cancel_scoped(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
	) -> Result<bool> {
		execution::cancel_if_scoped(outside, &self.federation.store, &self.run, token)
			.await
			.map_err(Into::into)
	}
	async fn admit(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		// A new step waits behind an Authority Change and rechecks its Visibility
		// Epoch (ADR 0121). If the Tenant read fails, `Guard::begin` checks it again.
		if let Ok(tenant) = self.federation.store.run_tenant(outside, self.run.id).await {
			crate::database::authority_change::enter_releasing(
				outside,
				&self.federation.store,
				tenant.as_str(),
				&mut self.visibility,
			)
			.await?;
			self.tenant = Some(tenant.as_str().to_owned());
		}
		let store = &self.federation.store;
		let remote = !self.run.is_local(store.deployment.as_str());
		let guard = if let Some(tenant) = self.tenant.as_deref().filter(|_| remote) {
			let gate = super::outages::Gate::new(
				&store.pool,
				tenant,
				"Node",
				&[&self.run.home_node],
				self.run.id,
			);
			let gate_admit = gate.clone();
			let ticket = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					gate_admit
						.admit(outside, chrono::Duration::minutes(2))
						.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value?;
			let result = Guard::begin(outside, &self.federation, &self.run).await;
			match &result {
				Err(NativeError::NodeUnreachable {
					node,
					after_effect: false,
				}) if node == &self.run.home_node => {
					if let Some(wait) =
						crate::database::provider_io::try_isolated_root_scoped(move |outside| {
							Box::pin(async move {
								gate.failed(
									outside,
									ticket,
									"unavailable",
									chrono::Duration::zero(),
								)
								.await
							})
						})
						.await
						.map_err(|_| Error::Conflict("node is draining".into()))?
						.value?
					{
						return Err(Error::Port(Box::new(wait)));
					}
				}
				Ok(_) => {
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move { gate.answered(outside, ticket).await })
					})
					.await
					.map_err(|_| Error::Conflict("node is draining".into()))?;
				}
				_ => {
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move { gate.yield_retry(outside, ticket).await })
					})
					.await
					.map_err(|_| Error::Conflict("node is draining".into()))?;
				}
			}
			result?
		} else {
			Guard::begin(outside, &self.federation, &self.run).await?
		};
		self.guard = Some(guard);
		Ok(())
	}
	async fn recover_terminal_completion(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
		error: &Error,
	) -> Result<bool> {
		if self.run.is_local(self.federation.store.deployment.as_str())
			|| !matches!(
				error,
				Error::ForbiddenBecause(_)
					| Error::RemoteSemantic(aidash_domain::semantic::Failure::Authority)
			) || self.run.context.is_independent_reading()
		{
			return Ok(false);
		}
		let Ok(tool) = self.run.state.tool() else {
			return Ok(false);
		};
		if !tool.finalizing {
			return Ok(false);
		}
		let Some(completion) = self.run.context.final_completion.clone() else {
			return Ok(false);
		};
		let phase = if completion.failed() {
			aidash_domain::RunPhase::Failed
		} else {
			aidash_domain::RunPhase::Completed
		};
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		let frozen = self
			.federation
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				super::settlement::terminal::frozen_in(tx, self.run.id, phase).await
			})
			.await?;
		let Some(frozen) = frozen else {
			return Ok(false);
		};
		// Conductor abandonments belong to the receiving Card, never the Home.
		let abandon: Vec<_> = tool.abandoning.iter().map(|task| task.id).collect();
		let home = Home::new(self.federation.clone(), self.run.clone());
		match home
			.send_frozen_complete(
				outside,
				&self.run.completion_key(),
				&completion,
				&abandon,
				&frozen,
			)
			.await
		{
			Ok(message) => {
				aidash_harness::agent::restore_final_turn(&mut self.run)?;
				let impossible = message.failed();
				self.run.context.final_completion = Some(Box::new(message));
				self.run.context.final_settlement = Some(Box::new(frozen));
				self.run.state = if impossible {
					aidash_domain::RunState::Failed(aidash_domain::run_state::TerminalState {})
				} else {
					aidash_domain::RunState::Completed(aidash_domain::run_state::TerminalState {})
				};
				self.run.end_from_completion(None);
				self.run.context.goal_transcript = None;
				let event = if impossible {
					aidash_domain::run_state::RunEventKind::Failed
				} else {
					aidash_domain::run_state::RunEventKind::Completed
				};
				self.federation
					.store
					.save_run(&scope, &self.run, token, event)
					.await?;
				Ok(true)
			}
			Err(
				NativeError::ForbiddenBecause(_)
				| NativeError::Unauthorized
				| NativeError::RemoteSemantic(_),
			) => Ok(false),
			Err(other) => Err(other.into()),
		}
	}
	async fn invoke(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
	) -> Result<()> {
		if aidash_harness::recovery::pause_exhausted_item(
			&self.recovery,
			&self.run,
			token,
			chrono::Utc::now(),
		)
		.await?
		{
			return Ok(());
		}
		if self.run.phase() == aidash_domain::RunPhase::Thinking
			&& let Some((attempt, included)) = self.run.recovery.main_inference.take()
		{
			let store = self.federation.store.clone();
			let run = self.run.clone();
			// The step can hold its authority lease here (ADR 0010).
			let held = super::agent::beside_step(move |outside| {
				Box::pin(async move {
					store
						.hold_unaccepted_response(outside, &run, token, attempt, included)
						.await
				})
			})
			.await?;
			if held {
				return Ok(());
			}
		}
		if self.run.phase() == aidash_domain::RunPhase::ToolCall
			&& self.run.is_local(self.federation.store.deployment.as_str())
			&& let Some(tenant) = self.tenant.as_deref()
		{
			let scope = TenancyScope::tenant(tenant).map_err(NativeError::from)?;
			let task_id = self.run.task_id;
			let pool = self.federation.store.pool.clone();
			// The step can hold its authority lease here (ADR 0010).
			let reason = super::agent::beside_step(move |outside| {
				Box::pin(async move {
					pool.scoped_with(outside, &scope, async |tx| {
						super::task_pods::waits::returned_reason(tx, task_id).await
					})
					.await
				})
			})
			.await?;
			if let Some(reason) = reason {
				return Err(Error::Conflict(format!(
					"TASK_CAPACITY_EXHAUSTED: {reason}"
				)));
			}
		}
		self.open_stint(outside, token).await?;
		let environment = crate::bootstrap::execution_environment(
			&self.federation,
			self.guard.as_ref(),
			&self.run,
		);
		let mut visibility = super::agent::Visibility {
			visibility: &mut self.visibility,
			store: &self.federation.store,
			tenant: self.tenant.as_deref(),
		};
		let result = aidash_harness::agent::Executor::new(&environment)
			.advance(outside, &mut self.run, token, &mut visibility)
			.await;
		self.offloaded = environment.take_offloaded();
		self.receipt_due = environment.take_receipt_due();
		result
	}
	async fn finish_authority(&mut self, result: Result<()>) -> Result<()> {
		let result = if let Some(guard) = self.guard.take() {
			guard
				.finish(result.map_err(NativeError::from))
				.await
				.map_err(Into::into)
		} else {
			result
		};
		if std::mem::take(&mut self.receipt_due) && result.is_ok() {
			let store = self.federation.store.clone();
			let run = self.run.clone();
			// The step is saved. A receipt that is not sent now stays pending, and
			// the reaper of discarded outputs sends it.
			let sent = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move { store.acknowledge_journal_query(outside, &run).await })
			})
			.await;
			if let Err(error) = sent {
				tracing::debug!(%error, "Journal Query receipt waits for the reaper");
			}
		}
		// Closing Extraction reads the retained Journal after the terminal commit.

		self.offloaded.clear();
		result
	}
	async fn defer_placement(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
		space: Uuid,
	) -> Result<()> {
		super::placement::defer(outside, &self.federation.store, self.run.id, token, space).await?;
		Ok(())
	}
	async fn resume_visibility(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		self.visibility
			.resume(outside, &self.federation.store)
			.await
			.map_err(Into::into)
	}
	fn capture_task_scope(
		&self,
	) -> Box<dyn aidash_application::ports::execution::worker::TaskScope> {
		Box::new(crate::database::task_scope::CapturedTaskScope::capture())
	}
	fn rebind_visibility(&mut self) {
		self.visibility.rebind_current_task();
	}
}

pub(crate) struct Terminal {
	pub(crate) federation: Federation,
}
struct Failure {
	guard: Option<DeliveryGuard>,
	record: FailureDelivery,
	federation: Federation,
	token: Uuid,
	_visibility: VisibilityEpoch,
}
#[async_trait]
impl TerminalRepository for Terminal {
	async fn claim_failure(
		&self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
		seconds: i32,
	) -> Result<Option<Box<dyn FailureScope>>> {
		let visibility =
			VisibilityEpoch::begin_for(outside, &self.federation.store, "failure_delivery").await?;
		let Some(record) = self
			.federation
			.store
			.claim_failure_delivery(token, seconds)
			.await?
		else {
			return Ok(None);
		};
		Ok(Some(Box::new(Failure {
			guard: None,
			record,
			federation: self.federation.clone(),
			token,
			_visibility: visibility,
		})))
	}
	async fn pending_inputs(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<RunMetadata>> {
		self.federation
			.store
			.pending_terminal_run_message(outside)
			.await
			.map_err(Into::into)
	}
	async fn deliver_inputs(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<()> {
		self.federation
			.deliver_run_message_metadata(outside, run)
			.await
			.map_err(Into::into)
	}
	async fn defer_inputs(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
	) -> Result<()> {
		self.federation
			.store
			.defer_run_message_delivery(outside, &claimed(), run)
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl FailureScope for Failure {
	fn metadata(&self) -> &RunMetadata {
		&self.record.metadata
	}
	fn target(&self) -> TaskStatus {
		self.record.target.task_status()
	}
	async fn remote_grant(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<bool> {
		Ok(crate::authorization::peer::admission::run_grant(
			outside,
			&self.federation.store,
			&self.record.metadata,
		)
		.await?
		.is_some())
	}
	async fn finish_cancelled_declaration(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<bool> {
		self.federation
			.store
			.finish_cancelled_declaration(
				outside,
				&self.federation,
				&claimed(),
				&self.record,
				self.token,
			)
			.await
			.map_err(Into::into)
	}
	async fn admit(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.guard =
			Some(DeliveryGuard::begin(outside, &self.federation, &self.record.metadata).await?);
		Ok(())
	}
	async fn recover_terminal_transition(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		error: &Error,
	) -> Result<Option<TaskStatus>> {
		if self
			.record
			.metadata
			.is_local(self.federation.store.deployment.as_str())
			|| !matches!(
				error,
				Error::ForbiddenBecause(_)
					| Error::RemoteSemantic(aidash_domain::semantic::Failure::Authority)
			) {
			return Ok(None);
		}
		let target = self.record.target.task_status();
		let phase = match target {
			TaskStatus::Completed => aidash_domain::RunPhase::Completed,
			TaskStatus::Failed => aidash_domain::RunPhase::Failed,
			_ => aidash_domain::RunPhase::Cancelled,
		};
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.record.metadata.id)
			.await?;
		let frozen = self
			.federation
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				super::settlement::terminal::frozen_in(tx, self.record.metadata.id, phase).await
			})
			.await?;
		let Some(frozen) = frozen else {
			return Ok(None);
		};
		let through_seq = self
			.federation
			.store
			.run_input_high_watermark(outside, &scope, self.record.metadata.id)
			.await?;
		let home = Home::for_delivery(self.federation.clone(), self.record.metadata.clone());
		match home
			.send_frozen_terminal_transition(
				outside,
				target,
				0,
				through_seq,
				self.record.target.reason(),
				&frozen,
			)
			.await
		{
			Ok(Some(task)) => Ok(Some(task.status)),
			Ok(None)
			| Err(
				NativeError::ForbiddenBecause(_)
				| NativeError::Unauthorized
				| NativeError::RemoteSemantic(_),
			) => Ok(None),
			Err(other) => Err(other.into()),
		}
	}
	async fn deliver_inputs(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.federation
			.deliver_run_message_metadata(outside, &self.record.metadata)
			.await
			.map_err(Into::into)
	}
	async fn task(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<Task> {
		Home::for_delivery(self.federation.clone(), self.record.metadata.clone())
			.with_authority(self.guard.as_ref().and_then(DeliveryGuard::local_authority))
			.task(outside)
			.await
			.map_err(Into::into)
	}
	async fn transition(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		status: TaskStatus,
	) -> Result<Task> {
		self.federation
			.transition_terminal_metadata(
				outside,
				&self.record.metadata,
				status,
				self.guard.as_ref().and_then(DeliveryGuard::local_authority),
				self.record.target.reason(),
			)
			.await
			.map_err(Into::into)
	}
	async fn finish_authority(&mut self, result: Result<TaskStatus>) -> Result<TaskStatus> {
		if let Some(guard) = self.guard.take() {
			guard
				.finish(result.map_err(NativeError::from))
				.await
				.map_err(Into::into)
		} else {
			result
		}
	}
	async fn pause_authority(&mut self, failure: &AuthorityFailure) -> Result<()> {
		self.federation
			.store
			.pause_for_execution(
				&self.record.metadata,
				self.token,
				&failure.reason(),
				failure.pause(),
				failure.refusal(),
			)
			.await
			.map_err(Into::into)
	}
	async fn cancel(&mut self) -> Result<()> {
		self.federation
			.store
			.cancel_owned_execution(&claimed(), &self.record.metadata, self.token)
			.await
			.map_err(Into::into)
	}
	async fn finish(&mut self, result: Result<TaskStatus>) -> Result<()> {
		self.federation
			.store
			.finish_failure_delivery(
				&claimed(),
				&self.record,
				self.token,
				result.map_err(NativeError::from),
			)
			.await
			.map_err(Into::into)
	}
	fn capture_task_scope(
		&self,
	) -> Box<dyn aidash_application::ports::execution::worker::TaskScope> {
		Box::new(crate::database::task_scope::CapturedTaskScope::capture())
	}
	fn rebind_visibility(&mut self) {
		self._visibility.rebind_current_task();
	}
}

/// The service a Run waits for while native memory is closed (ADR 0129).
const MEMORY: &str = "Native memory";

/// The failure of a refusal that waiting cannot end (#2188).
fn operator_needed(code: &PodCode, message: &str) -> ExecutionFailure {
	ExecutionFailure::OperatorNeeded(format!(
		"The Execution Pod refused the request ({code}: {message})."
	))
}

/// Keep backend codes and native failure identity out of the application use case.
pub(crate) fn classify_failure(error: &NativeError) -> ExecutionFailure {
	match error {
		NativeError::QueueLimit => ExecutionFailure::QueueLimit,
		NativeError::LockOrderViolation => ExecutionFailure::Database(error.to_string()),
		NativeError::Conflict(message) if message.starts_with("TASK_CAPACITY_EXHAUSTED:") => {
			ExecutionFailure::TaskPodCapacityExhausted(message.clone())
		}
		NativeError::TaskPodCapacityPending(pending) => {
			ExecutionFailure::TaskPodCapacityPending(pending.clone())
		}
		// A local embedding or vector outage is typed `Unavailable` where it
		// occurs, so it retries and pauses like a Home one. `SemanticUnavailable`
		// also reports invariant and allowance violations, which never retry.
		NativeError::RemoteSemantic(reason) => ExecutionFailure::Semantic(*reason),
		NativeError::Context(reason) => ExecutionFailure::Context(*reason),
		NativeError::SummaryExhausted(block) => ExecutionFailure::SummaryExhausted(*block),
		NativeError::ExposureRetired(reason) => ExecutionFailure::ExposureRetired(reason.clone()),
		NativeError::ProjectionRetired(reason) => {
			ExecutionFailure::ProjectionRetired(reason.clone())
		}
		NativeError::DeciderOutage => ExecutionFailure::DeciderOutage,
		NativeError::DependencyWait(wait) => ExecutionFailure::DependencyWait(wait.as_ref().clone()),
		NativeError::PodOutage(outage) if outage.code.wait_class().needs_person() => {
			operator_needed(&outage.code, &outage.message)
		}
		NativeError::Runner(refusal) if refusal.code.wait_class().needs_person() => {
			operator_needed(&refusal.code, &refusal.message)
		}
		NativeError::PodOutage(outage) => {
			let now = chrono::Utc::now();
			match outage.code {
				// Waiting for command room is a Command Admission wait, not an
				// Outage: no worker is held and the retry is at most ten seconds.
				PodCode::QueueFull => ExecutionFailure::DependencyWait(DependencyWait {
					service: "Scratch Space".into(),
					reason: outage.message.clone(),
					asked: None,
					outage_id: None,
probes: true,
					started_at: now,
					next_try: now + chrono::Duration::seconds(10),
				}),
				// A busy Browser or MCP endpoint frees on its own and is not an
				// Outage worth the service cadence.
				PodCode::BrowserBusy | PodCode::McpBusy => {
					ExecutionFailure::DependencyWait(DependencyWait {
						service: if outage.code == PodCode::McpBusy {
							"MCP endpoint"
						} else {
							"Agent Browser"
						}
						.into(),
						reason: outage.message.clone(),
						asked: None,
						outage_id: None,
probes: true,
						started_at: now,
						next_try: now + chrono::Duration::seconds(10),
					})
				}
				// The MCP endpoint itself is the dependency.
				PodCode::McpStartFailed | PodCode::McpCallFailed => {
					ExecutionFailure::ServiceOutage("MCP endpoint".into())
				}
				_ => ExecutionFailure::ServiceOutage("Execution Pod".into()),
			}
		}
		NativeError::RunnerTimeout(_) => ExecutionFailure::ServiceOutage("Runner".into()),
		NativeError::MediaDecoderBusy | NativeError::MediaDecodeTimeout => {
			ExecutionFailure::ServiceOutage("Media decoder".into())
		}
		NativeError::ReadTimeout(message) => ExecutionFailure::Other(message.clone()),
		NativeError::McpSessionMemoryShort(_) => {
			ExecutionFailure::ServiceOutage("MCP endpoint".into())
		}
		NativeError::McpListing(failure) => match failure {
			aidash_application::ports::tools::ListFailure::ListingTimeout
			| aidash_application::ports::tools::ListFailure::Unreachable
			| aidash_application::ports::tools::ListFailure::InitializeFailed => {
				ExecutionFailure::ServiceOutage("MCP endpoint".into())
			}
			// A listing that is too large or malformed will not heal by waiting.
			aidash_application::ports::tools::ListFailure::ListingTooLarge
			| aidash_application::ports::tools::ListFailure::InvalidResponse => {
				ExecutionFailure::Other(error.to_string())
			}
		},
		NativeError::MemoryClosed => ExecutionFailure::ServiceOutage(MEMORY.into()),
		// A missing binding at admission does not heal while the Run waits.
		NativeError::ProviderUnbound { .. } => ExecutionFailure::Other(error.to_string()),
		NativeError::BudgetExhausted { stop, message } => ExecutionFailure::Budget {
			stop: *stop,
			message: message.clone(),
		},
		NativeError::NodeUnreachable { node, after_effect } => ExecutionFailure::NodeUnreachable {
			node: node.clone(),
			retry: !after_effect,
		},
		// The harness owns bounded compact-and-retry; an overflow that escapes
		// it has exhausted recovery and must pause rather than transport-retry.
		NativeError::BrokerRequestBodyTooLarge => ExecutionFailure::Inference {
			transport: false,
			status: Some(413),
			message: error.to_string(),
		},
		NativeError::ContextOverflow => ExecutionFailure::Context(
			aidash_domain::context::recovery::Failure::OverflowRetriesExhausted,
		),
		NativeError::ForbiddenBecause(_)
		| NativeError::ScratchAccessDenied(_)
		| NativeError::Unauthorized
		| NativeError::CredentialForbidden(_) => {
			ExecutionFailure::Authority(AuthorityFailure::Denied(None))
		}
		NativeError::AuthorityRefused(refusal) => {
			ExecutionFailure::Authority(AuthorityFailure::Denied(Some((**refusal).clone())))
		}
		NativeError::IdentityStatusUnavailable => {
			ExecutionFailure::Authority(AuthorityFailure::IdentityUnavailable)
		}
		NativeError::AccountSuspended { epoch } => {
			ExecutionFailure::Authority(AuthorityFailure::AccountSuspended { epoch: *epoch })
		}
		NativeError::MediaRouteUnavailable { .. } => {
			ExecutionFailure::MediaRoute(error.to_string())
		}
		// No step makes an Authority Change today; if one ever does, it tries again.
		NativeError::SweepBusy(_)
		| NativeError::TransactionPending
		| NativeError::StaleInference
		// The harness stops on Settling; the Card Writer ends the Run.
		| NativeError::Settling
		| NativeError::PolicyBusy { .. } => ExecutionFailure::Deferred,
		NativeError::ToolRetry {
			message,
			count,
			retry_after,
		} => ExecutionFailure::ToolRetry {
			message: message.clone(),
			count: *count,
			retry_after: *retry_after,
		},
		NativeError::Upstream(_)
		| NativeError::Internal(_)
		| NativeError::Unavailable(_)
		| NativeError::RunLockContended
		| NativeError::Runner(_)
		| NativeError::InferenceStalled => ExecutionFailure::Inference {
			transport: true,
			status: None,
			message: error.to_string(),
		},
		NativeError::ProviderThrottle(throttle) => ExecutionFailure::Throttle {
			status: throttle.status,
			retry_after: throttle.retry_after,
			message: error.to_string(),
		},
		NativeError::ProviderRejected { status, .. }
		| NativeError::ProviderInputTooLarge { status, .. } => ExecutionFailure::Inference {
			transport: false,
			status: Some(*status),
			message: error.to_string(),
		},
		// A reached usage limit lifts by itself, so the Run waits for it (ADR
		// 0129). For every other plan failure the owner must act (connect or
		// reconnect); retrying the same Run would not help (ADR 0007).
		NativeError::Plan(aidash_domain::plan_connections::Failure::UsageLimit) => {
			ExecutionFailure::PlanAllowance(error.to_string())
		}
		NativeError::Plan(_) => ExecutionFailure::Inference {
			transport: false,
			status: None,
			message: error.to_string(),
		},
		// Typed at their source, so a settlement never reads them back from text.
		NativeError::StaleTaskPodRead => ExecutionFailure::Boundary {
			failure: BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration),
			message: error.to_string(),
		},
		NativeError::RecipientInputLimit(_) => ExecutionFailure::Boundary {
			failure: BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit),
			message: error.to_string(),
		},
		// Every remaining variant is a caller, authority or configuration error
		// that retrying the step would not fix. They are listed so a new variant
		// cannot silently become an environment Outage.
		NativeError::TaskModel(_)
		| NativeError::Connection(_)
		| NativeError::Invalid(_)
		| NativeError::InvalidDocument(_)
		| NativeError::JournalExpired
		| NativeError::ScratchSettings(_)
		| NativeError::Conflict(_)
		| NativeError::UnresolvedChildren
		| NativeError::ApprovalDecided { .. }
		| NativeError::NotFound(_)
		| NativeError::FederationDisabled
		| NativeError::Unprocessable(_)
		| NativeError::CredentialUnauthorized(_)
		| NativeError::ResumeBlocked(_)
		| NativeError::RunHidden(_)
		| NativeError::RemoteExecutionRefused(_)
		| NativeError::Refused(_)
		| NativeError::ToolRefused(_)
		// The harness turns a denied wait into Goal Feedback; one that escapes
		// it is a refusal the same step cannot overturn by retrying.
		| NativeError::ConductorWaitDenied(_)
		| NativeError::RateLimited
		| NativeError::TenantCreation(_)
		| NativeError::TenantDeleted
		| NativeError::NodeLimitReached
		| NativeError::OAuthClientSecretsUnavailable
		| NativeError::SemanticUnavailable
		| NativeError::OrchestrationUnavailable
		| NativeError::ConnectionStoreUnavailable
		| NativeError::ToolNotDelivered { .. }
		// Work handed back for a transaction's owner that no owner took.
		| NativeError::OutsideTransaction(_) => ExecutionFailure::Other(error.to_string()),
		// The database, not the Run, could not continue. The Run waits and resumes
		// from its last persisted phase, however long the outage lasts (#728).
		NativeError::PlacementContention(_)
		| NativeError::Framework(_)
		| NativeError::Database(_)
		| NativeError::Json(_)
		| NativeError::Io(_) => {
			if error.is_transient_database() {
				ExecutionFailure::DatabaseUnavailable
			} else if match error {
				NativeError::Database(sqlx::Error::Database(_)) => true,
				NativeError::Framework(framework) => framework.database_error().is_some(),
				_ => false,
			} {
				// Waiting cannot fix it; it ends the Run as a database error (#1848).
				ExecutionFailure::Database(error.to_string())
			} else {
				ExecutionFailure::Other(error.to_string())
			}
		}
	}
}

#[cfg(test)]
mod tests;
