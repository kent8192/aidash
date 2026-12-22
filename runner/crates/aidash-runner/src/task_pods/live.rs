//! What Kubernetes says about Task Pods and Task Layer claims. Labels and the
//! placement annotation are the Runner's only source for either (ADR 0217).
use super::*;
use k8s_openapi::{
	api::core::v1::{PersistentVolumeClaim, Pod},
	apimachinery::pkg::apis::meta::v1::ObjectMeta,
};

pub(super) const LAYER: &str = "aidash.run/task-layer";
pub(super) const SPACE: &str = "aidash.run/scratch-space";
pub(super) const POD: &str = "aidash.run/pod";
pub(super) const POD_GENERATION: &str = "aidash.run/pod-generation";
pub(super) const TASK_GENERATION: &str = "aidash.run/task-generation";
pub(super) const PLACEMENT: &str = "aidash.run/task-placement";
const ADMISSION: &str = "aidash.run/admission";

pub(super) fn label<'a>(meta: &'a ObjectMeta, key: &str) -> Option<&'a str> {
	meta.labels.as_ref()?.get(key).map(String::as_str)
}

pub(super) fn generation(meta: &ObjectMeta, key: &str) -> Option<u64> {
	label(meta, key)?
		.parse()
		.ok()
		.filter(|&n| n > 0 && n <= i64::MAX as u64)
}

/// The disposable startup probe is no Execution Pod row.
pub(super) fn probe(meta: &ObjectMeta) -> bool {
	label(meta, ADMISSION) == Some("true")
}

/// The placement a Pod was created with, or was given when a Task claimed it.
pub(super) fn placement(pod: &Pod) -> Option<V> {
	let raw = pod.metadata.annotations.as_ref()?.get(PLACEMENT)?;
	serde_json::from_str(raw).ok()
}

/// A Pod whose sandbox can no longer run.
pub(super) fn ended(pod: &Pod) -> bool {
	let Some(status) = &pod.status else {
		return false;
	};
	matches!(status.phase.as_deref(), Some("Failed" | "Succeeded"))
		|| status.container_statuses.iter().flatten().any(|c| {
			c.name == "execution" && c.state.as_ref().is_some_and(|s| s.terminated.is_some())
		})
}

/// Both placements name one Pod incarnation, whatever Task it serves.
pub(super) fn same_incarnation(a: &V, b: &V) -> bool {
	["pod_id", "pod_generation", "layer_id", "scratch_space_id"]
		.iter()
		.all(|k| !a[k].is_null() && a[k] == b[k])
}

pub(super) fn claim_name(layer: &str) -> String {
	format!("task-layer-{layer}")
}

/// The storage a claim requests, in bytes.
pub(super) fn requested_storage(claim: &PersistentVolumeClaim) -> Option<u64> {
	let requests = claim.spec.as_ref()?.resources.as_ref()?.requests.as_ref()?;
	memory_bytes(&requests.get("storage")?.0)
}

/// A Task Pod in Kubernetes, with the placement it carries.
pub(crate) struct Placed {
	pub(crate) uid: String,
	pub(crate) placement: V,
}

impl Controller {
	/// The Pods that may still run a sandbox for one Execution Pod row.
	pub(super) async fn pods_of(&self, pod_id: &str) -> Reply<Vec<Pod>> {
		let mut pods = self
			.kube
			.list(&format!("{POD}={pod_id}"))
			.await
			.map_err(|_| unavailable())?;
		pods.retain(|pod| !ended(pod));
		Ok(pods)
	}

	/// Every labelled Task Pod that carries the placement its name derives from.
	pub(crate) async fn placed_pods(&self) -> Reply<Vec<Placed>> {
		let pods = self.kube.list(LAYER).await.map_err(|_| unavailable())?;
		Ok(pods
			.into_iter()
			.filter(|pod| !probe(&pod.metadata))
			.filter_map(|pod| {
				let placement = placement(&pod)?;
				let named = id(&placement["pod_id"]).is_ok()
					&& positive(&placement["pod_generation"]).is_ok()
					&& pod.metadata.name.as_deref() == Some(&name(&placement));
				let uid = pod.metadata.uid.filter(|_| named)?;
				Some(Placed { uid, placement })
			})
			.collect())
	}

	/// The journal of the operations that ran in one Pod incarnation.
	pub(crate) fn task_journal(&self, p: &V) -> Reply<PathBuf> {
		Ok(self.task_folder(p)?.join(allocation(p)))
	}

