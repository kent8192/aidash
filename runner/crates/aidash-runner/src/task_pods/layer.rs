//! Reads, prunes and deletes Task Layer volumes. The server keeps every copy;
//! the Runner passes the bytes on and stores none (ADR 0217).
use super::*;
use aidash_runner_protocol::task::{
	LayerRelease, Prune, PruneChunk, SnapshotRequest, SpaceRequest, Usage,
};
use axum::body::{Body, Bytes};
use futures::{StreamExt, stream};
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use tokio::{
	sync::{OwnedMutexGuard, mpsc, oneshot},
	time::{Instant, sleep},
};
use tracing::Instrument;

const HELPER: &str = "/opt/aidash/aidash-pod-helper";
/// Labels a reader Pod with its Layer.
const READER: &str = "aidash.run/checkpoint";
/// An empty tar archive, as the helper writes it.
const EMPTY_ARCHIVE: usize = 10240;
const COPY_LIMIT: Duration = Duration::from_secs(1800);
const READER_START_LIMIT: Duration = Duration::from_secs(120);
/// A reader must start its helper this soon after the claim was checked.
const READER_EXEC_SECONDS: u64 = 60;
/// How long a request waits for the one that reads or prunes the same Layer.
const READER_WAIT: Duration = Duration::from_secs(5);

fn reader_name(layer: &str) -> String {
	format!("layer-read-{layer}")
}

fn deletion_pending() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::PurgeUnconfirmed,
		"Task Layer claim deletion is pending",
	)
}

