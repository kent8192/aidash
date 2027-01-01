//! The Runner sees the same immutable Script and operation on every poll.
//! Only the first Start allocates a Pod. Observe and Stop must never create one.
use super::*;
use aidash_domain::{scratch::execution_pod::PodCapacity, task::specialist::BaseImage};
use aidash_integrations::{
	runner::{PodLease, RunnerHttp, RunnerRefusal},
	sandbox::{ScriptAccess, ScriptAction, ScriptSandbox},
};
use aidash_runner_protocol::{EgressCredential, ExecutionPodErrorCode, PodReceipt};
use app::{
	ports::tools::{SessionScope, TrialPlace},
	script_tools::{
		ScriptCaller, ScriptFailure, ScriptReceipt, ScriptRun, ScriptRunner, ScriptStatus,
		ScriptVersion,
	},
};
use async_trait::async_trait;
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
	collections::BTreeMap,
	num::{NonZeroU32, NonZeroU64},
	sync::{Arc, OnceLock},
};

#[derive(Default, Deserialize)]
struct Profile {
	#[serde(default)]
	admission: bool,
	cpu_millis: Option<u32>,
	cpu: Option<f64>,
	memory_bytes: Option<u64>,
	storage_bytes: Option<u64>,
	working_bytes: Option<u64>,
	runner: Option<Settings>,
	#[serde(default)]
	egress: Egress,
}

#[derive(Deserialize)]
struct Settings {
	#[serde(default)]
	images: BTreeMap<BaseImage, String>,
	endpoint: String,
	image: String,
	#[serde(default)]
	external_agent_jobs: bool,
	acp_control_url: Option<String>,
}

#[derive(Default, Deserialize)]
struct Egress {
	endpoint: Option<String>,
	#[serde(default)]
	tenant_endpoints: BTreeMap<String, String>,
}

/// How the Pods of External Agents reach Aidash and the model gateway.
#[derive(Clone)]
pub(crate) struct ExternalAgents {
	/// The origin of the server's internal routes.
	pub control_url: String,
	gateway: Option<String>,
	gateways: BTreeMap<String, String>,
}

impl ExternalAgents {
	/// The origin of the gateway that serves a Workspace. A Tenant can have an IP address of its
	/// own.
	pub fn gateway(&self, tenant: TenantId, ws: WorkspaceId) -> app::Result<&str> {
		self.gateways
			.get(&tenant.to_string())
			.or_else(|| self.gateways.get(&ws.to_string()))
			.or(self.gateway.as_ref())
			.map(String::as_str)
			.ok_or_else(|| {
				app::Error::Unavailable(
					"External Agents that a Connection pays for need egress.endpoint in the capability profile"
						.into(),
				)
			})
	}
}

fn capacity_from_profile(profile: &Profile) -> PodCapacity {
	let defaults = PodCapacity::default();
	let cpu_millis = profile
		.cpu_millis
		.filter(|&v| v > 0)
		.or_else(|| {
			profile
				.cpu
				.filter(|v| v.is_finite() && *v > 0.0)
				.and_then(|cores| {
					let millis = (cores * 1000.0).round() as u64;
					u32::try_from(millis).ok().filter(|&v| v > 0)
				})
		})
		.unwrap_or(defaults.cpu_millis);
	let memory_bytes = profile
		.memory_bytes
		.filter(|&v| v > 0)
		.unwrap_or(defaults.memory_bytes);
	let storage_bytes = profile
		.storage_bytes
		.filter(|&v| v > 0)
		.or_else(|| profile.working_bytes.filter(|&v| v > 0))
		.unwrap_or(defaults.storage_bytes);
	PodCapacity {
		cpu_millis,
		memory_bytes,
		storage_bytes,
	}
}

fn capacity_from_slice(raw: &[u8]) -> serde_json::Result<PodCapacity> {
	let profile: Profile = serde_json::from_slice(raw)?;
	Ok(capacity_from_profile(&profile))
}

