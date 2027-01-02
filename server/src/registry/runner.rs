//! The Runner sees the same immutable Script and operation on every poll.
//! Only the first Start allocates a Pod. Observe and Stop must never create one.
use super::*;
use aidash_domain::{
	AcceleratorRequest, PodNeeds, PodReason, RuntimeKind,
	custom_image::{Architecture, PinnedImage},
	scratch::execution_pod::PodCapacity,
	task::specialist::BaseImage,
};
use aidash_integrations::{
	image_registry::{DestinationRegistryConfig, OciImageRegistry, auth::RegistryCredentialSource},
	inspection::{HttpInspector, InspectorConfig},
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
	inspection: Option<InspectionProfile>,
	#[serde(default)]
	egress: Egress,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct InspectionLimitsProfile {
	#[serde(default)]
	pub registrations_per_month: Option<u32>,
	#[serde(default)]
	pub bytes_per_month: Option<u64>,
	#[serde(default)]
	pub concurrent: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct InspectionProfile {
	#[serde(default)]
	pub provider: String,
	#[serde(default)]
	pub endpoint: String,
	#[serde(default)]
	pub reserved_slots: Option<u32>,
	#[serde(default)]
	pub recheck_hours: Option<u32>,
	#[serde(default)]
	pub dormant_days: Option<u32>,
	#[serde(default)]
	pub retirement_grace_days: Option<u32>,
	#[serde(default)]
	pub limits: Option<InspectionLimitsProfile>,
}

#[derive(Deserialize)]
struct Settings {
	#[serde(default)]
	images: BTreeMap<BaseImage, String>,
	endpoint: String,
	image: String,
	#[serde(default)]
	external_agent_image: Option<String>,
	#[serde(default)]
	custom_images: Option<CustomImagesProfile>,
	#[serde(default)]
	runtime: RuntimeKind,
	#[serde(default)]
	accelerators: Vec<AcceleratorRequest>,
	#[serde(default)]
	external_agent_jobs: bool,
	acp_control_url: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct CustomImagesProfile {
	#[serde(default)]
	pub enabled: bool,
	#[serde(default)]
	pub registry_push_url: Option<String>,
	#[serde(default)]
	pub registry_pull_prefix: Option<String>,
	#[serde(default)]
	pub registry_username: Option<String>,
	#[serde(default)]
	pub registry_password_env: Option<String>,
	#[serde(default)]
	pub inspector_endpoint: Option<String>,
	#[serde(default)]
	pub inspector_token_env: Option<String>,
	#[serde(default)]
	pub max_image_bytes: Option<u64>,
	#[serde(default)]
	pub storage_quota_bytes: Option<u64>,
	#[serde(default)]
	pub retirement_grace_days: Option<u32>,
	#[serde(default)]
	pub dormant_days: Option<u32>,
	#[serde(default)]
	pub allowed_architectures: Vec<Architecture>,
	#[serde(default)]
	pub recheck_hours: Option<u32>,
	#[serde(default)]
	pub registrations_per_month: Option<u32>,
	#[serde(default)]
	pub bytes_per_month: Option<u64>,
	#[serde(default)]
	pub concurrent_inspections: Option<u32>,
}

#[derive(Default, Deserialize)]
struct Egress {
	endpoint: Option<String>,
	#[serde(default)]
	tenant_endpoints: BTreeMap<String, String>,
	#[serde(default)]
	tenant_groups: BTreeMap<String, String>,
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
	/// Whether an Egress gateway endpoint is configured for `tenant` (and optional `workspace`)
	/// (ADR 0295 OA6, M1). Never grants isolation to Tenant B merely because Tenant A has a
	/// dedicated endpoint.
	pub fn has_gateway_for(&self, tenant: TenantId, workspace: Option<WorkspaceId>) -> bool {
		self.gateways.contains_key(&tenant.to_string())
			|| workspace.is_some_and(|ws| self.gateways.contains_key(&ws.to_string()))
			|| self.gateway.is_some()
	}

	/// Whether `tenant` itself or any Workspace belonging to `tenant` has an Egress gateway
	/// endpoint (ADR 0295 M-R2-04). Used by Tenant-level operations (sign-in, Tenant Registry)
	/// so Workspace-only gateway configs stay consistent with Workspace execution and UI.
	pub fn has_gateway_for_any(
		&self,
		tenant: TenantId,
		workspaces: impl IntoIterator<Item = WorkspaceId>,
	) -> bool {
		self.has_gateway_for(tenant, None)
			|| workspaces
				.into_iter()
				.any(|ws| self.gateways.contains_key(&ws.to_string()))
	}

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
	pub external_agent_image: Option<String>,
	pub custom_images: CustomImagesProfile,
	pub inspection: Option<InspectionProfile>,
	needs: PodNeeds,
	/// Or why this Deployment runs none.
	external_agents: std::result::Result<ExternalAgents, &'static str>,
	/// Tenant-level Egress IP group assignments parsed from `egress.tenant_groups`
	/// (ADR 0295 M-R2-10).
	egress_tenant_groups: std::collections::HashMap<TenantId, String>,
}

/// Server-side attachment metadata returned alongside [`PodReceipt`] so callers can
/// distinguish initial Pod seeding and replacement recovery from same-Pod re-ensures
/// (ADR 0295 R2-H1, R2-M7, R3-L2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnsuredPodMeta {
	/// Replacement reason when this incarnation replaced a previous Pod (`pod_generation > 1`).
	pub replaced_reason: Option<PodReason>,
	/// Resolved base image pinned for this Pod.
	pub image: String,
}

impl Runner {
	/// One that a test answers for.
	#[cfg(test)]
	pub(crate) fn at(http: RunnerHttp) -> Self {
		Self {
			http: Arc::new(http),
			image: "runner".into(),
			external_agent_image: None,
			custom_images: CustomImagesProfile::default(),
			inspection: None,
			images: Default::default(),
			needs: PodNeeds::default(),
			external_agents: Ok(ExternalAgents {
				control_url: "https://server.test".into(),
				gateway: Some("https://gateway.test".into()),
				gateways: BTreeMap::new(),
			}),
			egress_tenant_groups: Default::default(),
		}
	}

	/// One of a Deployment that runs no External Agents.
	#[cfg(test)]
	pub(crate) fn without_external_agents() -> Self {
		let runner = serde_json::json!({"endpoint": "https://runner.test", "image": "runner"});
		let profile = serde_json::json!({"admission": true, "runner": runner});
		Self::of(serde_json::from_value(profile).unwrap()).unwrap()
	}

	/// Test Runner profile that advertises an Egress gateway without talking over the network.
	#[cfg(test)]
	pub(crate) fn with_gateway_only() -> Self {
		let profile = serde_json::json!({
			"admission": true,
			"runner": {
				"endpoint": "https://runner.test",
				"image": "runner",
				"external_agent_jobs": true,
				"acp_control_url": "https://server.test"
			},
			"egress": {
				"endpoint": "https://gateway.test"
			}
		});
		Self::of(serde_json::from_value(profile).unwrap()).unwrap()
	}

	/// Build a test `Runner` directly from a JSON capability profile value.
	#[cfg(test)]
	pub(crate) fn from_profile_value_for_test(profile: Value) -> Option<Self> {
		Self::of(serde_json::from_value(profile).ok()?)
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

	/// Live isolation facts for `tenant` (and optional `workspace`), sharing the exact same
	/// capability-profile parsing and endpoint resolution as [`Self::for_agents`] and
	/// [`ExternalAgents::gateway`] (ADR 0295 OA6, M1).
	///
	/// In production (`not(test)`), always reads `AIDASH_CAPABILITY_PROFILE` through a short-lived
	/// cache invalidated on path/mtime/size changes or after 10 s instead of pinning to startup
	/// `store.runner`.
	pub(crate) fn isolation_for(
		store: &Store,
		tenant: TenantId,
		workspace: Option<WorkspaceId>,
	) -> aidash_domain::external_agent::IsolationFacts {
		#[cfg(test)]
		if let Some(runner) = &store.runner {
			return aidash_domain::external_agent::IsolationFacts {
				has_gateway: runner
					.external_agents()
					.is_ok_and(|agents| agents.has_gateway_for(tenant, workspace)),
				has_delegated_sandbox: runner.external_agents().is_ok(),
			};
		}
		let _ = store;
		Self::configured_isolation_for(tenant, workspace)
	}

	/// Live isolation facts from `AIDASH_CAPABILITY_PROFILE` (without a test `Store` override).
	pub(crate) fn configured_isolation_for(
		tenant: TenantId,
		workspace: Option<WorkspaceId>,
	) -> aidash_domain::external_agent::IsolationFacts {
		let agents =
			Self::configured_cached().and_then(|runner| runner.external_agents().ok().cloned());
		let has_gateway = agents
			.as_ref()
			.is_some_and(|agents| agents.has_gateway_for(tenant, workspace));
		let has_delegated_sandbox = agents.is_some();
		aidash_domain::external_agent::IsolationFacts {
			has_gateway,
			has_delegated_sandbox,
		}
	}

	/// Live Tenant-level isolation facts checking both the Tenant and all of its Workspaces so
	/// Workspace-only gateway endpoints remain consistent across sign-in, Registry, and UI
	/// (ADR 0295 M-R2-04).
	pub(crate) fn isolation_for_tenant_workspaces(
		store: &Store,
		tenant: TenantId,
		workspaces: impl IntoIterator<Item = WorkspaceId>,
	) -> aidash_domain::external_agent::IsolationFacts {
		#[cfg(test)]
		if let Some(runner) = &store.runner {
			return aidash_domain::external_agent::IsolationFacts {
				has_gateway: runner
					.external_agents()
					.is_ok_and(|agents| agents.has_gateway_for_any(tenant, workspaces)),
				has_delegated_sandbox: runner.external_agents().is_ok(),
			};
		}
		let _ = store;
		Self::configured_isolation_for_tenant_workspaces(tenant, workspaces)
	}

	pub(crate) fn configured_isolation_for_tenant_workspaces(
		tenant: TenantId,
		workspaces: impl IntoIterator<Item = WorkspaceId>,
	) -> aidash_domain::external_agent::IsolationFacts {
		let agents =
			Self::configured_cached().and_then(|runner| runner.external_agents().ok().cloned());
		let has_gateway = agents
			.as_ref()
			.is_some_and(|agents| agents.has_gateway_for_any(tenant, workspaces));
		let has_delegated_sandbox = agents.is_some();
		aidash_domain::external_agent::IsolationFacts {
			has_gateway,
			has_delegated_sandbox,
		}
	}

	/// Parse `egress.tenant_groups` from the active capability profile for standalone Egress
	/// gateways so dedicated IP groups accept ACP traffic for their assigned Tenants
	/// (ADR 0295 M-R2-10).
	pub(crate) fn egress_tenant_groups(
		store: &Store,
	) -> std::collections::HashMap<TenantId, String> {
		#[cfg(test)]
		if let Some(runner) = &store.runner {
			return runner.egress_tenant_groups.clone();
		}
		let _ = store;
		Self::configured_cached()
			.map(|runner| runner.egress_tenant_groups)
			.unwrap_or_default()
	}

	fn configured_cached() -> Option<Self> {
		let path = std::env::var_os("AIDASH_CAPABILITY_PROFILE")?;
		Self::configured_cached_at(path.as_os_str())
	}

	fn configured_cached_at(path: &std::ffi::OsStr) -> Option<Self> {
		use std::{
			ffi::OsString,
			sync::Mutex,
			time::{Duration, Instant, SystemTime},
		};
		#[derive(Clone, PartialEq, Eq)]
		struct Stamp {
			path: OsString,
			exists: bool,
			modified: Option<SystemTime>,
			len: u64,
			#[cfg(unix)]
			ino: Option<u64>,
		}
		struct Entry {
			until: Instant,
			stamp: Stamp,
			runner: Option<Runner>,
		}
		static CACHE: OnceLock<Mutex<Option<Entry>>> = OnceLock::new();
		const TTL: Duration = Duration::from_secs(10);

		let meta = std::fs::metadata(path).ok();
		let stamp = Stamp {
			path: path.to_os_string(),
			exists: meta.is_some(),
			modified: meta.as_ref().and_then(|m| m.modified().ok()),
			len: meta.as_ref().map_or(0, |m| m.len()),
			#[cfg(unix)]
			ino: meta.as_ref().map(|m| {
				use std::os::unix::fs::MetadataExt as _;
				m.ino()
			}),
		};
		let cache = CACHE.get_or_init(|| Mutex::new(None));
		if let Ok(guard) = cache.lock()
			&& let Some(entry) = guard.as_ref()
			&& Instant::now() < entry.until
			&& entry.stamp == stamp
		{
			return entry.runner.clone();
		}
		let runner = std::fs::read(path)
			.ok()
			.and_then(|raw| serde_json::from_slice::<Profile>(&raw).ok())
			.and_then(Self::of);
		if let Ok(mut guard) = cache.lock() {
			*guard = Some(Entry {
				until: Instant::now() + TTL,
				stamp,
				runner: runner.clone(),
			});
		}
		runner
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
		let gateway = profile
			.egress
			.endpoint
			.map(|url| url.trim().trim_end_matches('/').to_owned())
			.filter(|url| !url.is_empty());
		let gateways = profile
			.egress
			.tenant_endpoints
			.into_iter()
			.filter_map(|(k, v)| {
				let trimmed = v.trim().trim_end_matches('/').to_owned();
				(!trimmed.is_empty()).then_some((k, trimmed))
			})
			.collect();
		let egress_tenant_groups = profile
			.egress
			.tenant_groups
			.into_iter()
			.filter_map(|(k, v)| {
				let tenant = k.parse::<TenantId>().ok()?;
				let group = v.trim().to_owned();
				(!group.is_empty()).then_some((tenant, group))
			})
			.collect();
		let external_agents = match control_url {
			_ if !settings.external_agent_jobs => {
				Err("runner.external_agent_jobs is not enabled in the capability profile")
			}
			None => Err("runner.acp_control_url is missing in the capability profile"),
			Some(control_url) => Ok(ExternalAgents {
				control_url,
				gateway,
				gateways,
			}),
		};
		Some(Self {
			http: Arc::new(RunnerHttp {
				endpoint: settings.endpoint,
				tls: Default::default(),
			}),
			image: settings.image,
			external_agent_image: settings.external_agent_image,
			custom_images: settings.custom_images.unwrap_or_default(),
			inspection: profile.inspection,
			images: settings.images,
			needs: PodNeeds {
				runtime: settings.runtime,
				accelerators: settings.accelerators,
			},
			external_agents,
			egress_tenant_groups,
		})
	}

	/// Image settings exposed into `Registry.image_settings` for domain/application pinning.
	pub(crate) fn image_settings(&self) -> aidash_application::registry::ImageSettings {
		self.image_settings_with_inspector(false)
	}

	pub(crate) fn image_settings_with_inspector(
		&self,
		has_store_inspector: bool,
	) -> aidash_application::registry::ImageSettings {
		let cfg = &self.custom_images;
		let insp = self.inspection.as_ref();
		let has_inspector = has_store_inspector
			|| insp.is_some_and(|i| !i.endpoint.trim().is_empty())
			|| cfg
				.inspector_endpoint
				.as_deref()
				.is_some_and(|s| !s.trim().is_empty())
			|| std::env::var("AIDASH_INSPECTOR_ENDPOINT")
				.ok()
				.is_some_and(|s| !s.trim().is_empty());
		let enabled = if !cfg.enabled {
			Err("runner.custom_images.enabled is false in the capability profile".into())
		} else if !has_inspector {
			Err("custom images require an inspection provider to be configured".into())
		} else {
			Ok(())
		};
		let grace_days = cfg
			.retirement_grace_days
			.or_else(|| insp.and_then(|i| i.retirement_grace_days))
			.unwrap_or(7)
			.min(90);
		let dormant_days = cfg
			.dormant_days
			.or_else(|| insp.and_then(|i| i.dormant_days))
			.unwrap_or(30);
		aidash_application::registry::ImageSettings {
			official: self.images.clone(),
			default_official: Some(self.image.clone()),
			external_agent_image: self.external_agent_image.clone(),
			enabled,
			storage_quota_bytes: cfg.storage_quota_bytes.unwrap_or(0),
			max_image_bytes: cfg.max_image_bytes.unwrap_or(20 * 1024 * 1024 * 1024),
			grace: chrono::Duration::days(i64::from(grace_days)),
			dormant_days: i64::from(dormant_days),
		}
	}

	pub(crate) fn allowed_architectures(&self) -> Vec<Architecture> {
		if self.custom_images.allowed_architectures.is_empty() {
			vec![Architecture::Amd64, Architecture::Arm64]
		} else {
			self.custom_images.allowed_architectures.clone()
		}
	}

	pub(crate) fn inspection_limits(&self) -> aidash_application::images::InspectionLimits {
		let defaults = aidash_application::images::InspectionLimits::default();
		let cfg = &self.custom_images;
		let insp_limits = self.inspection.as_ref().and_then(|i| i.limits.as_ref());
		aidash_application::images::InspectionLimits {
			registrations_per_month: cfg
				.registrations_per_month
				.or_else(|| insp_limits.and_then(|l| l.registrations_per_month))
				.unwrap_or(defaults.registrations_per_month),
			bytes_per_month: cfg
				.bytes_per_month
				.or_else(|| insp_limits.and_then(|l| l.bytes_per_month))
				.unwrap_or(defaults.bytes_per_month),
			concurrent: cfg
				.concurrent_inspections
				.or_else(|| insp_limits.and_then(|l| l.concurrent))
				.unwrap_or(defaults.concurrent),
		}
	}

	pub(crate) fn recheck_hours(&self) -> i64 {
		let hours = self
			.custom_images
			.recheck_hours
			.or_else(|| self.inspection.as_ref().and_then(|i| i.recheck_hours))
			.unwrap_or(20)
			.clamp(1, 23);
		i64::from(hours)
	}

	pub(crate) fn reserved_slots(&self) -> u32 {
		self.inspection
			.as_ref()
			.and_then(|i| i.reserved_slots)
			.unwrap_or(1)
	}

	pub(crate) async fn configured_inspector(
		runner: Option<&Self>,
	) -> app::Result<Option<Arc<dyn app::ports::inspection::ImageInspector>>> {
		if let Some(runner) = runner {
			return runner.build_inspector().await;
		}
		if let Some(path) = std::env::var_os("AIDASH_CAPABILITY_PROFILE") {
			let raw = tokio::fs::read(path)
				.await
				.map_err(|_| app::Error::Unavailable("Runner profile".into()))?;
			let profile: Profile = serde_json::from_slice(&raw)?;
			if let Some(insp) = profile.inspection
				&& !insp.endpoint.trim().is_empty()
			{
				let endpoint = insp.endpoint.trim().to_owned();
				let mut cfg = InspectorConfig::new(endpoint.clone());
				if insp.provider == "bundled" {
					let client = aidash_integrations::runner::RunnerTls::for_inspector()
						.client_for(aidash_domain::workload::Workload::Inspector, &endpoint)
						.await?;
					return Ok(Some(Arc::new(HttpInspector::with_client(cfg, client)?)));
				}
				for env_name in ["AIDASH_INSPECTION_TOKEN", "AIDASH_INSPECTOR_TOKEN"] {
					if let Ok(tok) = std::env::var(env_name)
						&& !tok.trim().is_empty()
					{
						cfg.bearer_token = Some(secrecy::SecretString::from(tok));
						break;
					}
				}
				return Ok(Some(Arc::new(HttpInspector::new(cfg)?)));
			}
		}
		if let Ok(endpoint) = std::env::var("AIDASH_INSPECTOR_ENDPOINT")
			&& !endpoint.trim().is_empty()
		{
			let mut cfg = InspectorConfig::new(endpoint);
			for env_name in ["AIDASH_INSPECTOR_TOKEN", "AIDASH_INSPECTION_TOKEN"] {
				if let Ok(tok) = std::env::var(env_name)
					&& !tok.trim().is_empty()
				{
					cfg.bearer_token = Some(secrecy::SecretString::from(tok));
					break;
				}
			}
			return Ok(Some(Arc::new(HttpInspector::new(cfg)?)));
		}
		Ok(None)
	}

	pub(crate) async fn build_inspector(
		&self,
	) -> app::Result<Option<Arc<dyn app::ports::inspection::ImageInspector>>> {
		if let Some(insp) = &self.inspection
			&& !insp.endpoint.trim().is_empty()
		{
			let endpoint = insp.endpoint.trim().to_owned();
			let mut cfg = InspectorConfig::new(endpoint.clone());
			if insp.provider == "bundled" {
				let client = aidash_integrations::runner::RunnerTls::for_inspector()
					.client_for(aidash_domain::workload::Workload::Inspector, &endpoint)
					.await?;
				return Ok(Some(Arc::new(HttpInspector::with_client(cfg, client)?)));
			}
			for env_name in ["AIDASH_INSPECTION_TOKEN", "AIDASH_INSPECTOR_TOKEN"] {
				if let Ok(tok) = std::env::var(env_name)
					&& !tok.trim().is_empty()
				{
					cfg.bearer_token = Some(secrecy::SecretString::from(tok));
					break;
				}
			}
			return Ok(Some(Arc::new(HttpInspector::new(cfg)?)));
		}
		let endpoint = self
			.custom_images
			.inspector_endpoint
			.clone()
			.or_else(|| std::env::var("AIDASH_INSPECTOR_ENDPOINT").ok())
			.filter(|s| !s.trim().is_empty());
		let Some(endpoint) = endpoint else {
			return Ok(None);
		};
		let mut cfg = InspectorConfig::new(endpoint);
		let token_env = self
			.custom_images
			.inspector_token_env
			.as_deref()
			.unwrap_or("AIDASH_INSPECTOR_TOKEN");
		if let Ok(tok) = std::env::var(token_env)
			&& !tok.trim().is_empty()
		{
			cfg.bearer_token = Some(secrecy::SecretString::from(tok));
		} else if let Ok(tok) = std::env::var("AIDASH_INSPECTION_TOKEN")
			&& !tok.trim().is_empty()
		{
			cfg.bearer_token = Some(secrecy::SecretString::from(tok));
		}
		Ok(Some(Arc::new(HttpInspector::new(cfg)?)))
	}

	pub(crate) fn build_image_registry(
		&self,
		credentials: Arc<dyn RegistryCredentialSource>,
	) -> app::Result<Option<Arc<dyn app::ports::inspection::ImageRegistry>>> {
		let push_url = self
			.custom_images
			.registry_push_url
			.clone()
			.or_else(|| std::env::var("AIDASH_CUSTOM_IMAGES_PUSH_URL").ok())
			.filter(|s| !s.trim().is_empty());
		let Some(push_url) = push_url else {
			return Ok(None);
		};
		let pull_prefix = self
			.custom_images
			.registry_pull_prefix
			.clone()
			.or_else(|| std::env::var("AIDASH_CUSTOM_IMAGES_PULL_PREFIX").ok())
			.filter(|s| !s.trim().is_empty())
			.unwrap_or_else(|| {
				push_url
					.trim_start_matches("https://")
					.trim_start_matches("http://")
					.trim_end_matches('/')
					.to_owned()
			});
		let pass_env = self
			.custom_images
			.registry_password_env
			.as_deref()
			.unwrap_or("AIDASH_CUSTOM_IMAGES_REGISTRY_PASSWORD");
		let password = std::env::var(pass_env)
			.ok()
			.filter(|s| !s.is_empty())
			.map(secrecy::SecretString::from);
		let cfg = DestinationRegistryConfig {
			push_url,
			pull_prefix,
			username: self.custom_images.registry_username.clone(),
			password,
		};
		Ok(Some(Arc::new(OciImageRegistry::new(
			cfg,
			Some(credentials),
		)?)))
	}

	/// What jobs of External Agents need. An error if this Deployment runs none.
	pub fn external_agents(&self) -> app::Result<&ExternalAgents> {
		self.external_agents.as_ref().map_err(|reason| {
			app::Error::Unavailable(format!("External Agents are not enabled here: {reason}"))
		})
	}

	/// Record the resolved digest with the first lease across all engines (internal & ACP).
	pub(crate) fn pin_images(
		&self,
		before: &WorkspaceState,
		state: &mut WorkspaceState,
		now: DateTime<Utc>,
	) -> app::Result<()> {
		Arc::make_mut(&mut state.registry).image_settings = self.image_settings();
		state.pin_images(before, now)
	}

	pub async fn ensure_pod(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		lease: &PodLease,
		slots: u32,
	) -> app::Result<(PodLease, PodReceipt)> {
		let (current, receipt, _) = self
			.ensure_pod_with_meta(store, outside, lease, slots)
			.await?;
		Ok((current, receipt))
	}

	pub(crate) async fn ensure_pod_with_meta(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		lease: &PodLease,
		slots: u32,
	) -> app::Result<(PodLease, PodReceipt, EnsuredPodMeta)> {
		self.needs.validate()?;
		let SessionScope::Run(auth) = lease.scope else {
			let tenant_id = match lease.scope.place() {
				TrialPlace::Tenant(tenant) => tenant.to_string(),
				TrialPlace::Workspace(ws) => store
					.scope(outside, ws)
					.await?
					.tenant()
					.map(|id| id.to_string())
					.ok_or_else(|| app::Error::NotFound("Tenant".into()))?,
			};
			// Retention never overrides withdrawal (`IM38`), including for Trial Pods.
			let trial_digest = self
				.image
				.split_once("@sha256:")
				.map(|(_, hex)| format!("sha256:{hex}"));
			if let Some(digest) = trial_digest {
				let withdrawn = store
					.pool
					.atomic_read_only_with(
						outside,
						&crate::database::scope::DatabaseScope::Global,
						async |tx| {
							use reinhardt::db::orm::Model;
							let row = crate::models::ImageWithdrawals::objects()
								.filter(
									crate::models::ImageWithdrawals::field_digest()
										.eq(digest.clone()),
								)
								.all_with_executor(tx)
								.await?
								.pop();
							Ok::<_, Error>(
								row.filter(|r| r.reinstated_at.is_none()).map(|r| r.reason),
							)
						},
					)
					.await?;
				if let Some(reason) = withdrawn {
					return Err(app::Error::Refused(format!(
						"image_withdrawn: trial image withdrawn ({reason})"
					)));
				}
			}
			let receipt = self
				.http
				.pod(lease)
				.ensure_with_needs(outside, &self.image, slots, None, &self.needs, &tenant_id)
				.await?;
			return Ok((
				*lease,
				receipt,
				EnsuredPodMeta {
					replaced_reason: None,
					image: self.image.clone(),
				},
			));
		};
		let (image, architectures, custom_image_id, delegated_auth) = {
			let pin: Option<(String, Vec<String>, Option<Uuid>, bool)> = store
				.read_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| {
						let run = state.admit(auth, now)?;
						let delegated_auth = state.definition(run).is_ok_and(|def| {
							matches!(
								def.agent.engine,
								aidash_domain::AgentEngine::ExternalAcp {
									harness: aidash_domain::external_agent::Harness::Antigravity,
									connection_id: None,
									..
								}
							)
						});
						let task = state.task(auth.task_id)?;
						if let Some(pinned) = task.pinned_image(auth.run_id)? {
							// Retention never overrides withdrawal (`IM38`).
							if let Some(w) = state.registry.withdrawn_digests.get(&pinned.digest)
								&& w.stops_runs(now)
							{
								return Err(app::Error::Refused(format!(
									"image_withdrawn:{}: {}",
									w.kind, w.reason
								)));
							}
							if let Some(img_id) = pinned.image_id
								&& let Some(img) = state.registry.images.get(&img_id)
								&& let Some(w) = &img.withdrawal
								&& w.stops_runs(now)
							{
								return Err(app::Error::Refused(format!(
									"image_withdrawn:{}: {}",
									w.kind, w.reason
								)));
							}
							let arches = pinned
								.architectures
								.iter()
								.map(|a| a.as_str().to_owned())
								.collect();
							return Ok(Some((
								pinned.reference,
								arches,
								pinned.image_id,
								delegated_auth,
							)));
						}
						if let Some(legacy) = task.kept::<String>(auth.run_id, "execution_image")? {
							return Ok(Some((legacy, Vec::new(), None, delegated_auth)));
						}
						Ok(None)
					},
				)
				.await?;
			if let Some(found) = pin {
				found
			} else {
				// A Deployment can enable its Runner after this lease started.
				let runner = self.clone();
				store
					.transact_task(
						outside,
						auth.workspace_id,
						auth.task_id,
						move |state, now| {
							let (choice, delegated_auth) = {
								let run = state.admit(auth, now)?;
								let definition = state.definition(run)?;
								let delegated_auth = matches!(
									definition.agent.engine,
									aidash_domain::AgentEngine::ExternalAcp {
										harness:
											aidash_domain::external_agent::Harness::Antigravity,
										connection_id: None,
										..
									}
								);
								let task = state.task(auth.task_id)?;
								if let Some(pinned) = task.pinned_image(auth.run_id)? {
									let arches = pinned
										.architectures
										.iter()
										.map(|a| a.as_str().to_owned())
										.collect();
									return Ok((
										pinned.reference,
										arches,
										pinned.image_id,
										delegated_auth,
									));
								}
								(
									WorkspaceState::image_choice(
										task,
										definition.agent.uses.base_image.as_ref(),
									),
									delegated_auth,
								)
							};
							Arc::make_mut(&mut state.registry).image_settings =
								runner.image_settings();
							let pinned: PinnedImage = state.resolve_image(&choice, now)?;
							let reference = pinned.reference.clone();
							let arches = pinned
								.architectures
								.iter()
								.map(|a| a.as_str().to_owned())
								.collect();
							let image_id = pinned.image_id;
							state
								.task_mut(auth.task_id)?
								.keep_pinned_image(auth.run_id, &pinned)?;
							state.pin_run_image(auth.task_id, auth.run_id, &reference, now)?;
							Ok((reference, arches, image_id, delegated_auth))
						},
					)
					.await?
			}
		};
		if let Some(img_id) = custom_image_id {
			// Best-effort dormancy clock refresh when a custom image starts a Pod (`IM40`).
			if let Ok(scope) = store.scope(outside, auth.workspace_id).await
				&& let Some(tid) = scope.tenant()
			{
				let _ = store
					.tenant_tx(outside, tid.into(), async |tx| {
						use reinhardt::db::orm::Model;
						if let Some(mut row) = crate::models::TenantImages::objects()
							.filter(crate::models::TenantImages::field_tenant_id().eq(tid))
							.filter(crate::models::TenantImages::field_id().eq(img_id))
							.all_with_executor(tx)
							.await?
							.pop()
						{
							row.last_used_at = Some(crate::store::clock(tx).await?);
							row.put(tx).await?;
						}
						Ok(())
					})
					.await;
			}
		}
		let (mut row, _attach) = store
			.attach_pod(outside, auth, &image, self.needs.runtime)
			.await?;
		// R3-L2: Preserve the prior incarnation's true loss/disposal reason from
		// `RunPod.replaced_reason` instead of `row.reason` (which becomes Created/Reused).
		let mut replaced_reason = row
			.replaced_reason
			.or_else(|| (row.pod_generation.get() > 1).then_some(PodReason::PodLost));
		let tenant_id = store
			.scope(outside, auth.workspace_id)
			.await?
			.tenant()
			.map(|id| id.to_string())
			.ok_or_else(|| app::Error::NotFound("Tenant".into()))?;
		let mut retried = false;
		loop {
			// H2-3: Always confirm retirement of any prior incarnation recorded on the
			// durable row before calling `ensure` — across initial creation, retries on
			// the same Worker, Worker takeovers (Attach::Rebind), and `replace_pod`.
			if let Some(older) = row.retire_through {
				let retiring = lease_for(
					lease.scope,
					row.pod_generation,
					active_run_lease_expiry(store, outside, auth).await?,
				);
				self.http
					.pod(&retiring)
					.retire_with_reason(outside, older, Some("replaced"))
					.await?;
				row = store
					.pod_retired(outside, auth, row.pod_generation, older)
					.await?;
			}
			let expires_at = active_run_lease_expiry(store, outside, auth).await?;
			let current = lease_for(lease.scope, row.pod_generation, expires_at);
			match self
				.http
				.pod(&current)
				.ensure_with_options(
					outside,
					&image,
					slots,
					None,
					&self.needs,
					architectures.clone(),
					delegated_auth,
					&tenant_id,
				)
				.await
			{
				Ok(receipt) => {
					store
						.pod_attached(
							outside,
							auth,
							row.pod_generation,
							Some(receipt.pod_uid.clone()),
							Some(receipt.node.clone()),
							receipt.reused,
						)
						.await?;
					// R2-H1 & R2-M7: Return attachment metadata so `pod_tools` restores `/work`
					// into a replacement Pod BEFORE recording `RecoveryReport`, and never
					// re-notifies or re-restores on subsequent same-Pod `ensure` calls.
					return Ok((
						current,
						receipt,
						EnsuredPodMeta {
							replaced_reason,
							image,
						},
					));
				}
				Err(err) => {
					if let Some(refusal) = RunnerRefusal::of(&err) {
						if matches!(
							refusal.code,
							ExecutionPodErrorCode::Unschedulable
								| ExecutionPodErrorCode::VolumeUnprovisionable
						) {
							// M6: Persist cross-process pressure on this Run's Starting row
							// so the Server release loop frees a longest-idle Pod.
							if let Err(error) = store.note_pod_pressure_for(outside, auth).await {
								tracing::warn!(
									run_id = %auth.run_id,
									%error,
									"could not persist Execution Pod pressure"
								);
								store.note_pod_pressure();
							}
							return Err(err);
						}
						// H2: Advance pod_generation ONLY on confirmed Pod disappearance/discard,
						// never on transient 503 PodUnavailable or RunnerUnavailable.
						let replace_reason = match refusal.code {
							ExecutionPodErrorCode::PodDiscarded => {
								Some(PodReason::TerminationUnconfirmed)
							}
							ExecutionPodErrorCode::NodeLost
							| ExecutionPodErrorCode::PodInterrupted => Some(PodReason::PodLost),
							_ => None,
						};
						if !retried && let Some(why) = replace_reason {
							retried = true;
							row = store
								.replace_pod(outside, auth, row.pod_generation, why)
								.await?;
							replaced_reason = row.replaced_reason.or(Some(why));
							continue;
						}
					}
					return Err(err);
				}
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

pub(crate) fn lease_for(
	scope: SessionScope,
	pod_generation: NonZeroU64,
	expires_at: DateTime<Utc>,
) -> PodLease {
	PodLease {
		scope,
		pod_id: scope.id(),
		pod_generation,
		capacity: configured_capacity(),
		expires_at,
	}
}

pub(crate) fn lease_at(scope: SessionScope, expires_at: DateTime<Utc>) -> PodLease {
	lease_for(scope, NonZeroU64::MIN, expires_at)
}

pub(crate) fn lease(scope: SessionScope) -> PodLease {
	lease_at(scope, Utc::now() + chrono::Duration::minutes(1))
}

pub(crate) async fn retire_run_pods(
	store: &Store,
	outside: &mut OutsideTx,
	space: aidash_domain::ScratchSpace,
) {
	let released = match store
		.release_pod(
			outside,
			space.workspace_id,
			space.task_id,
			space.run_id,
			PodReason::RunEnded,
		)
		.await
	{
		Ok(pod) => pod,
		Err(error) => {
			tracing::warn!(%error, run_id = %space.run_id, "could not mark Execution Pod releasing on Run end");
			None
		}
	};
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
	let scope = SessionScope::Run(RunAuthority {
		workspace_id: space.workspace_id,
		task_id: space.task_id,
		run_id: space.run_id,
		generation,
	});
	let pod_generation = released
		.as_ref()
		.map_or(NonZeroU64::MIN, |pod| pod.pod_generation);
	let lease = lease_for(
		scope,
		pod_generation,
		Utc::now() + chrono::Duration::minutes(1),
	);
	let pod = runner.http.pod(&lease);
	let stopped = pod
		.retire_with_reason(
			outside,
			lease.pod_generation,
			Some(PodReason::RunEnded.as_str()),
		)
		.await;
	if let Err(error) = &stopped {
		tracing::warn!(%error, run_id = %space.run_id, "Pods of an ended Run were not retired");
	}
	// Only the last generation can still own a volume: the others went with their Pods.
	let volume = pod.release(outside, None).await;
	if let Err(error) = &volume {
		tracing::warn!(%error, run_id = %space.run_id, "Pod release failed");
	}
	if stopped.is_ok()
		&& volume.is_ok()
		&& let Some(row) = released
	{
		let retired_clear = if row.retire_through.is_some() {
			match store
				.clear_pod_retire_through(
					outside,
					space,
					row.pod_generation,
					row.execution_generation,
					row.pod_generation,
				)
				.await
			{
				Ok(cleared) => cleared,
				Err(error) => {
					tracing::warn!(%error, run_id = %space.run_id, "could not clear Run Pod retire_through");
					false
				}
			}
		} else {
			true
		};
		if retired_clear
			&& let Err(error) = store
				.pod_gone(
					outside,
					space,
					row.pod_generation,
					Some(row.execution_generation),
					PodReason::RunEnded,
					true,
				)
				.await
		{
			tracing::warn!(%error, run_id = %space.run_id, "could not record Run Pod gone");
		}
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
		record_pod_generation: Option<NonZeroU64>,
	) -> app::Result<PodLease> {
		let ws = request.call.workspace_id;
		let digest = request.call.request_sha256()?;
		let mut lease = lease(scope(request));
		// Only read the live execution_pod row when starting or falling back for legacy calls
		// that have no persisted pod_generation in script_calls.logs (M5).
		let fallback_run_pod_gen = if let ScriptCaller::Run(auth) = request.call.caller
			&& record_pod_generation.is_none()
		{
			self.store
				.get_execution_pod(outside, auth.workspace_id, auth.run_id)
				.await?
				.map(|pod| pod.pod_generation)
		} else {
			None
		};
		self.store
			.workspace_tx(outside, ws, async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				let mut row = scripts::find_call(tx, request.call, &digest)
					.await?
					.filter(|r| r.id == request.operation_id && r.status == "running")
					.ok_or_else(denied)?;
				let deadline =
					row.started_at + chrono::Duration::seconds(i64::from(request.seconds.get()));
				if let Some(pod_gen) = record_pod_generation {
					if let Some(entry) = row
						.logs
						.as_array_mut()
						.and_then(|arr| arr.first_mut())
						.and_then(Value::as_object_mut)
					{
						entry.insert("pod_generation".into(), serde_json::json!(pod_gen.get()));
					} else {
						row.logs = serde_json::json!([{"pod_generation": pod_gen.get()}]);
					}
					row.put(tx).await?;
					lease.pod_generation = pod_gen;
				} else if let Some(saved_gen) = row
					.logs
					.as_array()
					.and_then(|arr| arr.first())
					.and_then(|entry| entry.get("pod_generation"))
					.and_then(Value::as_u64)
					.and_then(NonZeroU64::new)
				{
					lease.pod_generation = saved_gen;
				} else if let Some(pod_gen) = fallback_run_pod_gen {
					lease.pod_generation = pod_gen;
				}
				match action {
					ScriptAction::Start => {
						if request.resumed || now >= deadline {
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
						} else {
							lease.expires_at = lease.expires_at.min(deadline);
						}
					}
					ScriptAction::Renew => {
						if now >= deadline {
							return Err(denied());
						}
						if let ScriptCaller::Run(auth) = request.call.caller {
							lease.expires_at =
								lease_end(tx, ws, auth.run_id).await?.ok_or_else(denied)?;
						} else {
							lease.expires_at = lease.expires_at.min(deadline);
						}
					}
					ScriptAction::Observe => {
						if matches!(lease.scope, SessionScope::Trial { .. }) && now < deadline {
							lease.expires_at = lease.expires_at.min(deadline);
						}
					}
					ScriptAction::Stop => {}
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
		let mut lease = self.recheck(outside, request, action, None).await?;
		let mut credential = None;
		if action == ScriptAction::Start {
			let (ensured, _) = self
				.runner
				.ensure_pod(&self.store, outside, &lease, 1)
				.await?;
			lease = self
				.recheck(outside, request, action, Some(ensured.pod_generation))
				.await?;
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
		database::{lock_order, native::Transaction, test_root},
		testing::{hire, workspace},
	};
	use aidash_domain::RunPodState;
	use aidash_domain::{
		ids::IdentityId,
		task::{GoalText, NewTask, TaskLimits},
	};
	use aidash_integrations::runner::fixture::Fixture;
	use app::ports::WorkspaceRepository;
	use reinhardt::db::orm::Model as _;
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	use rstest::rstest;
	use serde_json::json;
	use std::sync::Mutex;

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
	fn pod_lease_separates_pod_generation_from_execution_generation() {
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
		assert_eq!(run_lease.pod_generation.get(), 1);
		let reused_lease = lease_for(
			SessionScope::Run(auth),
			NonZeroU64::new(3).unwrap(),
			Utc::now(),
		);
		assert_eq!(reused_lease.pod_generation.get(), 3);
		assert_eq!(reused_lease.scope, SessionScope::Run(auth));
		let trial_lease = lease_at(
			SessionScope::Trial {
				place: TrialPlace::Workspace(ws),
				id: Uuid::from_u128(4),
			},
			Utc::now(),
		);
		assert_eq!(trial_lease.pod_generation.get(), 1);
	}

	/// Fake Runner supporting Pod reuse, one-shot `pod_discarded` replacement, and retire/release.
	struct FakeRunner {
		images: Arc<Mutex<Vec<String>>>,
		requests: Arc<Mutex<Vec<(String, u64)>>>,
		discard_generation: Arc<Mutex<Option<u64>>>,
		ensure_error_once: Arc<Mutex<Option<(u16, &'static str)>>>,
		fail_retire_once: Arc<std::sync::atomic::AtomicBool>,
		_front: Fixture,
		_server: MockServiceWorker,
	}

	impl FakeRunner {
		async fn start(store: &mut Store) -> Self {
			let requests = Arc::new(Mutex::new(Vec::new()));
			let images = Arc::new(Mutex::new(Vec::new()));
			let discard_generation = Arc::new(Mutex::new(None::<u64>));
			let ensure_error_once = Arc::new(Mutex::new(None::<(u16, &'static str)>));
			let fail_retire_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
			let seen_gens = Arc::new(Mutex::new(std::collections::BTreeSet::<u64>::new()));
			let recorded = images.clone();
			let discard = discard_generation.clone();
			let err_once = ensure_error_once.clone();
			let fail_retire = fail_retire_once.clone();
			let server = MockServiceWorker::new();
			let seen = requests.clone();
			let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/[a-z]+/[a-z]+$").unwrap();
			server.handle(rest::post(route).respond_with(move |request| {
				let body: Value = request.body_json().unwrap();
				let call = request.url.rsplitn(3, '/').take(2).collect::<Vec<_>>();
				let call = format!("{}/{}", call[1], call[0]);
				let generation = body["placement"]["pod_generation"].as_u64().unwrap();
				seen.lock().unwrap().push((call.clone(), generation));
				if call == "pods/ensure" {
					recorded
						.lock()
						.unwrap()
						.push(body["image"].as_str().unwrap().to_owned());
				}
				match call.as_str() {
					"pods/ensure" => {
						if let Some((status, code)) = err_once.lock().unwrap().take() {
							return MockResponse::json(json!({
								"code": code,
								"message": code,
							}))
							.with_status(status);
						}
						if *discard.lock().unwrap() == Some(generation) {
							return MockResponse::json(json!({
								"code": "pod_discarded",
								"message": "discarded",
							}))
							.with_status(409);
						}
						let reused = !seen_gens.lock().unwrap().insert(generation);
						MockResponse::json(json!({
							"protocol": "aidash-runner/3",
							"pod": format!("pod-{generation}"),
							"claim": "scratch",
							"pod_uid": format!("uid-{generation}"),
							"node": "node-a",
							"reused": reused,
							"reset": false,
							"image_changed": false,
							"claim_uid": null,
							"clears": 0,
						}))
					}
					"pods/stop" => MockResponse::json(json!({"stopped": true})),
					"pods/retire" => {
						if fail_retire.swap(false, std::sync::atomic::Ordering::SeqCst) {
							return MockResponse::json(json!({
								"code": "runner_unavailable",
								"message": "retire failed",
							}))
							.with_status(503);
						}
						assert!(body["through_generation"].as_u64().unwrap() <= generation);
						MockResponse::json(json!({ "stopped": [generation] }))
					}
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
				discard_generation,
				ensure_error_once,
				fail_retire_once,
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
		image: Option<aidash_domain::custom_image::ImageChoice>,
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
		let pod = FakeRunner::start(&mut store).await;
		let first = format!("office@sha256:{}", "a".repeat(64));
		store
			.runner
			.as_mut()
			.unwrap()
			.images
			.insert(BaseImage::Office, first.clone());
		let auth = late_run(
			&store,
			ws,
			person,
			Some(aidash_domain::custom_image::ImageChoice::Official(
				BaseImage::Office,
			)),
		)
		.await;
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
		assert_eq!(*pod.images.lock().unwrap(), vec![first; 2]);
	}

	/// Hold a write lock on the Tenant row (not the Workspace) to prove Pod lifecycle never waits
	/// for a Tenant-level change.
	async fn tenant_rival(store: &Store, ws: WorkspaceId) -> Transaction {
		let scope = test_root(async |outside| store.scope(outside, ws).await.unwrap()).await;
		let mut locked = store.pool.begin_elsewhere(&scope).await.unwrap();
		lock_order::lock_rows::<lock_order::Tenants, lock_order::Update>(
			&mut *locked,
			lock_order::SortedIds::new([scope.tenant().unwrap()]),
		)
		.await
		.unwrap();
		locked
	}

	#[rstest]
	#[case::alone(false)]
	#[case::beside_a_change_of_the_tenant(true)]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn second_execution_generation_reuses_pod_in_one_ensure_and_discard_replaces_it_once(
		#[case] is_locked: bool,
	) {
		let (_db, mut store, ws, person) = workspace().await;
		let pod = FakeRunner::start(&mut store).await;
		let auth1 = late_run(&store, ws, person, None).await;
		let runner = store.runner.clone().unwrap();
		// Generation 1 creates pod_generation 1.
		test_root(async |outside| {
			let lease1 = lease(SessionScope::Run(auth1));
			let (ensured1, receipt1) = runner
				.ensure_pod(&store, outside, &lease1, 1)
				.await
				.unwrap();
			assert_eq!(ensured1.pod_generation.get(), 1);
			assert!(!receipt1.reused);
			assert_eq!(receipt1.pod_uid, "uid-1");
		})
		.await;
		// Yield and acquire next execution generation.
		let auth2 = test_root(async |outside| {
			store
				.transact_task(outside, ws, auth1.task_id, move |state, now| {
					state.leave(auth1, aidash_domain::task::Leave::Yield, now)?;
					state.acquire(
						auth1.task_id,
						auth1.run_id,
						"worker-2",
						chrono::Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap()
		})
		.await;
		pod.requests.lock().unwrap().clear();
		let rival = match is_locked {
			true => Some(tenant_rival(&store, ws).await),
			false => None,
		};
		// Generation 2 reuses pod_generation 1 in a single `pods/ensure`, without waiting on Tenant lock.
		let (ensured2, receipt2) = test_root(async |outside| {
			let lease2 = super::lease(SessionScope::Run(auth2));
			tokio::time::timeout(PATIENCE, runner.ensure_pod(&store, outside, &lease2, 1))
				.await
				.expect("waited for the lock of the Tenant")
				.unwrap()
		})
		.await;
		assert_eq!(ensured2.pod_generation.get(), 1);
		assert!(receipt2.reused);
		assert_eq!(
			*pod.requests.lock().unwrap(),
			vec![("pods/ensure".into(), 1)]
		);

		// If the Runner reports `pod_discarded` for pod_generation 1, ensure advances once to 2.
		pod.requests.lock().unwrap().clear();
		*pod.discard_generation.lock().unwrap() = Some(1);
		let (ensured3, receipt3) = test_root(async |outside| {
			let lease2 = super::lease(SessionScope::Run(auth2));
			tokio::time::timeout(PATIENCE, runner.ensure_pod(&store, outside, &lease2, 1))
				.await
				.expect("waited for the lock of the Tenant")
				.unwrap()
		})
		.await;
		assert_eq!(ensured3.pod_generation.get(), 2);
		assert!(!receipt3.reused);
		assert_eq!(receipt3.pod, "pod-2");
		assert_eq!(
			*pod.requests.lock().unwrap(),
			vec![
				("pods/ensure".into(), 1),
				("pods/retire".into(), 2),
				("pods/ensure".into(), 2),
			]
		);
		let row = test_root(async |outside| {
			store
				.get_execution_pod(outside, ws, auth2.run_id)
				.await
				.unwrap()
				.unwrap()
		})
		.await;
		assert_eq!(row.pod_generation.get(), 2);
		assert_eq!(row.replacements, 1);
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
		let pod = FakeRunner::start(&mut store).await;
		let auth = late_run(&store, ws, person, None).await;
		let runner = store.runner.clone().unwrap();
		test_root(async |outside| {
			let lease = lease(SessionScope::Run(auth));
			runner.ensure_pod(&store, outside, &lease, 1).await.unwrap();
		})
		.await;
		pod.requests.lock().unwrap().clear();
		let rival = match is_locked {
			true => Some(tenant_rival(&store, ws).await),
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
		retired.expect("waited for the lock of the Tenant");
		assert_eq!(
			*pod.requests.lock().unwrap(),
			vec![("pods/retire".into(), 1), ("layer/release".into(), 1)]
		);
		let row = test_root(async |outside| {
			store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap()
		})
		.await;
		assert_eq!(row.state, aidash_domain::RunPodState::Gone);
		if let Some(rival) = rival {
			rival.rollback().await.unwrap();
		}
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn pod_unavailable_keeps_generation_while_pod_interrupted_replaces_and_retire_retries() {
		let (_db, mut store, ws, person) = workspace().await;
		let pod = FakeRunner::start(&mut store).await;
		let auth = late_run(&store, ws, person, None).await;
		let runner = store.runner.clone().unwrap();
		let lease = lease(SessionScope::Run(auth));

		test_root(async |outside| {
			// H2: 503 PodUnavailable is transient and must NOT advance pod_generation to 2.
			*pod.ensure_error_once.lock().unwrap() = Some((503, "pod_unavailable"));
			let err = runner
				.ensure_pod(&store, outside, &lease, 1)
				.await
				.err()
				.unwrap();
			assert_eq!(
				RunnerRefusal::of(&err).unwrap().code,
				ExecutionPodErrorCode::PodUnavailable
			);
			let row = store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(row.pod_generation.get(), 1);
			assert_eq!(row.state, RunPodState::Starting);

			// H2 + M9: Confirmed PodInterrupted advances 1 -> 2 and logs `lost` on generation 1.
			*pod.ensure_error_once.lock().unwrap() = Some((409, "pod_interrupted"));
			let (ensured, _) = runner.ensure_pod(&store, outside, &lease, 1).await.unwrap();
			assert_eq!(ensured.pod_generation.get(), 2);
			let lost_activity = store
				.look(outside, ws, async move |tx, _| {
					let rows = crate::models::RunActivities::objects()
						.filter(crate::models::RunActivities::field_workspace_id().eq(ws.get()))
						.filter(crate::models::RunActivities::field_run_id().eq(auth.run_id.get()))
						.filter(
							crate::models::RunActivities::field_activity_kind()
								.eq("execution_pod".to_owned()),
						)
						.all_with_executor(tx)
						.await?;
					Ok(rows)
				})
				.await
				.unwrap();
			let lost = lost_activity
				.iter()
				.find(|a| a.status.as_deref() == Some("lost"))
				.expect("expected lost activity");
			assert_eq!(lost.payload["pod_generation"], 1);

			// H2-3: Failed retire on Attach::Create retries retire even after Worker takeover (Attach::Rebind).
			store
				.release_pod_for(outside, auth, None, PodReason::Paused)
				.await
				.unwrap();
			pod.requests.lock().unwrap().clear();
			pod.fail_retire_once
				.store(true, std::sync::atomic::Ordering::SeqCst);
			assert!(runner.ensure_pod(&store, outside, &lease, 1).await.is_err());
			assert_eq!(
				*pod.requests.lock().unwrap(),
				vec![("pods/retire".into(), 3)]
			);
			let row_pending = store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(row_pending.retire_through, NonZeroU64::new(2));

			// Worker takeover (next execution generation -> Attach::Rebind) must STILL
			// retire generation 2 before calling ensure(3), and clear retire_through.
			let auth2 = store
				.transact_task(outside, ws, auth.task_id, move |state, now| {
					state.leave(auth, aidash_domain::task::Leave::Yield, now)?;
					state.acquire(
						auth.task_id,
						auth.run_id,
						"worker-takeover",
						chrono::Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap();
			let lease2 = super::lease(SessionScope::Run(auth2));
			pod.requests.lock().unwrap().clear();
			let (ensured3, _) = runner
				.ensure_pod(&store, outside, &lease2, 1)
				.await
				.unwrap();
			assert_eq!(ensured3.pod_generation.get(), 3);
			assert_eq!(
				*pod.requests.lock().unwrap(),
				vec![("pods/retire".into(), 3), ("pods/ensure".into(), 3)]
			);
			let row_done = store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(row_done.retire_through, None);
		})
		.await;
	}

	/// M1: `Runner::configured_cached_at` reflects live updates to the capability profile file
	/// immediately when the file changes (global gateway -> removed -> tenant-scoped gateway),
	/// instead of staying pinned to a startup snapshot.
	#[test]
	fn configured_cached_at_reloads_when_profile_file_changes() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("capability-profile.json");
		let tenant_a = TenantId::from(Uuid::new_v4());
		let tenant_b = TenantId::from(Uuid::new_v4());

		let write_profile = |egress: Value| {
			let body = json!({
				"admission": true,
				"runner": {
					"endpoint": "https://runner.test",
					"image": "runner:latest",
					"external_agent_jobs": true,
					"acp_control_url": "https://server.test"
				},
				"egress": egress
			});
			std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
		};

		write_profile(json!({ "endpoint": "https://egress.test" }));
		let first = Runner::configured_cached_at(path.as_os_str())
			.expect("profile should parse")
			.external_agents()
			.unwrap()
			.clone();
		assert!(first.has_gateway_for(tenant_a, None));
		assert!(first.has_gateway_for(tenant_b, None));

		// Removing the gateway endpoint immediately invalidates the cached view.
		write_profile(json!({}));
		let second = Runner::configured_cached_at(path.as_os_str())
			.expect("updated profile should parse")
			.external_agents()
			.unwrap()
			.clone();
		assert!(!second.has_gateway_for(tenant_a, None));
		assert!(!second.has_gateway_for(tenant_b, None));

		// Adding a tenant-specific endpoint isolates only that tenant.
		write_profile(json!({
			"tenant_endpoints": {
				tenant_a.to_string(): "https://egress-a.test"
			}
		}));
		let third = Runner::configured_cached_at(path.as_os_str())
			.expect("tenant-scoped profile should parse")
			.external_agents()
			.unwrap()
			.clone();
		assert!(third.has_gateway_for(tenant_a, None));
		assert!(!third.has_gateway_for(tenant_b, None));
	}
}
