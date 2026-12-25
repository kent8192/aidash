//! Operator diagnostic for starting an assigned Task's Execution Pod.
use crate::apps::{
	execution::repositories::scope_egress::ScratchAuthority, workspaces::repositories::scratch,
};
use crate::{
	Error, Result,
	config::{Config, ScratchOperatorPolicy},
	store::Store,
};
use aidash_application::{
	egress::ScopeAuthority,
	ports::capabilities::execution_pod::{
		ExecutionPodError, ExecutionPodErrorCode, ExecutionPodRuntime, ExecutionPodSettings,
	},
	tenancy::TenancyScope,
};
use aidash_domain::scratch::{ScratchSpace, ScratchState};
use reinhardt::commands::{
	CapabilityCommand, CapabilityContext, CapabilityRequirement, CommandError, CommandResult,
};
use std::ops::ControlFlow;
use uuid::Uuid;

pub struct Command;
#[async_trait::async_trait]
impl CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		clap::Command::new("execution-pod")
			.about("Inspect an Execution Pod")
			.subcommand_required(true)
			.arg_required_else_help(true)
			.subcommand(
				clap::Command::new("ensure")
					.arg(
						clap::Arg::new("task")
							.long("task")
							.required(true)
							.value_parser(clap::value_parser!(Uuid)),
					)
					.arg(
						clap::Arg::new("layer-bytes")
							.long("layer-bytes")
							.value_parser(clap::value_parser!(u64)),
					)
					.about("Ensure an assigned Task Pod is ready")
					.arg(
						clap::Arg::new("space")
							.long("space")
							.required(true)
							.value_parser(clap::value_parser!(Uuid)),
					),
			)
	}
	fn requirements(&self, _: &clap::ArgMatches) -> Vec<CapabilityRequirement> {
		Vec::new()
	}
	async fn execute(
		&self,
		matches: &clap::ArgMatches,
		_: &CapabilityContext,
	) -> CommandResult<()> {
		let result: Result<()> = async {
			let (_, args) = matches
				.subcommand()
				.ok_or_else(|| Error::Invalid("execution-pod requires ensure".into()))?;
			let space = *args
				.get_one::<Uuid>("space")
				.ok_or_else(|| Error::Invalid("ensure requires --space".into()))?;
			let settings = crate::config::startup::load_settings()?;
			crate::bootstrap::require_migrated(&settings).await?;
			let config = Config::from_settings(&settings)?;
			let connection =
				crate::database::runtime::connect_command(&config.database_url, 4).await?;
			let pool = connection.into_postgres().ok_or(Error::Internal(
				"the command connection is not PostgreSQL".into(),
			))?;
			let store = Store::from_pool(pool, config.deployment.clone()).await?;
			let task = *args
				.get_one::<Uuid>("task")
				.ok_or(Error::Invalid("the task argument is required".into()))?;
			let bytes = args.get_one::<u64>("layer-bytes").copied();
			let result = run(&store, &config.scratch_policy, space, task, bytes).await;
			store.pool.close().await;
			store.control_pool.close().await;
			store.restoration_pool.close().await;
			println!("{}", result?);
			Ok(())
		}
		.await;
		result.map_err(|error| CommandError::ExecutionError(error.to_string()))
	}
}

async fn run(
	store: &Store,
	policy: &ScratchOperatorPolicy,
	id: Uuid,
	task: Uuid,
	bytes: Option<u64>,
) -> Result<&'static str> {
	let mut waiting = false;
	loop {
		match try_place(store, policy, id, task, bytes).await? {
			Ok(result) => return Ok(result),
			Err(pending) => {
				if !waiting {
					eprintln!("Waiting for Task Pod capacity: {}", pending.reason);
					waiting = true;
				}
				tokio::time::sleep(pending.retry_after()).await;
			}
		}
	}
}

