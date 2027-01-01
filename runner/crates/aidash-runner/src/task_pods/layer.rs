//! Reads, prunes and deletes Pod-owned ephemeral Task Layer volumes (ADR 0278).
//! Checkpoints stream directly from the live Execution Pod into `BlobStore`;
//! standalone offline reader Pods are retired.
use super::*;
use aidash_runner_protocol::task::{
	LayerRelease, Prune, PruneChunk, SnapshotRequest, SpaceRequest, Usage,
};
use axum::body::{Body, Bytes};
use futures::{StreamExt, stream};
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument;

const HELPER: &str = "/opt/aidash/aidash-pod-helper";
const COPY_LIMIT: Duration = Duration::from_secs(1800);

fn deletion_pending() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::PurgeUnconfirmed,
		"Task Layer claim deletion is pending",
	)
}

/// Fail unless the exec is known to have succeeded.
fn succeeded(outcome: Outcome, stderr: &[u8]) -> Reply<()> {
	let detail = match outcome {
		Outcome::Remote(status) if status.status.as_deref() == Some("Success") => return Ok(()),
		Outcome::Remote(status) => status.message.unwrap_or_default(),
		Outcome::Unknown(reason) => reason,
	};
	tracing::warn!(
		detail,
		stderr = %String::from_utf8_lossy(stderr),
		"Task Layer helper failed"
	);
	Err(unavailable())
}

impl Controller {
	/// Stream the Task Layer as a tar archive directly from its live Execution Pod.
	/// Every refusal comes before the first byte, and a copy that breaks off
	/// later breaks the body too.
	pub(crate) async fn copy_layer(
		&self,
		task: Uuid,
		request: TaskRequest<SnapshotRequest>,
	) -> Reply<Body> {
		let p = accept(task, &request)?;
		let is_final = matches!(
			&request.request,
			SnapshotRequest::Layer {
				checkpoint: aidash_runner_protocol::task::Checkpoint::Final(_),
				..
			}
		);
		if let SnapshotRequest::Layer {
			task_generation, ..
		} = &request.request
			&& *task_generation != request.placement.fence.task_generation
		{
			return Err(stale());
		}
		let (SnapshotRequest::Layer { claim_uid, .. } | SnapshotRequest::Stint { claim_uid, .. }) =
			&request.request;
		let lease = request.lease_expires_at;
		self.refuse_retired(&p)?;
		let (pod, claim) = self.held(&p).await?;
		let pod = pod
			.filter(|pod| !live::ended(pod) && pod.metadata.deletion_timestamp.is_none())
			.ok_or_else(live::layer_gone)?;
		let mounted_uid = live::ephemeral_claim_uid(&pod, claim.as_ref());
		if let Some(claim) = &claim {
			if claim.metadata.deletion_timestamp.is_some() {
				return Err(live::layer_gone());
			}
			live::check_claim(&p, claim)?;
			self.check_volume(claim).await?;
		}
		if mounted_uid.is_none() || (claim_uid.is_some() && mounted_uid != *claim_uid) {
			return Err(live::layer_gone());
		}
		self.refuse_other_writers(&p).await?;
		let placement = live::effective(&pod, &p)?;
		let pod_name = name(&p);
		let pod_uid = pod.metadata.uid.as_deref().ok_or_else(unavailable)?;
		let mut scope = self.execution_scope(&json!({"placement": placement}))?;
		if is_final {
			// Freeze new command admission and stop any active guest writers
			// while retaining the owning Pod so the final checkpoint captures a
			// quiescent filesystem before StopPod deletes the ephemeral volume
			// (ADR 0278).
			let slots = self.space_record(&p)?["command_slots"]
				.as_u64()
				.unwrap_or(32);
			scope.close_command_admission(&pod_name, pod_uid).await?;
			self.allow_commands(&pod_name, pod_uid, false, slots)
				.await?;
			scope
				.quiesce_active_commands(&pod_name, pod_uid, &placement)
				.await?;
			still_granted(&p, lease)?;
		}
		scope.read_deadline = Some(lease.unsigned_abs());
		let (to, mut chunks) = mpsc::channel(4);
		let (settled, outcome) = oneshot::channel();
		tokio::spawn(
			async move {
				let result = scope.copy_running(&p, to).await;
				let _ = settled.send(result);
			}
			.in_current_span(),
		);
		let Some(first) = chunks.recv().await else {
			outcome.await.unwrap_or_else(|_| Err(unavailable()))?;
			// The smallest archive is not empty.
			return Err(unavailable());
		};
		let rest = stream::unfold(Some((chunks, outcome)), |copy| async move {
			let (mut chunks, outcome) = copy?;
			if let Some(chunk) = chunks.recv().await {
				return Some((Ok(chunk), Some((chunks, outcome))));
			}
			match outcome.await {
				Ok(Ok(())) => None,
				_ => Some((
					Err(std::io::Error::other("Task Layer copy broke off")),
					None,
				)),
			}
		});
		Ok(Body::from_stream(
			stream::once(std::future::ready(Ok(first))).chain(rest),
		))
	}

