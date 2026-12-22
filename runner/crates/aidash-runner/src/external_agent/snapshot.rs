//! Private, job-scoped copies of a person's profile (ADR 0252).
//!
//! A copy holds credentials, so it is deleted with its job and is only made on
//! a storage class that deletes the volume too. Nothing is written back.
use super::{Jobs, io, master_name, name, profile_of, unavailable};
use crate::Reply;
use aidash_runner_protocol::job::{Call, JobRequest, ProfileMode, SnapshotStrategy};
use k8s_openapi::{
	api::core::v1::{PersistentVolumeClaim, Pod},
	apimachinery::pkg::apis::meta::v1::ObjectMeta,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};

/// Marks the Pods and claims that exist only for one job's copy.
const LABEL: &str = "aidash-external-agent-job";
const OPERATION: &str = "aidash/operation";

/// Held while a job needs the master profile. Dropping it lets the next job
/// of the same profile start.
pub(super) type Barrier = Option<tokio::sync::oneshot::Sender<()>>;

#[derive(Deserialize)]
pub(super) struct Settings {
	#[serde(default, rename = "snapshot_strategy")]
	strategy: SnapshotStrategy,
	/// Harnesses with a recorded test that a refresh from a copied token does
	/// not invalidate the master profile.
	#[serde(default, rename = "snapshot_harnesses")]
	harnesses: Vec<String>,
	#[serde(default = "default_wait", rename = "snapshot_wait_seconds")]
	wait_seconds: u64,
	/// Allow copies although the sessions made on them are lost. It exists to
	/// check the copy mechanism itself. A deployment leaves it off, so every job
	/// runs on the master profile until sessions have their own storage (ADR 0252).
	#[serde(default, rename = "snapshot_disposable_sessions")]
	disposable_sessions: bool,
}
fn default_wait() -> u64 {
	120
}
impl Settings {
	pub(super) fn parse(config: &Value) -> Reply<Self> {
		serde_json::from_value::<Self>(config.clone())
			.ok()
			.filter(|s| (1..=3600).contains(&s.wait_seconds))
			.ok_or_else(|| {
				tracing::error!("invalid External Agent snapshot settings");
				unavailable()
			})
	}
	pub(super) fn strategy(&self) -> SnapshotStrategy {
		self.strategy
	}
	pub(super) fn wait(&self) -> Duration {
		Duration::from_secs(self.wait_seconds)
	}
	/// Choose what the job mounts. Only a prompt that starts a session may use
	/// a copy, because earlier sessions exist only on the master profile.
	fn mount(&self, request: &JobRequest) -> Mount {
		let starts_session = matches!(request.job.request, Call::Prompt { session: None, .. });
		if !self.disposable_sessions
			|| request.profile_mode != Some(ProfileMode::EphemeralSnapshot)
			|| !starts_session
			|| !self.harnesses.contains(&request.job.harness)
		{
			return Mount::Master;
		}
		match self.strategy {
			SnapshotStrategy::Serialized => Mount::Master,
			// The gateway supplies the credential, so nothing needs copying.
			_ if request.job.gateway.is_some() => Mount::Empty,
			SnapshotStrategy::CsiClone => Mount::Clone,
			SnapshotStrategy::SnapshotterPod => Mount::Copy,
		}
	}
}

/// What `/profile` is in the job's Pod. Recorded at admission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mount {
	#[default]
	Master,
	Empty,
	Clone,
	Copy,
}
impl Mount {
	pub(super) fn of(record: &Value) -> Reply<Self> {
		match record.get("profile_mount") {
			None => Ok(Self::Master),
			Some(mount) => serde_json::from_value(mount.clone()).map_err(io),
		}
	}
	pub(super) fn mode(self) -> ProfileMode {
		match self {
			Self::Master => ProfileMode::MasterSerialized,
			_ => ProfileMode::EphemeralSnapshot,
		}
	}
	/// Whether the job owns a claim that holds copied credentials.
	fn has_claim(self) -> bool {
		matches!(self, Self::Clone | Self::Copy)
	}
}

