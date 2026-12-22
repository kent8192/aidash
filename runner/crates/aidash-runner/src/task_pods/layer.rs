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
	sync::{mpsc, oneshot},
	time::{Instant, sleep},
};
use tracing::Instrument;

const HELPER: &str = "/opt/aidash/aidash-pod-helper";
/// An empty tar archive, as the helper writes it.
const EMPTY_ARCHIVE: usize = 10240;
const COPY_LIMIT: Duration = Duration::from_secs(1800);
const READER_START_LIMIT: Duration = Duration::from_secs(120);
/// A reader must start its helper this soon after the claim was checked.
const READER_EXEC_SECONDS: u64 = 60;
const RELEASE_WAIT: Duration = Duration::from_secs(5);

fn reader_name(layer: &str) -> String {
	format!("layer-read-{layer}")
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
		self.refuse_retired(&p)?;
		let (pod, claim) = self.held(&p).await?;
		let claim = claim
			.filter(|claim| claim.metadata.deletion_timestamp.is_none())
			.ok_or_else(live::layer_gone)?;
		live::check_claim(&p, &claim)?;
		self.refuse_other_writers(&p).await?;
		let running = pod.filter(|pod| !live::ended(pod));
		if let Some(pod) = &running {
			live::effective(pod, &p)?;
		}
		if never_bound(&claim) {
			return Ok(Body::from(vec![0; EMPTY_ARCHIVE]));
		}
		self.check_volume(&claim).await?;

		let (to, mut chunks) = mpsc::channel(4);
		let (settled, outcome) = oneshot::channel();
		let controller = self.clone();
		// Owns the exec and its reader Pod, so that both end also when the
		// server hangs up.
		tokio::spawn(
			async move {
				let result = if running.is_some() {
					controller.copy_running(&p, to).await
				} else {
					controller.copy_offline(&p, &claim, to).await
				};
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

	async fn copy_running(&self, p: &V, to: mpsc::Sender<Bytes>) -> Reply<()> {
		let request = Exec {
			pod: name(p),
			container: "execution".into(),
			command: vec![HELPER.into(), "checkpoint".into()],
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
		to: mpsc::Sender<Bytes>,
	) -> Reply<()> {
		let reader = self.start_reader(p, claim, false).await?;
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
		let layer = id(&p["layer_id"])?;
		let left = self
			.kube
			.get(&reader_name(layer))
			.await
			.map_err(|_| unavailable())?;
		// A measurement never breaks off the copy another reader makes.
		if left.as_ref().is_some_and(|reader| !live::ended(reader)) {
			return Err(unavailable());
		}
		if left.is_some() {
			self.remove_reader(layer).await?;
		}
		let reader = self.create_reader(&p, &claim, false).await?;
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

	/// Mount an unused volume in a trusted Pod. A Layer has one reader, so a
	/// repeated call replaces the one an earlier call left behind.
	async fn start_reader(
		&self,
		p: &V,
		claim: &PersistentVolumeClaim,
		writable: bool,
	) -> Reply<Reader> {
		if !self.admitted() {
			return Err(unavailable());
		}
		self.remove_reader(id(&p["layer_id"])?).await?;
		self.create_reader(p, claim, writable).await
	}

	async fn create_reader(
		&self,
		p: &V,
		claim: &PersistentVolumeClaim,
		writable: bool,
	) -> Reply<Reader> {
		let layer = id(&p["layer_id"])?;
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
				"labels": {"aidash-sandbox": "true", "aidash.run/checkpoint": layer},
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
		let reader = Reader {
			name,
			uid: created.metadata.uid.ok_or_else(unavailable)?,
			placement,
		};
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

	/// Best effort: the Pod's own deadline ends it, and the next reader or the
	/// release of the Layer removes it first.
	async fn end_reader(&self, reader: &Reader) {
		if let Err(error) = self
			.kube
			.delete(&reader.name, &reader.uid, Duration::from_secs(60))
			.await
		{
			tracing::warn!(%error, pod = reader.name, "Task Layer reader left behind");
		}
	}

	async fn remove_reader(&self, layer: &str) -> Reply<()> {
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
			.delete_layer_claim(&p, &claim, named.claim_uid.as_deref())
			.await?
		else {
			return Ok(false);
		};
		// Kubernetes keeps the claim until its volume is unmounted everywhere.
		let deadline = Instant::now() + RELEASE_WAIT;
		loop {
			let held = self
				.kube
				.get_claim(&claim)
				.await
				.map_err(|_| unavailable())?;
			if held.and_then(|held| held.metadata.uid).as_ref() != Some(&uid) {
				return Ok(true);
			}
			if Instant::now() >= deadline {
				return Err(refusal(
					StatusCode::CONFLICT,
					Code::PurgeUnconfirmed,
					"Task Layer claim deletion is pending",
				));
			}
			sleep(Duration::from_millis(250)).await;
		}
	}

	/// The UID of the claim whose deletion began, if the named one is there.
	async fn delete_layer_claim(
		&self,
		p: &V,
		name: &str,
		named: Option<&str>,
	) -> Reply<Option<String>> {
		let _lock = self.execution_lock.lock().await;
		let Some(claim) = self.kube.get_claim(name).await.map_err(|_| unavailable())? else {
			return Ok(None);
		};
		let uid = claim.metadata.uid.clone().ok_or_else(unavailable)?;
		if named.is_some_and(|named| named != uid) {
			return Ok(None);
		}
		live::check_claim(p, &claim)?;
		let layer = id(&p["layer_id"])?;
		self.remove_reader(layer).await?;
		let pods = self.kube.list("").await.map_err(|_| unavailable())?;
		if pods.iter().filter(|pod| !live::ended(pod)).any(|pod| {
			live::mounts(pod, name) || live::label(&pod.metadata, live::LAYER) == Some(layer)
		}) {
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
			self.kube
				.delete_claim(name, &uid)
				.await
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
		let _lock = self.execution_lock.lock().await;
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
		let layer = format!("{}={}", live::LAYER, id(&p["layer_id"])?);
		let writers = self.kube.list(&layer).await.map_err(|_| unavailable())?;
		if writers.iter().any(|pod| !live::ended(pod)) {
			return Err(stale());
		}
		// The list was computed from the files this incarnation left.
		let last = live::label(&claim.metadata, live::POD) == p["pod_id"].as_str()
			&& live::generation(&claim.metadata, live::POD_GENERATION)
				== p["pod_generation"].as_u64();
		if !last {
			return Err(live::unconfirmed_volume(
				"Another Pod mounted the Task Layer volume last",
			));
		}
		self.check_volume(&claim).await?;
		let staged = base_transfer::staging(&self.root, id(&p["scratch_space_id"])?)?;
		let input = fs::read(staged.join(base_transfer::digest(&digest)?)).map_err(|_| bad())?;
		let reader = self.start_reader(&p, &claim, true).await?;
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
