//! Harness-owned files and execution capabilities. No Registry tool identity grants authority.
#[path = "approvals.rs"]
pub(crate) mod approvals;
#[path = "configuration.rs"]
pub(crate) mod configuration;
#[path = "contracts.rs"]
pub mod contracts;
#[path = "endpoints.rs"]
pub(crate) mod endpoints;
#[path = "errors.rs"]
pub(crate) mod errors;
#[path = "extraction.rs"]
pub(crate) mod extraction;
#[path = "federation_previews.rs"]
pub(crate) mod federation_previews;
#[path = "limits.rs"]
pub mod limits;
#[path = "management.rs"]
pub(crate) mod management;
#[path = "network.rs"]
pub(crate) mod network;
#[path = "objects.rs"]
pub mod objects;
#[path = "operations.rs"]
pub mod operations;
#[path = "python.rs"]
pub(crate) mod python;
#[path = "reclamation.rs"]
pub mod reclamation;
#[path = "records.rs"]
pub(crate) mod records;
#[path = "references.rs"]
pub(crate) mod references;
#[path = "service.rs"]
pub(crate) mod service;
#[path = "sessions.rs"]
pub(crate) mod sessions;
#[path = "skills.rs"]
pub(crate) mod skills;
#[path = "thread_lifecycle.rs"]
pub(crate) mod thread_lifecycle;
#[path = "tools.rs"]
pub(crate) mod tools;

use crate::{Error, Result};
use std::{path::PathBuf, sync::Arc};

impl Default for Profile {
	fn default() -> Self {
		Self {
			mcp: Default::default(),
			legacy_limits: None,
			egress: None,
			admission: false,
			outbound_origins: vec![],
			storage: PathBuf::from("/var/lib/aidash/capabilities"),
			blob_storage: Default::default(),
			working_bytes: 1 << 30,
			legacy_retained_bytes: None,
			temporary_bytes: 256 << 20,
			cpu: 2,
			memory_bytes: 2 << 30,
			processes: 128,
			// A command may run for 10 minutes unless the Run asks for less; a
			// Deployment may raise the maximum to a day (#1009, ADR 0141).
			operation_seconds: 600,
			maximum_seconds: 600,
			background_maximum_seconds:
				aidash_domain::capabilities::operations::DEFAULT_BACKGROUND_MAXIMUM_SECONDS,
			idle_seconds: 1800,
			recovery_seconds: 7 * 86400,
			grant_seconds: 3600,
			// A Stint sleeps through a wait for a person, so it may last a week.
			approval_seconds: 7 * 86400,
			output_bytes: 8 << 20,
			staging_seconds: 86400,
			preview_port: None,
			preview_maximum_seconds: None,
			runner: None,
		}
	}
}
impl Profile {
	/// The removed keys an old profile still names, for the startup warning.
	pub(crate) fn ignored_keys(&self) -> Option<String> {
		let keys = [
			self.legacy_limits.as_ref().map(|_| "limits"),
			self.legacy_retained_bytes
				.as_ref()
				.map(|_| "retained_bytes"),
		]
		.into_iter()
		.flatten()
		.collect::<Vec<_>>();
		(!keys.is_empty()).then(|| keys.join(", "))
	}
}
#[derive(Clone)]
pub struct Runtime(
	pub Arc<Profile>,
	Arc<tokio::sync::OnceCell<Arc<dyn aidash_application::ports::blob_store::BlobStore>>>,
	/// The Deployment's capacity values of `[deployment]` (#1168). Unset until
	/// startup reads them; a Runtime built without the Deployment's settings,
	/// as by a test or a command, does not measure the object store volume.
	pub(crate) Option<aidash_domain::capacity::DeploymentCapacity>,
	Option<aidash_integrations::runner::RunnerTls>,
	/// Registers the background release of abandoned uploads; see
	/// [`Runtime::upload_releases`].
	Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>>,
	/// Process-wide disk spool shared with [`crate::database::admission::StepAdmission`].
	/// Defaults to [`aidash_application::worker_budget::WorkerSpool::disabled`] until
	/// [`Store`] attaches the shared instance.
	Arc<aidash_application::worker_budget::WorkerSpool>,
);
impl std::fmt::Debug for Runtime {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Runtime").field(&self.0).finish()
	}
}
impl Runtime {
	pub fn with_runner_tls(mut self, tls: aidash_integrations::runner::RunnerTls) -> Self {
		self.3 = Some(tls);
		self
	}

