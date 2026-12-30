//! Profile concurrency and Pod retirement for trusted ACP Pods (ADR 0279).
//!
//! ACP Pods mount zero PersistentVolumeClaims, CSI VolumeSnapshot clones, or
//! snapshotter Pods. Encrypted `/profile` credential bundles and `/session`
//! archives live in external storage (`BlobStore` / Secret Store), and every
//! ACP Pod mounts five bounded Pod-local `emptyDir` volumes.
use super::{Jobs, TERMINATION_GRACE_SECONDS, io, name, unavailable};
use crate::Reply;
use aidash_runner_protocol::job::{Call, JobRequest, ProfileMode, SnapshotStrategy};
use k8s_openapi::{api::core::v1::Pod, apimachinery::pkg::apis::meta::v1::ObjectMeta};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashSet, time::Duration};
use tokio::time::Instant;

/// Marks ACP Job Pods for orphan cleanup on startup.
pub(super) const LABEL: &str = "aidash-external-agent-job";
pub(super) const OPERATION: &str = "aidash/operation";

/// The kubelet reports the end of a Pod a little after its grace period.
const STOP_WAIT: Duration = Duration::from_secs(TERMINATION_GRACE_SECONDS + 10);

/// Held while a `MasterSerialized` job occupies a profile queue. Dropping it
/// lets the next queued job for the same profile start.
pub(super) type Barrier = Option<tokio::sync::oneshot::Sender<()>>;

#[derive(Deserialize)]
pub(super) struct Settings {
	/// Harnesses proven safe under concurrent OAuth token use (RFC 9700 §4.14,
	/// ADR 0279). Jobs on these harnesses run concurrently in `EphemeralSnapshot`
	/// mode from unpacked read-only `/profile` bundles.
	#[serde(default, rename = "snapshot_harnesses")]
	harnesses: Vec<String>,
	/// Default internal Aidash ACP control endpoint URL (ADR 0279).
	#[serde(default, rename = "control_endpoint")]
	control_endpoint: Option<String>,
	#[serde(default, rename = "snapshot_strategy")]
	strategy: Option<SnapshotStrategy>,
}

impl Settings {
	pub(super) fn parse(config: &Value) -> Reply<Self> {
		if config
			.get("storage_class")
			.is_some_and(|v| !v.is_null() && v.as_str().is_some_and(|s| !s.is_empty()))
		{
			tracing::error!(
				"external_agent_jobs.storage_class is retired under ADR 0279; ACP Pods mount emptyDir only"
			);
			return Err(unavailable());
		}
		if let Some(raw) = config.get("snapshot_strategy").and_then(Value::as_str)
			&& matches!(raw, "csi_clone" | "snapshotter_pod")
		{
			tracing::error!(
				strategy = raw,
				"CSI clone and snapshotter Pod strategies are retired under ADR 0279"
			);
			return Err(unavailable());
		}
		serde_json::from_value::<Self>(config.clone()).map_err(|_| {
			tracing::error!("invalid External Agent job settings");
			unavailable()
		})
	}

	pub(super) fn strategy(&self) -> SnapshotStrategy {
		self.strategy.unwrap_or(SnapshotStrategy::ExternalStorage)
	}

	pub(super) fn snapshot_harnesses(&self) -> Vec<String> {
		self.harnesses.clone()
	}

	pub(super) fn control_endpoint(&self) -> Option<&str> {
		self.control_endpoint
			.as_deref()
			.filter(|url| !url.trim().is_empty())
	}

	/// Select the effective profile concurrency mode (ADR 0279 Decision 3):
	/// - Sign-in jobs always serialize (`MasterSerialized`) because they update
	///   the master OAuth credential bundle.
	/// - API-key Gateway jobs mount an empty `/profile` `emptyDir` and run with
	///   unrestricted concurrency (`EphemeralSnapshot`).
	/// - Verified `snapshot_harnesses` jobs run concurrently (`EphemeralSnapshot`)
	///   including follow-up session turns, because `/session` lives in `BlobStore`.
	/// - Unverified OAuth harnesses serialize (`MasterSerialized`).
	pub(super) fn effective_mode(&self, request: &JobRequest) -> ProfileMode {
		if matches!(request.job.request, Call::Authenticate {}) {
			return ProfileMode::MasterSerialized;
		}
		if request.job.gateway.is_some() {
			return ProfileMode::EphemeralSnapshot;
		}
		if self.strategy() == SnapshotStrategy::Serialized {
			return ProfileMode::MasterSerialized;
		}
		if request.profile_mode == Some(ProfileMode::EphemeralSnapshot)
			&& self.harnesses.contains(&request.job.harness)
		{
			return ProfileMode::EphemeralSnapshot;
		}
		ProfileMode::MasterSerialized
	}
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

fn ended(pod: &Pod) -> bool {
	pod.status
		.as_ref()
		.and_then(|status| status.phase.as_deref())
		.is_some_and(|phase| matches!(phase, "Succeeded" | "Failed"))
}

impl Jobs {
	pub(super) fn choose_mode(&self, request: &JobRequest) -> Reply<ProfileMode> {
		let settings = Settings::parse(&self.controller.config["external_agent_jobs"])?;
		Ok(settings.effective_mode(request))
	}