fn operation(record: &Value) -> Reply<&str> {
	record["operation_id"].as_str().ok_or_else(unavailable)
}
fn claim_name(record: &Value) -> Reply<String> {
	Ok(format!("acp-profile-job-{}", operation(record)?))
}
fn copier_name(record: &Value) -> Reply<String> {
	Ok(format!("acp-snap-{}", operation(record)?))
}
/// Copy the entries of the profile, never `/source/.` itself: a non-root Pod
/// may not change the metadata of the target volume's root directory. The file
/// system creates `lost+found`, which only root can read.
fn copy_command() -> Value {
	json!([
		"/usr/bin/find",
		"/source",
		"-mindepth",
		"1",
		"-maxdepth",
		"1",
		"!",
		"-name",
		"lost+found",
		"-exec",
		"/bin/cp",
		"-a",
		"-t",
		"/target",
		"{}",
		"+"
	])
}
fn annotation<'a>(metadata: &'a ObjectMeta, key: &str) -> Option<&'a str> {
	metadata.annotations.as_ref()?.get(key).map(String::as_str)
}
fn orphan(metadata: &ObjectMeta, active: &HashSet<String>) -> bool {
	metadata
		.labels
		.as_ref()
		.is_some_and(|l| l.contains_key(LABEL))
		&& annotation(metadata, OPERATION).is_some_and(|id| !active.contains(id))
}

impl Jobs {
	/// Fall back to the master profile when a copy could outlive its job.
	pub(super) async fn choose_mount(&self, request: &JobRequest) -> Reply<Mount> {
		let config = &self.config["external_agent_jobs"];
		let mount = Settings::parse(config)?.mount(request);
		if mount.has_claim()
			&& self
				.deleting_storage(&config["storage_class"])
				.await
				.is_err()
		{
			return Ok(Mount::Master);
		}
		// A `WaitForFirstConsumer` class creates the master volume only once a Pod
		// mounts it. The clone's Pod does not, so the first job runs on the master.
		if mount == Mount::Clone && !self.master_is_bound(request).await {
			return Ok(Mount::Master);
		}
		Ok(mount)
	}

	async fn master_is_bound(&self, request: &JobRequest) -> bool {
		self.kube
			.get_claim(&master_name(&profile_of(request)))
			.await
			.ok()
			.flatten()
			.and_then(|claim| claim.status?.phase)
			.as_deref()
			== Some("Bound")
	}

	/// Require a class that deletes a volume with its claim. `Retain` would keep
	/// the copied credentials.
	async fn deleting_storage(&self, class: &Value) -> Reply<()> {
		let class = class.as_str().ok_or_else(unavailable)?;
		let observed = self.kube.get_storage_class(class).await.ok().flatten();
		if observed.is_some_and(|c| c["reclaimPolicy"] == "Delete") {
			return Ok(());
		}
		tracing::error!(
			class,
			"External Agent snapshots need a readable storage class with reclaimPolicy Delete"
		);
		Err(unavailable())
	}

	/// Create the job's own claim and, for a copy, fill it. Returns the volume
	/// for the job's Pod. A clone is not bound yet: a `WaitForFirstConsumer`
	/// class binds it only once that Pod is scheduled.
	pub(super) async fn snapshot(
		&self,
		record: &Value,
		mount: Mount,
		master: &str,
		barrier: &mut Barrier,
	) -> Reply<Value> {
		let config = &self.config["external_agent_jobs"];
		self.deleting_storage(&config["storage_class"]).await?;
		let claim = claim_name(record)?;
		self.create_job_claim(record, &claim, (mount == Mount::Clone).then_some(master))
			.await?;
		if mount == Mount::Copy {
			let copier = copier_name(record)?;
			let wait = Settings::parse(config)?.wait();
			let copied = self.copy(record, &copier, master, &claim, wait).await;
			// The master profile stays locked until the copier is gone.
			self.retire_pod(record, &copier).await?;
			copied?;
			drop(barrier.take());
		}
		Ok(json!({"name":"profile","persistentVolumeClaim":{"claimName":claim}}))
	}

	/// Release the master profile once the storage has taken the clone.
	pub(super) async fn release_bound_clone(
		&self,
		record: &Value,
		barrier: &mut Barrier,
	) -> Reply<()> {
		if barrier.is_none() || Mount::of(record)? != Mount::Clone {
			return Ok(());
		}
		let claim = self
			.kube
			.get_claim(&claim_name(record)?)
			.await
			.map_err(io)?
			.ok_or_else(unavailable)?;
		if claim.status.and_then(|s| s.phase).as_deref() == Some("Bound") {
			drop(barrier.take());
		}
		Ok(())
	}

