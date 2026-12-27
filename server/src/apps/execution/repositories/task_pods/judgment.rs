//! A test invocation owns a throw-away Layer and no Task, Stint, Fold or gateway credential.
//! The normal placement ledger accounts for its capacity and retires it on lease expiry.
use super::*;
use crate::apps::workspaces::repositories::scratch;
use crate::authorization::{access::Access, execution};
use aidash_application::{
	OutsideTx,
	ports::{
		capabilities::execution_pod::{
			CommandCode, CommandRequest, CommandResult, ExecutionPodError, ExecutionPodRuntime,
		},
		execution::investigation::Suite,
	},
	tenancy::TenancyScope,
};
use aidash_domain::Run;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(super) struct Pin {
	pub layer: Uuid,
	pub task: Uuid,
	space: Uuid,
	generation: i64,
	base: Uuid,
	inherited: Option<Uuid>,
	patch: Option<Uuid>,
	result: Option<Uuid>,
	retained: Option<Uuid>,
	pub checkpoint: Option<Uuid>,
}

impl Pin {
	pub(super) fn new(layer: &TaskLayer, checkpoint: Option<Uuid>) -> Self {
		Self {
			layer: layer.id,
			task: layer.task_id,
			space: layer.scratch_space_id,
			generation: layer.task_generation,
			base: layer.base_version_id,
			inherited: layer.inherited_version_id,
			patch: layer.patch_version_id,
			result: layer.result_version_id,
			retained: layer.retained_version_id,
			checkpoint,
		}
	}
	pub(super) fn matches(self, layer: &TaskLayer) -> bool {
		!layer.discarded
			&& !layer.lost
			&& layer.judgment_source.is_none()
			&& Self::new(layer, self.checkpoint) == self
	}
}

fn denied() -> Error {
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ReadRecheckFailed)
}

async fn source(tx: &mut dyn TransactionExecutor, run: &Run) -> Result<Option<TaskLayer>> {
	let mut layers = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(run.task_id))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.into_iter()
		.filter(|l| !l.discarded && !l.lost && l.judgment_source.is_none());
	let found = layers.next();
	if layers.next().is_some() {
		return Err(denied());
	}
	Ok(found)
}

async fn authorize(access: &mut Access, store: &Store, run: &Run) -> Result<()> {
	if !run.is_local(store.deployment.as_str())
		|| aidash_application::ports::execution::investigation::shell(run).is_none()
		|| !access.run_visible(run.metadata()).await?
	{
		return Err(denied());
	}
	access.recheck_run_reads(run.id).await?;
	execution::invoke_run_tool(access, run, "shell").await?;
	execution::recheck_run_tool(access, store, run, "shell").await
}

pub(crate) async fn recheck(
	access: &mut Access,
	store: &Store,
	run: &Run,
	result: &Value,
) -> Result<()> {
	let pin: Pin = serde_json::from_value(result["source"].clone())?;
	authorize(access, store, run).await?;
	let layer = source(&mut **access.tx, run).await?.ok_or_else(denied)?;
	if !pin.matches(&layer)
		|| (pin.checkpoint.is_some()
			&& inherit::choose(access.tx.native_mut(), None, &layer)
				.await?
				.map(|c| c.id)
				!= pin.checkpoint)
	{
		return Err(denied());
	}
	Ok(())
}

async fn approve(
	outside: &mut OutsideTx,
	store: &Store,
	judge: &Run,
	run: &Run,
	suite: Suite,
	operation: Uuid,
) -> Result<bool> {
	use aidash_application::capabilities::approvals::{
		self, ToolCallApproval, ToolCallRequest, ToolCallTarget,
	};
	let Some(binding) = aidash_application::ports::execution::investigation::shell(run) else {
		return Ok(false);
	};
	let metadata = judge.metadata();
	let decision = Access::scoped_with_setup(
		outside,
		async || execution::access_for_run(store, &metadata, true),
		async |access| {
			authorize(access, store, run).await?;
			let mut scope = crate::bootstrap::approval_scope(Some(store), access);
			scope.run = Some(Box::new(judge.clone()));
			Ok(approvals::tool_call(
				&mut scope,
				&judge.metadata(),
				ToolCallRequest {
					key: format!("judgment:{operation}"),
					tool: ToolCallTarget::Registry(binding.identity.local()),
					operation: approvals::INVOKE.into(),
					call: aidash_domain::provider::ToolCall {
						id: operation.to_string(),
						name: "shell".into(),
						arguments: json!({"command":suite.command()}),
					},
					area: None,
					read_only: false,
					host: None,
					context_revision: None,
					ask_person: false,
				},
			)
			.await?)
		},
	)
	.await?
	.ok_or_else(denied)?;
	match decision {
		ToolCallApproval::Approved { .. } => Ok(true),
		ToolCallApproval::Refused(_) => Ok(false),
		ToolCallApproval::Pending { .. } => Err(Error::TransactionPending),
	}
}

