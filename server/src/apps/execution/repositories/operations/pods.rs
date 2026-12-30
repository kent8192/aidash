//! Agent tools in the Execution Pod of a Run's Scratch Space (#745): the Pod a
//! tool call reaches, and the capability worker's view of Pod operations.
use super::{Operation, reconciliation::Repository};
use crate::apps::execution::repositories::outages::Waiter;
use crate::{
	Error as NativeError, Result as NativeResult,
	apps::{
		execution::{
			repositories::{
				placement,
				scope_egress::ScratchAuthority,
				task_pods::{self, PlacementWait, inherit::Attempt},
			},
			services::execution_pod_command::pod_settings,
		},
		workspaces::repositories::{attachment_bytes::AttachmentBytes, scratch},
	},
	authorization::{access::Access, identity::SubjectIdentity},
	config::ScratchOperatorPolicy,
	database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
	store::Store,
};
use aidash_application::{
	Error, Result,
	ports::capabilities::{
		execution_pod::{
			CommandResult, EgressCredential, ExecutionPodError, ExecutionPodErrorCode,
			ExecutionPodRuntime, ExecutionPodSettings,
		},
		pod_operations::{PodContext, PodOperation, PodOperationRepository},
	},
	scratch::space_base::TaskPlacement,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::capabilities::operations::{OperationEvent, OperationState};
use aidash_domain::{
	RunMetadata,
	capabilities::faults::{PodFault, RuntimeGap},
	scratch::ScratchSpace,
};
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, IntoIden as _, JoinType, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use std::{ops::ControlFlow, sync::Arc};
use uuid::Uuid;

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
/// Selects operations whose recorded input says they run in a Pod.
const POD_ROWS: &str = "input->>'runtime' = 'pod'";

/// The operator policy Pod settings and Run credentials come from. A running
/// server binds it with its Federation; a process without it cannot run tools.
fn policy(store: &Store) -> NativeResult<ScratchOperatorPolicy> {
	store
		.in_process
		.get()
		.map(|bound| bound.config.scratch_policy.clone())
		.ok_or_else(|| {
			PodFault::RuntimeUnavailable {
				gap: RuntimeGap::NoPodPolicy,
			}
			.into()
		})
}

/// The commands of `task` that were never sent to its Pod.
fn prepared_commands(task: Uuid) -> reinhardt::query::SelectStatement {
	Query::select()
		.column("id")
		.from("core_operations")
		.and_where(
			Expr::col("run_id").in_subquery(
				Query::select()
					.column("id")
					.from("task_executions")
					.and_where(Expr::col("task_id").eq(Expr::value(task)))
					.to_owned(),
			),
		)
		.and_where(Expr::col("state").eq(OperationState::Prepared.as_str()))
		.and_where(Expr::cust(POD_ROWS))
		.to_owned()
}

/// A prepared command has a placement but may still need its first ensure.
pub(crate) async fn has_prepared_command(
	executor: impl crate::database::native::Executor,
	task: Uuid,
) -> NativeResult<bool> {
	let sql = prepared_commands(task)
		.limit(1)
		.to_string(PostgresQueryBuilder);
	Ok(crate::database::native::query_scalar::<Uuid>(&sql)
		.scalar_optional(executor)
		.await?
		.is_some())
}

/// Tell the commands of `task` that wait for its first Pod that the Runner
/// refused to admit it.
pub(crate) async fn refuse_prepared(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	task: Uuid,
	code: ExecutionPodErrorCode,
	message: &str,
) -> NativeResult<()> {
	let waiting: Vec<Uuid> = crate::database::native::query_scalar(
		&prepared_commands(task).to_string(PostgresQueryBuilder),
	)
	.scalar_all(store.pool.in_scope_with(outside, &MAINTENANCE))
	.await?;
	aidash_application::capabilities::pod::refuse_waiting(
		outside,
		&Repository { store },
		waiting,
		code,
		message,
	)
	.await?;
	Ok(())
}

/// Distinct from every other advisory lock namespace in the server.
const RUN_REVOCATION_LOCK: i64 = 2_101_001;

/// The lock on whether `run` is revoked, until the transaction ends. A Run
/// without a revocation has no row to lock, so both sides take this lock:
/// exclusively to revoke, shared by a transaction that commits work for the Run
/// only while it is not revoked.
fn revocation(run: Uuid) -> (LockResource, LockKey, Vec<SimpleExpr>) {
	let key = SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(run.to_string()).into(),
			Expr::value(RUN_REVOCATION_LOCK).into(),
		],
	);
	(
		LockResource::AdvisoryRunRevocation,
		LockKey::Uuid(run),
		vec![key],
	)
}

/// Keep `run` from being revoked until the transaction ends. Read
/// [`run_revoked`] after it: a revocation that committed first is seen then,
/// and a later one waits. A caller that holds the Run already is refused
/// instead of waiting for a revocation that is committing (ADR 0256).
async fn hold_unrevoked(tx: &mut dyn TransactionExecutor, run: Uuid) -> NativeResult<()> {
	let (resource, key, args) = revocation(run);
	// lock-wait: a revocation holds it for one insert.
	lock_order::queries::advisory_xact_shared_late(tx, resource, key, args).await
}

/// Wait for every transaction that is committing work for `run`, before the
/// revocation is recorded. Taken first in its transaction.
pub(super) async fn lock_to_revoke(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> NativeResult<()> {
	let (resource, key, args) = revocation(run);
	// lock-wait: every shared holder keeps it for one short transaction.
	lock_order::queries::advisory_xact(tx, resource, key, args).await
}

/// Whether the Read Recheck has marked this Run revoked (ADR 0136). A marked
/// Run starts nothing new in the Pod, so a call after the stop cannot slip in.
async fn run_revoked(
	executor: impl crate::database::native::Executor,
	tenant: &str,
	run: Uuid,
) -> NativeResult<bool> {
	let sql = Query::select()
		.column(Alias::new("run_id"))
		.from(Alias::new("egress_run_revocations"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.to_string(PostgresQueryBuilder);
	Ok(crate::database::native::query_scalar::<Uuid>(&sql)
		.scalar_optional(executor)
		.await?
		.is_some())
}

/// Whether the Task runs a Duty's Router or Watcher script. Its commands get
/// the credential the App API answers with Records only (#1657 d10).
async fn runs_duty_script(
	executor: impl crate::database::native::Executor,
	tenant: &str,
	task: Uuid,
) -> NativeResult<bool> {
	// orm-query-exception: a scoped pool, which takes no ORM query, may run it too
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(task)))
		.and_where(Expr::col("duty_script").eq(true))
		.to_string(PostgresQueryBuilder);
	Ok(crate::database::native::query_scalar::<Uuid>(&sql)
		.scalar_optional(executor)
		.await?
		.is_some())
}

/// Classify only a lock acquisition in allocation itself. Pool admission and
/// the Atomic Transaction gate can report the same code for other reasons.
async fn abort_placement<T>(
	tx: crate::database::native::Open<'_, crate::database::native::Transaction>,
	space: Uuid,
	error: NativeError,
) -> NativeResult<T> {
	tx.rollback().await?;
	Err(if error.has_database_code("55P03") {
		NativeError::PlacementContention(aidash_application::PlacementContention::new(space, error))
	} else {
		error
	})
}

/// Who a Run's Scratch Space work acts for. Phase 1 checks it under the
/// caller's authority transaction. Work done with no transaction open is
/// recorded only by a transaction that holds it again (ADR 0255 §4): between
/// the two, the starter can lose the Scratch Space, the credential or the Run
/// can be revoked, and the Space can be wiped.
#[derive(Clone)]
pub(crate) struct RunAuthority {
	identity: SubjectIdentity,
	/// The delegation chain the Run acts for.
	subjects: Vec<String>,
	/// The Deployment the authority was checked on.
	deployment: String,
	run: RunMetadata,
	/// The worker the work is done for; `None` for the server's own work.
	lease: Option<Lease>,
}

/// A worker's lease of a Run, and the Stint open under it.
#[derive(Clone, Copy)]
struct Lease {
	token: Uuid,
	stint: Option<Uuid>,
}

/// How often a Run row another transaction holds is tried again, and the pause
/// between two tries.
const LEASE_TRIES: usize = 40;
const LEASE_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);

impl std::fmt::Debug for RunAuthority {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("RunAuthority")
			.field("run", &self.run.id)
			.finish_non_exhaustive()
	}
}

impl RunAuthority {
	pub(crate) async fn preflight(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
		scope: &TenancyScope,
	) -> NativeResult<Option<std::sync::Arc<crate::authorization::identity::OriginChecks>>> {
		crate::authorization::identity::OriginChecks::for_worker_with(
			outside,
			pool,
			scope,
			&self.identity,
			self.run.id,
		)
		.await
	}

	pub(crate) fn of(access: &Access, run: &RunMetadata) -> Self {
		Self::acting(&access.identity, &access.subjects, &access.node_id, run)
	}