pub(crate) fn configured_capacity() -> PodCapacity {
	static CAPACITY: OnceLock<PodCapacity> = OnceLock::new();
	*CAPACITY.get_or_init(|| {
		std::env::var_os("AIDASH_CAPABILITY_PROFILE")
			.and_then(|path| std::fs::read(path).ok())
			.and_then(|raw| capacity_from_slice(&raw).ok())
			.unwrap_or_default()
	})
}

#[derive(Clone)]
pub(crate) struct Runner {
	images: BTreeMap<BaseImage, String>,
	pub http: Arc<RunnerHttp>,
	pub image: String,
	/// Or why this Deployment runs none.
	external_agents: std::result::Result<ExternalAgents, &'static str>,
}

impl Runner {
	/// One that a test answers for.
	#[cfg(test)]
	pub(crate) fn at(http: RunnerHttp) -> Self {
		Self {
			http: Arc::new(http),
			image: "runner".into(),
			images: Default::default(),
			external_agents: Ok(ExternalAgents {
				control_url: "https://server.test".into(),
				gateway: Some("https://gateway.test".into()),
				gateways: BTreeMap::new(),
			}),
		}
	}

	/// One of a Deployment that runs no External Agents.
	#[cfg(test)]
	pub(crate) fn without_external_agents() -> Self {
		let runner = serde_json::json!({"endpoint": "https://runner.test", "image": "runner"});
		let profile = serde_json::json!({"admission": true, "runner": runner});
		Self::of(serde_json::from_value(profile).unwrap()).unwrap()
	}

	/// The one that runs Pods and the jobs of External Agents for `store`.
	pub async fn for_agents(store: &Store) -> app::Result<Option<Self>> {
		#[cfg(test)]
		if let Some(runner) = &store.runner {
			return Ok(Some(runner.clone()));
		}
		let _ = store;
		Self::configured().await
	}

	pub async fn configured() -> app::Result<Option<Self>> {
		let Some(path) = std::env::var_os("AIDASH_CAPABILITY_PROFILE") else {
			return Ok(None);
		};
		let profile: Profile = serde_json::from_slice(
			&tokio::fs::read(path)
				.await
				.map_err(|_| app::Error::Unavailable("Runner profile".into()))?,
		)?;
		Ok(Self::of(profile))
	}

	fn of(profile: Profile) -> Option<Self> {
		let settings = profile.runner.filter(|_| profile.admission)?;
		let control_url = settings
			.acp_control_url
			.map(|url| url.trim().trim_end_matches('/').to_owned())
			.filter(|url| !url.is_empty());
		let external_agents = match control_url {
			_ if !settings.external_agent_jobs => {
				Err("runner.external_agent_jobs is not enabled in the capability profile")
			}
			None => Err("runner.acp_control_url is missing in the capability profile"),
			Some(control_url) => Ok(ExternalAgents {
				control_url,
				gateway: profile.egress.endpoint,
				gateways: profile.egress.tenant_endpoints,
			}),
		};
		Some(Self {
			http: Arc::new(RunnerHttp {
				endpoint: settings.endpoint,
				tls: Default::default(),
			}),
			image: settings.image,
			images: settings.images,
			external_agents,
		})
	}

	/// What jobs of External Agents need. An error if this Deployment runs none.
	pub fn external_agents(&self) -> app::Result<&ExternalAgents> {
		self.external_agents.as_ref().map_err(|reason| {
			app::Error::Unavailable(format!("External Agents are not enabled here: {reason}"))
		})
	}

	fn image_for(
		&self,
		task: &app::coordination::TaskState,
		agent: Option<BaseImage>,
	) -> app::Result<&str> {
		let variant = task.available.base_image.or(agent).unwrap_or_default();
		let image = match self.images.get(&variant) {
			Some(image) => image,
			None if variant == BaseImage::Base => &self.image,
			None => {
				return Err(app::Error::Invalid(format!(
					"The {variant:?} image is not configured"
				)));
			}
		};
		Ok(image)
	}