	/// Whether this Pod incarnation has a stop proof or a pending stop.
	pub(super) fn stop_recorded(&self, p: &V) -> Reply<bool> {
		let journal = self.task_journal(p)?;
		for file in ["stopped.json", "retire.json"] {
			if journal.join(file).try_exists().map_err(|_| unavailable())? {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Refuse a Pod generation this Runner already retired from the Warm Pool.
	/// In memory only: the server's generations are the fence across restarts.
	pub(super) fn refuse_retired(&self, pod_id: &str, generation: u64) -> Reply<()> {
		if self.retired_generation(pod_id)? >= generation {
			return Err(stale());
		}
		Ok(())
	}
	pub(super) fn retired_generation(&self, pod_id: &str) -> Reply<u64> {
		let retired = self.pool_retired.lock().map_err(|_| unavailable())?;
		Ok(retired.get(pod_id).copied().unwrap_or(0))
	}

	/// Refuse while another incarnation can still write this Task Layer. The
	/// server stops it or ensures this one; the Runner never decides that.
	pub(super) async fn refuse_other_writers(&self, p: &V) -> Reply<()> {
		let layer = format!("{LAYER}={}", id(&p["layer_id"])?);
		let (own, mounted) = tokio::try_join!(self.pods_of(id(&p["pod_id"])?), async {
			self.kube.list(&layer).await.map_err(|_| unavailable())
		})?;
		let own_name = name(p);
		if own
			.iter()
			.chain(mounted.iter().filter(|pod| !ended(pod)))
			.any(|pod| pod.metadata.name.as_deref() != Some(&own_name))
		{
			return Err(stale());
		}
		Ok(())
	}

	/// Name the newest placement on the claim it mounts. The UID and resource
	/// version make a concurrent change win over this one.
	pub(super) async fn label_claim(&self, p: &V, claim: &PersistentVolumeClaim) -> Reply<()> {
		let mut wanted = json!({
			LAYER: p["layer_id"],
			SPACE: p["scratch_space_id"],
			POD: p["pod_id"],
			POD_GENERATION: p["pod_generation"].to_string(),
		});
		if let Some(task) = p["task_generation"].as_u64() {
			wanted[TASK_GENERATION] = task.to_string().into();
		}
		let held = json!(claim.metadata.labels);
		if wanted
			.as_object()
			.is_some_and(|w| w.iter().all(|(k, v)| held[k] == *v))
		{
			return Ok(());
		}
		let patch = json!({"metadata":{
			"uid": claim.metadata.uid,
			"resourceVersion": claim.metadata.resource_version,
			"labels": wanted,
		}});
		self.kube
			.patch_claim(&claim_name(id(&p["layer_id"])?), patch)
			.await
			.map_err(|_| unavailable())?;
		Ok(())
	}

	/// A Warm Pod now serves a Task: its label and placement say so.
	pub(super) async fn claim_warm_pod(&self, p: &V, pod: &Pod) -> Reply<()> {
		let patch = json!({"metadata":{
			"uid": pod.metadata.uid,
			"resourceVersion": pod.metadata.resource_version,
			"labels": {TASK_GENERATION: p["task_generation"].to_string()},
			"annotations": {PLACEMENT: p.to_string()},
		}});
		self.kube
			.patch(&name(p), patch)
			.await
			.map_err(|_| unavailable())?;
		Ok(())
	}
}

/// The claim belongs to this Layer, and no newer placement holds it.
pub(super) fn check_claim(p: &V, claim: &PersistentVolumeClaim) -> Reply<()> {
	let meta = &claim.metadata;
	if label(meta, LAYER) != p["layer_id"].as_str()
		|| label(meta, SPACE) != p["scratch_space_id"].as_str()
	{
		return Err(refusal(
			StatusCode::CONFLICT,
			Code::UnconfirmedLayerVolume,
			"Task Layer claim labels do not match the placement",
		));
	}
	let newer = |key: &str, requested: &V| {
		generation(meta, key)
			.zip(requested.as_u64())
			.is_some_and(|(held, requested)| held > requested)
	};
	// A smaller reservation predates the growth the claim already has. A larger
	// one waits for the server's expansion and runs on the volume as it is.
	let shrinks = p["capacity"]["storage_bytes"]
		.as_u64()
		.zip(requested_storage(claim))
		.is_some_and(|(wanted, held)| wanted < held);
	if newer(TASK_GENERATION, &p["task_generation"])
		|| label(meta, POD) == p["pod_id"].as_str() && newer(POD_GENERATION, &p["pod_generation"])
		|| shrinks
	{
		return Err(stale());
	}
	Ok(())
}

/// The placement a live Pod runs with, when the request names the same one.
///
/// `claim-task` wrote that placement into the Pod once and `fenced-exec`
/// compares it exactly, so a request that differs only in its storage
/// reservation runs with the recorded one.
pub(super) fn effective(pod: &Pod, p: &V, route: &str) -> Reply<V> {
	let recorded = placement(pod).ok_or_else(stale)?;
	if recorded == *p {
		return Ok(recorded);
	}
	if same_incarnation(&recorded, p) {
		if route == "pods/ensure" && recorded["task_id"].is_null() {
			return Ok(p.clone());
		}
		if matches!(route, "pods/stop" | "pods/delete") {
			return Ok(recorded);
		}
	}
	if recorded["capacity"].is_object() && p["capacity"].is_object() {
		let mut resized = recorded.clone();
		resized["capacity"]["storage_bytes"] = p["capacity"]["storage_bytes"].clone();
		if resized == *p {
			return Ok(recorded);
		}
	}
	Err(stale())
}
