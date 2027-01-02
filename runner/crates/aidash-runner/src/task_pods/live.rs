//! What Kubernetes says about Task Pods and Task Layer claims. Labels and the
//! placement annotation are the Runner's only source for either (ADR 0217).
use super::*;
use aidash_runner_protocol::task::Incarnation;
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
pub(crate) fn placement(pod: &Pod) -> Option<V> {
	let raw = pod.metadata.annotations.as_ref()?.get(PLACEMENT)?;
	serde_json::from_str(raw).ok()
}

/// A Pod whose sandbox can no longer run.
pub(crate) fn ended(pod: &Pod) -> bool {
	let Some(status) = &pod.status else {
		return false;
	};
	matches!(status.phase.as_deref(), Some("Failed" | "Succeeded"))
		|| status.container_statuses.iter().flatten().any(|c| {
			matches!(c.name.as_str(), "execution" | "acp-auth")
				&& c.state.as_ref().is_some_and(|s| s.terminated.is_some())
		})
}

/// Both placements name one Pod incarnation, whatever Task it serves.
pub(super) fn same_incarnation(a: &V, b: &V) -> bool {
	["pod_id", "pod_generation", "layer_id", "scratch_space_id"]
		.iter()
		.all(|k| !a[k].is_null() && a[k] == b[k])
}

pub(super) fn claim_name(pod_name: &str) -> String {
	format!("{pod_name}-scratch")
}

/// Whether `pod` mounts its Task Layer on a disk `emptyDir` fallback rather
/// than a CSI Generic Ephemeral Volume (ADR 0278).
pub(super) fn uses_empty_dir(pod: &Pod) -> bool {
	pod.spec
		.as_ref()
		.and_then(|spec| spec.volumes.as_ref())
		.and_then(|volumes| volumes.iter().find(|v| v.name == "scratch"))
		.is_some_and(|v| v.empty_dir.is_some())
}

/// The durable volume identifier reported for `pod`: its CSI Generic Ephemeral
/// PVC UID when provisioned by CSI, or `ephemeral-<pod-uid>` when running on
/// the size-bounded disk `emptyDir` fallback (ADR 0278).
pub(super) fn ephemeral_claim_uid(
	pod: &Pod,
	claim: Option<&PersistentVolumeClaim>,
) -> Option<String> {
	if let Some(uid) = claim.and_then(|c| c.metadata.uid.clone()) {
		return Some(uid);
	}
	if uses_empty_dir(pod) {
		return pod
			.metadata
			.uid
			.as_deref()
			.map(|uid| format!("ephemeral-{uid}"));
	}
	None
}

/// The storage a claim requests, in bytes.
pub(super) fn requested_storage(claim: &PersistentVolumeClaim) -> Option<u64> {
	let requests = claim.spec.as_ref()?.resources.as_ref()?.requests.as_ref()?;
	memory_bytes(&requests.get("storage")?.0)
}

/// The Pod mounts this claim (either a CSI Generic Ephemeral Volume
/// `<pod-name>-scratch` or a legacy standalone PVC reference).
pub(super) fn mounts(pod: &Pod, claim: &str) -> bool {
	let pod_ephemeral = pod
		.metadata
		.name
		.as_deref()
		.is_some_and(|pod_name| claim_name(pod_name) == claim);
	pod.spec
		.iter()
		.flat_map(|spec| spec.volumes.iter().flatten())
		.any(|volume| {
			volume
				.persistent_volume_claim
				.as_ref()
				.is_some_and(|source| source.claim_name == claim)
				|| (pod_ephemeral && volume.name == "scratch" && volume.ephemeral.is_some())
		})
}

pub(super) fn layer_gone() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::LayerGone,
		"Task Layer volume no longer exists",
	)
}

pub(super) fn unconfirmed_volume(message: &str) -> Failure {
	refusal(StatusCode::CONFLICT, Code::UnconfirmedLayerVolume, message)
}

/// Which claim a Pod may mount as its Task Layer.
pub(crate) enum Volume {
	/// The claim with this UID. Another one under its name is not the Layer.
	Named(String),
	/// The Layer's claim, created when there is none.
	New,
}