	/// The authority of `identity` on Node `deployment`, for a caller whose
	/// lease is released.
	pub(crate) fn acting(
		identity: &SubjectIdentity,
		subjects: &[String],
		deployment: &str,
		run: &RunMetadata,
	) -> Self {
		Self {
			identity: identity.clone(),
			subjects: subjects.to_vec(),
			deployment: deployment.to_owned(),
			run: run.clone(),
			lease: None,
		}
	}

	/// The same authority for a worker that holds the Run under `token`, with
	/// `stint` open: work of a worker that lost either is refused.
	pub(crate) fn leased(self, token: Uuid, stint: Option<Uuid>) -> Self {
		Self {
			lease: Some(Lease { token, stint }),
			..self
		}
	}

	/// Phase 1 checked again in `tx`, which keeps it true until it ends. It
	/// covers, in the order they are locked: the policy and the credential, the
	/// Run's current grant with `thread.read` for its whole delegation chain,
	/// the absence of a revocation, the worker's lease, the Run's binding and
	/// the Scratch Space. Everything the Run records about work done outside a
	/// transaction commits behind it: a placement, a mount and a Stint Rebase.
	///
	/// Returns the Space, whose identity and wipe generation the caller
	/// compares with what its work was done for. Called before `tx` locks
	/// anything else, because it waits behind a change of the policy.
	pub(crate) async fn hold(
		&self,
		tx: &mut crate::database::native::Transaction,
	) -> NativeResult<ScratchSpace> {
		let snapshot = self.identity.lock_saved(tx).await?;
		crate::apps::identity::models::DashboardExecutionOrigin::require_current(tx, self.run.id)
			.await?;
		let mut access = Access::borrow(tx, &self.deployment, None, &self.identity, snapshot);
		access.subjects.clone_from(&self.subjects);
		self.hold_grant(&mut access).await?;
		hold_unrevoked(&mut **access.tx, self.run.id).await?;
		if let Some(lease) = self.lease {
			self.hold_lease(&mut access, lease).await?;
		}
		let space = usable_space(&mut access, &self.run, space_refused).await?;
		access.finish_borrow().await?;
		Ok(space)
	}

	/// The Run's grant, or its admission when another Home owns the Run, still
	/// names this chain, and everyone on it may read the Thread.
	async fn hold_grant(&self, access: &mut Access) -> NativeResult<()> {
		if self.run.is_local(&self.deployment) {
			crate::apps::execution::repositories::node_cancellations::require_run_open(
				&mut **access.tx,
				self.run.id,
			)
			.await?;
			aidash_application::authorization::execution::hold_worker(
				&mut crate::bootstrap::execution_grant_scope(access),
				&self.deployment,
				&self.run,
			)
			.await?;
		} else {
			crate::apps::identity::repositories::peer_admission::hold_admitted(access, &self.run)
				.await?;
		}
		if access.subjects != self.subjects {
			return Err(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}

	/// The worker still holds the Run: its lease runs, nobody stopped the Run
	/// and its Stint is open. A takeover waits until the transaction ends. The
	/// row is never waited for in the database, since its holder may want what
	/// this transaction holds; a renewal of the lease is over in a moment.
	async fn hold_lease(&self, access: &mut Access, lease: Lease) -> NativeResult<()> {
		let mut held = Query::select();
		held.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(self.run.id)))
			.and_where(Expr::col("lease_owner").eq(Expr::value(lease.token)))
			// The transaction can have waited since it began.
			.and_where(crate::apps::execution::models::RunLease::live_now(
				"task_executions",
			))
			.and_where(Expr::col("control").eq("ACTIVE"));
		if let Some(stint) = lease.stint {
			held.and_where(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from("stints")
					.and_where(Expr::col("id").eq(Expr::value(stint)))
					.and_where(Expr::col("run_id").eq(Expr::value(self.run.id)))
					.and_where(Expr::col("ended_at").is_null())
					.to_owned(),
			));
		}
		let read = held.to_string(PostgresQueryBuilder);
		for _ in 0..LEASE_TRIES {
			if lock_order::scalar_optional::<Uuid>(
				&mut **access.tx,
				LockResource::TaskExecutions,
				vec![LockKey::Uuid(self.run.id)],
				LockMode::NoKeyUpdate,
				Some(NonBlocking::SkipLocked),
				held.clone(),
			)
			.await?
			.is_some()
			{
				return Ok(());
			}
			if crate::database::native::query_scalar::<Uuid>(&read)
				.scalar_optional(&mut **access.tx)
				.await?
				.is_none()
			{
				return Err(NativeError::Conflict("worker lease lost".into()));
			}
			tokio::time::sleep(LEASE_PAUSE).await;
		}
		Err(NativeError::TransactionPending)
	}
}