async fn try_place(
	store: &Store,
	policy: &ScratchOperatorPolicy,
	id: Uuid,
	task: Uuid,
	bytes: Option<u64>,
) -> Result<std::result::Result<&'static str, aidash_application::CapacityPending>> {
	let (tenant, scope, space) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let tenant = scratch::tenant_by_id(outside, &store.pool, id).await?;
			let scope = TenancyScope::tenant(&tenant)?;
			let space = store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					scratch::read(&mut **tx, &tenant, id)
						.await?
						.ok_or_else(|| Error::NotFound("Scratch Space".into()))
				})
				.await?;
			Ok::<_, Error>((tenant, scope, space))
		}))
		.await?;
	let authority = ScratchAuthority::new(store.clone(), policy.clone());
	// Recheck current state and Tenant/Node deletion using the gateway's authority.
	authority
		.current(&aidash_domain::egress::ScopeId {
			tenant: tenant.clone(),
			node: space.node.to_string(),
			scratch_space: id,
		})
		.await?;
	let image = &store
		.capabilities
		.0
		.runner
		.as_ref()
		.ok_or_else(|| Error::Invalid("Runner unavailable".into()))?
		.image;
	use crate::apps::execution::models::task_pods::TaskLayer;
	use crate::apps::execution::repositories::{
		operations::pods::capacity_wait_with_live,
		task_pods::{self, PlacementWait, inherit::Attempt},
	};
	use reinhardt::db::orm::Model;
	let settings = pod_settings(&space, &tenant, policy, image)?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			task_pods::cluster::largest_free_bytes(outside, store).await;
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					let layers = TaskLayer::objects()
						.filter(TaskLayer::field_scratch_space_id().eq(id))
						.filter(TaskLayer::field_task_id().eq(task))
						.all_with_executor(&mut **tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					if layers.is_empty() {
						return Err(Error::NotFound("Task Layer in Scratch Space".into()));
					}
					Ok(())
				})
				.await?;
			if let Some(bytes) = bytes {
				// The authorized Layer belongs to this Tenant. Its backing pool
				// can also carry reservations from other Tenants.
				let maintenance = TenancyScope::Deployment(
					aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
				);
				store
					.control_pool
					.scoped_with(outside, &maintenance, async |reservation| {
						task_pods::expand(
							reservation,
							&tenant,
							id,
							task,
							bytes,
							settings.capacity_bytes,
						)
						.await
					})
					.await?;
			}
			// A Task that inherits a ready Checkpoint Tree needing blob work is
			// placed again once that work ran outside every transaction (ADR 0255 §4).
			let mut attempts = task_pods::inherit::Attempts::default();
			let placed = loop {
				let prepared = attempts.prepared();
				let may_prepare = attempts.may_prepare();
				let attempt = async {
					let mut settings = settings.clone();
					let mut tx = store
						.control_pool
						.begin_with(outside, &TenancyScope::tenant(&tenant)?)
						.await?;
					let effective =
						crate::apps::identity::repositories::execution_settings::task_pod_capacity(
							&mut **tx,
							&tenant,
							&policy.task_pods,
						)
						.await?;
					settings.task_capacity = Some(effective.capacity);
					settings.task_reservation = effective.reservation;
					let wait = match task_pods::try_place(
						store, &mut tx, &tenant, id, task, &settings, prepared,
					)
					.await?
					{
						Ok(binding) => {
							settings.use_task_placement(&binding);
							tx.commit().await?;
							return Ok(Attempt::Done(Ok((binding, settings))));
						}
						Err(PlacementWait::Prepare(preparation)) if may_prepare => {
							tx.rollback().await?;
							return Ok(Attempt::Prepare(preparation));
						}
						Err(wait) => wait,
					};
					let checkpoint = wait.checkpoint().is_some();
					// Commit any pool retirement or successful PVC expansion before waiting.
					let error = capacity_wait_with_live(
						&mut tx,
						&tenant,
						id,
						task,
						&settings,
						policy,
						wait,
						&std::collections::HashSet::new(),
					)
					.await?;
					tx.commit().await?;
					task_pods::outbox::wake();
					// The copy or tree the Task waits for is built by loops that learn of
					// the request only now it is committed.
					if checkpoint {
						task_pods::wake_checkpoint_work();
					}
					match error {
						Error::TaskPodCapacityPending(pending) => Ok(Attempt::Done(Err(pending))),
						error => Err(error),
					}
				}
				.await;
				if let ControlFlow::Break(outcome) = attempts.settle(outside, store, attempt).await
				{
					break outcome?;
				}
			};
			let (binding, settings) = match placed {
				Ok(placed) => placed,
				Err(pending) => return Ok(Err(pending)),
			};
			let runner = task_pods::bound_runner(store, &tenant, binding).await?;
			ensure_output(outside, &runner, &settings).await.map(Ok)
		},
	))
	.await
}

