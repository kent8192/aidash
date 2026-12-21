//! Agent tools in the Execution Pod of a Run's Scratch Space (#745): the Pod a
//! tool call reaches, and the capability worker's view of Pod operations.
use super::{Operation, reconciliation::Repository};
use crate::{
	Error as NativeError, Result as NativeResult,
	apps::{
		execution::{
			repositories::{
				placement,
				scope_egress::ScratchAuthority,
				task_pods::{self, PlacementWait},
			},
			services::execution_pod_command::pod_settings,
		},
		workspaces::repositories::scratch,
	},
	authorization::access::Access,
	config::ScratchOperatorPolicy,
	store::Store,
};
use aidash_application::{
	Error, Result,
	ports::capabilities::{
		execution_pod::{
			CommandResult, EgressCredential, ExecutionPodError, ExecutionPodErrorCode,
			ExecutionPodRuntime,
		},
		pod_operations::{PodContext, PodOperation, PodOperationRepository},
	},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{RunMetadata, scratch::ScratchSpace};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use serde_json::Value;
use std::sync::Arc;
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
			NativeError::Conflict(
				"RUNTIME_UNAVAILABLE: this process has no Scratch Space policy for Execution Pods"
					.into(),
			)
		})
}

/// A prepared command has a placement but may still need its first ensure.
pub(crate) async fn has_prepared_command(
	executor: impl crate::database::native::Executor,
	task: Uuid,
) -> NativeResult<bool> {
	let sql = Query::select()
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
		.and_where(Expr::col("state").eq("prepared"))
		.and_where(Expr::cust(POD_ROWS))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	Ok(crate::database::native::query_scalar::<Uuid>(&sql)
		.scalar_optional(executor)
		.await?
		.is_some())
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

/// Classify only a lock acquisition in allocation itself. Pool admission and
/// the Atomic Transaction gate can report the same code for other reasons.
async fn abort_placement(
	tx: crate::database::native::Transaction,
	space: Uuid,
	error: NativeError,
) -> NativeResult<PodContext> {
	tx.rollback().await?;
	Err(if error.has_database_code("55P03") {
		NativeError::PlacementContention(aidash_application::PlacementContention::new(space, error))
	} else {
		error
	})
}

async fn context(
	store: &Store,
	policy: &ScratchOperatorPolicy,
	space: &ScratchSpace,
	tenant: &str,
	run: Uuid,
	task: Uuid,
	allocate: bool,
) -> NativeResult<PodContext> {
	let image = &store
		.capabilities
		.0
		.runner
		.as_ref()
		.ok_or_else(|| NativeError::Conflict("RUNTIME_UNAVAILABLE: no isolated runner".into()))?
		.image;
	let mut settings = pod_settings(space, tenant, policy, image)?;
	let mut prepared: Option<task_pods::fold::MaterializedSnapshot> = None;
	let mut force_upload = false;
	let mut attempts = 0usize;
	let binding = loop {
		let mut placement_tx = store
			.control_pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
		// The Runner sizes the Pod's requests from this; an existing Pod gets the
		// current policy even though only a new placement stores the capacity.
		let effective = crate::apps::identity::repositories::execution_settings::task_pod_capacity(
			&mut *placement_tx,
			tenant,
			&policy.task_pods,
		)
		.await?;
		settings.task_reservation = effective.reservation;
		let binding = if allocate {
			settings.task_capacity = Some(effective.capacity);
			let attempt = task_pods::place_for_tool_step(
				store,
				&mut placement_tx,
				tenant,
				space.id,
				task,
				&mut settings,
				prepared.as_ref(),
			)
			.await;
			match attempt {
				Ok(task_pods::PlaceAttempt::Placed(placed)) => placed,
				Ok(task_pods::PlaceAttempt::Wait(wait)) => {
					// A confirmed shortage belongs to the transaction that saw the
					// complete budget. A busy acquisition must leave no such record.
					let pressure =
						matches!(wait, PlacementWait::Budget | PlacementWait::Cluster(_));
					let pending = match capacity_wait_with_live(
						&mut placement_tx,
						tenant,
						space.id,
						task,
						&settings,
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
					return Err(pending);
				}
				Ok(task_pods::PlaceAttempt::Materialize(plan)) => {
					placement_tx.rollback().await?;
					if attempts >= task_pods::fold::MAX_MATERIALIZE_ATTEMPTS {
						return Err(NativeError::Conflict(
							"source checkpoint changed repeatedly during placement".into(),
						));
					}
					attempts += 1;
					let reuse = prepared
						.take()
						.filter(|p| p.plan.matches(&plan) && !force_upload);
					prepared = Some(match reuse {
						Some(existing) => existing,
						None => {
							Box::pin(task_pods::fold::materialize_snapshot(
								store,
								&plan,
								force_upload,
							))
							.await?
						}
					});
					force_upload = false;
					continue;
				}
				Err(error)
					if task_pods::bases::is_missing_blob(&error)
						&& attempts < task_pods::fold::MAX_MATERIALIZE_ATTEMPTS =>
				{
					placement_tx.rollback().await?;
					attempts += 1;
					prepared = None;
					force_upload = true;
					continue;
				}
				Err(error) => return abort_placement(placement_tx, space.id, error).await,
			}
		} else {
			task_pods::existing(&mut *placement_tx, space.id, task).await?
		};
		// The requested capacity is used only to select a new placement. Compare
		// the placed settings on both dispatch and settlement.
		settings.task_capacity = None;
		settings.use_task_placement(&binding);
		placement_tx.commit().await?;
		break binding;
	};
	// The outbox sends the Pod's `EnsurePod`; a command waits for the server
	// to see it Running in its prepared step (#1731), not here, where the
	// caller holds the Scratch Space.
	crate::apps::execution::repositories::task_pods::outbox::wake();
	let credential = ScratchAuthority::new(store.clone(), policy.clone())
		.credential(tenant, space.id, run)
		.await?;
	let runner =
		crate::apps::execution::repositories::task_pods::bound_runner(store, tenant, binding)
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
	Ok(PodContext {
		admission: Some(Arc::new(PodGates { pod, runner })),
		runtime,
		settings,
		credential: Some(EgressCredential(credential)),
		// Only the Agent Browser needs one; `browser_credential` adds it (#1822).
		browser_credential: String::new(),
	})
}

/// The Agent Browser credential for `run` in the Pod's Scratch Space. Empty when
/// none can be issued: browser tools then refuse and every other Pod use goes
/// on (ADR 0163).
pub(crate) async fn browser_credential(
	store: &Store,
	tenant: &str,
	pod: &PodContext,
	run: Uuid,
) -> String {
	let Ok(space) = pod.scratch_space_id().parse::<Uuid>() else {
		return String::new();
	};
	let Ok(policy) = policy(store) else {
		return String::new();
	};
	ScratchAuthority::new(store.clone(), policy)
		.browser_credential(tenant, space, run)
		.await
		.unwrap_or_default()
}

/// The Pod a Run's tools reach, from the Scratch Space bound to the Run as it
/// is now. None when this Deployment has no Runner.
pub(crate) async fn tool_context(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
) -> Result<Option<PodContext>> {
	context_for_tool(store, access, run, true, |_, _| Error::Forbidden).await
}

/// A detached file call keeps the Scratch Space membership stable through settlement.
pub(crate) async fn settle_file_context(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
) -> Result<Option<PodContext>> {
	context_for_tool(store, access, run, false, |_, _| Error::Forbidden).await
}

pub(crate) async fn recheck_attachment_space(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	pod: &PodContext,
) -> Result<()> {
	use crate::apps::execution::repositories::egress_credentials;

	let current = settle_file_context(store, access, run)
		.await?
		.ok_or(aidash_application::Error::Forbidden)?;
	if pod.scratch_space_id() != current.scratch_space_id() {
		return Err(aidash_application::Error::Conflict(
			"Task Scratch Space changed".into(),
		));
	}
	// A replacement Pod can serve the same Scratch Space. Publish only the
	// bytes or Goal evidence read under the current placement and authority.
	// Forbidden pauses the Run for a resume. A Conflict here would not retry:
	// the worker classifies it as `ExecutionFailure::Other` and fails the Run.
	// Another server process, or this one after a long idle, holds a different
	// secret. Recheck the original credential against its durable Run and
	// Space binding (#1466).
	let token = pod.credential.as_ref().ok_or(Error::Forbidden)?;
	let owner = egress_credentials::lookup(store, &token.0)
		.await
		.map_err(|error| match error {
			NativeError::Unauthorized => Error::Forbidden,
			other => other.into(),
		})?;
	if owner.kind != egress_credentials::RUN
		|| owner.tenant != access.identity.tenant
		|| owner.run_id() != Some(run.id)
		|| owner.owner_id != run.id
		|| owner
			.space_id()
			.is_none_or(|space| space.to_string() != current.scratch_space_id())
		|| pod.settings != current.settings
		|| pod.runtime.execution_fence() != current.runtime.execution_fence()
	{
		return Err(aidash_application::Error::Forbidden);
	}
	Ok(())
}

/// Authorize and snapshot the Run's Scratch Space under `access`, without
/// opening a placement transaction or contacting the Runner.
pub(crate) async fn prepare_tool_space(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	denied: fn(Uuid, &'static str) -> Error,
) -> Result<Option<(ScratchOperatorPolicy, ScratchSpace, String)>> {
	if store.capabilities.0.runner.is_none() {
		return Ok(None);
	}
	let policy = policy(store)?;
	let mut services = scratch::NativeScratchServices { policy: &policy };
	let (space_id, starter) = services.run_binding_metadata(access, run).await?;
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
	Ok(Some((policy, space, tenant)))
}

/// Resolve and (when `allocate` is true) place the Execution Pod without
/// borrowing any caller `Access` transaction (#2101, ADR 0220 / ADR 0224).
pub(crate) async fn resolve_context(
	store: &Store,
	policy: &ScratchOperatorPolicy,
	space: &ScratchSpace,
	tenant: &str,
	run: Uuid,
	task: Uuid,
	allocate: bool,
) -> Result<PodContext> {
	Ok(context(store, policy, space, tenant, run, task, allocate).await?)
}

pub(crate) async fn context_for_tool(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	allocate: bool,
	denied: fn(Uuid, &'static str) -> Error,
) -> Result<Option<PodContext>> {
	let Some((policy, space, tenant)) = prepare_tool_space(store, access, run, denied).await?
	else {
		return Ok(None);
	};
	// Placement commits its own capacity record and the Pod's credentials are
	// issued on their own connections while this authority holds the Space.
	// Neither may wait on what the authority holds (ADR 0220, #1847).
	Ok(Some(
		crate::database::native::beside(
			"tool_pod_context",
			resolve_context(
				store,
				&policy,
				&space,
				&tenant,
				run.id,
				run.task_id,
				allocate,
			),
		)
		.await?,
	))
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
		return Err(NativeError::Forbidden.into());
	}
	// See `context_for_tool`: the lookup must not wait on this authority.
	Ok(crate::database::native::beside(
		"inspection_pod_context",
		context(store, &policy, &space, &tenant, run.id, target, false),
	)
	.await?)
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

/// The Scratch Space whose Execution Pod a Run's tools use.
pub(crate) async fn run_space(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
) -> Result<Uuid> {
	let policy = policy(store)?;
	let mut services = scratch::NativeScratchServices { policy: &policy };
	let (space_id, _) = services.run_binding_metadata(access, run).await?;
	Ok(space_id)
}

/// Stop a Live preview, a Background process of its Run in the Execution Pod.
/// Returns whether the Runner confirmed the stop; a failed stop request is an
/// error so callers can tell it from an unconfirmed stop (#781).
pub(crate) async fn stop_preview(store: &Store, preview: Uuid) -> NativeResult<bool> {
	let runner = crate::bootstrap::operation_runner(store)?;
	aidash_application::capabilities::pod::previews::stop(&runner, preview)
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
async fn scan_after(store: &Store, after: Option<Uuid>) -> NativeResult<Vec<Uuid>> {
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
				.add(Expr::col("state").is_in(["prepared", "submitted", "running", "cancelling"]))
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
		.scalar_all(store.pool.in_scope(&MAINTENANCE))
		.await
}

/// One sweep's batch: the rows after the cursor, wrapping to the start of the
/// id order when fewer remain.
pub(crate) async fn next_batch(store: &Store) -> NativeResult<Vec<Uuid>> {
	let after = *SCAN_AFTER
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner());
	let mut ids = scan_after(store, after).await?;
	if ids.len() < SCAN_BATCH && after.is_some() {
		for id in scan_after(store, None).await? {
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
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	op: &PodOperation,
) -> NativeResult<bool> {
	let active = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(op.run_id)))
			.and_where(Expr::col("tenant").eq(op.tenant.clone()))
			.and_where(Expr::col("control").eq("ACTIVE"))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.lock(reinhardt::query::LockType::NoKeyUpdate)
			.lock_behavior(reinhardt::query::LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	Ok(active.is_some() && !run_revoked(tx, &op.tenant, op.run_id).await?)
}

#[async_trait]
impl PodOperationRepository for Repository<'_> {
	async fn pending(&self) -> Result<Vec<Uuid>> {
		Ok(next_batch(self.store).await?)
	}

	async fn load(&self, id: Uuid) -> Result<PodOperation> {
		let operation: Operation = crate::database::native::query_as(
			&crate::apps::execution::capabilities::services::sessions::select("core_operations")
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::cust(POD_ROWS))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(self.store.pool.in_scope(&MAINTENANCE))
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
		.fetch_optional(self.store.pool.in_scope(&MAINTENANCE))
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

	async fn placement_ready(&self, operation: &PodOperation) -> Result<bool> {
		Ok(placement::command_ready(self.store, operation).await?)
	}

	async fn defer_placement(&self, operation: &PodOperation, space: Uuid) -> Result<()> {
		placement::defer_command(self.store, operation, space).await?;
		Ok(())
	}

	async fn context(&self, operation: &PodOperation) -> Result<PodContext> {
		if operation.state == "prepared"
			&& (operation.result.get("placement_wait").is_some()
				|| operation.result.get("placement_recheck").is_some())
		{
			self.resume_command(operation, None).await?;
		}
		let policy = policy(self.store)?;
		// A Thread never changes its Scratch Space (#697), and a deleted one
		// fails `scratch::read`, so the recorded id stays the Run's space.
		let space_id: Uuid = operation.input["scratch_space_id"]
			.as_str()
			.and_then(|id| id.parse().ok())
			.ok_or(NativeError::Forbidden)?;
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(&operation.tenant)?)
			.await?;
		if run_revoked(&mut *tx, &operation.tenant, operation.run_id).await? {
			return Err(NativeError::Forbidden.into());
		}
		let task = crate::database::native::query_scalar::<Uuid>(
			&Query::select()
				.column("task_id")
				.from("task_executions")
				.and_where(Expr::col("tenant").eq(operation.tenant.clone()))
				.and_where(Expr::col("id").eq(Expr::value(operation.run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?
		.ok_or(NativeError::Forbidden)?;
		let space = scratch::hold_for_use(&mut *tx, &operation.tenant, space_id)
			.await?
			.ok_or_else(|| NativeError::NotFound("Scratch Space".into()))?;
		tx.commit().await?;
		let defer_for_storage = !operation.run_finished
			&& !operation.run_cancelled
			&& !operation.admission_disabled
			&& (operation.state == "prepared"
				|| aidash_application::capabilities::pod::is_pre_dispatch_refused(operation));
		if defer_for_storage {
			require_writable_storage(self.store, &operation.tenant, task).await?;
		}
		if operation.state == "prepared" {
			// This background attempt has released its read transaction.
			task_pods::cluster::largest_free_bytes(self.store).await;
		}
		let result = context(
			self.store,
			&policy,
			&space,
			&operation.tenant,
			operation.run_id,
			task,
			operation.state == "prepared",
		)
		.await?;
		Ok(result)
	}

	async fn background_after_context_lost(
		&self,
		operation: &PodOperation,
	) -> Result<Option<CommandResult>> {
		let runner = crate::bootstrap::operation_runner(self.store)?;
		match runner.result(&operation.id.to_string()).await {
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
		operation: &PodOperation,
		state: &str,
		result: &Value,
	) -> Result<bool> {
		if operation.state == "prepared" && state == "submitted" {
			let wait = placement::command_wait(&operation.result)?;
			if let Some(ticket) = placement::command_ticket(&operation.result, wait.as_ref())? {
				// Ensure and Running observations happen outside Access. Repeat
				// the proof through publication of the exact send intent.
				let saved = self
					.resume_command(operation, Some((result, ticket)))
					.await?;
				if saved && let Some(wait) = &wait {
					placement::recovered(wait);
				}
				return Ok(saved);
			}
		}
		self.save_pod(
			operation.id,
			&operation.state,
			state,
			result,
			(operation.state == "prepared").then_some(operation),
		)
		.await
	}

	async fn save(&self, id: Uuid, expected: &str, state: &str, result: &Value) -> Result<bool> {
		self.save_pod(id, expected, state, result, None).await
	}
}

impl Repository<'_> {
	/// A parked command outlived its original permission check. Rebuild the
	/// operation identity and check the Run, Binding, remote Tool list, and
	/// the current Space membership. No transaction spans placement or ensure.
	async fn resume_command(
		&self,
		op: &PodOperation,
		intent: Option<(&Value, Uuid)>,
	) -> NativeResult<bool> {
		use aidash_application::ports::capabilities::reconciliation::OperationReconciliationRepository as _;
		let snapshot = self.snapshot(op.id).await?;
		if snapshot.tenant != op.tenant
			|| snapshot.run_id != op.run_id
			|| snapshot.generation != op.generation
			|| snapshot.kind != op.kind
			|| snapshot.input != op.input
			|| snapshot.state != "prepared"
			|| snapshot.result != op.result
		{
			return Err(NativeError::Conflict("stale prepared command".into()));
		}
		let identity = crate::authorization::identity::SubjectIdentity {
			http_session: None,
			credential_id: snapshot.credential_id,
			tenant: snapshot.tenant,
			subject: snapshot.principal,
		};
		let mut access = Access::begin(self.store, &identity).await?;
		let checked = async {
			access.subjects = serde_json::from_value(snapshot.subjects)?;
			let mut check = access.rechecking(op.run_id);
			let run = check.run_for_action(op.run_id).await?;
			if super::remote_tools::withdrawn(check.tx.as_mut(), run.id, &op.kind).await?
				|| run_revoked(&mut **check.tx, &op.tenant, op.run_id).await?
			{
				return Err(NativeError::Forbidden);
			}
			let policy = policy(self.store)?;
			let mut services = scratch::NativeScratchServices { policy: &policy };
			let (space, starter) = services
				.run_binding_metadata(&mut check, &run.metadata())
				.await?;
			let current = scratch::hold_for_use(&mut **check.tx, &op.tenant, space)
				.await?
				.ok_or(NativeError::Forbidden)?;
			if !current.may_use(&starter)
				|| current.node != run.node
				|| op.input["scratch_space_id"] != space.to_string()
			{
				return Err(NativeError::Forbidden);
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
					.value(Alias::new("state"), "submitted")
					.value(Alias::new("result"), result.clone())
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.cond_where(placement::command_identity(op))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **check.tx)
			.await?;
			Ok(changed.rows_affected() == 1)
		}
		.await;
		access.finish(checked).await
	}

	async fn save_pod(
		&self,
		id: Uuid,
		expected: &str,
		state: &str,
		result: &Value,
		observed: Option<&PodOperation>,
	) -> Result<bool> {
		let mut tx = self.store.pool.begin(&MAINTENANCE).await?;
		// Concurrent submit/reconcile workers may observe the same queued command.
		// Keep the first refusal and emit one observation on the first actual receipt.
		if let Some(op) = observed
			&& state == "submitted"
			&& !active_command_run(tx.as_mut(), op).await?
		{
			tx.rollback().await?;
			return Ok(false);
		}
		let mut prior_query = Query::select();
		prior_query
			.column(Alias::new("result"))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("state").eq(expected.to_owned()))
			.and_where(Expr::cust(POD_ROWS))
			.lock(reinhardt::query::LockType::NoKeyUpdate);
		// An empty `Condition::all()` renders as `AND  AND` (#1821), so the
		// identity is added only when a caller attests to one.
		if let Some(op) = observed {
			prior_query.cond_where(placement::command_identity(op));
		}
		let prior: Option<Value> =
			crate::database::native::query_scalar(&prior_query.to_string(PostgresQueryBuilder))
				.scalar_optional(&mut *tx)
				.await?;
		let Some(prior) = prior else {
			tx.commit().await?;
			return Ok(false);
		};
		if state == "prepared" && prior["pod_status"].is_string() {
			tx.commit().await?;
			return Ok(false);
		}
		// A stale send must not restore `dispatch_pending`. A receipt is marked by
		// `pod_status`. A send whose outcome is unknown clears the flag without a
		// receipt, so the next pass polls before it sends again. Submission
		// already sets `runner_acknowledged`, so the first queue refusal, written
		// while the flag is still set, is kept.
		if result["dispatch_pending"] == true
			&& (prior["pod_status"].is_string()
				|| (prior["dispatch_pending"] != true && prior["runner_acknowledged"] == true))
		{
			tx.commit().await?;
			return Ok(false);
		}
		// A late refusal may update a pending dispatch. Once the durable
		// pending flag has cleared, the same refusal cannot re-arm it.
		if expected == "submitted"
			&& result["dispatch_pending"] == true
			&& prior["dispatch_pending"] != true
		{
			tx.commit().await?;
			return Ok(false);
		}
		let mut result = result.clone();
		let prior_wait = placement::command_wait(&prior)?;
		let prior_ticket = placement::command_ticket(&prior, prior_wait.as_ref())?;
		if prior_ticket.is_some() && observed.is_none() {
			// The caller cannot attest to this generation or ticket.
			tx.rollback().await?;
			return Ok(false);
		}
		if let Some(prior_ticket) = prior_ticket {
			if let Some(ticket) = result.get("placement_wait")
				&& ticket != &prior["placement_wait"]
			{
				tx.rollback().await?;
				return Ok(false);
			}
			crate::database::native::query(
				&Query::select()
					.expr(crate::database::scope::set_config(
						"aidash.placement_ticket",
						prior_ticket.to_string(),
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			let fields = result.as_object_mut().ok_or_else(|| {
				NativeError::Conflict("prepared command result must be an object".into())
			})?;
			fields.remove("placement_wait");
			if state == "prepared" {
				fields.insert(
					"placement_recheck".into(),
					Value::String(prior_ticket.to_string()),
				);
			} else {
				fields.remove("placement_recheck");
			}
			if fields.get("waiting_reason").and_then(Value::as_str) == Some(placement::REASON) {
				fields.remove("waiting_reason");
			}
		}
		if state == "uncertain" && result["dispatch_pending"] == true {
			// Losing the placement ends the original dispatch. Keep the intent
			// through the receipt checks above, then retire its retry markers.
			if prior["dispatch_pending"] != true
				|| prior["execution_fence"] != result["execution_fence"]
			{
				tx.commit().await?;
				return Ok(false);
			}
			let object = result
				.as_object_mut()
				.expect("dispatch intent is an object");
			object.remove("dispatch_pending");
			object.remove("pod_admission_pending");
			object.remove("waiting_reason");
			object.insert("effects_may_have_occurred".into(), Value::Bool(true));
			object.insert("termination_confirmed".into(), Value::Bool(false));
		} else if result["dispatch_pending"] == true && prior["runner_acknowledged"] == true {
			// The dispatch intent already exists. Update only pre-dispatch
			// metadata while the row is still pending, preserving any receipt.
			if expected != "submitted" || state != expected || prior["dispatch_pending"] != true {
				tx.commit().await?;
				return Ok(false);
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
				.value(Alias::new("state"), state.to_owned())
				.value(Alias::new("result"), result.clone())
				.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("state")).eq(Expr::value(expected.to_owned())))
				.and_where(Expr::cust(POD_ROWS))
				.returning([Alias::new("run_id")])
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if let Some(run) = run
			&& let Some(notice) = result.get("background_exit")
		{
			crate::apps::execution::models::RunInput::admit_background_exit(
				&mut *tx,
				self.store.deployment.as_ref(),
				run,
				id,
				notice,
			)
			.await?;
		}
		tx.commit().await?;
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
			let mut clear_tx = self.store.pool.begin(&MAINTENANCE).await?;
			if let Some(task_id) = crate::database::native::query_scalar::<Uuid>(
				&Query::select()
					.column("task_id")
					.from("task_executions")
					.and_where(Expr::col("id").eq(Expr::value(run_id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *clear_tx)
			.await?
			{
				crate::apps::execution::repositories::task_pods::waits::clear_placement_wait(
					&mut clear_tx,
					task_id,
				)
				.await?;
				clear_tx.commit().await?;
			}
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
pub(crate) async fn storage_write_hold(
	store: &Store,
	tenant: &str,
	task: Uuid,
) -> NativeResult<Option<aidash_application::CapacityPending>> {
	let Some(reason) =
		crate::apps::execution::repositories::task_pods::storage::write_hold(store, tenant, task)
			.await?
	else {
		return Ok(None);
	};
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	let waited_seconds =
		crate::apps::execution::repositories::task_pods::waits::storage_wait(&mut tx, task)
			.await?
			.map(|wait| {
				(chrono::Utc::now() - wait.since)
					.to_std()
					.unwrap_or_default()
					.as_secs()
			})
			.unwrap_or(0);
	tx.commit().await?;
	Ok(Some(aidash_application::CapacityPending {
		reason,
		waited_seconds,
	}))
}

/// Defer new writers when `task`'s Task Layer storage writes are held, while
/// keeping wait/reason state updated and notifying the Conductor past deadline.
pub(crate) async fn require_writable_storage(
	store: &Store,
	tenant: &str,
	task: Uuid,
) -> NativeResult<()> {
	let Some(pending) = storage_write_hold(store, tenant, task).await? else {
		return Ok(());
	};
	if let Ok(settings) = policy(store)
		&& pending.waited_seconds >= settings.task_pods.capacity_wait().as_secs()
	{
		let space = {
			let mut tx = store
				.control_pool
				.begin(&TenancyScope::tenant(tenant)?)
				.await?;
			let space = crate::database::native::query_scalar::<Uuid>(
				&Query::select()
					.column("scratch_space_id")
					.from("execution_task_layers")
					.and_where(Expr::col("task_id").eq(Expr::value(task)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			tx.commit().await?;
			space.unwrap_or_else(Uuid::nil)
		};
		crate::apps::execution::repositories::task_pods::wait_release::notify_unresolvable(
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

/// Return whether writes to `run`'s Task Layer are on hold, typed for `aidash_application`.
pub(crate) async fn run_storage_write_hold(
	store: &Store,
	tenant: &str,
	run: &RunMetadata,
) -> Result<Option<aidash_application::CapacityPending>> {
	storage_write_hold(store, tenant, run.task_id)
		.await
		.map_err(Into::into)
}

/// Defer new writers on `task`'s Task Layer when storage writes are held, typed
/// for `aidash_application`.
pub(crate) async fn require_app_writable_storage(
	store: &Store,
	tenant: &str,
	task: Uuid,
) -> Result<()> {
	require_writable_storage(store, tenant, task)
		.await
		.map_err(Into::into)
}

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
					.add(Expr::col("has_volume").eq(Expr::value(false)))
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
					.add(Expr::col(("core_operations", "state")).is_in([
						"running",
						"completed",
						"failed",
						"cancelled",
						"uncertain",
					]))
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
#[allow(dead_code)]
pub(crate) async fn capacity_wait(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings,
	policy: &ScratchOperatorPolicy,
	cluster: Option<String>,
) -> NativeResult<NativeError> {
	capacity_wait_with_live(
		tx,
		tenant,
		space,
		task,
		settings,
		policy,
		cluster.map_or(PlacementWait::Budget, PlacementWait::Cluster),
		&std::collections::HashSet::new(),
	)
	.await
}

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
	let (kind, cluster) = match wait {
		PlacementWait::Budget => (WaitKind::Budget, None),
		PlacementWait::Cluster(reason) => (WaitKind::Cluster, Some(reason)),
		PlacementWait::Checkpoint => (WaitKind::Checkpoint, None),
	};
	let wait = waits::record_with_live(
		tx,
		tenant,
		space,
		task,
		settings,
		cluster,
		kind,
		live_blocked,
	)
	.await?;
	let waited = (chrono::Utc::now() - wait.since)
		.to_std()
		.unwrap_or_default();
	let limit = policy.task_pods.capacity_wait();
	if waited >= limit {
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