/// The Run's open Stint.
pub(crate) async fn open_stint(
	executor: impl crate::database::native::Executor,
	run: Uuid,
) -> NativeResult<Option<Uuid>> {
	crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("stints")
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("ended_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(executor)
	.await
}

/// The refusal of a Scratch Space for callers that do not say why: only a
/// file call explains it to the Agent.
pub(crate) fn space_refused(_: Uuid, _: &'static str) -> Error {
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
}

/// The Scratch Space `run` may work in now, held for use until the transaction
/// of `access` ends: the Run is not revoked, and its starter may use the Space
/// bound to it, on the Run's Node.
async fn usable_space(
	access: &mut Access,
	run: &RunMetadata,
	denied: fn(Uuid, &'static str) -> Error,
) -> Result<ScratchSpace> {
	let (space_id, starter) = scratch::run_binding(access, run).await?;
	let tenant = access.identity.tenant.clone();
	if run_revoked(&mut **access.tx, &tenant, run.id).await? {
		return Err(denied(run.id, "the Run was revoked"));
	}
	let space = scratch::hold_for_use(&mut **access.tx, &tenant, space_id)
		.await?
		.ok_or_else(|| NativeError::NotFound("Scratch Space".into()))?;
	if !space.may_use(&starter) {
		return Err(denied(
			run.id,
			"the Run starter cannot use the Scratch Space",
		));
	}
	if space.node != run.node {
		return Err(denied(
			run.id,
			"the Scratch Space belongs to a different Node",
		));
	}
	Ok(space)
}

/// Allocate `task`'s Pod in `space`, each attempt in a transaction of its
/// own. An attempt that inherits a ready Checkpoint Tree rolls back and the
/// tree is prepared before the next one, with no transaction open (ADR 0255
/// §2c). A wait is recorded and returned as the error the caller reports.
/// `settings` are those of `space` as it was admitted; each attempt holds
/// `authority` and reads the Space again, since the Run can lose it and its
/// budget can change while a tree is prepared.
#[allow(clippy::too_many_arguments)] // Each argument is one placement input.
pub(in crate::apps::execution::repositories) async fn place(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	authority: &RunAuthority,
	policy: &ScratchOperatorPolicy,
	space: &ScratchSpace,
	tenant: &str,
	task: Uuid,
	image: &str,
	settings: &mut ExecutionPodSettings,
) -> NativeResult<TaskPlacement> {
	let mut attempts = task_pods::inherit::Attempts::default();
	loop {
		let prepared = attempts.prepared();
		let may_prepare = attempts.may_prepare();
		let attempt = async {
			let scope = TenancyScope::tenant(tenant)?;
			let checks = authority
				.preflight(outside, &store.control_pool, &scope)
				.await?;
			let mut placement_tx = store.control_pool.begin_with(outside, &scope).await?;
			placement_tx.origins = checks;
			let current = authority.hold(&mut placement_tx).await?;
			if current.id != space.id || current.wipe_generation != space.wipe_generation {
				return Err(PodFault::SpaceChangedBeforePlacement.into());
			}
			*settings = pod_settings(&current, tenant, policy, image)?;
			// The Runner sizes the Pod's requests from this; an existing Pod gets
			// the current policy even though only a new placement stores it.
			let effective =
				crate::apps::identity::repositories::execution_settings::task_pod_capacity(
					&mut **placement_tx,
					tenant,
					&policy.task_pods,
				)
				.await?;
			settings.task_reservation = effective.reservation;
			settings.task_capacity = Some(effective.capacity);
			let attempt = task_pods::place_for_tool(
				store,
				&mut placement_tx,
				tenant,
				space.id,
				task,
				settings,
				prepared,
			)
			.await;
			let wait = match attempt {
				Ok(Ok(binding)) => {
					placement_tx.commit().await?;
					return Ok(Attempt::Done(binding));
				}
				Ok(Err(PlacementWait::Prepare(preparation))) if may_prepare => {
					placement_tx.rollback().await?;
					return Ok(Attempt::Prepare(preparation));
				}
				Ok(Err(wait)) => wait,
				Err(error) => return abort_placement(placement_tx, space.id, error).await,
			};
			// A confirmed shortage belongs to the transaction that saw the
			// complete budget. A busy acquisition must leave no such record.
			let pressure = matches!(wait, PlacementWait::Budget | PlacementWait::Cluster(_));
			let checkpoint = wait.checkpoint().is_some();
			let pending = match capacity_wait_with_live(
				&mut placement_tx,
				tenant,
				space.id,
				task,
				settings,
				policy,
				wait,
				&std::collections::HashSet::new(),
			)
			.await
			{
				Ok(pending) => pending,
				Err(error) => return abort_placement(placement_tx, space.id, error).await,
			};
			placement_tx.commit().await?;
			// Reclamation can require another Space or an external snapshot.
			// The independent pass rediscovers committed waits after a crash.
			if pressure && matches!(pending, NativeError::TaskPodCapacityPending(_)) {
				task_pods::wait_release::notify();
			}
			// The copy or tree this Task waits for is captured and built by
			// loops that learn of the request only now it is committed.
			if checkpoint {
				task_pods::wake_checkpoint_work();
			}
			Err(pending)
		}
		.await;
		if let ControlFlow::Break(outcome) = attempts.settle(outside, store, attempt).await {
			return outcome;
		}
	}
}

/// Place `task`'s Pod in `space` for `allocate`, or find its placement without
/// one, and issue the Run's credential. Allocation can prepare an inherited
/// tree between attempts, so a caller that allocates holds no transaction
/// (ADR 0255 §4).
#[allow(clippy::too_many_arguments)] // Each argument is one placement input.
async fn context(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	policy: &ScratchOperatorPolicy,
	space: &ScratchSpace,
	tenant: &str,
	run: Uuid,
	task: Uuid,
	allocate: Option<&RunAuthority>,
	waiter: Waiter,
) -> NativeResult<(PodContext, TaskPlacement)> {
	let image = &store
		.capabilities
		.0
		.runner
		.as_ref()
		.ok_or_else(|| {
			NativeError::from(PodFault::RuntimeUnavailable {
				gap: RuntimeGap::NoRunnerImage,
			})
		})?
		.image;
	let mut settings = pod_settings(space, tenant, policy, image)?;
	let binding = if let Some(authority) = allocate {
		place(
			outside,
			store,
			authority,
			policy,
			space,
			tenant,
			task,
			image,
			&mut settings,
		)
		.await?
	} else {
		let mut tx = store
			.control_pool
			.begin_with(outside, &TenancyScope::tenant(tenant)?)
			.await?;
		let effective = crate::apps::identity::repositories::execution_settings::task_pod_capacity(
			&mut **tx,
			tenant,
			&policy.task_pods,
		)
		.await?;
		settings.task_reservation = effective.reservation;
		let binding = match waiter {
			// The worker settles commands that were sent before the Task ended.
			Waiter::Sweep => task_pods::answering(&mut **tx, space.id, task).await?,
			Waiter::Step => task_pods::existing(&mut **tx, space.id, task).await?,
		};
		tx.commit().await?;
		binding
	};
	// The requested capacity is used only to select a new placement. Compare
	// the placed settings on both dispatch and settlement.
	settings.task_capacity = None;
	settings.use_task_placement(&binding);
	// The outbox sends the Pod's `EnsurePod`; a command waits for the server
	// to see it Running in its prepared step (#1731), not here, where the
	// caller holds the Scratch Space.
	crate::apps::execution::repositories::task_pods::outbox::wake();
	let inline = store
		.control_pool
		.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			runs_duty_script(&mut **tx, tenant, task).await
		})
		.await?;
	let authority = ScratchAuthority::new(store.clone(), policy.clone());
	let credential = if inline {
		authority
			.inline_script_credential(outside, tenant, space.id, run)
			.await?
	} else {
		authority.credential(outside, tenant, space.id, run).await?
	};
	let runner = crate::apps::execution::repositories::task_pods::bound_runner(
		store,
		tenant,
		binding.clone(),
	)
	.await?;
	let endpoint = runner.endpoint.clone();
	let runtime: Arc<dyn ExecutionPodRuntime> = Arc::new(runner);
	use crate::apps::execution::repositories::outages::{Gate, PodGates};
	let pod = Gate::new(
		&store.pool,
		tenant,
		"Execution Pod",
		&[
			&endpoint,
			&settings.scratch_space_id,
			&task.to_string(),
			&space.wipe_generation.to_string(),
			&serde_json::to_string(&settings)?,
		],
		run,
	);
	let runner = Gate::new(&store.pool, tenant, "Runner", &[&endpoint], run);
	Ok((
		PodContext {
			admission: Some(Arc::new(PodGates {
				pod,
				runner,
				waiter,
			})),
			runtime,
			settings,
			credential: Some(EgressCredential(credential)),
			// Only the Agent Browser needs one; `browser_credential` adds it (#1822).
			browser_credential: String::new(),
		},
		binding,
	))
}

/// Phase 1 of reaching a Run's Task Pod (ADR 0255 §4), checked under the
/// caller's authority transaction: the Run is not revoked, and its starter
/// may use the Scratch Space bound to it, on this Node.
#[derive(Clone)]
pub(crate) struct Admitted {
	policy: ScratchOperatorPolicy,
	space: ScratchSpace,
	authority: RunAuthority,
	tenant: String,
	run: Uuid,
	task: Uuid,
}

impl std::fmt::Debug for Admitted {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Admitted")
			.field("space", &self.space.id)
			.field("run", &self.run)
			.field("task", &self.task)
			.finish_non_exhaustive()
	}
}

impl Admitted {
	/// Place for `authority` instead of the one phase 1 was checked under: the
	/// same Run, held by a worker for the Stint it is starting.
	pub(crate) fn held_by(self, authority: RunAuthority) -> Self {
		Self { authority, ..self }
	}

	/// Place for the worker that runs `run`, under the lease and the Stint it
	/// has now. A Run no worker leases has neither to check.
	async fn for_worker(self, access: &mut Access, run: &RunMetadata) -> NativeResult<Self> {
		let Some(token) = run.lease_owner else {
			return Ok(self);
		};
		let stint = open_stint(&mut **access.tx, run.id).await?;
		let authority = self.authority.clone().leased(token, stint);
		Ok(self.held_by(authority))
	}

	/// Phase 2: place the Task's Pod and issue the Run's credential. The
	/// calling task holds no transaction: inheriting a checkpoint's tree
	/// reads and stages blobs between placement attempts.
	pub(crate) async fn place(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
	) -> NativeResult<Placed> {
		crate::database::provider_io::require_no_transaction("Task Pod placement");
		let (context, binding) = context(
			outside,
			store,
			&self.policy,
			&self.space,
			&self.tenant,
			self.run,
			self.task,
			Some(&self.authority),
			Waiter::Step,
		)
		.await?;
		Ok(Placed {
			space: self.space.id,
			wipe_generation: self.space.wipe_generation,
			task: self.task,
			binding,
			context,
		})
	}
}

/// A Task Pod placed with no transaction open, for its caller to check once
/// it holds its authority again.
#[derive(Clone)]
pub(crate) struct Placed {
	space: Uuid,
	wipe_generation: i64,
	task: Uuid,
	binding: TaskPlacement,
	context: PodContext,
}

impl Placed {
	/// The placed Pod, for work that runs before phase 3.
	pub(crate) fn context(&self) -> &PodContext {
		&self.context
	}

	/// What was placed.
	pub(crate) fn placement(&self) -> &TaskPlacement {
		&self.binding
	}

	/// Phase 3, under the caller's re-entered authority, where `admitted` is
	/// phase 1 checked again: the Run still reaches the same Scratch Space at
	/// the same wipe generation, and its Task the same placement (Pod and
	/// Task generations, Layer, base and patches).
	async fn recheck(&self, access: &mut Access, admitted: &Admitted) -> Result<PodContext> {
		let changed = |what: &str| -> Error {
			PodFault::PlacementContextChanged { what: what.into() }.into()
		};
		if admitted.space.id != self.space || admitted.task != self.task {
			return Err(changed("the Run's Scratch Space"));
		}
		if admitted.space.wipe_generation != self.wipe_generation {
			return Err(changed("the Scratch Space's wipe generation"));
		}
		let current = match task_pods::existing(&mut **access.tx, self.space, self.task).await {
			Ok(current) => current,
			Err(NativeError::NotFound(_)) => return Err(changed("the Task's placement")),
			Err(error) => return Err(error.into()),
		};
		let same = current.fence == self.binding.fence
			&& current.scratch_space_id == self.binding.scratch_space_id
			&& current.layer_id == self.binding.layer_id
			&& current.base_manifest == self.binding.base_manifest
			&& current.patch == self.binding.patch
			&& current.inherited == self.binding.inherited;
		if !same {
			return Err(changed("the Task's placement"));
		}
		Ok(self.context.clone())
	}
}