async fn capture(
	outside: &mut OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	tenant: &str,
	run: &Run,
) -> Result<Option<Pin>> {
	let planned = store
		.control_pool
		.scoped_with(outside, scope, async |tx| {
			let Some(layer) = source(&mut **tx, run).await? else {
				return Ok(None);
			};
			locks::space(&mut **tx, tenant, layer.scratch_space_id).await?;
			let requested = if layer.has_volume && !layer.task_ended {
				inherit::request_copy(tx, &layer).await?
			} else {
				None
			};
			let checkpoint = inherit::choose(tx, None, &layer).await?.map(|r| r.id);
			Ok(Some((layer, requested, checkpoint)))
		})
		.await?;
	let Some((layer, requested, checkpoint)) = planned else {
		return Ok(None);
	};
	if let Some(id) = requested {
		wake_checkpoint_work();
		loop {
			let selected = store
				.control_pool
				.scoped_with(outside, scope, async |tx| {
					inherit::choose(tx, None, &layer).await
				})
				.await?;
			if selected.is_some_and(|r| r.id == id) {
				return Ok(Some(Pin::new(&layer, Some(id))));
			}
			tokio::time::sleep(Duration::from_secs(1)).await;
		}
	}
	if layer.has_volume && !layer.task_ended {
		return Err(Error::TransactionPending);
	}
	Ok(Some(Pin::new(&layer, checkpoint)))
}

async fn place(
	outside: &mut OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	tenant: &str,
	owner: Uuid,
	pin: Pin,
) -> Result<TaskPlacement> {
	let policy = &store
		.in_process
		.get()
		.ok_or(Error::TransactionPending)?
		.config
		.scratch_policy;
	let image = &store
		.capabilities
		.0
		.runner
		.as_ref()
		.ok_or(Error::TransactionPending)?
		.image;
	let mut attempts = inherit::Attempts::default();
	loop {
		let mut prepare = None;
		let result = store
			.control_pool
			.scoped_with(outside, scope, async |tx| {
				let space = scratch::read(&mut **tx, tenant, pin.space)
					.await?
					.ok_or_else(denied)?;
				let mut settings =
					crate::apps::execution::services::execution_pod_command::pod_settings(
						&space, tenant, policy, image,
					)?;
				let capacity =
					crate::apps::identity::repositories::execution_settings::task_pod_capacity(
						&mut **tx,
						tenant,
						&policy.task_pods,
					)
					.await?;
				settings.task_capacity = Some(capacity.capacity);
				settings.task_reservation = capacity.reservation;
				settings.docker_enabled = false;
				let outcome = allocate(
					store,
					tx,
					tenant,
					pin.space,
					owner,
					&mut settings,
					PlacementMode::Investigation { source: pin },
					attempts.prepared(),
				)
				.await?;
				match outcome {
					Err(PlacementWait::Prepare(preparation)) if attempts.may_prepare() => {
						prepare = Some(preparation);
						Err(Error::TransactionPending)
					}
					other => Ok(inherit::Attempt::Done(other)),
				}
			})
			.await;
		let attempt = match (result, prepare) {
			(Err(Error::TransactionPending), Some(prep)) => Ok(inherit::Attempt::Prepare(prep)),
			(other, _) => other,
		};
		wake_checkpoint_work();
		if let std::ops::ControlFlow::Break(outcome) = attempts.settle(store, attempt).await {
			match outcome? {
				Ok(binding) => return Ok(binding),
				Err(PlacementWait::Checkpoint(_)) => {
					tokio::time::sleep(Duration::from_secs(1)).await
				}
				Err(_) => return Err(Error::TransactionPending),
			}
		}
	}
}

