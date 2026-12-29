//! The Runner sees the same immutable Script and operation on every poll.
//! Only the first Start allocates a Pod. Observe and Stop must never create one.
use super::*;
use aidash_domain::scratch::execution_pod::PodCapacity;
use aidash_integrations::{
	runner::{PodLease, RunnerHttp},
	sandbox::{ScriptAccess, ScriptAction, ScriptSandbox},
};
use aidash_runner_protocol::EgressCredential;
use app::{
	ports::tools::SessionScope,
	script_tools::{
		ScriptCaller, ScriptFailure, ScriptReceipt, ScriptRun, ScriptRunner, ScriptStatus,
		ScriptVersion,
	},
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::{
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
}

#[derive(Deserialize)]
struct Settings {
	endpoint: String,
	image: String,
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
	pub http: Arc<RunnerHttp>,
	pub image: String,
}

impl Runner {
	pub async fn configured() -> app::Result<Option<Self>> {
		let Some(path) = std::env::var_os("AIDASH_CAPABILITY_PROFILE") else {
			return Ok(None);
		};
		let profile: Profile = serde_json::from_slice(
			&tokio::fs::read(path)
				.await
				.map_err(|_| app::Error::Unavailable("Runner profile".into()))?,
		)?;
		let Some(settings) = profile.runner.filter(|_| profile.admission) else {
			return Ok(None);
		};
		Ok(Some(Self {
			http: Arc::new(RunnerHttp {
				endpoint: settings.endpoint,
				tls: Default::default(),
			}),
			image: settings.image,
		}))
	}
}

pub(crate) fn lease_at(scope: SessionScope, expires_at: DateTime<Utc>) -> PodLease {
	PodLease {
		scope,
		pod_id: scope.id(),
		pod_generation: NonZeroU64::MIN,
		capacity: configured_capacity(),
		expires_at,
	}
}

pub(crate) fn lease(scope: SessionScope) -> PodLease {
	lease_at(scope, Utc::now() + chrono::Duration::minutes(1))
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
			workspace_id: request.call.workspace_id,
			id: request.operation_id,
		},
	}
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
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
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
					let saved = scripts::unpack(&tool)?.0;
					if request.version.config != saved.config
						|| request.version.artifacts != saved.artifacts
					{
						return Err(denied());
					}
					if let ScriptCaller::Run(auth) = request.call.caller {
						lease.expires_at = TaskRuns::rows(tx, ws.get())
							.await?
							.into_iter()
							.find(|r| r.id == auth.run_id.get())
							.and_then(|r| r.lease_expires_at)
							.ok_or_else(denied)?;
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
				.http
				.pod(&lease)
				.ensure(outside, &self.runner.image, 1, None)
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
	if let SessionScope::Trial { .. } = scope
		&& let Err(error) = runner.pod(&lease(scope)).release(outside, None).await
	{
		tracing::warn!(%error,operation=%request.operation_id,"Script Pod release failed");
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
	use super::*;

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
}