/// Work a Scratch Space call runs with no transaction open (ADR 0255 §4).
/// The owner of the authority transaction releases it, runs the work, and
/// calls again with what the work returned.
pub(crate) enum OutsideWork {
	/// Place the Run's Task Pod.
	Place(Box<Admitted>),
	/// Read a saved Task Layer or the Space Base.
	Read(Box<task_pods::view::Read>),
	/// Read a Thread Attachment the Run may copy.
	Attachment(Box<AttachmentBytes>),
}

/// What [`OutsideWork`] returned, for the call made again.
#[derive(Clone)]
pub(crate) enum OutsideDone {
	Placed(Box<Placed>),
	Read(Box<task_pods::view::Drawn>),
	Attachment { digest: String, bytes: bytes::Bytes },
}

impl OutsideWork {
	pub(crate) async fn run(
		self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
	) -> NativeResult<OutsideDone> {
		match self {
			Self::Place(admitted) => Ok(OutsideDone::Placed(Box::new(
				admitted.place(outside, store).await?,
			))),
			Self::Read(read) => Ok(OutsideDone::Read(Box::new(read.run(outside, store).await?))),
			Self::Attachment(attachment) => Ok(OutsideDone::Attachment {
				digest: attachment.digest().to_owned(),
				bytes: attachment.read(store, outside).await?.into(),
			}),
		}
	}
}

impl std::fmt::Debug for OutsideWork {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Place(admitted) => f.debug_tuple("Place").field(admitted).finish(),
			Self::Read(read) => f.debug_tuple("Read").field(read).finish(),
			Self::Attachment(attachment) => f
				.debug_tuple("Attachment")
				.field(&attachment.digest())
				.finish(),
		}
	}
}

impl std::fmt::Display for OutsideWork {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Place(_) => "the Task Pod must be placed outside this transaction",
			Self::Read(_) => "the saved tree must be read outside this transaction",
			Self::Attachment(_) => "the attachment must be read outside this transaction",
		})
	}
}

impl std::error::Error for OutsideWork {}

/// Phase 1 under `access`. `None` when this Deployment has no Runner.
async fn admit(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	denied: fn(Uuid, &'static str) -> Error,
) -> Result<Option<Admitted>> {
	if store.capabilities.0.runner.is_none() {
		return Ok(None);
	}
	let policy = policy(store)?;
	let space = usable_space(access, run, denied).await?;
	Ok(Some(Admitted {
		policy,
		space,
		authority: RunAuthority::of(access, run),
		tenant: access.identity.tenant.clone(),
		run: run.id,
		task: run.task_id,
	}))
}

/// The Agent Browser credential for `run` in the Pod's Scratch Space. Empty when
/// none can be issued: browser tools then refuse and every other Pod use goes
/// on (ADR 0163).
pub(crate) async fn browser_credential(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	pod: &PodContext,
	run: Uuid,
) -> NativeResult<String> {
	let Ok(space) = pod.scratch_space_id().parse::<Uuid>() else {
		return Ok(String::new());
	};
	let Ok(policy) = policy(store) else {
		return Ok(String::new());
	};
	match ScratchAuthority::new(store.clone(), policy)
		.browser_credential(outside, tenant, space, run)
		.await
	{
		Ok(credential) => Ok(credential),
		// A transient refusal must let the browser retry with a credential.
		Err(error) if error.is_transient_database() => Err(error),
		Err(_) => Ok(String::new()),
	}
}

/// Who has a Run's Task Pod placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placer {
	/// The worker that leases the Run: each placement holds its lease.
	Worker,
	/// The server, for work that outlives the step that started it.
	Server,
}

/// Attempts of a call whose authority transactions end before the work it
/// hands back runs (ADR 0234, ADR 0255 §4). The caller writes the loop: each
/// attempt is one transaction, given what [`Self::placed`] holds.
#[derive(Default)]
pub(crate) struct Rounds {
	done: Option<OutsideDone>,
	rounds: usize,
}

impl Rounds {
	/// The most times one call runs work handed back to it.
	const LIMIT: usize = 3;

	/// What the work the last attempt handed back returned, for the next one.
	pub(crate) fn placed(&self) -> Option<&OutsideDone> {
		self.done.as_ref()
	}

	/// Take the result of an attempt whose transaction has ended. Work it
	/// handed back runs here, under `outside`; any other result ends the loop.
	pub(crate) async fn settle<T>(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		attempt: NativeResult<T>,
	) -> ControlFlow<NativeResult<T>> {
		match attempt {
			Err(NativeError::OutsideTransaction(work)) if self.rounds < Self::LIMIT => {
				self.rounds += 1;
				match work.into_work().run(outside, store).await {
					Ok(done) => {
						self.done = Some(done);
						ControlFlow::Continue(())
					}
					Err(error) => ControlFlow::Break(Err(error)),
				}
			}
			attempt => ControlFlow::Break(attempt),
		}
	}
}

/// The Pod a Run's tools reach, from the Scratch Space bound to the Run as it
/// is now, placed if it has none. None when this Deployment has no Runner.
///
/// Placement runs with no transaction open (ADR 0255 §4). Without `placed`
/// this is phase 1, ending in [`NativeError::OutsideTransaction`] for the
/// owner of `access` to place the Pod once its transaction has ended (see
/// [`Rounds`]); with what that placed, phase 3.
pub(crate) async fn tool_context(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	placed: Option<&OutsideDone>,
) -> Result<Option<PodContext>> {
	context_handed(store, access, run, Placer::Server, placed, space_refused).await
}

/// Phase 1 of [`tool_context`], for a caller that runs the phases itself.
pub(crate) async fn admit_tool(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
) -> Result<Option<Admitted>> {
	admit(store, access, run, space_refused).await
}

/// Phase 3 of [`tool_context`], for a caller that runs the phases itself:
/// phase 1 checked again under the re-entered `access`, then the placement.
pub(crate) async fn recheck_placed(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	placed: &Placed,
) -> Result<PodContext> {
	let again = admit(store, access, run, space_refused)
		.await?
		.ok_or_else(no_runner)?;
	placed.recheck(access, &again).await
}