pub(crate) async fn check(
	outside: &mut OutsideTx,
	store: &Store,
	judge: &Run,
	run: &Run,
	suite: Suite,
	operation: Uuid,
	remaining_ms: u64,
) -> Result<Option<(Value, u64)>> {
	if store.capabilities.0.runner.is_none()
		|| remaining_ms < 1000
		|| !approve(outside, store, judge, run, suite, operation).await?
	{
		return Ok(None);
	}
	let tenant = store.run_tenant(run.id).await?;
	let tenant = tenant.as_str();
	let scope = TenancyScope::tenant(tenant)?;
	let Some(pin) = outside
		.deadline(Duration::from_secs(120))
		.run(capture(outside, store, &scope, tenant, run))
		.await
		.map_err(|_| Error::TransactionPending)??
	else {
		return Ok(None);
	};
	// Neither an Agent-supplied identifier nor the source Task is a placement key.
	let owner = Uuid::new_v5(&operation, run.id.as_bytes());
	let binding = outside
		.deadline(Duration::from_secs(180))
		.run(place(outside, store, &scope, tenant, owner, pin))
		.await
		.map_err(|_| Error::TransactionPending)??;
	let layer_id = binding.layer_id;
	let outcome = async {
		await_running(outside, store, &binding).await?;
		let runner = bound_runner(store, tenant, binding).await?;
		let metadata = judge.metadata();
		Access::scoped_with_setup(
			outside,
			async || execution::access_for_run(store, &metadata, true),
			async |access| recheck(access, store, run, &json!({"source":pin})).await,
		)
		.await?
		.ok_or_else(denied)?;
		let seconds = (remaining_ms / 1000).min(300);
		let command = CommandRequest {
			operation_id: operation.to_string(),
			scratch_space_id: pin.space.to_string(),
			run_id: owner.to_string(),
			code: CommandCode::Tests {
				isolated_tests: suite,
			},
			expected_session_id: None,
			cwd: None,
			duty_thread_id: None,
			timeout_seconds: Some(seconds as u32),
			background: false,
			notify_on_exit: false,
			proxy_credential: None,
		};
		let mut started = None;
		let deadline = outside.deadline(Duration::from_secs(seconds + 30));
		let run_command = async {
			let mut result = runner.execute(outside, &command).await?;
			loop {
				match result.status.as_str() {
					"queued" => {}
					"running" => {
						started.get_or_insert_with(Instant::now);
					}
					_ => return Ok::<_, ExecutionPodError>(result),
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
				result = runner.result(outside, &command.operation_id).await?;
			}
		};
		// Bound even an unresponsive Runner. A lost status is never evidence
		// of a successful test. Never retain stdout, stderr or error bodies.
		let submitted = Instant::now();
		let result = deadline.run(run_command).await.ok().and_then(|r| r.ok());
		let elapsed = started.unwrap_or(submitted).elapsed().as_millis() as u64;
		let (data, duration) = receipt(&command, result.as_ref(), elapsed);
		Ok(Some((
			json!({"suite":suite,"source":pin,"completed":data.is_some(),"exit_code":data}),
			duration,
		)))
	}
	.await;
	store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			locks::space(&mut **tx, tenant, pin.space).await?;
			if let Some(rows) = lifecycle::load(&mut **tx, layer_id).await? {
				if rows.layer.judgment_source != Some(pin.layer) || rows.layer.task_id != owner {
					return Err(denied());
				}
				if !rows.layer.task_ended {
					lifecycle::apply_rows(&mut **tx, rows, &Event::ThreadDeleted, Utc::now())
						.await?;
				}
			}
			Ok(())
		})
		.await?;
	outbox::wake();
	outcome
}

/// Only trust the receipt of this exact command. Missing runner support,
/// isolation failures, lost outcomes and absent executables prove no defect.
fn receipt(
	command: &CommandRequest,
	result: Option<&CommandResult>,
	elapsed: u64,
) -> (Option<i32>, u64) {
	let bound = u64::from(command.timeout_seconds.unwrap_or_default()) * 1000;
	let Some(result) = result.filter(|r| {
		r.operation_id == command.operation_id
			&& r.run_id.as_ref() == Some(&command.run_id)
			&& r.scratch_space_id.as_ref() == Some(&command.scratch_space_id)
			&& r.left_running.is_none()
			&& r.stop_pending != Some(true)
	}) else {
		return (None, elapsed.min(bound));
	};
	let duration = result.active_ms.unwrap_or(elapsed).min(bound);
	let code = result.exit_code.filter(|n| {
		result.status == "completed" && result.active_ms.is_some() && !matches!(*n, 125..=127)
	});
	(code, duration)
}

#[cfg(test)]
#[test]
fn judgment_receipt_drops_streams_and_rejects_a_different_placement() {
	let command:CommandRequest=serde_json::from_value(json!({"operation_id":"op","run_id":"copy","scratch_space_id":"space","code":{"isolated_tests":"unittest"},"timeout_seconds":10})).unwrap();
	let mut result:CommandResult=serde_json::from_value(json!({"operation_id":"op","run_id":"copy","scratch_space_id":"space","status":"completed","exit_code":1,"active_ms":412,"stderr":"synthetic-source","output_tail":"private","message":"private","stdout":"synthetic-source"})).unwrap();
	let data = receipt(&command, Some(&result), 9520);
	assert_eq!(data, (Some(1), 412));
	assert!(!json!(data).to_string().contains("synthetic-source"));
	result.exit_code = Some(125);
	assert_eq!(receipt(&command, Some(&result), 9520).0, None);
	result.exit_code = Some(0);
	result.run_id = Some("another".into());
	assert_eq!(receipt(&command, Some(&result), 9520), (None, 9520));
	assert_eq!(receipt(&command, None, 25000), (None, 10000));
}