	/// Retire the ACP Pod (recording its billing allocation receipt and removing
	/// the `aidash.dev/allocation-receipt` finalizer). No PVCs exist to delete.
	///
	/// A Pod that still runs saves its turn within its grace period. This waits for
	/// that, because the next job of a serialized profile goes on from it.
	pub(super) async fn retire(&self, record: &Value) -> Reply<()> {
		let name = name(record)?;
		let deadline = Instant::now() + STOP_WAIT;
		while let Some(pod) = self.owned(record, &name).await? {
			self.controller.dispose(&pod, true).await.map_err(io)?;
			if ended(&pod) || Instant::now() >= deadline {
				break;
			}
		}
		Ok(())
	}

	/// Delete orphaned ACP Job Pods from jobs this Runner no longer tracks.
	pub(super) async fn remove_orphans(&self, active: &HashSet<String>) -> Reply<()> {
		let selector = format!("{LABEL}=true");
		let pods: Vec<Pod> = self.controller.kube.list(&selector).await.map_err(io)?;
		for pod in pods.iter().filter(|p| orphan(&p.metadata, active)) {
			self.controller.dispose(pod, true).await.map_err(io)?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		Controller, allocation,
		kube_transport::{Exec, Execution, KubeTransport, Watch},
	};
	use k8s_openapi::api::core::v1::PodStatus;
	use serde_json::json;
	use std::sync::{Arc, Mutex};

	fn status(phase: &str, state: Value) -> PodStatus {
		serde_json::from_value(json!({
			"phase": phase,
			"startTime": "2026-12-01T00:00:00Z",
			"containerStatuses": [{
				"name": "acp",
				"ready": false,
				"restartCount": 0,
				"image": "runner",
				"imageID": "runner",
				"state": state,
			}],
		}))
		.unwrap()
	}

	/// One Pod that goes on for `saving` after it was told to stop.
	struct Saving {
		pod: Mutex<Option<Pod>>,
		told: Mutex<Option<Instant>>,
		saving: Duration,
	}

	#[async_trait::async_trait]
	impl KubeTransport for Saving {
		async fn get(&self, _: &str) -> anyhow::Result<Option<Pod>> {
			let mut pod = self.pod.lock().unwrap();
			let told = *self.told.lock().unwrap();
			if let Some(pod) = pod.as_mut()
				&& told.is_some_and(|told| told.elapsed() >= self.saving)
			{
				let end = json!({"exitCode": 0, "finishedAt": "2026-12-01T00:00:45Z"});
				pod.status = Some(status("Succeeded", json!({"terminated": end})));
			}
			Ok(pod.clone())
		}
		async fn delete(&self, _: &str, _: &str, _: Duration) -> anyhow::Result<()> {
			self.told.lock().unwrap().get_or_insert_with(Instant::now);
			let mut pod = self.pod.lock().unwrap();
			pod.as_mut().unwrap().metadata.deletion_timestamp =
				serde_json::from_value(json!("2026-12-01T00:00:00Z"))?;
			anyhow::bail!("the Pod still exists")
		}
		/// The Runner has the receipt and lets the Pod go.
		async fn patch(&self, _: &str, _: Value) -> anyhow::Result<Pod> {
			Ok(self.pod.lock().unwrap().take().unwrap())
		}
		async fn create(&self, _: &Pod) -> anyhow::Result<Pod> {
			unimplemented!()
		}
		async fn list(&self, _: &str) -> anyhow::Result<Vec<Pod>> {
			unimplemented!()
		}
		async fn resize(&self, _: &str, _: Value) -> anyhow::Result<Pod> {
			unimplemented!()
		}
		fn watch(&self, _: &str) -> Watch {
			unimplemented!()
		}
		async fn exec(&self, _: Exec) -> Execution {
			unimplemented!()
		}
	}

	#[tokio::test(start_paused = true)]
	async fn a_pod_is_waited_for_while_it_saves_its_turn() {
		for (saving, waited) in [(45, 45..60), (3600, 70..90)] {
			let saving = Duration::from_secs(saving);
			let operation = uuid::Uuid::new_v4();
			let record = json!({"operation_id": operation, "digest": "a".repeat(64)});
			let mut pod: Pod = serde_json::from_value(json!({
				"metadata": {
					"name": name(&record).unwrap(),
					"uid": uuid::Uuid::new_v4(),
					"resourceVersion": "1",
				},
				"spec": {"nodeName": "node", "containers": [{"name": "acp"}]},
				"status": status("Running", json!({"running": {}})),
			}))
			.unwrap();
			allocation::Origin {
				tenant: "acme".into(),
				digest: "a".repeat(64),
			}
			.mark(operation, &mut pod);
			let cluster = Arc::new(Saving {
				pod: Mutex::new(Some(pod)),
				told: Mutex::default(),
				saving,
			});
			let root = tempfile::tempdir().unwrap();
			let controller = Controller::new(cluster.clone(), root.path().to_path_buf(), json!({}));

			let begun = Instant::now();
			controller.jobs().retire(&record).await.unwrap();

			let waited_for = begun.elapsed().as_secs();
			assert!(waited.contains(&waited_for), "{saving:?}: {waited_for} s");
			let gone = cluster.pod.lock().unwrap().is_none();
			assert_eq!(gone, waited_for >= saving.as_secs());
		}
	}

	fn request(call: Value, gateway: bool, mode: Option<&str>) -> JobRequest {
		let mut value = json!({
			"operation_id": uuid::Uuid::nil(),
			"profile_id": "b".repeat(64),
			"tenant": "acme",
			"job": {"harness": "codex", "timeout_seconds": 5, "request": call},
		});
		if let Some(mode) = mode {
			value["profile_mode"] = json!(mode);
		}
		if gateway {
			value["job"]["gateway"] = json!({"base_url": "https://gateway.test/", "headers": {}});
		}
		serde_json::from_value(value).unwrap()
	}

	#[test]
	fn gateway_and_verified_harnesses_run_concurrently_while_unverified_and_auth_serialize() {
		let prompt_new = json!({"operation": "prompt", "text": "Work"});
		let prompt_follow_up = json!({"operation": "prompt", "text": "More", "session": "s-1"});
		let auth = json!({"operation": "authenticate"});

		let verified = Settings::parse(&json!({"snapshot_harnesses": ["codex"]}))
			.ok()
			.unwrap();
		assert_eq!(verified.strategy(), SnapshotStrategy::ExternalStorage);
		assert_eq!(
			verified.effective_mode(&request(
				prompt_new.clone(),
				false,
				Some("ephemeral_snapshot")
			)),
			ProfileMode::EphemeralSnapshot
		);
		// Cross-Pod session continuation also runs in EphemeralSnapshot mode under ADR 0279.
		assert_eq!(
			verified.effective_mode(&request(
				prompt_follow_up.clone(),
				false,
				Some("ephemeral_snapshot")
			)),
			ProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			verified.effective_mode(&request(auth.clone(), false, None)),
			ProfileMode::MasterSerialized
		);
		// API-key Gateway jobs always run concurrently without profile serialization.
		let unverified = Settings::parse(&json!({})).ok().unwrap();
		assert_eq!(
			unverified.effective_mode(&request(prompt_new.clone(), true, None)),
			ProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			unverified.effective_mode(&request(prompt_new, false, Some("ephemeral_snapshot"))),
			ProfileMode::MasterSerialized
		);
	}

	#[test]
	fn retired_pvc_and_snapshot_settings_are_rejected() {
		for config in [
			json!({"storage_class": "csi"}),
			json!({"snapshot_strategy": "csi_clone"}),
			json!({"snapshot_strategy": "snapshotter_pod"}),
			json!({"snapshot_strategy": "shared"}),
			json!({"snapshot_harnesses": "codex"}),
		] {
			assert!(Settings::parse(&config).is_err(), "{config}");
		}
	}
}