pub(crate) fn pod_settings(
	space: &ScratchSpace,
	tenant: &str,
	policy: &ScratchOperatorPolicy,
	default_image: &str,
) -> Result<ExecutionPodSettings> {
	if space.wipe_pending() {
		return Err(Error::Conflict("Scratch Space wipe is pending".into()));
	}
	if space.state != ScratchState::Active {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let (ceilings, hosts) = scratch::effective_policy(policy, tenant);
	let settings = space.settings.effective_for(&ceilings, &hosts);
	if let Some(reason) = settings.shared_pod_refusal(&ceilings) {
		return Err(Error::Conflict(reason.to_string()));
	}
	if settings.docker_enabled && !ceilings.docker_allowed {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	}
	if let Some(image) = &settings.execution_image
		&& !policy
			.tenant_images
			.get(tenant)
			.is_some_and(|images| images.contains(image))
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	}
	let cpu = settings.cpu_millis / 1000;
	let mut fallback_images = policy
		.tenant_images
		.get(tenant)
		.cloned()
		.unwrap_or_default();
	fallback_images.push(default_image.to_owned());
	fallback_images.sort();
	fallback_images.dedup();
	Ok(ExecutionPodSettings {
		fallback_images,
		command_slots: cpu
			.saturating_mul(2)
			.min(u32::try_from(settings.memory_bytes / (512 << 20)).unwrap_or(u32::MAX))
			.clamp(1, 32),
		scratch_space_id: space.id.to_string(),
		image: settings
			.execution_image
			.unwrap_or_else(|| default_image.to_owned()),
		cpu,
		cpu_millis: Some(settings.cpu_millis),
		task_capacity: None,
		task_reservation: Default::default(),
		memory_bytes: settings.memory_bytes,
		capacity_bytes: settings.capacity_bytes,
		docker_enabled: settings.docker_enabled,
		tenant_id: Some(tenant.to_owned()),
	})
}