	/// Runs in the scope of the Pod, whose guest refuses an older placement or
	/// an ended lease.
	async fn copy_running(&self, p: &V, to: mpsc::Sender<Bytes>) -> Reply<()> {
		let lock = self.session_lock(format!("checkpoint:{}", name(p)))?;
		let _copy = lock.lock().await;
		let request = Exec {
			pod: name(p),
			container: "execution".into(),
			command: self.fence_exec(vec![HELPER.into(), "checkpoint".into()])?,
			input: vec![],
			cap: 4096,
			deadline: COPY_LIMIT,
		};
		let done = self.kube.exec_output(request, to).await;
		succeeded(done.outcome, &done.stderr.data)
	}

	/// The bytes a Task Layer holds, read from its live Execution Pod.
	/// Without a live Pod, no Pod-owned ephemeral volume exists (ADR 0278).
	pub(crate) async fn used_storage(
		&self,
		task: Uuid,
		call: TaskRequest<SpaceRequest>,
	) -> Reply<Usage> {
		let p = accept(task, &call)?;
		bound::same_space(&call)?;
		self.refuse_retired(&p)?;
		self.require_admission()?;
		let (pod, _) = self.held(&p).await?;
		if pod.is_some_and(|pod| !live::ended(&pod)) {
			let (at, request) = self.bind(task, call, Gate::Read).await?;
			return at.files("usage", &request).await;
		}
		Ok(Usage {
			bytes: 0,
			root_bytes: 0,
		})
	}

	/// The claim is bound to a volume that names it back.
	async fn check_volume(&self, claim: &PersistentVolumeClaim) -> Reply<()> {
		let unconfirmed = || live::unconfirmed_volume("Persistent volume binding changed");
		let name = claim
			.spec
			.as_ref()
			.and_then(|spec| spec.volume_name.as_deref())
			.filter(|name| !name.is_empty())
			.ok_or_else(unconfirmed)?;
		let volume = self
			.kube
			.volume(name)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(unconfirmed)?;
		let binding = volume
			.spec
			.and_then(|spec| spec.claim_ref)
			.ok_or_else(unconfirmed)?;
		let phase = claim.status.as_ref().and_then(|s| s.phase.as_deref());
		if phase != Some("Bound")
			|| claim.metadata.uid.is_none()
			|| volume.metadata.deletion_timestamp.is_some()
			|| binding.uid != claim.metadata.uid
			|| binding.name != claim.metadata.name
			|| binding.namespace.as_deref() != self.config["namespace"].as_str()
		{
			return Err(unconfirmed());
		}
		Ok(())
	}