/// [`tool_context`] under an authority inherited from a worker's lease, whose
/// owner releases the lease to place the Pod.
pub(crate) async fn context_under_lease(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	placed: Option<&OutsideDone>,
	denied: fn(Uuid, &'static str) -> Error,
) -> Result<Option<PodContext>> {
	context_handed(store, access, run, Placer::Worker, placed, denied).await
}

async fn context_handed(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	placer: Placer,
	placed: Option<&OutsideDone>,
	denied: fn(Uuid, &'static str) -> Error,
) -> Result<Option<PodContext>> {
	let Some(mut admitted) = admit(store, access, run, denied).await? else {
		return Ok(None);
	};
	if let Some(OutsideDone::Placed(placed)) = placed {
		return placed.recheck(access, &admitted).await.map(Some);
	}
	if placer == Placer::Worker {
		admitted = admitted.for_worker(access, run).await?;
	}
	Err(outside(OutsideWork::Place(Box::new(admitted))))
}

/// The Pod of a Task already placed, without placing one: a detached file
/// call keeps the Scratch Space membership stable through settlement.
pub(crate) async fn settle_file_context(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	denied: fn(Uuid, &'static str) -> Error,
) -> Result<Option<PodContext>> {
	let Some(admitted) = admit(store, access, run, denied).await? else {
		return Ok(None);
	};
	context_beside(
		"tool_pod_context",
		store,
		&admitted.policy,
		&admitted.space,
		&admitted.tenant,
		admitted.run,
		admitted.task,
	)
	.await
	.map(Some)
	.map_err(Into::into)
}

/// The [`context`] of a placed Pod, looked up while the caller's authority holds
/// the Space. It has a task root of its own, since the caller's is lent to that
/// authority, and its transactions keep to the bounds of
/// [`beside`](crate::database::native::beside), so they do not wait on what the
/// authority holds (ADR 0220, #1847).
async fn context_beside(
	site: &'static str,
	store: &Store,
	policy: &ScratchOperatorPolicy,
	space: &ScratchSpace,
	tenant: &str,
	run: Uuid,
	task: Uuid,
) -> NativeResult<PodContext> {
	let (store, policy) = (store.clone(), policy.clone());
	let (space, tenant) = (space.clone(), tenant.to_owned());
	let found = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(crate::database::native::beside(site, async move {
			context(
				outside,
				&store,
				&policy,
				&space,
				&tenant,
				run,
				task,
				None,
				Waiter::Step,
			)
			.await
		}))
	})
	.await
	.map_err(|error| NativeError::Conflict(error.to_string()))?;
	found.apply_refusal_note();
	Ok(found.value?.0)
}

fn outside(work: OutsideWork) -> Error {
	NativeError::OutsideTransaction(crate::error::HandedBack::new(work)).into()
}

fn no_runner() -> Error {
	PodFault::RuntimeUnavailable {
		gap: RuntimeGap::NoExecutionPods,
	}
	.into()
}

pub(crate) async fn recheck_attachment_space(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	pod: &PodContext,
) -> Result<()> {
	use crate::apps::execution::repositories::egress_credentials;

	let current = settle_file_context(store, access, run, space_refused)
		.await?
		.ok_or(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	if pod.scratch_space_id() != current.scratch_space_id() {
		return Err(aidash_application::Error::Conflict(
			"Task Scratch Space changed".into(),
		));
	}
	// A replacement Pod can serve the same Scratch Space. Publish only the
	// bytes or Goal evidence read under the current placement and authority.
	// Another server process, or this one after a long idle, holds a different
	// secret. Recheck the original credential against its durable Run and
	// Space binding (#1466).
	let token = pod.credential.as_ref().ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let owner = egress_credentials::lookup_in(&mut access.tx, &token.0)
		.await
		.map_err(|error| match error {
			NativeError::Unauthorized => {
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
			}
			other => other.into(),
		})?;
	if !matches!(
		owner.kind.as_str(),
		egress_credentials::RUN
			| crate::apps::execution::repositories::tools::script::INLINE_SCRIPT
	) || owner.tenant != access.identity.tenant
		|| owner.run_id() != Some(run.id)
		|| owner.owner_id != run.id
		|| owner
			.space_id()
			.is_none_or(|space| space.to_string() != current.scratch_space_id())
		|| pod.settings != current.settings
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	match (
		pod.runtime.execution_fence(),
		current.runtime.execution_fence(),
	) {
		(read, now) if read == now => Ok(()),
		// The Task's Pod was replaced, which advances its Task generation too
		// (ADR 0181). The worker tries the step again and reads the replacement;
		// a Conflict would fail the Run and Forbidden would pause it as if its
		// grant were gone (#1719).
		(Some(read), Some(now)) if read.task_id == now.task_id => Err(Error::Unavailable(
			"the Task Pod was replaced while a file was read".into(),
		)),
		_ => Err(Error::ForbiddenBecause(
			aidash_domain::forbidden::ForbiddenReason::ReadRecheckFailed,
		)),
	}
}

/// The running Pod of another Task in the Run's Scratch Space, to read its Task
/// Layer in place (#1384 decision 3). Nothing is placed: `target` must hold a
/// Pod already. The caller has checked that the Run may read `target`'s Card.
pub(crate) async fn inspection_context(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	target: Uuid,
) -> Result<PodContext> {
	let policy = policy(store)?;
	let mut services = scratch::NativeScratchServices { policy: &policy };
	let (space_id, starter) = services.run_binding_metadata(access, run).await?;
	let tenant = access.identity.tenant.clone();
	let space = scratch::hold_for_use(&mut **access.tx, &tenant, space_id)
		.await?
		.ok_or_else(|| NativeError::NotFound("Scratch Space".into()))?;
	if !space.may_use(&starter) || space.node != run.node {
		return Err(
			NativeError::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible).into(),
		);
	}
	context_beside(
		"inspection_pod_context",
		store,
		&policy,
		&space,
		&tenant,
		run.id,
		target,
	)
	.await
	.map_err(Into::into)
}

/// The Run's Task selects the Duty directory when a Duty started it.
pub(crate) async fn working_directory(
	access: &mut Access,
	run: &RunMetadata,
) -> NativeResult<String> {
	let duty = if run.is_local(&access.node_id) {
		let sql = Query::select()
			.column(Alias::new("started_by_duty"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.clone()))
			.and_where(Expr::col("id").eq(Expr::value(run.task_id)))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query_scalar::<Option<Uuid>>(&sql)
			.scalar_optional(&mut **access.tx)
			.await?
			.flatten()
	} else {
		None
	};
	Ok(aidash_domain::scratch::working_directory(
		run.thread_id,
		duty,
	))
}

/// The Scratch Space a Run's tools read and its wipe generation, once the Run
/// may use it as it may to have its Pod placed there. `None` when this
/// Deployment has no Runner.
pub(crate) async fn readable_space(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	denied: fn(Uuid, &'static str) -> Error,
) -> Result<Option<(Uuid, i64)>> {
	Ok(admit(store, access, run, denied)
		.await?
		.map(|admitted| (admitted.space.id, admitted.space.wipe_generation)))
}

/// Stop a Live preview, a Background process of its Run in the Execution Pod.
/// Returns whether the Runner confirmed the stop; a failed stop request is an
/// error so callers can tell it from an unconfirmed stop (#781).
pub(crate) async fn stop_preview(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	preview: Uuid,
) -> NativeResult<bool> {
	let runner = crate::bootstrap::operation_runner(store)?;
	aidash_application::capabilities::pod::previews::stop(outside, &runner, preview)
		.await
		.map_err(NativeError::from)?;
	Ok(true)
}

/// Active Pod operations one sweep looks at.
const SCAN_BATCH: usize = 16;

/// Where the last sweep stopped. A sweep writes only rows that changed, so
/// ordering by `updated_at` let 16 quiet long-running commands take every
/// slot and starve new ones. Sweeps instead walk the active rows in id order
/// from here and wrap around, so each row is seen within a few sweeps.
static SCAN_AFTER: std::sync::Mutex<Option<Uuid>> = std::sync::Mutex::new(None);

/// The next `SCAN_BATCH` active Pod operations after `after` in id order.
async fn scan_after(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	after: Option<Uuid>,
) -> NativeResult<Vec<Uuid>> {
	let cancelled_runs = Query::select()
		.column("id")
		.from_as("task_executions", "run")
		.and_where(Expr::col(("run", "tenant")).equals(("core_operations", "tenant")))
		.and_where(
			Condition::any()
				.add(Expr::col(("run", "phase")).eq("CANCELLED"))
				.add(Expr::col(("run", "control")).eq("CANCELLED")),
		)
		.to_owned();
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("core_operations"))
		.and_where(
			Condition::any()
				.add(Expr::col("state").is_in(OperationState::ACTIVE.map(OperationState::as_str)))
				.add(
					Condition::all()
						.add(Expr::cust("result->>'left_running' IS NOT NULL"))
						.add(Expr::cust(
							"result->>'run_stop_confirmed' IS DISTINCT FROM 'true'",
						))
						.add(Expr::cust(
							"result->>'background_retired' IS DISTINCT FROM 'true'",
						))
						.add(Expr::col("run_id").in_subquery(cancelled_runs)),
				),
		)
		.and_where(Expr::cust(POD_ROWS))
		.order_by(Alias::new("id"), Order::Asc)
		.limit(SCAN_BATCH as u64);
	if let Some(after) = after {
		query.and_where(Expr::col(Alias::new("id")).gt(Expr::value(after)));
	}
	crate::database::native::query_scalar(&query.to_string(PostgresQueryBuilder))
		.scalar_all(store.pool.in_scope_with(outside, &MAINTENANCE))
		.await
}

/// One sweep's batch: the rows after the cursor, wrapping to the start of the
/// id order when fewer remain.
pub(crate) async fn next_batch(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> NativeResult<Vec<Uuid>> {
	let after = *SCAN_AFTER
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner());
	let mut ids = scan_after(outside, store, after).await?;
	if ids.len() < SCAN_BATCH && after.is_some() {
		for id in scan_after(outside, store, None).await? {
			if ids.len() == SCAN_BATCH {
				break;
			}
			if !ids.contains(&id) {
				ids.push(id);
			}
		}
	}
	*SCAN_AFTER
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner()) = if ids.len() == SCAN_BATCH {
		ids.last().copied()
	} else {
		None
	};
	Ok(ids)
}

/// Serialize cancellation and revocation with publication of the send
/// intent. A busy Run remains eligible on the next reconciliation pass.
async fn active_command_run(
	tx: &mut dyn TransactionExecutor,
	op: &PodOperation,
) -> NativeResult<bool> {
	// Before the Run row, as `RunAuthority::hold` takes them.
	hold_unrevoked(&mut *tx, op.run_id).await?;
	let active = lock_order::scalar_optional::<Uuid>(
		tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(op.run_id)],
		LockMode::NoKeyUpdate,
		Some(NonBlocking::SkipLocked),
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(op.run_id)))
			.and_where(Expr::col("tenant").eq(op.tenant.clone()))
			.and_where(Expr::col("control").eq("ACTIVE"))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.to_owned(),
	)
	.await?;
	Ok(active.is_some() && !run_revoked(tx, &op.tenant, op.run_id).await?)
}

