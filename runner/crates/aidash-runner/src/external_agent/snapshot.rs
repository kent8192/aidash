//! Profile concurrency and Pod retirement for trusted ACP Pods (ADR 0279).
//!
//! ACP Pods mount zero PersistentVolumeClaims, CSI VolumeSnapshot clones, or
//! snapshotter Pods. Encrypted `/profile` credential bundles and `/session`
//! archives live in external storage (`BlobStore` / Secret Store), and every
//! ACP Pod mounts four bounded Pod-local `emptyDir` volumes.
use super::{Jobs, io, name, unavailable};
use crate::Reply;
use aidash_runner_protocol::job::{Call, JobRequest, ProfileMode, SnapshotStrategy};
use k8s_openapi::{api::core::v1::Pod, apimachinery::pkg::apis::meta::v1::ObjectMeta};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;

/// Marks ACP Job Pods for orphan cleanup on startup.
pub(super) const LABEL: &str = "aidash-external-agent-job";
pub(super) const OPERATION: &str = "aidash/operation";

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

impl Jobs {
	pub(super) fn choose_mode(&self, request: &JobRequest) -> Reply<ProfileMode> {
		let settings = Settings::parse(&self.controller.config["external_agent_jobs"])?;
		Ok(settings.effective_mode(request))
	}

	/// Retire the ACP Pod (recording its billing allocation receipt and removing
	/// the `aidash.dev/allocation-receipt` finalizer). No PVCs exist to delete.
	pub(super) async fn retire(&self, record: &Value) -> Reply<()> {
		self.retire_pod(record, &name(record)?).await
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
	use serde_json::json;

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