	/// Ensure the Pod-owned ephemeral volume (and any ended Pod holding it) is
	/// deleted. Returns `false` when already gone (ADR 0278).
	pub(crate) async fn release_layer(
		&self,
		task: Uuid,
		request: TaskRequest<LayerRelease>,
	) -> Reply<bool> {
		let p = accept(task, &request)?;
		let (placement, named) = (&request.placement, &request.request);
		if named.scratch_space_id != placement.scratch_space_id {
			return Err(bad());
		}
		if named.task_generation != placement.fence.task_generation {
			return Err(stale());
		}
		self.refuse_retired(&p)?;
		let pod_name = name(&p);
		let claim_name = live::claim_name(&pod_name);
		let (deleted_pod, claim_uid) = self
			.delete_layer_volume(
				&p,
				&pod_name,
				&claim_name,
				named.claim_uid.as_deref(),
				request.lease_expires_at,
			)
			.await?;
		if let Some(uid) = claim_uid {
			if !self.claim_gone(&claim_name, &uid, CLAIM_WAIT).await {
				return Err(deletion_pending());
			}
			return Ok(true);
		}
		Ok(deleted_pod)
	}

	/// Whether any live Pod still runs on the volume, labelled as this Layer's or not.
	pub(super) async fn layer_mounted(&self, pod_name: &str, layer: &str) -> Reply<bool> {
		let claim = live::claim_name(pod_name);
		let pods = self.kube.list("").await.map_err(|_| unavailable())?;
		Ok(pods.iter().filter(|pod| !live::ended(pod)).any(|pod| {
			live::mounts(pod, &claim) || live::label(&pod.metadata, live::LAYER) == Some(layer)
		}))
	}