	/// Record the resolved digest with the first lease. Pod creation must never
	/// take a Tenant or Workspace write lock to decide which image to use.
	pub(crate) fn pin_images(
		&self,
		before: &WorkspaceState,
		state: &mut WorkspaceState,
	) -> app::Result<()> {
		let mut pins = Vec::new();
		for (&id, task) in &state.tasks {
			// Reject an unavailable selection while the Requester can still fix it.
			if !before.tasks.contains_key(&id) {
				for pin in &task.agents {
					if let Some(agent) = state.registry.agents.get(pin)
						&& !agent.definition.engine.harness_kind().is_external()
					{
						self.image_for(task, agent.definition.uses.base_image)?;
					}
				}
			}
			for run in task.runs.values() {
				if run.phase != aidash_domain::RunPhase::Running
					|| before
						.tasks
						.get(&id)
						.and_then(|old| old.runs.get(&run.id))
						.is_some_and(|old| old.execution_generation == run.execution_generation)
					|| task.kept::<String>(run.id, "execution_image")?.is_some()
				{
					continue;
				}
				let Ok(definition) = state.definition(run) else {
					continue;
				};
				if definition.agent.engine.harness_kind().is_external() {
					continue;
				}
				let image = self.image_for(task, definition.agent.uses.base_image)?;
				pins.push((id, run.id, image));
			}
		}
		for (id, run, image) in pins {
			state.task_mut(id)?.keep(run, "execution_image", &image)?;
		}
		Ok(())
	}

	pub async fn ensure_pod(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		lease: &PodLease,
		slots: u32,
	) -> app::Result<PodReceipt> {
		let image = match lease.scope {
			SessionScope::Trial { .. } => self.image.clone(),
			SessionScope::Run(auth) => {
				let pin = store
					.read_task(
						outside,
						auth.workspace_id,
						auth.task_id,
						move |state, now| {
							state.admit(auth, now)?;
							state
								.task(auth.task_id)?
								.kept::<String>(auth.run_id, "execution_image")
						},
					)
					.await?;
				if let Some(image) = pin {
					image
				} else {
					// A Deployment can enable its Runner after this lease started.
					let runner = self.clone();
					store
						.transact_task(
							outside,
							auth.workspace_id,
							auth.task_id,
							move |state, now| {
								let run = state.admit(auth, now)?;
								let task = state.task(auth.task_id)?;
								if let Some(pin) =
									task.kept::<String>(auth.run_id, "execution_image")?
								{
									return Ok(pin);
								}
								let definition = state.definition(run)?;
								let image = runner
									.image_for(task, definition.agent.uses.base_image)?
									.to_owned();
								state.task_mut(auth.task_id)?.keep(
									auth.run_id,
									"execution_image",
									&image,
								)?;
								Ok(image)
							},
						)
						.await?
				}
			}
		};
		self.ensure_image(store, outside, lease, slots, &image)
			.await
	}

	async fn ensure_image(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		lease: &PodLease,
		slots: u32,
		image: &str,
	) -> app::Result<PodReceipt> {
		match self
			.http
			.pod(lease)
			.ensure(outside, image, slots, None)
			.await
		{
			Ok(receipt) => Ok(receipt),
			Err(err) => {
				let SessionScope::Run(auth) = lease.scope else {
					return Err(err);
				};
				let Some(older) = NonZeroU64::new(lease.pod_generation.get() - 1).filter(|_| {
					RunnerRefusal::of(&err)
						.is_some_and(|r| r.code == ExecutionPodErrorCode::StaleGeneration)
				}) else {
					return Err(err);
				};
				// It ends only what this generation replaced, so it asks for no newer lease.
				let retiring = self::lease(lease.scope);
				self.http.pod(&retiring).retire(outside, older).await?;
				let expires_at = active_run_lease_expiry(store, outside, auth).await?;
				let refreshed = lease_at(lease.scope, expires_at);
				self.http
					.pod(&refreshed)
					.ensure(outside, image, slots, None)
					.await
			}
		}
	}
}