async fn ensure_output(
	outside: &mut aidash_application::OutsideTx,
	runner: &impl ExecutionPodRuntime,
	settings: &ExecutionPodSettings,
) -> Result<&'static str> {
	// A Runner response or error can contain arbitrary text, including credentials.
	// A successful ensure means the Pod is ready; print no Runner-supplied text.
	runner.ensure(outside, settings).await.map_err(|error| {
		let code = match error {
			ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::Unknown(_),
				..
			} => "runner_error".to_owned(),
			ExecutionPodError::Transport(aidash_application::Error::Port(source))
				if source
					.is::<aidash_application::ports::capabilities::execution_pod::RunnerTimeout>(
					) =>
			{
				return Error::from(aidash_application::Error::Port(source));
			}
			ExecutionPodError::Transport(_) => "runner_unavailable".to_owned(),
			ExecutionPodError::Remote { code, .. } => code.to_string(),
		};
		Error::upstream(
			aidash_application::upstream::Service::Runner,
			"ensure Execution Pod",
			format!("Execution Pod ensure failed: {code}"),
		)
	})?;
	Ok("Execution Pod: ready")
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::database::{run_owner, run_root};
	use aidash_integrations::runner::RunnerHttp;
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	use serde_json::{Value, json};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};

	#[test]
	fn settings_use_current_limits_and_never_round_cpu_above_the_space_limit() {
		let now = chrono::Utc::now();
		let id = Uuid::new_v4();
		let parsed = Command
			.cli()
			.try_get_matches_from([
				"execution-pod",
				"ensure",
				"--space",
				&id.to_string(),
				"--task",
				&Uuid::new_v4().to_string(),
			])
			.unwrap();
		let id = *parsed
			.subcommand_matches("ensure")
			.unwrap()
			.get_one::<Uuid>("space")
			.unwrap();
		let mut space = ScratchSpace {
			is_default: false,
			id,
			node: aidash_domain::nodes::NodeName::derived("test"),
			name: "test".into(),
			creator: "alice".into(),
			members: Default::default(),
			state: ScratchState::Active,
			revision: 0,
			wipe_generation: 0,
			wipe_completed_generation: 0,
			settings: Default::default(),
			created_at: now,
			last_used_at: now,
		};
		space.settings.cpu_millis = 2500;
		space.settings.memory_bytes = 99;
		let policy = ScratchOperatorPolicy::default();
		let settings = pod_settings(&space, "acme", &policy, "default-image").unwrap();
		assert_eq!(settings.scratch_space_id, space.id.to_string());
		assert_eq!(settings.tenant_id.as_deref(), Some("acme"));
		assert_eq!(settings.cpu, 2);
		assert_eq!(settings.memory_bytes, 99);
		assert_eq!(settings.image, "default-image");
		space.settings.shared_pod = true;
		assert!(matches!(
			pod_settings(&space, "acme", &policy, "default-image"),
			Err(Error::Conflict(_))
		));
		space.settings.shared_pod = false;
		space.settings.cpu_millis = 999;
		assert_eq!(
			pod_settings(&space, "acme", &policy, "default-image")
				.unwrap()
				.cpu,
			0
		);
	}

	#[tokio::test]
	async fn runner_receives_credential_but_output_and_error_do_not_echo_it() {
		let parsed = Command
			.cli()
			.try_get_matches_from([
				"execution-pod",
				"ensure",
				"--space",
				"00000000-0000-0000-0000-000000000000",
				"--task",
				"00000000-0000-0000-0000-000000000001",
			])
			.unwrap();
		let id = parsed
			.subcommand_matches("ensure")
			.unwrap()
			.get_one::<Uuid>("space")
			.unwrap();
		let calls = Arc::new(AtomicUsize::new(0));
		let counter = calls.clone();
		let server = MockServiceWorker::new();
		server.handle(
			rest::post("/v3/tasks/00000000-0000-0000-0000-000000000004/pods/ensure")
				.expect(3)
				.respond_with(move |request| {
					let body: Value = request.body_json().unwrap();
					assert!(body.get("egress_credential").is_none());
					match counter.fetch_add(1, Ordering::SeqCst) {
						0 => MockResponse::json(
							json!({"protocol":"aidash-runner/3", "pod":"secret-canary", "claim":"secret-canary"}),
						),
						1 => MockResponse::json(
							json!({"code":"invalid_request", "message":"secret-canary"}),
						)
						.with_status(400),
						_ => MockResponse::json(
							json!({"code":"secret-canary", "message":"secret-canary"}),
						)
						.with_status(400),
					}
				}),
		);
		server.start().await;
		let secure = aidash_integrations::runner::fixture::Fixture::new(&server.url()).await;
		let runner = RunnerHttp {
			directory: None,
			placement: Some(aidash_integrations::runner::fixture::task_pod(*id)),
			endpoint: secure.endpoint.clone(),
			tls: secure.tls(),
		};
		let settings = ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: id.to_string(),
			image: "image".into(),
			cpu: 2,
			cpu_millis: None,
			task_capacity: None,
			task_reservation: Default::default(),
			memory_bytes: 1024,
			capacity_bytes: 2048,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		};
		let (output, error, unknown) = run_owner(run_root(async |outside| {
			(
				ensure_output(outside, &runner, &settings).await,
				ensure_output(outside, &runner, &settings).await,
				ensure_output(outside, &runner, &settings).await,
			)
		}))
		.await;
		let output = output.unwrap();
		assert_eq!(output, "Execution Pod: ready");
		assert!(!output.contains("secret-canary"));
		let error = error.unwrap_err().to_string();
		assert!(!error.contains("secret-canary"));
		assert!(error.contains("invalid_request"));
		let unknown = unknown.unwrap_err().to_string();
		assert!(!unknown.contains("secret-canary"));
		assert_eq!(calls.load(Ordering::SeqCst), 3);
	}
}