	/// Delete any lingering ended Pod and its Pod-owned CSI ephemeral claim.
	/// Refuses while a live Pod still mounts the volume.
	async fn delete_layer_volume(
		&self,
		p: &V,
		pod_name: &str,
		claim_name: &str,
		named: Option<&str>,
		lease: i64,
	) -> Reply<(bool, Option<String>)> {
		let _lock = self.pod_lock(id(&p["pod_id"])?)?.lock_owned().await;
		let _layer = self.layer_lock(p)?.lock_owned().await;
		still_granted(p, lease)?;
		// A later generation may have started while this request waited.
		self.refuse_replaced(p).await?;
		let pod = self.kube.get(pod_name).await.map_err(|_| unavailable())?;
		let claim = self
			.kube
			.get_claim(claim_name)
			.await
			.map_err(|_| unavailable())?;
		if let Some(expected) = named {
			match &claim {
				Some(c) => {
					let current_uid = c.metadata.uid.as_deref().filter(|u| !u.is_empty());
					let Some(current_uid) = current_uid else {
						// Never treat a claim with a missing/empty UID as gone.
						return if c.metadata.deletion_timestamp.is_some() {
							Err(deletion_pending())
						} else {
							Err(unavailable())
						};
					};
					if current_uid != expected {
						return Ok((false, None));
					}
				}
				None => {
					let current_uid = pod
						.as_ref()
						.and_then(|p| live::ephemeral_claim_uid(p, None));
					if current_uid.as_deref() != Some(expected) {
						return Ok((false, None));
					}
				}
			}
		}
		let mut deleted_pod = false;
		if let Some(pod) = pod {
			if !live::ended(&pod) {
				return Err(refusal(
					StatusCode::CONFLICT,
					Code::PurgeUnconfirmed,
					"Task Layer volume is still mounted",
				));
			}
			let recorded = live::placement(&pod)
				.filter(|held| live::same_incarnation(held, p))
				.ok_or_else(stale)?;
			let body =
				json!({"placement": recorded, "pod_uid": pod.metadata.uid, "reason": "pod_lost"});
			self.execution_scope(&body)?.stop_pod(&body).await?;
			deleted_pod = true;
		}
		let Some(claim) = self
			.kube
			.get_claim(claim_name)
			.await
			.map_err(|_| unavailable())?
		else {
			return Ok((deleted_pod, None));
		};
		let uid = claim
			.metadata
			.uid
			.clone()
			.filter(|uid| !uid.is_empty())
			.ok_or_else(unavailable)?;
		if named.is_some_and(|named| named != uid) {
			return Ok((deleted_pod, None));
		}
		live::check_claim(p, &claim)?;
		let layer = id(&p["layer_id"])?;
		if self.layer_mounted(pod_name, layer).await? {
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::PurgeUnconfirmed,
				"Task Layer volume is still mounted",
			));
		}
		let volume = match claim
			.spec
			.as_ref()
			.and_then(|spec| spec.volume_name.as_deref())
			.filter(|name| !name.is_empty())
		{
			Some(volume) => self.kube.volume(volume).await.map_err(|_| unavailable())?,
			None => None,
		};
		let policy = volume
			.and_then(|volume| volume.spec)
			.map(|spec| spec.persistent_volume_reclaim_policy);
		if policy.is_some_and(|policy| policy.as_deref() != Some("Delete")) {
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::PurgeUnsupported,
				"Persistent volume reclaim policy must be Delete",
			));
		}
		if claim.metadata.deletion_timestamp.is_none() {
			// Removing the reader can outlast the lease.
			still_granted(p, lease)?;
			tokio::time::timeout(CLAIM_WAIT, self.kube.delete_claim(claim_name, &uid))
				.await
				.map_err(|_| deletion_pending())?
				.map_err(|_| unavailable())?;
		}
		Ok((deleted_pod, Some(uid)))
	}

	/// Confirm whether the Pod-owned ephemeral volume is missing, or prune
	/// duplicated base files inside the live Execution Pod (no offline reader
	/// Pods under ADR 0278).
	pub(crate) async fn prune_layer(&self, task: Uuid, request: TaskRequest<Prune>) -> Reply<bool> {
		let p = accept(task, &request)?;
		self.refuse_retired(&p)?;
		let digest = match (request.request.digest, request.request.confirm_missing) {
			(Some(digest), false) => Some(digest),
			(None, true) => None,
			_ => return Err(bad()),
		};
		let _lock = self.pod_lock(id(&p["pod_id"])?)?.lock_owned().await;
		let _layer = self.layer_lock(&p)?.lock_owned().await;
		still_granted(&p, request.lease_expires_at)?;
		// A later generation may have started while this request waited.
		self.refuse_replaced(&p).await?;
		let (pod, claim) = self.held(&p).await?;
		let pod = pod
			.filter(|pod| !live::ended(pod) && pod.metadata.deletion_timestamp.is_none())
			.ok_or_else(live::layer_gone)?;
		let Some(digest) = digest else {
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::LayerPresent,
				"Task Layer volume exists",
			));
		};
		if let Some(claim) = &claim {
			if claim.metadata.deletion_timestamp.is_some() {
				return Err(live::layer_gone());
			}
			live::check_claim(&p, claim)?;
			self.check_volume(claim).await?;
		}
		let mounted_uid = live::ephemeral_claim_uid(&pod, claim.as_ref());
		let ran = &self.space_record(&p)?["claim_uid"];
		if ran.is_null() || *ran != json!(mounted_uid) {
			return Err(live::unconfirmed_volume(
				"This Pod did not mount the Task Layer volume",
			));
		}
		self.require_running(&p)?;
		let staged = base_transfer::staging(&self.root, id(&p["scratch_space_id"])?)?;
		let input = fs::read(staged.join(base_transfer::digest(&digest)?)).map_err(|_| bad())?;
		self.renew_lease(&p, request.lease_expires_at.unsigned_abs())
			.await?;
		let placement = live::effective(&pod, &p)?;
		let scope = self.execution_scope(&json!({"placement": placement}))?;
		let done = self
			.kube
			.exec(Exec {
				pod: name(&p),
				container: "execution".into(),
				command: scope.fence_exec(vec![
					HELPER.into(),
					"checkpoint".into(),
					"prune-layer".into(),
				])?,
				input,
				cap: 4096,
				deadline: COPY_LIMIT,
			})
			.await;
		succeeded(done.outcome, &done.stderr.data)?;
		Ok(true)
	}

	/// Keep one part of the list a later `prune_layer` names by digest.
	pub(crate) async fn stage_prune_chunk(
		&self,
		task: Uuid,
		request: TaskRequest<PruneChunk>,
	) -> Reply<bool> {
		let p = accept(task, &request)?;
		self.refuse_retired(&p)?;
		let _lock = self.task_lock.lock().await;
		self.require_running(&p)?;
		let staged = base_transfer::staging(&self.root, id(&p["scratch_space_id"])?)?;
		base_transfer::chunk(&staged, &request.request)
	}
}