#[async_trait]
impl PodOperationRepository for Repository<'_> {
	async fn pending(&self, outside: &mut aidash_application::OutsideTx) -> Result<Vec<Uuid>> {
		Ok(next_batch(outside, self.store).await?)
	}

	async fn load(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<PodOperation> {
		let operation: Operation = crate::database::native::query_as(
			&crate::apps::execution::capabilities::services::sessions::select("core_operations")
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::cust(POD_ROWS))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(self.store.pool.in_scope_with(outside, &MAINTENANCE))
		.await?
		.ok_or_else(|| NativeError::NotFound("operation unavailable".into()))?;
		let status: Option<(String, String)> = crate::database::native::query_as(
			&Query::select()
				.columns(["phase", "control"])
				.from(Alias::new("task_executions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(operation.run_id)))
				.and_where(
					Expr::col(Alias::new("tenant")).eq(Expr::value(operation.tenant.clone())),
				)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["phase", "control"])
		.fetch_optional(self.store.pool.in_scope_with(outside, &MAINTENANCE))
		.await?;
		Ok(PodOperation {
			generation: operation.generation,
			id: operation.id,
			tenant: operation.tenant,
			run_id: operation.run_id,
			kind: operation.kind,
			state: operation.state,
			input: operation.input,
			result: operation.result,
			run_cancelled: status
				.as_ref()
				.is_some_and(|(phase, control)| phase == "CANCELLED" || control == "CANCELLED"),
			run_finished: status.as_ref().is_none_or(|(phase, _)| {
				matches!(phase.as_str(), "COMPLETED" | "FAILED" | "CANCELLED")
			}),
			admission_disabled: !self.store.capabilities.0.admission,
		})
	}

	async fn placement_ready(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: &PodOperation,
	) -> Result<bool> {
		Ok(placement::command_ready(outside, self.store, operation).await?)
	}

	async fn defer_placement(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: &PodOperation,
		space: Uuid,
	) -> Result<()> {
		placement::defer_command(outside, self.store, operation, space).await?;
		Ok(())
	}

	async fn context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: &PodOperation,
	) -> Result<PodContext> {
		if operation.state == OperationState::Prepared
			&& (operation.result.get("placement_wait").is_some()
				|| operation.result.get("placement_recheck").is_some())
		{
			self.resume_command(outside, operation, None).await?;
		}
		let policy = policy(self.store)?;
		// A Thread never changes its Scratch Space (#697), and a deleted one
		// fails `scratch::read`, so the recorded id stays the Run's space.
		let space_id: Uuid = operation.input["scratch_space_id"]
			.as_str()
			.and_then(|id| id.parse().ok())
			.ok_or(NativeError::Internal(
				"an operation has no readable Scratch Space id".into(),
			))?;
		let scope = TenancyScope::tenant(&operation.tenant)?;
		let (task, space) = self
			.store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				if run_revoked(&mut **tx, &operation.tenant, operation.run_id).await? {
					return Err(NativeError::ForbiddenBecause(
						aidash_domain::ForbiddenReason::AuthorityChanged,
					));
				}
				let task = crate::database::native::query_scalar::<Uuid>(
					&Query::select()
						.column("task_id")
						.from("task_executions")
						.and_where(Expr::col("tenant").eq(operation.tenant.clone()))
						.and_where(Expr::col("id").eq(Expr::value(operation.run_id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?
				.ok_or(NativeError::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
				let space = scratch::hold_for_use(&mut **tx, &operation.tenant, space_id)
					.await?
					.ok_or_else(|| NativeError::NotFound("Scratch Space".into()))?;
				Ok((task, space))
			})
			.await?;
		let defer_for_storage = !operation.run_finished
			&& !operation.run_cancelled
			&& !operation.admission_disabled
			&& (operation.state == OperationState::Prepared
				|| aidash_application::capabilities::pod::is_pre_dispatch_refused(operation));
		if defer_for_storage {
			require_writable_storage(outside, self.store, &operation.tenant, task).await?;
		}
		if operation.state == OperationState::Prepared {
			// This background attempt has released its read transaction.
			task_pods::cluster::largest_free_bytes(outside, self.store).await;
		}
		let authority = if operation.state == OperationState::Prepared {
			Some(self.saved_authority(outside, operation).await?)
		} else {
			None
		};
		let (result, _) = context(
			outside,
			self.store,
			&policy,
			&space,
			&operation.tenant,
			operation.run_id,
			task,
			authority.as_ref(),
			Waiter::Sweep,
		)
		.await?;
		Ok(result)
	}

	async fn background_after_context_lost(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: &PodOperation,
	) -> Result<Option<CommandResult>> {
		let runner = crate::bootstrap::operation_runner(self.store)?;
		let op_id = operation.id.to_string();
		match runner.result(outside, &op_id).await {
			Ok(reply) => Ok(Some(reply)),
			Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::CommandNotFound,
				..
			}) => Ok(None),
			Err(error) => Err(aidash_application::capabilities::pod::tool_error(error)),
		}
	}

	async fn save_attempt(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: &PodOperation,
		state: OperationState,
		result: &Value,
	) -> Result<bool> {
		if operation.state == OperationState::Prepared && state == OperationState::Submitted {
			let wait = placement::command_wait(&operation.result)?;
			if let Some(ticket) = placement::command_ticket(&operation.result, wait.as_ref())? {
				// Ensure and Running observations happen outside Access. Repeat
				// the proof through publication of the exact send intent.
				let saved = self
					.resume_command(outside, operation, Some((result, ticket)))
					.await?;
				if saved && let Some(wait) = &wait {
					placement::recovered(wait);
				}
				return Ok(saved);
			}
		}
		self.save_pod(
			outside,
			operation.id,
			operation.state,
			state,
			result,
			(operation.state == OperationState::Prepared).then_some(operation),
		)
		.await
	}

	async fn save(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		expected: OperationState,
		state: OperationState,
		result: &Value,
	) -> Result<bool> {
		self.save_pod(outside, id, expected, state, result, None)
			.await
	}
}

impl Repository<'_> {
	/// The authority that admitted a prepared command. Its Pod can be placed
	/// long after that, so the placement holds it again.
	async fn saved_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
		op: &PodOperation,
	) -> NativeResult<RunAuthority> {
		use aidash_application::ports::capabilities::reconciliation::OperationReconciliationRepository as _;
		let snapshot = self.snapshot(outside, op.id).await?;
		let run = self
			.store
			.run(
				outside,
				&TenancyScope::tenant(&snapshot.tenant)?,
				snapshot.run_id,
			)
			.await?
			.metadata();
		Ok(RunAuthority {
			identity: SubjectIdentity {
				http_session: None,
				credential_id: snapshot.credential_id,
				tenant: snapshot.tenant,
				subject: snapshot.principal,
			},
			subjects: serde_json::from_value(snapshot.subjects)?,
			deployment: self.store.deployment.as_str().to_owned(),
			run,
			// The command outlived the step that prepared it.
			lease: None,
		})
	}

	/// A parked command outlived its original permission check. Rebuild the
	/// operation identity and check the Run, Binding, remote Tool list, and
	/// the current Space membership. No transaction spans placement or ensure.
	async fn resume_command(
		&self,
		outside: &mut aidash_application::OutsideTx,
		op: &PodOperation,
		intent: Option<(&Value, Uuid)>,
	) -> NativeResult<bool> {
		use aidash_application::ports::capabilities::reconciliation::OperationReconciliationRepository as _;
		let snapshot = self.snapshot(outside, op.id).await?;
		if snapshot.tenant != op.tenant
			|| snapshot.run_id != op.run_id
			|| snapshot.generation != op.generation
			|| snapshot.kind != op.kind
			|| snapshot.input != op.input
			|| snapshot.state != OperationState::Prepared
			|| snapshot.result != op.result
		{
			return Err(NativeError::Conflict("stale prepared command".into()));
		}
		let identity = SubjectIdentity {
			http_session: None,
			credential_id: snapshot.credential_id,
			tenant: snapshot.tenant,
			subject: snapshot.principal,
		};
		Access::scoped_saved(outside, self.store, &identity, async |access| {
			access.subjects = serde_json::from_value(snapshot.subjects)?;
			let mut check = access.rechecking(op.run_id);
			let run = check.run_for_action(op.run_id).await?;
			// Before the Scratch Space, as `RunAuthority::hold` takes them.
			hold_unrevoked(&mut **check.tx, op.run_id).await?;
			if super::remote_tools::withdrawn(check.tx.as_mut(), run.id, &op.kind).await?
				|| run_revoked(&mut **check.tx, &op.tenant, op.run_id).await?
			{
				return Err(NativeError::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			let policy = policy(self.store)?;
			let mut services = scratch::NativeScratchServices { policy: &policy };
			let (space, starter) = services
				.run_binding_metadata(&mut check, &run.metadata())
				.await?;
			let current = scratch::hold_for_use(&mut **check.tx, &op.tenant, space)
				.await?
				.ok_or(NativeError::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			if !current.may_use(&starter)
				|| current.node != run.node
				|| op.input["scratch_space_id"] != space.to_string()
			{
				return Err(NativeError::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let Some((result, ticket)) = intent else {
				return Ok(true);
			};
			// Runner ensure can outlive the Task's placement. Re-read the
			// generation without taking a Space lock. The Runner still fences
			// a generation change after publication.
			if let Some(expected) = result.get("execution_fence") {
				let current = crate::apps::execution::repositories::task_pods::existing(
					&mut **check.tx,
					space,
					run.task_id,
				)
				.await?;
				if serde_json::to_value(current.fence)? != *expected {
					return Ok(false);
				}
			}
			if !active_command_run(check.tx.as_mut(), op).await? {
				return Ok(false);
			}
			// The first admission ended before the context and Runner calls. An
			// older Run may have become eligible since, so take the shared
			// boundary again in the transaction that records the send intent.
			if let Some(wait) = placement::command_wait(&op.result)? {
				let now = placement::clock(check.tx.as_mut()).await?;
				if !placement::admit(check.tx.as_mut(), op.id, true, wait.space, now).await? {
					return Ok(false);
				}
			}
			crate::database::native::query(
				&Query::select()
					.expr(crate::database::scope::set_config(
						"aidash.placement_ticket",
						ticket.to_string(),
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **check.tx)
			.await?;
			let changed = crate::database::native::query(
				&Query::update()
					.table("core_operations")
					.value(
						Alias::new("state"),
						OperationState::Prepared
							.next(OperationEvent::Dispatch)?
							.state
							.as_str(),
					)
					.value(Alias::new("result"), result.clone())
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.cond_where(placement::command_identity(op))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **check.tx)
			.await?;
			Ok(changed.rows_affected() == 1)
		})
		.await
	}

	async fn save_pod(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		expected: OperationState,
		state: OperationState,
		result: &Value,
		observed: Option<&PodOperation>,
	) -> Result<bool> {
		let outcome = self
			.store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				// Concurrent submit/reconcile workers may observe the same queued command.
				// Keep the first refusal and emit one observation on the first actual receipt.
				if let Some(op) = observed
					&& state == OperationState::Submitted
					&& !active_command_run(tx.as_mut(), op).await?
				{
					return Ok(None);
				}
				let mut prior_query = Query::select();
				prior_query
					.column(Alias::new("result"))
					.from(Alias::new("core_operations"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("state").eq(expected.as_str()))
					.and_where(Expr::cust(POD_ROWS));
				// An empty `Condition::all()` renders as `AND  AND` (#1821), so the
				// identity is added only when a caller attests to one.
				if let Some(op) = observed {
					prior_query.cond_where(placement::command_identity(op));
				}
				let prior: Option<Value> = lock_order::scalar_optional(
					&mut **tx,
					LockResource::CoreOperations,
					vec![LockKey::Uuid(id)],
					LockMode::NoKeyUpdate,
					None,
					prior_query,
				)
				.await?;
				let Some(prior) = prior else {
					return Ok(None);
				};
				// Only this mark is still added to an ended result. The rest can have
				// been erased since the caller read it.
				let mut marked = prior.clone();
				let result = if expected.active() {
					result
				} else {
					if let Some(confirmed) = result.get("run_stop_confirmed") {
						marked["run_stop_confirmed"] = confirmed.clone();
					}
					&marked
				};
				let state =
					if state == OperationState::Prepared && expected == OperationState::Submitted {
						// Only a first-send refusal can return this writer to placement. The
						// committed intent must still be the same, with no subsequent receipt.
						if prior["dispatch_pending"] != true || prior["pod_status"].is_string() {
							return Ok(None);
						}
						expected.next(OperationEvent::PlacementRefused)?.state
					} else {
						expected.observed(state, false)?
					};
				if state == OperationState::Prepared && prior["pod_status"].is_string() {
					return Ok(None);
				}
				// A stale send must not restore `dispatch_pending`. A receipt is marked by
				// `pod_status`. A send whose outcome is unknown clears the flag without a
				// receipt, so the next pass polls before it sends again. Submission
				// already sets `runner_acknowledged`, so the first queue refusal, written
				// while the flag is still set, is kept.
				if result["dispatch_pending"] == true
					&& (prior["pod_status"].is_string()
						|| (prior["dispatch_pending"] != true
							&& prior["runner_acknowledged"] == true))
				{
					return Ok(None);
				}
				// A late refusal may update a pending dispatch. Once the durable
				// pending flag has cleared, the same refusal cannot re-arm it.
				if expected == OperationState::Submitted
					&& result["dispatch_pending"] == true
					&& prior["dispatch_pending"] != true
				{
					return Ok(None);
				}
				let mut result = result.clone();
				let prior_wait = placement::command_wait(&prior)?;
				let prior_ticket = placement::command_ticket(&prior, prior_wait.as_ref())?;
				if prior_ticket.is_some() && observed.is_none() {
					// The caller cannot attest to this generation or ticket.
					return Ok(None);
				}
				if let Some(prior_ticket) = prior_ticket {
					if let Some(ticket) = result.get("placement_wait")
						&& ticket != &prior["placement_wait"]
					{
						return Ok(None);
					}
					crate::database::native::query(
						&Query::select()
							.expr(crate::database::scope::set_config(
								"aidash.placement_ticket",
								prior_ticket.to_string(),
							))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?;
					let fields = result.as_object_mut().ok_or_else(|| {
						NativeError::Conflict("prepared command result must be an object".into())
					})?;
					fields.remove("placement_wait");
					if state == OperationState::Prepared {
						fields.insert(
							"placement_recheck".into(),
							Value::String(prior_ticket.to_string()),
						);
					} else {
						fields.remove("placement_recheck");
					}
					if fields.get("waiting_reason").and_then(Value::as_str)
						== Some(placement::REASON)
					{
						fields.remove("waiting_reason");
					}
				}
				if state == OperationState::Uncertain && result["dispatch_pending"] == true {
					// Losing the placement ends the original dispatch. Keep the intent
					// through the receipt checks above, then retire its retry markers.
					if prior["dispatch_pending"] != true
						|| prior["execution_fence"] != result["execution_fence"]
					{
						return Ok(None);
					}
					let object = result
						.as_object_mut()
						.expect("dispatch intent is an object");
					object.remove("dispatch_pending");
					object.remove("pod_admission_pending");
					object.remove("waiting_reason");
					object.insert("effects_may_have_occurred".into(), Value::Bool(true));
					object.insert("termination_confirmed".into(), Value::Bool(false));
				} else if result["dispatch_pending"] == true && prior["runner_acknowledged"] == true
				{
					// The dispatch intent already exists. Update only pre-dispatch
					// metadata while the row is still pending, preserving any receipt.
					if expected != OperationState::Submitted
						|| state != expected
						|| prior["dispatch_pending"] != true
					{
						return Ok(None);
					}
					let proposed = result;
					result = prior.clone();
					for field in ["admission_wait_since", "pod_admission_pending"] {
						if let Some(value) = proposed.get(field) {
							result[field] = value.clone();
						}
					}
				}
				if let Some(since) = prior["admission_wait_since"].as_f64() {
					result["admission_wait_since"] = serde_json::json!(since);
				}
				let admitted = matches!(
					result["pod_status"].as_str(),
					Some("queued" | "running" | "completed" | "timed_out" | "stopped")
				) && !prior["pod_status"].is_string();
				let seconds = admitted.then(|| {
					result["admission_wait_since"]
						.as_f64()
						.map_or(0.0, |since| {
							(chrono::Utc::now().timestamp_millis() as f64 / 1000.0 - since).max(0.0)
						})
				});
				let run: Option<Uuid> = crate::database::native::query_scalar(
					&Query::update()
						.table(Alias::new("core_operations"))
						.value(Alias::new("state"), state.as_str())
						.value(Alias::new("result"), result.clone())
						.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
						.and_where(
							Expr::col(Alias::new("state")).eq(Expr::value(expected.as_str())),
						)
						.and_where(Expr::cust(POD_ROWS))
						.returning([Alias::new("run_id")])
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?;
				if let Some(run) = run
					&& let Some(notice) = result.get("background_exit")
				{
					crate::apps::execution::models::RunInput::admit_background_exit(
						&mut **tx,
						self.store.deployment.as_ref(),
						run,
						id,
						notice,
					)
					.await?;
				}
				Ok(Some((run, prior_wait, admitted, seconds, result)))
			})
			.await?;
		let Some((run, prior_wait, admitted, seconds, result)) = outcome else {
			return Ok(false);
		};
		if run.is_some()
			&& let Some(wait) = &prior_wait
		{
			placement::recovered(wait);
		}
		if run.is_some() && result["pod_admission_pending"] == true {
			crate::apps::execution::repositories::task_pods::wait_release::notify();
		}
		if let Some(run_id) = run
			&& admitted
		{
			self.store
				.pool
				.scoped_with(outside, &MAINTENANCE, async |clear_tx| {
					if let Some(task_id) = crate::database::native::query_scalar::<Uuid>(
						&Query::select()
							.column("task_id")
							.from("task_executions")
							.and_where(Expr::col("id").eq(Expr::value(run_id)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **clear_tx)
					.await?
					{
						crate::apps::execution::repositories::task_pods::waits::clear_placement_wait(
									clear_tx,
									task_id,
								)
								.await?;
					}
					Ok(())
				})
				.await?;
		}
		if run.is_some()
			&& let Some(seconds) = seconds
		{
			metrics::histogram!("aidash_command_admission_wait_seconds").record(seconds);
		}
		Ok(run.is_some())
	}
}

/// Return pending hold details when writes to `task`'s Task Layer are on hold.
async fn storage_write_hold(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	task: Uuid,
) -> NativeResult<Option<aidash_application::CapacityPending>> {
	let Some(reason) =
		crate::apps::execution::repositories::task_pods::storage::write_hold(tx, tenant, task)
			.await?
	else {
		return Ok(None);
	};
	let waited_seconds =
		crate::apps::execution::repositories::task_pods::waits::storage_wait(tx, task)
			.await?
			.map(|wait| {
				(chrono::Utc::now() - wait.since)
					.to_std()
					.unwrap_or_default()
					.as_secs()
			})
			.unwrap_or(0);
	Ok(Some(aidash_application::CapacityPending {
		reason,
		waited_seconds,
	}))
}

/// Defer new writers when `task`'s Task Layer storage writes are held, while
/// keeping wait/reason state updated and notifying the Conductor past deadline.
pub(crate) async fn require_writable_storage(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	task: Uuid,
) -> NativeResult<()> {
	let pending = store
		.control_pool
		.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			storage_write_hold(tx, tenant, task).await
		})
		.await?;
	let Some(pending) = pending else {
		return Ok(());
	};
	if let Ok(settings) = policy(store)
		&& pending.waited_seconds >= settings.task_pods.capacity_wait().as_secs()
	{
		let space = {
			let mut tx = store
				.control_pool
				.begin_with(outside, &TenancyScope::tenant(tenant)?)
				.await?;
			let space = crate::database::native::query_scalar::<Uuid>(
				&Query::select()
					.column("scratch_space_id")
					.from("execution_task_layers")
					.and_where(Expr::col("task_id").eq(Expr::value(task)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?;
			tx.commit().await?;
			space.unwrap_or_else(Uuid::nil)
		};
		crate::apps::execution::repositories::task_pods::wait_release::notify_unresolvable(
			outside,
			store,
			tenant,
			space,
			task,
			&std::collections::HashSet::new(),
			true,
		)
		.await?;
	}
	Err(NativeError::TaskPodCapacityPending(pending))
}

/// Return whether writes to `run`'s Task Layer are on hold, for a tool whose own
/// transaction is open.
pub(crate) async fn run_storage_write_hold(
	store: &Store,
	tenant: &str,
	run: &RunMetadata,
) -> Result<Option<aidash_application::CapacityPending>> {
	store
		.control_pool
		.scoped_beside(
			"storage_write_hold",
			&TenancyScope::tenant(tenant)?,
			async |tx| storage_write_hold(tx, tenant, run.task_id).await,
		)
		.await
		.map_err(Into::into)
}

/// Defer new writers on `task`'s Task Layer when storage writes are held, typed
/// for `aidash_application`.
pub(crate) async fn require_app_writable_storage(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	task: Uuid,
) -> Result<()> {
	require_writable_storage(outside, store, tenant, task)
		.await
		.map_err(Into::into)
}

/// Whether `task` ran a Stint or a command, so a fresh Task could repeat work
/// (ADR 0210). A missing volume says nothing about it: every Pod takes its
/// volume along when it ends, even one that never started (ADR 0278).
async fn work_begun(
	tx: &mut crate::database::native::Transaction,
	task: Uuid,
) -> NativeResult<bool> {
	let has_layer_work = crate::database::native::query(
		&Query::select()
			.column("id")
			.from("execution_task_layers")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.cond_where(
				Condition::any()
					.add(Expr::col("last_stint_id").is_not_null())
					.add(Expr::col("retained_version_id").is_not_null())
					.add(Expr::col("result_version_id").is_not_null()),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?
	.is_some();
	if has_layer_work {
		return Ok(true);
	}
	let has_command = crate::database::native::query(
		&Query::select()
			.column(("core_operations", "id"))
			.from("core_operations")
			.join(
				JoinType::InnerJoin,
				"task_executions",
				Expr::col(("task_executions", "id")).equals(("core_operations", "run_id")),
			)
			.and_where(Expr::col(("task_executions", "task_id")).eq(Expr::value(task)))
			.cond_where(
				Condition::any()
					.add(
						Expr::col(("core_operations", "state")).is_in(
							[
								OperationState::Running,
								OperationState::Completed,
								OperationState::Failed,
								OperationState::Cancelled,
								OperationState::Uncertain,
							]
							.map(OperationState::as_str),
						),
					)
					.add(
						Expr::col(("core_operations", "result"))
							.binary(
								reinhardt::query::BinOper::PgOperator(
									reinhardt::query::types::PgBinOper::JsonGetByIndex,
								),
								Expr::value("runner_acknowledged"),
							)
							.eq(Expr::value(serde_json::json!(true))),
					),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?
	.is_some();
	Ok(has_command)
}

/// Record why `task` waits for room for its Task Pod and say so; once it has
/// waited longer than the Deployment allows, end the tool call instead
/// (#1384 decisions 10 and 11). The Run goes on, and a later call waits
/// afresh.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn capacity_wait_with_live(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings,
	policy: &ScratchOperatorPolicy,
	wait: PlacementWait,
	live_blocked: &std::collections::HashSet<Uuid>,
) -> NativeResult<NativeError> {
	use crate::apps::execution::repositories::task_pods::waits::{self, WaitKind};
	let (kind, cluster, pinned) = match wait {
		PlacementWait::Budget => (WaitKind::Budget, None, None),
		PlacementWait::Cluster(reason) => (WaitKind::Cluster, Some(reason), None),
		PlacementWait::Checkpoint(pinned) => (WaitKind::Checkpoint, None, pinned),
		// Files the caller could not prepare again: the Task waits like any
		// other, on the checkpoint they come from when they have one.
		PlacementWait::Prepare(preparation) => {
			(WaitKind::Checkpoint, None, preparation.checkpoint())
		}
	};
	let wait = if kind == WaitKind::Checkpoint {
		waits::record_checkpoint(tx, tenant, task, pinned).await?
	} else {
		waits::record_with_live(
			tx,
			tenant,
			space,
			task,
			settings,
			cluster,
			kind,
			live_blocked,
		)
		.await?
	};
	let waited = (chrono::Utc::now() - wait.since)
		.to_std()
		.unwrap_or_default();
	let limit = policy.task_pods.capacity_wait();
	// A pinned checkpoint that is still being captured or built is progress,
	// not a shortage: its waiter is not bounced (ADR 0255 §3c). The wait's
	// clock restarted when it became a checkpoint wait, so the deadline
	// applies afresh once that checkpoint stops.
	let progressing = pinned.is_some() && waits::checkpoint_progressing(tx, task).await?;
	if waited >= limit && !progressing {
		let keep_alive =
			waits::storage_wait(tx, task).await?.is_some() || work_begun(tx, task).await?;
		if keep_alive {
			// Initial placement returns Queue items on deadline, but once work
			// has begun (or storage is held) keep the Task, conversation, and
			// Layer intact without returning to the Work Queue.
			return Ok(NativeError::TaskPodCapacityPending(
				aidash_application::CapacityPending {
					reason: wait.reason,
					waited_seconds: waited.as_secs(),
				},
			));
		}
		// The allocation still holds the Space and every Pod in its budget.
		// Only a placed Task can be stuck provisioning.
		if kind == WaitKind::Budget {
			task_pods::retire_provisioning(tx, space, task).await?;
		}
		// A Work Queue item gets the same deadline as a single Task (#1503
		// decision 11). Its Task is released to the queue as "capacity": the
		// completion that follows takes the marker and neither counts an
		// attempt nor reaches the circuit breaker.
		if let Some(item) =
			crate::apps::execution::repositories::work_queue_signals::queue_item_root(tx, task)
				.await?
		{
			waits::mark_returned(tx, tenant, task, item, &wait).await?;
			return Ok(NativeError::Conflict(format!(
				"TASK_CAPACITY_EXHAUSTED: waited {} minutes for room for this Task's Pod. The item returns to its Work Queue as capacity. {}",
				limit.as_secs() / 60,
				wait.reason
			)));
		}
		waits::clear_placement_wait(tx, task).await?;
		return Ok(NativeError::Conflict(format!(
			"TASK_CAPACITY_EXHAUSTED: waited {} minutes for room for this Task's Pod. {} Ask the Conductor or a person to free room, or try again later.",
			limit.as_secs() / 60,
			wait.reason
		)));
	}
	Ok(NativeError::TaskPodCapacityPending(
		aidash_application::CapacityPending {
			reason: wait.reason,
			waited_seconds: waited.as_secs(),
		},
	))
}

#[cfg(test)]
mod tests {
	#[test]
	fn pod_rows_are_selected_by_their_recorded_runtime() {
		assert_eq!(
			super::POD_ROWS,
			format!(
				"input->>'runtime' = '{}'",
				aidash_domain::capabilities::operations::POD_RUNTIME
			)
		);
	}
}