impl Volume {
	/// The server names the claim once a Pod reported it. Before that no sandbox
	/// wrote to one, so it may be created: for the first Pod of a Layer, for an
	/// ensure without an incarnation, which comes from a worker, and for a Layer
	/// that resumes from a saved copy, whose bytes arrive as the placement's patch.
	pub(super) fn of(incarnation: Option<&Incarnation>) -> Reply<Self> {
		let Some(named) = incarnation else {
			return Ok(Self::New);
		};
		if named.fresh && named.restore.is_some() {
			return Err(bad());
		}
		Ok(match &named.claim_uid {
			Some(uid) => Self::Named(uid.clone()),
			None => Self::New,
		})
	}

	/// Refuse a claim that must not be mounted, and the absence of one that
	/// must not be created. An empty volume never replaces a lost one.
	pub(crate) fn admit(&self, claim: Option<&PersistentVolumeClaim>) -> Reply<()> {
		let Some(claim) = claim else {
			return match self {
				Self::New => Ok(()),
				Self::Named(_) => Err(layer_gone()),
			};
		};
		let deleting = claim.metadata.deletion_timestamp.is_some();
		match self {
			Self::Named(uid) if deleting || claim.metadata.uid.as_ref() != Some(uid) => {
				Err(layer_gone())
			}
			// The Layer has no claim of its own until this one is gone.
			_ if deleting => Err(unavailable()),
			_ => Ok(()),
		}
	}

	/// Admit an `emptyDir` Pod-owned ephemeral volume (`ephemeral-<pod-uid>`).
	pub(crate) fn admit_ephemeral(&self, pod: Option<&Pod>) -> Reply<()> {
		match (self, pod) {
			(Self::New, _) => Ok(()),
			(Self::Named(uid), Some(pod))
				if pod.metadata.deletion_timestamp.is_none()
					&& ephemeral_claim_uid(pod, None).as_deref() == Some(uid.as_str()) =>
			{
				Ok(())
			}
			(Self::Named(_), _) => Err(layer_gone()),
		}
	}
}

/// A Task Pod in Kubernetes, with the placement it carries.
pub(crate) struct Placed {
	pub(crate) uid: String,
	pub(crate) placement: V,
}

impl Controller {
	/// The Pod of one incarnation and its Pod-owned CSI ephemeral claim
	/// (`<pod-name>-scratch`), when CSI provisioning is active (ADR 0278).
	pub(super) async fn held(&self, p: &V) -> Reply<(Option<Pod>, Option<PersistentVolumeClaim>)> {
		let pod = name(p);
		let claim = claim_name(&pod);
		tokio::try_join!(self.kube.get(&pod), self.kube.get_claim(&claim))
			.map_err(|_| unavailable())
	}