async fn active_run_lease_expiry(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> app::Result<DateTime<Utc>> {
	store
		.read_workspace(outside, auth.workspace_id, move |state, now| {
			let run = state.admit(auth, now)?;
			Ok(run
				.lease_expires_at
				.filter(|end| *end > now)
				.unwrap_or_else(|| now + chrono::Duration::minutes(1)))
		})
		.await
}

pub(crate) fn lease_at(scope: SessionScope, expires_at: DateTime<Utc>) -> PodLease {
	let pod_generation = match scope {
		SessionScope::Run(auth) => {
			NonZeroU64::new(auth.generation.get() as u64).unwrap_or(NonZeroU64::MIN)
		}
		SessionScope::Trial { .. } => NonZeroU64::MIN,
	};
	PodLease {
		scope,
		pod_id: scope.id(),
		pod_generation,
		capacity: configured_capacity(),
		expires_at,
	}
}

pub(crate) fn lease(scope: SessionScope) -> PodLease {
	lease_at(scope, Utc::now() + chrono::Duration::minutes(1))
}

pub(crate) async fn retire_run_pods(
	store: &Store,
	outside: &mut OutsideTx,
	space: aidash_domain::ScratchSpace,
) {
	let Ok(Some(runner)) = Runner::for_agents(store).await else {
		return;
	};
	let Ok(Some(generation)) = store
		.read_workspace(outside, space.workspace_id, move |state, _| {
			Ok(state
				.task(space.task_id)
				.ok()
				.and_then(|t| t.runs.get(&space.run_id))
				.map(|r| r.execution_generation))
		})
		.await
	else {
		return;
	};
	if generation.get() <= 0 {
		return;
	}
	let lease = lease(SessionScope::Run(RunAuthority {
		workspace_id: space.workspace_id,
		task_id: space.task_id,
		run_id: space.run_id,
		generation,
	}));
	let pod = runner.http.pod(&lease);
	if let Err(error) = pod.retire(outside, lease.pod_generation).await {
		tracing::warn!(%error, run_id = %space.run_id, "Pods of an ended Run were not retired");
	}
	// Only the last generation can still own a volume: the others went with their Pods.
	if let Err(error) = pod.release(outside, None).await {
		tracing::warn!(%error, run_id = %space.run_id, "Pod release failed");
	}
}

struct Commands {
	store: Store,
	runner: Runner,
}

async fn sandbox(store: &Store) -> app::Result<ScriptSandbox> {
	let runner = Runner::configured()
		.await?
		.ok_or_else(|| app::Error::Unavailable("Runner disabled".into()))?;
	Ok(ScriptSandbox {
		runner: runner.http.clone(),
		access: Arc::new(Commands {
			store: store.clone(),
			runner,
		}),
		example_seconds: NonZeroU32::new(60).unwrap(),
	})
}

fn scope(request: &ScriptRun<'_>) -> SessionScope {
	match request.call.caller {
		ScriptCaller::Run(authority) => SessionScope::Run(authority),
		ScriptCaller::Duty(_) | ScriptCaller::Person(_) => SessionScope::Trial {
			place: TrialPlace::Workspace(request.call.workspace_id),
			id: request.operation_id,
		},
	}
}

/// When the lease of a Run ends, if somebody holds it.
async fn lease_end(
	tx: &mut Tx,
	ws: WorkspaceId,
	run: aidash_domain::ids::RunId,
) -> Result<Option<DateTime<Utc>>> {
	let column = |name| Expr::col(Alias::new(name));
	// orm-query-exception: single-column projection avoids loading multi-megabyte context_state JSONB across all Runs
	let (sql, args) = Query::select()
		.column(Alias::new("lease_expires_at"))
		.from(Alias::new("task_runs"))
		.and_where(column("workspace_id").eq(Expr::value(ws.get())))
		.and_where(column("id").eq(Expr::value(run.get())))
		.and_where(column("lease_expires_at").is_not_null())
		.build(PostgresQueryBuilder);
	let row = TransactionExecutor::fetch_optional(tx, &sql, convert_values(args)).await?;
	Ok(row.map(|row| row.get("lease_expires_at")).transpose()?)
}

impl Commands {
	async fn recheck(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
		action: ScriptAction,
	) -> app::Result<PodLease> {
		let ws = request.call.workspace_id;
		let digest = request.call.request_sha256()?;
		let mut lease = lease(scope(request));
		self.store
			.workspace_tx(outside, ws, async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				let row = scripts::find_call(tx, request.call, &digest)
					.await?
					.filter(|r| r.id == request.operation_id && r.status == "running")
					.ok_or_else(denied)?;
				if action == ScriptAction::Start {
					if request.resumed
						|| now
							>= row.started_at
								+ chrono::Duration::seconds(i64::from(request.seconds.get()))
					{
						return Err(denied());
					}
					let tool = scripts::enabled(tx, request.call, now).await?;
					let saved = script_version(&tool)?;
					if request.version.config != saved.config
						|| request.version.artifacts != saved.artifacts
					{
						return Err(denied());
					}
					if let ScriptCaller::Run(auth) = request.call.caller {
						lease.expires_at =
							lease_end(tx, ws, auth.run_id).await?.ok_or_else(denied)?;
					}
				}
				Ok(lease)
			})
			.await
			.map_err(Into::into)
	}
}

