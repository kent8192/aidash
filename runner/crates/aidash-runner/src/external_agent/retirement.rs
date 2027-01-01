//! Retire short-lived authentication Pods and settle their allocations.
use super::{Jobs, TERMINATION_GRACE_SECONDS, io, name};
use crate::Reply;
use k8s_openapi::{api::core::v1::Pod, apimachinery::pkg::apis::meta::v1::ObjectMeta};
use serde_json::Value;
use std::{collections::HashSet, time::Duration};
use tokio::time::Instant;

/// Marks ACP Job Pods for orphan cleanup on startup.
pub(super) const LABEL: &str = "aidash-external-agent-job";
pub(super) const OPERATION: &str = "aidash/operation";

/// The kubelet reports the end of a Pod a little after its grace period.
const STOP_WAIT: Duration = Duration::from_secs(TERMINATION_GRACE_SECONDS + 10);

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
	/// Retire the ACP Pod (recording its billing allocation receipt and removing
	/// the `aidash.dev/allocation-receipt` finalizer). No PVCs exist to delete.
	///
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
		let selector = format!("{LABEL}=sign-in");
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
		kube_transport::{Exec, Execution, KubeTransport, Outcome, Watch},
	};
	use k8s_openapi::api::core::v1::PodStatus;
	use kube::runtime::watcher::Event;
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
		forbidden: Mutex<Vec<&'static str>>,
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
		async fn create(&self, pod: &Pod) -> anyhow::Result<Pod> {
			let mut current = self.pod.lock().unwrap();
			anyhow::ensure!(current.is_none(), "duplicate authentication Pod");
			*current = Some(pod.clone());
			Ok(pod.clone())
		}
		async fn list(&self, _: &str) -> anyhow::Result<Vec<Pod>> {
			Ok(self.pod.lock().unwrap().iter().cloned().collect())
		}
		fn watch(&self, _: &str) -> Watch {
			let pod = self.pod.lock().unwrap().clone();
			Box::pin(futures::stream::iter(pod.map(Event::Apply)))
		}
		// Retirement may observe and delete a Pod, but must never start
		// another process in it or change its resources.
		async fn resize(&self, _: &str, _: Value) -> anyhow::Result<Pod> {
			self.forbidden.lock().unwrap().push("resize");
			anyhow::bail!("cannot resize a terminating Pod")
		}
		async fn exec(&self, _: Exec) -> Execution {
			self.forbidden.lock().unwrap().push("exec");
			Execution {
				stdout: Default::default(),
				stderr: Default::default(),
				outcome: Outcome::Unknown("cannot exec in a terminating Pod".into()),
			}
		}
	}

	#[tokio::test(start_paused = true)]
	async fn a_pod_is_waited_for_while_it_finishes_authentication() {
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
				pod: Mutex::default(),
				forbidden: Mutex::default(),
				told: Mutex::default(),
				saving,
			});
			cluster.create(&pod).await.unwrap();
			let root = tempfile::tempdir().unwrap();
			let controller = Controller::new(cluster.clone(), root.path().to_path_buf(), json!({}));

			let begun = Instant::now();
			controller.jobs().retire(&record).await.unwrap();

			let waited_for = begun.elapsed().as_secs();
			assert!(waited.contains(&waited_for), "{saving:?}: {waited_for} s");
			assert!(cluster.forbidden.lock().unwrap().is_empty());
			let gone = cluster.list("").await.unwrap().is_empty();
			assert_eq!(gone, waited_for >= saving.as_secs());
		}
	}
}