	/// The Pods that may still run a sandbox for one Execution Pod row.
	pub(super) async fn pods_of(&self, pod_id: &str) -> Reply<Vec<Pod>> {
		let mut pods = self.every_pod_of(pod_id).await?;
		pods.retain(|pod| !ended(pod));
		Ok(pods)
	}
	/// Also the ended ones, which still hold their volume.
	pub(super) async fn every_pod_of(&self, pod_id: &str) -> Reply<Vec<Pod>> {
		self.kube
			.list(&format!("{POD}={pod_id}"))
			.await
			.map_err(|_| unavailable())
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

	/// Refuse a Pod generation this Runner already retired from the Warm Pool, or
	/// one with a newer generation in the operation journal. The Pods in
	/// Kubernetes are the fence when the journal is lost.
	pub(super) fn refuse_retired(&self, p: &V) -> Reply<()> {
		if self.retired_generation(id(&p["pod_id"])?)? >= positive(&p["pod_generation"])? {
			return Err(stale_placement(p, "retired_generation"));
		}
		if self.newer_journal(p)? {
			return Err(stale_placement(p, "newer_journal"));
		}
		Ok(())
	}
	/// The generations of this Pod row that left a journal here.
	pub(super) fn journaled_generations(&self, p: &V) -> Reply<Vec<u64>> {
		let prefix = format!("task-{}-", id(&p["pod_id"])?);
		let folder = match fs::read_dir(self.task_folder(p)?) {
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
			folder => folder.map_err(|_| unavailable())?,
		};
		let mut generations = Vec::new();
		for entry in folder {
			let name = entry.map_err(|_| unavailable())?.file_name();
			let held = name.to_str().and_then(|name| name.strip_prefix(&prefix));
			generations.extend(held.and_then(|held| held.parse::<u64>().ok()));
		}
		Ok(generations)
	}
	/// Whether a later generation of this Pod row left a journal here, or a later
	/// Task generation ran in this one.
	pub(super) fn newer_journal(&self, p: &V) -> Reply<bool> {
		let generation = positive(&p["pod_generation"])?;
		if self
			.journaled_generations(p)?
			.iter()
			.any(|&held| held > generation)
		{
			return Ok(true);
		}
		// A Warm Pod names no Task, but a request for the Pod alone has no such key.
		let Some(task) = p.get("task_generation") else {
			return Ok(false);
		};
		let ran = self.space_record(p)?["task_generation"].as_u64();
		Ok(ran.unwrap_or(0) > task.as_u64().unwrap_or(0))
	}
	pub(super) fn retired_generation(&self, pod_id: &str) -> Reply<u64> {
		let retired = self.pool_retired.lock().map_err(|_| unavailable())?;
		Ok(retired.get(pod_id).copied().unwrap_or(0))
	}

	/// Refuse a placement that a later one replaced, as this Runner's journal or a
	/// Pod says, also an ended one. Returns the Pods of the row and the Layer.
	pub(super) async fn refuse_replaced(&self, p: &V) -> Reply<Vec<Pod>> {
		self.refuse_retired(p)?;
		let layer = format!("{LAYER}={}", id(&p["layer_id"])?);
		let (mut pods, mounted) = tokio::try_join!(self.every_pod_of(id(&p["pod_id"])?), async {
			self.kube.list(&layer).await.map_err(|_| unavailable())
		})?;
		let later = |pod: &Pod, key, field: &str| {
			generation(&pod.metadata, key) > Some(p[field].as_u64().unwrap_or(0))
		};
		if pods
			.iter()
			.any(|pod| later(pod, POD_GENERATION, "pod_generation"))
			|| mounted
				.iter()
				.any(|pod| later(pod, TASK_GENERATION, "task_generation"))
		{
			return Err(stale_placement(p, "newer_pod"));
		}
		pods.extend(mounted);
		Ok(pods)
	}

	/// Refuse while another incarnation can still write this Task Layer. The
	/// server stops it or ensures this one; the Runner never decides that.
	pub(super) async fn refuse_other_writers(&self, p: &V) -> Reply<()> {
		let pods = self.refuse_replaced(p).await?;
		let own_name = name(p);
		if pods
			.iter()
			.filter(|pod| !ended(pod))
			.any(|pod| pod.metadata.name.as_deref() != Some(&own_name))
		{
			return Err(stale_placement(p, "other_writer"));
		}
		Ok(())
	}

	/// Publish the binding of a Warm Pod or the next generation of a suspended Pod.
	pub(crate) async fn publish_placement(&self, p: &V, pod: &Pod) -> Reply<()> {
		let patch = json!({"metadata":{
			"uid": pod.metadata.uid.as_ref().ok_or_else(stale)?,
			"resourceVersion": pod.metadata.resource_version.as_ref().ok_or_else(stale)?,
			"labels": {TASK_GENERATION: p["task_generation"].to_string()},
			"annotations": {PLACEMENT: p.to_string()},
		}});
		self.kube
			.patch(&name(p), patch)
			.await
			.map_err(|_| unavailable())?;
		Ok(())
	}

	/// Claim a Warm Pod for a Task, stamping its tenant allocation origin and
	/// finalizer alongside its Task placement.
	pub(crate) async fn claim_warm_pod(
		&self,
		p: &V,
		pod: &Pod,
		settings_hash: &str,
		tenant: &str,
		digest: &str,
	) -> Reply<()> {
		let mut finalizers = pod.metadata.finalizers.clone().unwrap_or_default();
		if !finalizers
			.iter()
			.any(|held| held == crate::allocation::RECEIPT_FINALIZER)
		{
			finalizers.push(crate::allocation::RECEIPT_FINALIZER.into());
		}
		let patch = json!({"metadata":{
			"uid": pod.metadata.uid.as_ref().ok_or_else(stale)?,
			"resourceVersion": pod.metadata.resource_version.as_ref().ok_or_else(stale)?,
			"labels": {TASK_GENERATION: p["task_generation"].to_string()},
			"annotations": {
				PLACEMENT: p.to_string(),
				"aidash.run/settings": settings_hash,
				"aidash/area": id(&p["pod_id"])?,
				"aidash/epoch": positive(&p["pod_generation"])?.to_string(),
				"aidash/tenant": tenant,
				"aidash/digest": digest,
			},
			"finalizers": finalizers,
		}});
		self.kube
			.patch(&name(p), patch)
			.await
			.map_err(|_| unavailable())?;
		Ok(())
	}
}

/// The claim belongs to this Layer. Its labels never change, so they say nothing
/// about generations: the Pods and the claim's UID fence those (ADR 0217).
pub(super) fn check_claim(p: &V, claim: &PersistentVolumeClaim) -> Reply<()> {
	let meta = &claim.metadata;
	if label(meta, LAYER) != p["layer_id"].as_str()
		|| label(meta, SPACE) != p["scratch_space_id"].as_str()
	{
		return Err(unconfirmed_volume(
			"Task Layer claim labels do not match the placement",
		));
	}
	Ok(())
}

/// A Pod runs on the storage its placement reserves. A smaller reservation
/// predates the growth the claim already has. A larger one waits for the
/// server's expansion and runs on the volume as it is.
pub(super) fn check_storage(p: &V, claim: &PersistentVolumeClaim) -> Reply<()> {
	let shrinks = p["capacity"]["storage_bytes"]
		.as_u64()
		.zip(requested_storage(claim))
		.is_some_and(|(wanted, held)| wanted < held);
	if shrinks {
		Err(stale_placement(p, "storage_shrink"))
	} else {
		Ok(())
	}
}

/// A Warm Pod that this placement may claim: the same incarnation, no Task yet.
pub(super) fn claimable(pod: &Pod, p: &V) -> bool {
	placement(pod).is_some_and(|held| same_incarnation(&held, p) && held["task_id"].is_null())
}

/// A new Task generation may retain this incarnation and grow its storage.
/// No other placement field may change, including Task, base and patch.
pub(crate) fn rebindable(pod: &Pod, p: &V) -> bool {
	if ended(pod) || pod.metadata.deletion_timestamp.is_some() {
		return false;
	}
	let Some(mut old) = placement(pod) else {
		return false;
	};
	if !same_incarnation(&old, p)
		|| old["task_id"].is_null()
		|| old["task_generation"]
			.as_u64()
			.zip(p["task_generation"].as_u64())
			.is_none_or(|(a, b)| b <= a)
		|| old["capacity"]["storage_bytes"]
			.as_u64()
			.zip(p["capacity"]["storage_bytes"].as_u64())
			.is_none_or(|(a, b)| b < a)
	{
		return false;
	}
	old["task_generation"] = p["task_generation"].clone();
	old["capacity"]["storage_bytes"] = p["capacity"]["storage_bytes"].clone();
	old == *p
}

/// The placement a live Pod runs with, when the request names the same one.
///
/// `claim-task` wrote that placement into the Pod and `fenced-exec`
/// compares it exactly, so a request that differs only in its storage
/// reservation runs with the recorded one.
pub(crate) fn effective(pod: &Pod, p: &V) -> Reply<V> {
	let recorded = placement(pod).ok_or_else(|| stale_placement(p, "missing_placement"))?;
	if recorded == *p {
		return Ok(recorded);
	}
	if aligned_storage(&recorded, p) {
		Ok(recorded)
	} else {
		Err(stale_placement(p, "placement_mismatch"))
	}
}

fn aligned_storage(recorded: &V, p: &V) -> bool {
	if recorded["capacity"].is_object() && p["capacity"].is_object() {
		let mut resized = recorded.clone();
		resized["capacity"]["storage_bytes"] = p["capacity"]["storage_bytes"].clone();
		return resized == *p;
	}
	false
}

/// The placement a live Pod runs with when `pods/suspend` names the same
/// incarnation at the same or a newer execution generation (`held <= requested`).
/// Lets a newer generation recovering from a mid-rebind crash suspend the Pod's
/// actual older binding while still refusing stale generations (`held > requested`)
/// or any task/manifest/capacity mismatch (H3-1).
pub(crate) fn suspendable(pod: &Pod, p: &V) -> Reply<V> {
	let recorded = placement(pod).ok_or_else(|| stale_placement(p, "missing_placement"))?;
	if recorded == *p {
		return Ok(recorded);
	}
	if !same_incarnation(&recorded, p)
		|| recorded["task_id"].is_null()
		|| recorded["task_generation"]
			.as_u64()
			.zip(p["task_generation"].as_u64())
			.is_none_or(|(held, requested)| held > requested)
	{
		return Err(stale_placement(p, "placement_mismatch"));
	}
	let mut aligned = recorded.clone();
	aligned["task_generation"] = p["task_generation"].clone();
	if aligned == *p || aligned_storage(&aligned, p) {
		Ok(recorded)
	} else {
		Err(stale_placement(p, "placement_mismatch"))
	}
}