#[async_trait]
impl ScriptAccess for Commands {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
		action: ScriptAction,
	) -> app::Result<(PodLease, Option<EgressCredential>)> {
		let mut lease = self.recheck(outside, request, action).await?;
		let mut credential = None;
		if action == ScriptAction::Start {
			self.runner
				.ensure_pod(&self.store, outside, &lease, 1)
				.await?;
			lease = self.recheck(outside, request, action).await?;
			if !request.version.config.declared_effects.is_empty() {
				credential = Some(sdk::proxy_credential(
					&self.store,
					request.call,
					request.operation_id,
				)?);
			}
		}
		Ok((lease, credential))
	}
}

async fn discard(runner: &RunnerHttp, outside: &mut OutsideTx, request: &ScriptRun<'_>) {
	let scope = scope(request);
	if let SessionScope::Trial { .. } = scope {
		let lease = lease(scope);
		let _ = runner
			.pod(&lease)
			.stop(outside, &scope.id().to_string())
			.await;
		if let Err(error) = runner.pod(&lease).release(outside, None).await {
			tracing::warn!(%error,operation=%request.operation_id,"Script Pod release failed");
		}
	}
}

#[async_trait]
impl ScriptRunner for Store {
	async fn example(
		&self,
		outside: &mut OutsideTx,
		operation_id: Uuid,
		version: &ScriptVersion,
		input: &Value,
	) -> app::Result<ScriptReceipt> {
		sandbox(self)
			.await?
			.example(outside, operation_id, version, input)
			.await
	}
	async fn start_or_poll(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
	) -> std::result::Result<ScriptReceipt, ScriptFailure> {
		let sandbox = sandbox(self).await.map_err(ScriptFailure::Transport)?;
		let result = sandbox.start_or_poll(outside, request).await;
		if matches!(&result,Ok(receipt) if receipt.status!=ScriptStatus::Running && receipt.check(request.operation_id).is_ok())
			|| matches!(
				&result,
				Err(ScriptFailure::Remote {
					status: 400..=499,
					..
				})
			) {
			discard(&sandbox.runner, outside, request).await;
		}
		result
	}
	async fn stop(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
	) -> app::Result<ScriptReceipt> {
		let sandbox = sandbox(self).await?;
		let receipt = sandbox.stop(outside, request).await?;
		if receipt.status != ScriptStatus::Running && receipt.check(request.operation_id).is_ok() {
			discard(&sandbox.runner, outside, request).await;
		}
		Ok(receipt)
	}
}

#[cfg(test)]
mod tests {
	mod commands;