	async fn create_job_claim(
		&self,
		record: &Value,
		claim: &str,
		source: Option<&str>,
	) -> Reply<()> {
		let mut wanted = json!({"apiVersion":"v1","kind":"PersistentVolumeClaim",
			"metadata":{"name":claim,"labels":{"aidash-external-agent":"true",LABEL:"true"},
				"annotations":{"aidash/profile":record["profile"],OPERATION:record["operation_id"]}},
			"spec":{"accessModes":["ReadWriteOncePod"],
				"storageClassName":self.config["external_agent_jobs"]["storage_class"],
				"resources":{"requests":{"storage":"1Gi"}}}});
		if let Some(source) = source {
			wanted["spec"]["dataSource"] = json!({"kind":"PersistentVolumeClaim","name":source});
		}
		// Creation may race a retry. The observed claim decides.
		let _ = self
			.kube
			.create_claim(&serde_json::from_value(wanted.clone()).map_err(io)?)
			.await;
		let observed = self
			.kube
			.get_claim(claim)
			.await
			.map_err(io)?
			.ok_or_else(unavailable)?;
		let observed = serde_json::to_value(observed).map_err(io)?;
		let same = |path: &str| observed.pointer(path) == wanted.pointer(path);
		if observed["metadata"]["deletionTimestamp"].is_null()
			&& [
				"/metadata/annotations/aidash~1profile",
				"/metadata/annotations/aidash~1operation",
				"/spec/accessModes",
				"/spec/storageClassName",
				"/spec/dataSource/kind",
				"/spec/dataSource/name",
			]
			.into_iter()
			.all(same)
		{
			return Ok(());
		}
		Err(unavailable())
	}

	async fn copy(
		&self,
		record: &Value,
		copier: &str,
		master: &str,
		claim: &str,
		wait: Duration,
	) -> Reply<()> {
		let mut pod = self.pod(
			record,
			copier,
			wait.as_secs(),
			json!({"name":"snapshotter","command":copy_command(),
				"resources":{"requests":{"cpu":"100m","memory":"128Mi"},"limits":{"cpu":"1","memory":"512Mi","ephemeral-storage":"256Mi"}},
				"volumeMounts":[{"name":"source","mountPath":"/source","readOnly":true},{"name":"target","mountPath":"/target"},{"name":"temp","mountPath":"/tmp"}]}),
			json!([{"name":"source","persistentVolumeClaim":{"claimName":master,"readOnly":true}},
				{"name":"target","persistentVolumeClaim":{"claimName":claim}},
				{"name":"temp","emptyDir":{"sizeLimit":"64Mi"}}]),
		)?;
		let metadata = &mut pod.metadata;
		metadata
			.labels
			.get_or_insert_default()
			.insert(LABEL.into(), "true".into());
		metadata
			.annotations
			.get_or_insert_default()
			.insert(OPERATION.into(), operation(record)?.into());
		self.kube.create(&pod).await.map_err(io)?;
		tokio::time::timeout(wait, async {
			loop {
				let pod = self.owned(record, copier).await?.ok_or_else(unavailable)?;
				match pod.status.and_then(|s| s.phase).as_deref() {
					Some("Succeeded") => return Ok(()),
					Some("Failed") => return Err(unavailable()),
					_ => tokio::time::sleep(Duration::from_millis(500)).await,
				}
			}
		})
		.await
		.map_err(io)?
	}

	/// Delete everything the job made. Fails until the copied credentials are
	/// gone, and the caller retries.
	pub(super) async fn retire(&self, record: &Value) -> Reply<()> {
		self.retire_pod(record, &name(record)?).await?;
		let mount = Mount::of(record)?;
		if mount == Mount::Copy {
			self.retire_pod(record, &copier_name(record)?).await?;
		}
		if !mount.has_claim() {
			return Ok(());
		}
		let claim = claim_name(record)?;
		let Some(observed) = self.kube.get_claim(&claim).await.map_err(io)? else {
			return Ok(());
		};
		if annotation(&observed.metadata, OPERATION) != Some(operation(record)?) {
			return Err(unavailable());
		}
		self.delete_claim(&observed).await?;
		// Kubernetes keeps the claim until it has seen the Pod's volume detach.
		for _ in 0..20 {
			if self.kube.get_claim(&claim).await.map_err(io)?.is_none() {
				return Ok(());
			}
			tokio::time::sleep(Duration::from_millis(500)).await;
		}
		Err(unavailable())
	}