/// No Pod has mounted this claim yet, so there is nothing to read.
fn never_bound(claim: &PersistentVolumeClaim) -> bool {
	let bound = claim
		.spec
		.as_ref()
		.and_then(|spec| spec.volume_name.as_deref())
		.is_some_and(|name| !name.is_empty())
		|| claim
			.metadata
			.annotations
			.as_ref()
			.is_some_and(|a| a.contains_key("pv.kubernetes.io/bind-completed"));
	let phase = claim.status.as_ref().and_then(|s| s.phase.as_deref());
	!bound && phase == Some("Pending")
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

/// A trusted Pod on an otherwise unused Task Layer volume.
struct Reader {
	name: String,
	uid: String,
	placement: String,
}
impl Reader {
	fn exec(&self, action: &str, input: Vec<u8>) -> Exec {
		Exec {
			pod: self.name.clone(),
			container: "reader".into(),
			command: vec![
				HELPER.into(),
				"checkpoint".into(),
				action.into(),
				self.placement.clone(),
				(now() + READER_EXEC_SECONDS).to_string(),
			],
			input,
			cap: 4096,
			deadline: COPY_LIMIT,
		}
	}
}

impl Controller {
	/// Let one request at a time use the reader of a Layer, from its checks to
	/// the end of the reader. Taken before `execution_lock`.
	async fn use_reader(&self, p: &V) -> Reply<OwnedMutexGuard<()>> {
		let lock = self.session_lock(format!("layer:{}", id(&p["layer_id"])?))?;
		tokio::time::timeout(READER_WAIT, lock.lock_owned())
			.await
			.map_err(|_| unavailable())
	}

	/// Stream the Task Layer as a tar archive. Every refusal comes before the
	/// first byte, and a copy that breaks off later breaks the body too.
	pub(crate) async fn copy_layer(
		&self,
		task: Uuid,
		request: TaskRequest<SnapshotRequest>,
	) -> Reply<Body> {
		let p = accept(task, &request)?;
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
		let reading = self.use_reader(&p).await?;
		self.refuse_retired(&p)?;
		let (pod, claim) = self.held(&p).await?;
		let claim = claim
			.filter(|claim| {
				claim.metadata.deletion_timestamp.is_none()
					&& (claim_uid.is_none() || claim.metadata.uid == *claim_uid)
			})
			.ok_or_else(live::layer_gone)?;
		live::check_claim(&p, &claim)?;
		self.refuse_other_writers(&p).await?;
		let running = pod
			.filter(|pod| !live::ended(pod))
			.map(|pod| live::effective(&pod, &p))
			.transpose()?;
		if never_bound(&claim) {
			// A Pod may have bound the claim since it was read. An unbound one
			// holds no files, and `stale` makes the server ask again.
			let (_, held) = self.held(&p).await?;
			still_granted(&p, lease)?;
			if !held
				.is_some_and(|held| held.metadata.uid == claim.metadata.uid && never_bound(&held))
			{
				return Err(stale());
			}
			return Ok(Body::from(vec![0; EMPTY_ARCHIVE]));
		}
		self.check_volume(&claim).await?;

		let (to, mut chunks) = mpsc::channel(4);
		let (settled, outcome) = oneshot::channel();
		let controller = self.clone();
		// A copy that runs in the Task Pod needs no reader.
		let reading = running.is_none().then_some(reading);
		let running = match running {
			Some(placement) => {
				self.renew_lease(&p, lease.unsigned_abs()).await?;
				Some(self.execution_scope(&json!({"placement":placement}))?)
			}
			None => None,
		};
		// Owns the exec and its reader Pod, so that both end also when the
		// server hangs up.
		tokio::spawn(
			async move {
				let result = if let Some(scope) = running {
					scope.copy_running(&p, to).await
				} else {
					controller.copy_offline(&p, &claim, lease, to).await
				};
				drop(reading);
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

	async fn copy_offline(
		&self,
		p: &V,
		claim: &PersistentVolumeClaim,
		lease: i64,
		to: mpsc::Sender<Bytes>,
	) -> Reply<()> {
		let reader = self.start_reader(p, claim, lease).await?;
		let done = self
			.kube
			.exec_output(reader.exec("read-layer", vec![]), to)
			.await;
		self.end_reader(&reader).await;
		succeeded(done.outcome, &done.stderr.data)
	}

	/// The bytes a Task Layer holds, read in its Pod or, when none runs, in a
	/// reader of its own.
	pub(crate) async fn used_storage(
		&self,
		task: Uuid,
		call: TaskRequest<SpaceRequest>,
	) -> Reply<Usage> {
		let p = accept(task, &call)?;
		bound::same_space(&call)?;
		self.refuse_retired(&p)?;
		self.require_admission()?;
		let lease = call.lease_expires_at;
		let (pod, claim) = self.held(&p).await?;
		if pod.is_some_and(|pod| !live::ended(&pod)) {
			let (at, request) = self.bind(task, call, Gate::Admission).await?;
			return at.files("usage", &request).await;
		}
		let claim = claim.filter(|claim| claim.metadata.deletion_timestamp.is_none());
		let Some(claim) = claim else {
			return Ok(Usage { bytes: 0 });
		};
		live::check_claim(&p, &claim)?;
		if never_bound(&claim) {
			return Ok(Usage { bytes: 0 });
		}
		self.refuse_other_writers(&p).await?;
		self.check_volume(&claim).await?;
		// A measurement never breaks off the copy another request makes.
		let _reading = self.use_reader(&p).await?;
		let reader = self.start_reader(&p, &claim, lease).await?;
		let done = self.kube.exec(reader.exec("usage-layer", vec![])).await;
		self.end_reader(&reader).await;
		succeeded(done.outcome, &done.stderr.data)?;
		serde_json::from_slice(&done.stdout.data).map_err(|_| unavailable())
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

	/// Mount an unused volume in a trusted Pod and wait until it runs. The caller
	/// holds `use_reader`. A new Pod of the Layer removes the reader first, so a
	/// read never sees what that Pod writes.
	async fn start_reader(
		&self,
		p: &V,
		claim: &PersistentVolumeClaim,
		lease: i64,
	) -> Reply<Reader> {
		let reader = {
			let _lock = self.execution_lock.lock().await;
			still_granted(p, lease)?;
			let (pod, held) = self.held(p).await?;
			if pod.is_some_and(|pod| !live::ended(&pod)) {
				return Err(stale());
			}
			let held = held.ok_or_else(live::layer_gone)?;
			if held.metadata.uid != claim.metadata.uid {
				return Err(live::layer_gone());
			}
			live::check_claim(p, &held)?;
			self.refuse_other_writers(p).await?;
			self.create_reader(p, false).await?
		};
		self.ready_reader(reader, claim).await
	}

	/// Create the reader of a Layer, instead of one that an ended Runner left
	/// behind. Runs under `use_reader` and `execution_lock`.
	async fn create_reader(&self, p: &V, writable: bool) -> Reply<Reader> {
		if !self.admitted() {
			return Err(unavailable());
		}
		let layer = id(&p["layer_id"])?;
		self.remove_reader(layer).await?;
		let name = reader_name(layer);
		let placement = p.to_string();
		let capabilities = if writable {
			json!(["DAC_OVERRIDE", "FOWNER"])
		} else {
			json!(["DAC_READ_SEARCH"])
		};
		let config = |key: &str, empty: V| self.config.get(key).cloned().unwrap_or(empty);
		let pod = json!({
			"apiVersion": "v1",
			"kind": "Pod",
			"metadata": {
				"name": name.as_str(),
				"labels": {"aidash-sandbox": "true", READER: layer},
				"annotations": {live::PLACEMENT: placement.as_str()},
			},
			"spec": {
				"runtimeClassName": self.config["runtime_class"].as_str().unwrap_or("runsc"),
				"restartPolicy": "Never",
				"activeDeadlineSeconds": 1860,
				"terminationGracePeriodSeconds": 1,
				"automountServiceAccountToken": false,
				"nodeSelector": config("node_selector", json!({})),
				"tolerations": config("tolerations", json!([])),
				"volumes": [{
					"name": "layer",
					"persistentVolumeClaim": {"claimName": live::claim_name(layer)},
				}],
				"containers": [{
					"name": "reader",
					"image": self.config["helper_image"].as_str().ok_or_else(unavailable)?,
					"command": [HELPER, "checkpoint", "wait", "1850"],
					"env": [{"name": "AIDASH_CHECKPOINT_PLACEMENT", "value": placement.as_str()}],
					"resources": {"limits": {"cpu": "250m", "memory": "128Mi"}},
					"securityContext": {
						"runAsUser": 0,
						"readOnlyRootFilesystem": true,
						"allowPrivilegeEscalation": false,
						"capabilities": {"drop": ["ALL"], "add": capabilities},
					},
					"volumeMounts": [{
						"name": "layer",
						"mountPath": "/task-layer",
						"readOnly": !writable,
					}],
				}],
			},
		});
		let created = self
			.kube
			.create(&serde_json::from_value(pod).map_err(|_| bad())?)
			.await
			.map_err(|_| unavailable())?;
		Ok(Reader {
			name,
			uid: created.metadata.uid.ok_or_else(unavailable)?,
			placement,
		})
	}

	/// The reader once it runs. One that does not is removed.
	async fn ready_reader(&self, reader: Reader, claim: &PersistentVolumeClaim) -> Reply<Reader> {
		if let Err(error) = self.await_reader(&reader, claim).await {
			self.end_reader(&reader).await;
			return Err(error);
		}
		Ok(reader)
	}

	/// Wait until the reader runs, then prove that it mounted the checked claim.
	async fn await_reader(&self, reader: &Reader, claim: &PersistentVolumeClaim) -> Reply<()> {
		let deadline = Instant::now() + READER_START_LIMIT;
		loop {
			let pod = self
				.kube
				.get(&reader.name)
				.await
				.map_err(|_| unavailable())?
				.filter(|pod| pod.metadata.uid.as_ref() == Some(&reader.uid) && !live::ended(pod))
				.ok_or_else(unavailable)?;
			let ready = pod
				.status
				.iter()
				.flat_map(|status| status.conditions.iter().flatten())
				.any(|c| c.type_ == "Ready" && c.status == "True");
			if ready {
				break;
			}
			if Instant::now() >= deadline {
				return Err(unavailable());
			}
			sleep(Duration::from_millis(200)).await;
		}
		let name = claim.metadata.name.as_deref().ok_or_else(unavailable)?;
		let mounted = self.kube.get_claim(name).await.map_err(|_| unavailable())?;
		if mounted.and_then(|held| held.metadata.uid) != claim.metadata.uid {
			return Err(live::layer_gone());
		}
		Ok(())
	}

	/// Best effort: `sweep_readers`, the next reader or the release of the Layer
	/// removes one that stays.
	async fn end_reader(&self, reader: &Reader) {
		if let Err(error) = self
			.kube
			.delete(&reader.name, &reader.uid, Duration::from_secs(60))
			.await
		{
			tracing::warn!(%error, pod = reader.name, "Task Layer reader left behind");
		}
	}

	pub(super) async fn remove_reader(&self, layer: &str) -> Reply<()> {
		let name = reader_name(layer);
		if let Some(old) = self.kube.get(&name).await.map_err(|_| unavailable())? {
			let uid = old.metadata.uid.ok_or_else(unavailable)?;
			self.kube
				.delete(&name, &uid, Duration::from_secs(60))
				.await
				.map_err(|_| unavailable())?;
		}
		Ok(())
	}

	/// Delete the claim the server names. False when it is already gone.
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
		let layer = id(&p["layer_id"])?;
		let claim = live::claim_name(layer);
		let Some(uid) = self
			.delete_layer_claim(
				&p,
				&claim,
				named.claim_uid.as_deref(),
				request.lease_expires_at,
			)
			.await?
		else {
			return Ok(false);
		};
		if !self.claim_gone(&claim, &uid, CLAIM_WAIT).await {
			return Err(deletion_pending());
		}
		Ok(true)
	}

	/// Delete the readers no request uses any more, such as one whose deletion
	/// failed. A reader in use holds the lock of its Layer.
	pub(super) async fn sweep_readers(&self) -> Reply<()> {
		let readers = self.kube.list(READER).await.map_err(|_| unavailable())?;
		for reader in readers {
			let Some(layer) = live::label(&reader.metadata, READER) else {
				continue;
			};
			let lock = self.session_lock(format!("layer:{layer}"))?;
			let Ok(_unused) = lock.try_lock() else {
				continue;
			};
			let (Some(name), Some(uid)) = (&reader.metadata.name, &reader.metadata.uid) else {
				continue;
			};
			// Shorter than `READER_WAIT`, so the next request only waits.
			if let Err(error) = self.kube.delete(name, uid, Duration::from_secs(3)).await {
				tracing::warn!(%error, pod = name, "Task Layer reader left behind");
			}
		}
		Ok(())
	}

	/// Whether any Pod still runs on the volume, labelled as this Layer's or not.
	pub(super) async fn layer_mounted(&self, layer: &str) -> Reply<bool> {
		let claim = live::claim_name(layer);
		let pods = self.kube.list("").await.map_err(|_| unavailable())?;
		Ok(pods.iter().filter(|pod| !live::ended(pod)).any(|pod| {
			live::mounts(pod, &claim) || live::label(&pod.metadata, live::LAYER) == Some(layer)
		}))
	}

	/// The UID of the claim whose deletion began, if the named one is there.
	async fn delete_layer_claim(
		&self,
		p: &V,
		name: &str,
		named: Option<&str>,
		lease: i64,
	) -> Reply<Option<String>> {
		let _lock = self.execution_lock.lock().await;
		still_granted(p, lease)?;
		// A later generation may have started while this request waited.
		self.refuse_replaced(p).await?;
		let Some(claim) = self.kube.get_claim(name).await.map_err(|_| unavailable())? else {
			return Ok(None);
		};
		let uid = claim
			.metadata
			.uid
			.clone()
			.filter(|uid| !uid.is_empty())
			.ok_or_else(unavailable)?;
		if named.is_some_and(|named| named != uid) {
			return Ok(None);
		}
		live::check_claim(p, &claim)?;
		let layer = id(&p["layer_id"])?;
		self.remove_reader(layer).await?;
		if self.layer_mounted(layer).await? {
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
			// `execution_lock` is held, so an API that does not answer must not
			// keep every other Pod waiting.
			tokio::time::timeout(CLAIM_WAIT, self.kube.delete_claim(name, &uid))
				.await
				.map_err(|_| deletion_pending())?
				.map_err(|_| unavailable())?;
		}
		Ok(Some(uid))
	}

	/// Remove from an unused volume what the Space Base already holds, or tell
	/// the server whether the volume is really missing.
	pub(crate) async fn prune_layer(&self, task: Uuid, request: TaskRequest<Prune>) -> Reply<bool> {
		let p = accept(task, &request)?;
		self.refuse_retired(&p)?;
		let digest = match (request.request.digest, request.request.confirm_missing) {
			(Some(digest), false) => Some(digest),
			(None, true) => None,
			_ => return Err(bad()),
		};
		let _reading = self.use_reader(&p).await?;
		let _lock = self.execution_lock.lock().await;
		still_granted(&p, request.lease_expires_at)?;
		// A later generation may have started while this request waited.
		self.refuse_replaced(&p).await?;
		let (_, claim) = self.held(&p).await?;
		let claim = claim
			.filter(|claim| claim.metadata.deletion_timestamp.is_none())
			.ok_or_else(live::layer_gone)?;
		let Some(digest) = digest else {
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::LayerPresent,
				"Task Layer volume exists",
			));
		};
		live::check_claim(&p, &claim)?;
		let layer = id(&p["layer_id"])?;
		self.remove_reader(layer).await?;
		if self.layer_mounted(layer).await? {
			return Err(stale());
		}
		// The list was computed from the files this incarnation left on this
		// claim. `refuse_replaced` refused it if a newer one followed.
		let ran = &self.space_record(&p)?["claim_uid"];
		if ran.is_null() || *ran != json!(claim.metadata.uid) {
			return Err(live::unconfirmed_volume(
				"This Pod did not mount the Task Layer volume",
			));
		}
		self.check_volume(&claim).await?;
		let staged = base_transfer::staging(&self.root, id(&p["scratch_space_id"])?)?;
		let input = fs::read(staged.join(base_transfer::digest(&digest)?)).map_err(|_| bad())?;
		let reader = self.create_reader(&p, true).await?;
		let reader = self.ready_reader(reader, &claim).await?;
		let done = self.kube.exec(reader.exec("prune-layer", input)).await;
		self.end_reader(&reader).await;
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
		let staged = base_transfer::staging(&self.root, id(&p["scratch_space_id"])?)?;
		base_transfer::chunk(&staged, &request.request)
	}
}