	use super::*;
	use crate::{
		database::test_root,
		testing::{hire, rival, workspace},
	};
	use aidash_domain::{
		ids::IdentityId,
		task::{GoalText, NewTask, TaskLimits},
	};
	use aidash_integrations::runner::fixture::Fixture;
	use app::ports::WorkspaceRepository;
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	use rstest::rstest;
	use serde_json::json;
	use std::sync::{
		Mutex,
		atomic::{AtomicBool, Ordering},
	};

	#[test]
	fn pod_capacity_honors_capability_profile_working_bytes_and_cpu() {
		let profile = br#"{
			"admission": true,
			"cpu": 1.5,
			"memory_bytes": 2147483648,
			"working_bytes": 1073741824
		}"#;
		assert_eq!(
			capacity_from_slice(profile).unwrap(),
			PodCapacity {
				cpu_millis: 1500,
				memory_bytes: 2_147_483_648,
				storage_bytes: 1_073_741_824,
			}
		);
	}

	#[test]
	fn pod_capacity_prefers_explicit_storage_and_falls_back_to_defaults_on_zeros() {
		let explicit = br#"{
			"cpu_millis": 750,
			"cpu": 2.0,
			"storage_bytes": 4294967296,
			"working_bytes": 1073741824
		}"#;
		assert_eq!(
			capacity_from_slice(explicit).unwrap(),
			PodCapacity {
				cpu_millis: 750,
				memory_bytes: PodCapacity::default().memory_bytes,
				storage_bytes: 4_294_967_296,
			}
		);
		let zeros = br#"{"cpu": 0, "memory_bytes": 0, "working_bytes": 0}"#;
		assert_eq!(capacity_from_slice(zeros).unwrap(), PodCapacity::default());
	}

	#[test]
	fn a_profile_without_external_agents_says_what_is_missing() {
		let runner = |runner: Value, egress: Value| {
			let mut profile = serde_json::json!({
				"admission": true, "egress": egress,
				"runner": {"endpoint": "https://runner.test", "image": "runner"},
			});
			let settings = profile["runner"].as_object_mut().unwrap();
			settings.extend(runner.as_object().unwrap().clone());
			Runner::of(serde_json::from_value(profile).unwrap()).unwrap()
		};
		let url = "http://backend:8080/";
		for (settings, missing) in [
			(serde_json::json!({}), "external_agent_jobs"),
			(
				serde_json::json!({"acp_control_url": url}),
				"external_agent_jobs",
			),
			(
				serde_json::json!({"external_agent_jobs": true}),
				"acp_control_url",
			),
			(
				serde_json::json!({"external_agent_jobs": true, "acp_control_url": " "}),
				"acp_control_url",
			),
		] {
			let error = runner(settings, serde_json::json!({}))
				.external_agents()
				.err()
				.unwrap()
				.to_string();
			assert!(error.contains(missing), "{error}");
		}
		let enabled = serde_json::json!({"external_agent_jobs": true, "acp_control_url": url});
		// Only a Connection needs the gateway. A person's own account does not.
		let agents = runner(enabled.clone(), serde_json::json!({}));
		let agents = agents.external_agents().unwrap();
		assert_eq!(agents.control_url, "http://backend:8080");
		let (tenant, ws) = (Uuid::from_u128(1).into(), Uuid::from_u128(2).into());
		let error = agents.gateway(tenant, ws).unwrap_err().to_string();
		assert!(error.contains("egress.endpoint"), "{error}");
		let egress = serde_json::json!({"endpoint": "http://egress"});
		let agents = runner(enabled, egress);
		let agents = agents.external_agents().unwrap();
		assert_eq!(agents.gateway(tenant, ws).unwrap(), "http://egress");
		assert!(Runner::of(Profile::default()).is_none());
	}

	#[test]
	fn pod_lease_tracks_run_execution_generation_across_slot_rollovers() {
		let ws = WorkspaceId::from(Uuid::from_u128(1));
		let task = aidash_domain::ids::TaskId::from(Uuid::from_u128(2));
		let run = aidash_domain::ids::RunId::from(Uuid::from_u128(3));
		let auth = RunAuthority {
			workspace_id: ws,
			task_id: task,
			run_id: run,
			generation: aidash_domain::ids::ExecutionGeneration::try_from(7_i64).unwrap(),
		};
		let run_lease = lease_at(SessionScope::Run(auth), Utc::now());
		assert_eq!(run_lease.pod_generation.get(), 7);
		let trial_lease = lease_at(
			SessionScope::Trial {
				place: TrialPlace::Workspace(ws),
				id: Uuid::from_u128(4),
			},
			Utc::now(),
		);
		assert_eq!(trial_lease.pod_generation.get(), 1);
	}

	/// The Runner of a Run whose Pod of generation 1 still lives. It counts what it is asked.
	struct OldPod {
		images: Arc<Mutex<Vec<String>>>,
		requests: Arc<Mutex<Vec<String>>>,
		_front: Fixture,
		_server: MockServiceWorker,
	}

	impl OldPod {
		async fn start(store: &mut Store) -> Self {
			let requests = Arc::new(Mutex::new(Vec::new()));
			let images = Arc::new(Mutex::new(Vec::new()));
			let recorded = images.clone();
			let server = MockServiceWorker::new();
			let (seen, is_live) = (requests.clone(), AtomicBool::new(true));
			let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/[a-z]+/[a-z]+$").unwrap();
			server.handle(rest::post(route).respond_with(move |request| {
				let body: Value = request.body_json().unwrap();
				let call = request.url.rsplitn(3, '/').take(2).collect::<Vec<_>>();
				let call = format!("{}/{}", call[1], call[0]);
				seen.lock().unwrap().push(call.clone());
				if call == "pods/ensure" {
					recorded
						.lock()
						.unwrap()
						.push(body["image"].as_str().unwrap().to_owned());
				}
				let generation = body["placement"]["pod_generation"].as_u64().unwrap();
				let refused = || {
					let refusal = json!({"code": "stale_generation", "message": "stale"});
					MockResponse::json(refusal).with_status(409)
				};
				match call.as_str() {
					"pods/ensure" if is_live.load(Ordering::SeqCst) => refused(),
					"pods/ensure" => MockResponse::json(json!({
						"protocol": "aidash-runner/3", "pod": "new", "claim": "new-scratch",
						"reset": false, "image_changed": false, "claim_uid": null, "clears": 0,
					})),
					"pods/stop" if generation == 1 => {
						is_live.store(false, Ordering::SeqCst);
						MockResponse::json(json!({"stopped": true}))
					}
					"pods/stop" => MockResponse::json(json!({"gone": true})),
					"pods/retire" => {
						assert!(body["through_generation"].as_u64().unwrap() <= generation);
						let ended = is_live.swap(false, Ordering::SeqCst);
						let stopped = if ended { json!([1]) } else { json!([]) };
						MockResponse::json(json!({ "stopped": stopped }))
					}
					"layer/release" if generation < LATE => refused(),
					"layer/release" => MockResponse::json(json!({"gone": true})),
					other => panic!("unexpected {other}"),
				}
			}));
			server.start().await;
			let front = Fixture::new(&server.url()).await;
			store.runner = Some(Runner::at(RunnerHttp {
				endpoint: front.endpoint.clone(),
				tls: front.tls(),
			}));
			Self {
				requests,
				images,
				_front: front,
				_server: server,
			}
		}
	}

	const LATE: u64 = 400;
	const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

	/// A Run that a Worker holds in its generation [`LATE`].
	async fn late_run(
		store: &Store,
		ws: WorkspaceId,
		person: IdentityId,
		image: Option<BaseImage>,
	) -> RunAuthority {
		test_root(async |outside| {
			let agent = hire(store, outside, ws, "writer", "Tidy the files.").await;
			store
				.transact(outside, ws, |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Tidy".into(),
						goal: GoalText::parse("Tidy the files.")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = state.start_task(new, &[agent], now)?;
					state.task_mut(task)?.available.base_image = image;
					let run = *state.task(task)?.runs.keys().next().unwrap();
					let row = state.task_mut(task)?.runs.get_mut(&run).unwrap();
					row.execution_generation = (LATE as i64 - 1).try_into()?;
					state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)
				})
				.await
				.unwrap()
		})
		.await
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn task_image_is_pinned_across_pod_replacement_and_configuration_changes() {
		let (_db, mut store, ws, person) = workspace().await;
		let pod = OldPod::start(&mut store).await;
		let first = format!("office@sha256:{}", "a".repeat(64));
		store
			.runner
			.as_mut()
			.unwrap()
			.images
			.insert(BaseImage::Office, first.clone());
		let auth = late_run(&store, ws, person, Some(BaseImage::Office)).await;
		let mut runner = store.runner.clone().unwrap();
		let lease = lease(SessionScope::Run(auth));
		test_root(async |outside| {
			runner.ensure_pod(&store, outside, &lease, 1).await.unwrap();
			runner.images.insert(
				BaseImage::Office,
				format!("office@sha256:{}", "b".repeat(64)),
			);
			runner.ensure_pod(&store, outside, &lease, 1).await.unwrap();
		})
		.await;
		assert_eq!(*pod.images.lock().unwrap(), vec![first; 3]);
	}

	#[rstest]
	#[case::alone(false)]
	#[case::beside_a_change_of_the_tenant(true)]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_late_generation_replaces_an_old_pod_in_three_requests(#[case] is_locked: bool) {
		let (_db, mut store, ws, person) = workspace().await;
		let pod = OldPod::start(&mut store).await;
		let auth = late_run(&store, ws, person, None).await;
		let rival = match is_locked {
			true => Some(rival(&store, ws).await),
			false => None,
		};
		let runner = store.runner.clone().unwrap();
		let lease = lease(SessionScope::Run(auth));
		let receipt = test_root(async |outside| {
			let ensured = runner.ensure_pod(&store, outside, &lease, 1);
			tokio::time::timeout(PATIENCE, ensured).await
		})
		.await;
		let requests = pod.requests.lock().unwrap().clone();
		let count = requests.len();
		assert!(
			count <= 3,
			"{count} requests: {:?}",
			requests.iter().take(5).collect::<Vec<_>>()
		);
		assert_eq!(requests, ["pods/ensure", "pods/retire", "pods/ensure"]);
		let receipt = receipt.expect("waited for the lock of the Tenant").unwrap();
		assert_eq!(receipt.pod, "new");
		if let Some(rival) = rival {
			rival.rollback().await.unwrap();
		}
	}

	#[rstest]
	#[case::alone(false)]
	#[case::beside_a_change_of_the_tenant(true)]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_late_run_gives_its_pods_back_in_two_requests(#[case] is_locked: bool) {
		let (_db, mut store, ws, person) = workspace().await;
		let pod = OldPod::start(&mut store).await;
		let auth = late_run(&store, ws, person, None).await;
		let rival = match is_locked {
			true => Some(rival(&store, ws).await),
			false => None,
		};
		let space = aidash_domain::ScratchSpace {
			workspace_id: ws,
			task_id: auth.task_id,
			run_id: auth.run_id,
		};
		let retired = test_root(async |outside| {
			tokio::time::timeout(PATIENCE, retire_run_pods(&store, outside, space)).await
		})
		.await;
		let requests = pod.requests.lock().unwrap().clone();
		let count = requests.len();
		assert!(
			count <= 2,
			"{count} requests: {:?}",
			requests.iter().take(5).collect::<Vec<_>>()
		);
		retired.expect("waited for the lock of the Tenant");
		assert_eq!(requests, ["pods/retire", "layer/release"]);
		if let Some(rival) = rival {
			rival.rollback().await.unwrap();
		}
	}
}