	async fn delete_claim(&self, claim: &PersistentVolumeClaim) -> Reply<()> {
		let name = claim.metadata.name.as_deref().ok_or_else(unavailable)?;
		let uid = claim.metadata.uid.as_deref().ok_or_else(unavailable)?;
		self.kube.delete_claim(name, uid).await.map_err(io)
	}

	/// Delete the copies of jobs this Runner no longer knows, such as after its
	/// journal was lost. One Runner owns the sandbox namespace.
	pub(super) async fn remove_orphans(&self, active: &HashSet<String>) -> Reply<()> {
		let selector = format!("{LABEL}=true");
		let pods: Vec<Pod> = self.kube.list(&selector).await.map_err(io)?;
		for pod in pods.iter().filter(|p| orphan(&p.metadata, active)) {
			let name = pod.metadata.name.as_deref().ok_or_else(unavailable)?;
			let uid = pod.metadata.uid.as_deref().ok_or_else(unavailable)?;
			self.kube
				.delete(name, uid, Duration::from_secs(20))
				.await
				.map_err(io)?;
		}
		for claim in self.kube.list_claims(&selector).await.map_err(io)? {
			if orphan(&claim.metadata, active) {
				self.delete_claim(&claim).await?;
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn request(call: Value, gateway: bool) -> JobRequest {
		let mut value = json!({
			"operation_id": uuid::Uuid::nil(),
			"profile_id": "b".repeat(64),
			"profile_mode": "ephemeral_snapshot",
			"job": {"harness": "codex", "timeout_seconds": 5, "request": call},
		});
		if gateway {
			value["job"]["gateway"] = json!({"base_url": "https://gateway.test/", "headers": {}});
		}
		serde_json::from_value(value).unwrap()
	}
	fn settings(value: Value) -> Settings {
		Settings::parse(&value).ok().unwrap()
	}

	#[test]
	fn only_an_allowed_harness_starting_a_session_leaves_the_master_profile() {
		let new = json!({"operation": "prompt", "text": "Work"});
		let allowed = |strategy| json!({"snapshot_strategy": strategy, "snapshot_harnesses": ["codex"], "snapshot_disposable_sessions": true});
		for (strategy, mount) in [
			("serialized", Mount::Master),
			("csi_clone", Mount::Clone),
			("snapshotter_pod", Mount::Copy),
		] {
			assert_eq!(
				settings(allowed(strategy)).mount(&request(new.clone(), false)),
				mount
			);
		}
		let clones = settings(allowed("csi_clone"));
		assert_eq!(clones.mount(&request(new.clone(), true)), Mount::Empty);
		for call in [
			json!({"operation": "prompt", "text": "More", "session": "s-1"}),
			json!({"operation": "recover_history", "session": "s-1"}),
			json!({"operation": "inspect_authentication"}),
		] {
			assert_eq!(clones.mount(&request(call, false)), Mount::Master);
		}
		let mut unasked = request(new.clone(), false);
		unasked.profile_mode = None;
		assert_eq!(clones.mount(&unasked), Mount::Master);
		// No harness is allowed until someone names it, and none may lose its
		// sessions on an ordinary deployment.
		for config in [
			json!({"snapshot_strategy": "csi_clone", "snapshot_disposable_sessions": true}),
			json!({"snapshot_strategy": "csi_clone", "snapshot_harnesses": ["claude_code"], "snapshot_disposable_sessions": true}),
			json!({"snapshot_strategy": "csi_clone", "snapshot_harnesses": ["codex"]}),
		] {
			assert_eq!(
				settings(config).mount(&request(new.clone(), false)),
				Mount::Master
			);
		}
	}

	#[test]
	fn invalid_settings_close_the_job_api() {
		for config in [
			json!({"snapshot_strategy": "shared"}),
			json!({"snapshot_harnesses": "codex"}),
			json!({"snapshot_wait_seconds": 0}),
		] {
			assert!(Settings::parse(&config).is_err(), "{config}");
		}
	}
}