	pub fn runner_tls(&self) -> aidash_integrations::runner::RunnerTls {
		self.3.clone().unwrap_or_default()
	}

	/// The slot of the tasks that release abandoned uploads. Dropping a transfer
	/// starts one, so shutdown drains this slot after the work that holds
	/// transfers (ADR 0234).
	pub(crate) fn upload_releases(
		&self,
	) -> Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>> {
		self.4.clone()
	}

	pub(crate) fn require_egress_isolation(&self, has_store: bool) -> Result<()> {
		if has_store
			&& self
				.0
				.egress
				.as_ref()
				.is_some_and(|egress| egress.in_process)
		{
			return Err(Error::Invalid("provider_credentials.store requires egress.in_process=false; run egress-gateway with its own Workload Certificate".into()));
		}
		Ok(())
	}
	/// The Deployment's capacity values, set at startup from `[deployment]`.
	pub fn with_capacity(mut self, capacity: aidash_domain::capacity::DeploymentCapacity) -> Self {
		self.2 = Some(capacity);
		self
	}
	/// Attach the process-wide [`aidash_application::worker_budget::WorkerSpool`]
	/// owned by [`crate::database::admission::StepAdmission`].
	pub(crate) fn with_worker_spool(
		mut self,
		spool: Arc<aidash_application::worker_budget::WorkerSpool>,
	) -> Self {
		self.5 = spool;
		self
	}
	/// The shared process-wide [`aidash_application::worker_budget::WorkerSpool`].
	pub(crate) fn worker_spool(&self) -> &Arc<aidash_application::worker_budget::WorkerSpool> {
		&self.5
	}
	#[cfg(any(test, feature = "capability-runtime-tests"))]
	pub fn with_blob_store(
		mut self,
		store: Arc<dyn aidash_application::ports::blob_store::BlobStore>,
	) -> Self {
		let cell = tokio::sync::OnceCell::new();
		assert!(cell.set(store).is_ok(), "new blob store cell is empty");
		self.1 = Arc::new(cell);
		self
	}
	pub fn new(profile: Profile) -> Result<Self> {
		use crate::apps::execution::capabilities::serializers::core::BlobStorage;
		if let BlobStorage::S3 { bucket } | BlobStorage::Gcs { bucket } = &profile.blob_storage
			&& (bucket.trim().is_empty() || bucket.contains('/') || bucket != bucket.trim())
		{
			return Err(Error::Invalid("invalid blob storage bucket".into()));
		}
		if let Some(egress) = &profile.egress {
			egress.limits.validate()?;
			if egress.memory_limit_bytes == Some(0)
				|| (egress.in_process && !egress.tenant_groups.is_empty())
			{
				return Err(Error::Invalid("Egress IP groups require standalone gateways and a positive memory limit when set".into()));
			}
			if profile.runner.is_none() {
				return Err(Error::Invalid("Egress requires a Runner".into()));
			}
		}
		if !(1..=30 * 86_400).contains(&profile.mcp.human_wait_seconds)
			|| !(1..=100).contains(&profile.mcp.continuation_sends)
			|| !profile.storage.is_absolute()
			|| profile.storage.parent().is_none()
			|| profile.working_bytes == 0
			|| profile.working_bytes > 1 << 30
			|| profile.temporary_bytes == 0
			|| profile.temporary_bytes > i64::MAX as u64
			|| !(1..=64).contains(&profile.cpu)
			|| profile.memory_bytes < 64 << 20
			|| profile.memory_bytes > i64::MAX as u64
			|| !(16..=4096).contains(&profile.processes)
			|| profile.operation_seconds == 0
			|| !(1..=86400).contains(&profile.maximum_seconds)
			|| !(1..=aidash_domain::capabilities::operations::BACKGROUND_MAXIMUM_SECONDS)
				.contains(&profile.background_maximum_seconds)
			|| !(1..=1800).contains(&profile.idle_seconds)
			|| profile.recovery_seconds == 0
			|| profile.recovery_seconds > 365 * 86400
			// A Run grant lasts at least a minute, so a shorter maximum would
			// leave no grant an approver could give.
			|| !(aidash_application::capabilities::approvals::MIN_RUN_GRANT_SECONDS as u64..=3600)
				.contains(&profile.grant_seconds)
			|| !(1..=30 * 86400).contains(&profile.approval_seconds)
			|| !(1..=86400).contains(&profile.staging_seconds)
			|| profile.output_bytes == 0
			|| profile.output_bytes > 8 << 20
			|| profile.operation_seconds > profile.maximum_seconds
			|| profile.grant_seconds > 3600
		{
			return Err(Error::Invalid(
				"invalid capability execution profile".into(),
			));
		}
		for origin in profile.outbound_origins.iter() {
			let url = reqwest::Url::parse(origin)
				.map_err(|_| Error::Invalid("invalid outbound origin".into()))?;
			if url.scheme() != "https"
				|| url.port_or_known_default() != Some(443)
				|| origin != &url.origin().ascii_serialization()
			{
				return Err(Error::Invalid(
					"outbound origins require canonical HTTPS origins on port 443".into(),
				));
			}
		}
		Ok(Self(
			Arc::new(profile),
			Arc::new(tokio::sync::OnceCell::new()),
			None,
			None,
			Arc::new(tokio::sync::Mutex::new(
				aidash_application::task_group::DrainSupervisor::new(1),
			)),
			aidash_application::worker_budget::WorkerSpool::disabled(),
		))
	}
	pub(crate) async fn blob_store(
		&self,
	) -> Result<Arc<dyn aidash_application::ports::blob_store::BlobStore>> {
		use crate::apps::execution::capabilities::serializers::core::BlobStorage;
		use aidash_integrations::blob_store::{LocalBlobStore, ObjectBlobStore};
		let store = self
			.1
			.get_or_try_init(|| async {
				let store: Arc<dyn aidash_application::ports::blob_store::BlobStore> =
					match &self.0.blob_storage {
						BlobStorage::Local => {
							tokio::fs::create_dir_all(&self.0.storage).await?;
							if tokio::fs::symlink_metadata(&self.0.storage)
								.await?
								.file_type()
								.is_symlink()
							{
								return Err(Error::Invalid(
									"object storage must not be a symlink".into(),
								));
							}
							Arc::new(LocalBlobStore::new(&self.0.storage)?)
						}
						BlobStorage::S3 { bucket } => Arc::new(ObjectBlobStore::s3(bucket)?),
						BlobStorage::Gcs { bucket } => Arc::new(ObjectBlobStore::gcs(bucket)?),
					};
				Ok::<_, Error>(store)
			})
			.await?;
		Ok(store.clone())
	}
	pub fn from_env() -> Result<Self> {
		let profile: Profile = match std::env::var("AIDASH_CAPABILITY_PROFILE") {
			Ok(path) => serde_json::from_slice(&std::fs::read(path)?)?,
			Err(std::env::VarError::NotPresent) => Profile::default(),
			Err(_) => return Err(Error::Invalid("invalid capability profile path".into())),
		};
		if let Some(keys) = profile.ignored_keys() {
			static WARNED: std::sync::Once = std::sync::Once::new();
			WARNED.call_once(|| {
				tracing::warn!(
					keys = %keys,
					"the capability profile names keys #1168 removed; they are ignored (see docs/operations/core-capabilities.md)"
				);
			});
		}
		Self::new(profile)
	}
}

pub use crate::apps::execution::capabilities::serializers::core::{
	CoreCapabilities, Profile, RunnerProfile,
};
