use super::*;
use crate::kube_transport::KubeTransport;
use aidash_runner_protocol::task::LayerRelease;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
	fs::File,
	io::{Read, Seek, SeekFrom, Write},
	os::unix::fs::OpenOptionsExt,
};
const HELPER: &str = "/opt/aidash/aidash-pod-helper";
fn manifest(path: &Path, start: u64) -> std::io::Result<V> {
	let mut file = File::open(path)?;
	let len = file.metadata()?.len();
	if start > len {
		return Err(std::io::Error::other("invalid archive offset"));
	}
	file.seek(SeekFrom::Start(start))?;
	let mut archive = tar::Archive::new(file);
	let mut entries = vec![];
	let mut next = V::Null;
	for item in archive.entries()? {
		let mut item = item?;
		let path = item.path()?.to_string_lossy().into_owned();
		let path = path
			.strip_prefix("./")
			.unwrap_or(&path)
			.trim_end_matches('/');
		if path == "." {
			continue;
		}
		if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
			return Err(std::io::Error::other("invalid archive member"));
		}
		let mut attrs = json!({});
		if let Some(ext) = item.pax_extensions()? {
			for pair in ext {
				let pair = pair?;
				if let (Ok(k), Ok(v)) = (pair.key(), pair.value()) {
					attrs[k] = v.into()
				}
			}
		}
		let h = item.header();
		let ty = h.entry_type();
		let mut xattrs = json!({});
		for (key, v) in attrs.as_object().unwrap() {
			if let Some(k) = key.strip_prefix("AIDASH.xattr.")
				&& k.starts_with("user.")
				&& !k.starts_with("user.overlay.")
			{
				xattrs[k] = v.clone()
			}
		}
		let link = item.link_name()?.map(|p| p.to_string_lossy().into_owned());
		let mut row = json!({"path":path,"metadata":{"mode":h.mode()?,"uid":h.uid()?,"gid":h.gid()?,"mtime":attrs["mtime"].as_str().and_then(|s|s.parse::<f64>().ok()).map(V::from).unwrap_or(V::from(h.mtime()?)),"ctime_ns":attrs["AIDASH.ctime_ns"].as_str().and_then(|s|s.parse::<i64>().ok()).filter(|n|*n!=0),"fifo":ty.is_fifo(),"xattrs":xattrs,"symlink":if ty.is_symlink(){link.as_deref()}else{None},"hardlink":if ty.is_hard_link(){link.as_deref().map(|s|s.strip_prefix("./").unwrap_or(s))}else{None}}});
		let data = start + item.raw_file_position();
		let kind = if ty.is_file() {
			row["size"] = item.size().into();
			row["offset"] = data.into();
			"file"
		} else if ty.is_hard_link() && attrs.get("AIDASH.file_offset").is_some() {
			let num = |k: &str| {
				attrs[k]
					.as_str()
					.and_then(|s| s.parse::<u64>().ok())
					.ok_or_else(|| std::io::Error::other("bad hardlink"))
			};
			let offset = num("AIDASH.file_offset")?;
			let size = num("AIDASH.file_size")?;
			if offset
				.checked_add(size)
				.is_none_or(|v| v > start + item.raw_header_position())
			{
				return Err(std::io::Error::other("invalid hardlink range"));
			}
			row["size"] = size.into();
			row["offset"] = offset.into();
			"file"
		} else if ty.is_character_special()
			&& h.device_major()? == Some(0)
			&& h.device_minor()? == Some(0)
		{
			"deleted"
		} else if ty.is_dir() {
			if attrs["AIDASH.xattr.trusted.overlay.opaque"] == "eQ=="
				|| attrs["AIDASH.xattr.user.overlay.opaque"] == "eQ=="
			{
				"opaque"
			} else {
				"directory"
			}
		} else {
			"unsupported"
		};
		row["kind"] = kind.into();
		entries.push(row);
		if entries.len() == 512 {
			next = (data + item.size().div_ceil(512) * 512).into();
			break;
		}
	}
	Ok(json!({"entries":entries,"next":next}))
}
fn stat(path: &Path) -> Reply<V> {
	if !path.exists() {
		return Ok(V::Null);
	}
	let mut f = File::open(path).map_err(|_| unavailable())?;
	let mut hash = Sha256::new();
	let size = std::io::copy(&mut f, &mut hash).map_err(|_| unavailable())?;
	Ok(json!({"bytes":size,"digest":hex::encode(hash.finalize())}))
}
fn archive_reply(m: &V) -> V {
	let mut out = json!({"local":true,"digest":m["digest"],"bytes":m["bytes"]});
	if let Some(v) = m.get("versions") {
		out["versions"] = v.clone()
	}
	out
}
fn checkpoint_ident(p: &V, checkpoint: &V) -> Reply<String> {
	let map = checkpoint.as_object().ok_or_else(bad)?;
	if map.len() != 2 || !map.contains_key("of") || !map.contains_key("id") {
		return Err(bad());
	}
	match map["of"].as_str() {
		Some("stint") => Ok(id(&map["id"])?.to_owned()),
		Some("final") => {
			let number = map["id"].as_i64().filter(|&n| n >= 1).ok_or_else(bad)?;
			let layer = Uuid::parse_str(id(&p["layer_id"])?).map_err(|_| bad())?;
			let mut hasher = Sha256::new();
			hasher.update(layer.as_bytes());
			hasher.update(format!("final:{number}").as_bytes());
			let digest = hasher.finalize();
			let mut bytes = [0u8; 16];
			bytes.copy_from_slice(&digest[..16]);
			Ok(Uuid::from_bytes(bytes).to_string())
		}
		_ => Err(bad()),
	}
}

fn gone() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::LayerGone,
		"Task Layer volume no longer exists",
	)
}
fn unidentified(message: &str) -> Failure {
	refusal(StatusCode::CONFLICT, Code::UnconfirmedLayerVolume, message)
}
fn named_after(claim: &V, p: &V) -> bool {
	let labels = &claim["metadata"]["labels"];
	labels["aidash.run/task-layer"] == p["layer_id"]
		&& labels["aidash.run/scratch-space"] == p["scratch_space_id"]
}
/// Whether no volume was ever bound to the claim, so it holds no files.
fn never_bound(claim: &V) -> bool {
	claim["spec"]["volumeName"].is_null()
		&& claim["status"]["phase"] == "Pending"
		&& claim["metadata"]["annotations"]
			.get("pv.kubernetes.io/bind-completed")
			.is_none()
}
/// Whether a Pod that has not ended holds the Layer or its volume.
fn holds_layer(pod: &V, layer: &str, claim: &str) -> bool {
	!pod_ended(pod)
		&& (pod["metadata"]["labels"]["aidash.run/task-layer"] == layer
			|| pod["spec"]["volumes"]
				.as_array()
				.into_iter()
				.flatten()
				.any(|v| v["persistentVolumeClaim"]["claimName"] == claim))
}

async fn remove_reader(kube: &dyn KubeTransport, reader: &Reader) {
	if let Err(error) = kube
		.delete(&reader.name, &reader.uid, Duration::from_secs(60))
		.await
	{
		tracing::warn!(%error, reader = reader.name, "Task Layer reader deletion failed");
	}
}

const READER_PREFIX: &str = "layer-read-";
/// A reader Pod that this process still uses. The sweep removes every other one,
/// so a reader whose deletion failed never keeps the volume attached.
struct Reader {
	name: String,
	uid: String,
	active: Arc<Mutex<HashSet<String>>>,
}
impl Reader {
	fn register(active: &Arc<Mutex<HashSet<String>>>) -> Reply<Self> {
		let name = format!("{READER_PREFIX}{}", Uuid::new_v4());
		active
			.lock()
			.map_err(|_| unavailable())?
			.insert(name.clone());
		Ok(Self {
			name,
			uid: String::new(),
			active: active.clone(),
		})
	}
}
impl Drop for Reader {
	fn drop(&mut self) {
		if let Ok(mut active) = self.active.lock() {
			active.remove(&self.name);
		}
	}
}

/// A read that a new owner of the Layer ends.
struct LayerRead {
	id: Uuid,
	active: LayerReads,
	superseded: oneshot::Receiver<()>,
}
impl Drop for LayerRead {
	fn drop(&mut self) {
		if let Ok(mut active) = self.active.lock() {
			active.remove(&self.id);
		}
	}
}

struct PreparedLayerExec {
	target: String,
	container: &'static str,
	command: Vec<String>,
	input: Vec<u8>,
	cap: usize,
	reader: Option<Reader>,
	/// The volume that the reader mounts.
	volume: Option<String>,
}

impl Controller {
	pub(super) async fn stream_layer_checkpoint(&self, r: &V) -> Reply<Response> {
		use futures::StreamExt as _;
		let p = &r["placement"];
		let ident = match (r.get("checkpoint"), r.get("stint_id")) {
			(Some(checkpoint), None) => checkpoint_ident(p, checkpoint)?,
			(None, Some(stint)) => id(stint)?.to_owned(),
			_ => return Err(bad()),
		};
		let named = crate::execution_pod::claim_uid(r)?;
		if let Some(tg) = r.get("task_generation")
			&& tg.as_u64() != p["task_generation"].as_u64()
		{
			return Err(stale());
		}
		let layer = id(&p["layer_id"])?;
		let claim = format!("task-layer-{layer}");
		let layer_lock = self
			.session_lock(format!("layer:{layer}"))?
			.lock_owned()
			.await;
		let (prepared, mut read) = {
			let _exec_lock = self.execution_lock.lock().await;
			// This request may have waited behind a whole archive, so its owner and
			// its lease are read again now.
			let deadline = self
				.while_owner(r, Owner::Recorded, async { self.open_lease(r) })
				.await?;
			let own = name(p);
			let others = self
				.kube
				.list(&format!("aidash.run/task-layer={layer}"))
				.await
				.map_err(|_| unavailable())?;
			if others
				.iter()
				.any(|pod| pod.metadata.name.as_deref() != Some(&own) && !pod_ended(&json!(pod)))
			{
				return Err(stale());
			}
			let volume = self
				.kube
				.get_claim(&claim)
				.await
				.map_err(|_| unavailable())?
				.ok_or_else(gone)?;
			let uid = volume.metadata.uid.as_deref().ok_or_else(unavailable)?;
			if volume.metadata.deletion_timestamp.is_some()
				|| named.is_some_and(|named| named != uid)
			{
				return Err(gone());
			}
			let v = json!(&volume);
			if !named_after(&v, p) {
				return Err(unidentified(
					"Task Layer claim labels do not match placement",
				));
			}
			let state = load(
				&self
					.execution_scope(r)?
					.root
					.join("execution-v2-spaces")
					.join(format!("{own}.json")),
			)?;
			if !state["claim_uid"].is_null() && state["claim_uid"] != uid {
				return Err(unidentified("Task Layer claim was replaced"));
			}
			if v["spec"]["volumeName"].is_null() {
				// The volume can be bound at any time, so only the read that also
				// confirms the owner says that the Layer is empty.
				let (_read, current) = self.begin_layer_read(r, Owner::Recorded, Some(uid)).await?;
				if !never_bound(&current) {
					return Err(unavailable());
				}
				return Ok(axum::response::Response::builder()
					.status(StatusCode::OK)
					.header(axum::http::header::CONTENT_TYPE, "application/x-tar")
					.body(axum::body::Body::from(vec![0u8; 10240]))
					.unwrap());
			}
			let mut req = r.clone();
			req["stint_id"] = json!(ident);
			req["lease_expires_at"] = json!(deadline);
			self.open_layer(&req, false, Owner::Recorded, Some(uid))
				.await?
		};
		let (tx, mut rx) = tokio::sync::mpsc::channel::<std::io::Result<axum::body::Bytes>>(8);
		let (complete, outcome) = tokio::sync::oneshot::channel::<()>();
		let kube = self.kube.clone();
		tokio::spawn(async move {
			// The exec owns the only sender. A client that stopped reading blocks it
			// until the exec deadline at most, and never the cleanup below. A new
			// owner ends it at once, so its writes never enter a whole archive.
			let result = tokio::select! {
				biased;
				_ = &mut read.superseded => None,
				result = kube.exec_stdout_stream(
					Exec {
						pod: prepared.target,
						container: prepared.container.into(),
						command: prepared.command,
						input: prepared.input,
						cap: 8192,
						deadline: Duration::from_secs(1800),
					},
					tx,
				) => Some(result),
			};
			drop(read);
			// The next archive does not wait for this reader's deletion. The sweep
			// removes a reader that stays.
			drop(layer_lock);
			if let Some(reader) = prepared.reader {
				remove_reader(kube.as_ref(), &reader).await;
			}
			if matches!(result, Some(Outcome::Remote(status)) if status.status.as_deref() == Some("Success"))
			{
				let _ = complete.send(());
			}
		});
		let first = match rx.recv().await {
			Some(Ok(chunk)) if !chunk.is_empty() => chunk,
			_ => return Err(unavailable()),
		};
		// The end of the chunks alone does not prove a whole archive, so the body
		// ends with an error unless the exec reported success.
		let rest = futures::stream::unfold(Some((rx, outcome)), |state| async move {
			let (mut rx, outcome) = state?;
			match rx.recv().await {
				Some(item) => Some((item, Some((rx, outcome)))),
				None => match outcome.await {
					Ok(()) => None,
					Err(_) => Some((
						Err(std::io::Error::other("Task Layer archive read failed")),
						None,
					)),
				},
			}
		});
		let body_stream =
			futures::stream::once(async move { Ok::<_, std::io::Error>(first) }).chain(rest);
		Ok(axum::response::Response::builder()
			.status(StatusCode::OK)
			.header(axum::http::header::CONTENT_TYPE, "application/x-tar")
			.body(axum::body::Body::from_stream(body_stream))
			.unwrap())
	}
	/// Delete the volume the server named. An incomplete request is refused, so
	/// a missing field never widens what is deleted.
	async fn release_claim(&self, r: &V) -> Reply<V> {
		let p = &r["placement"];
		let request: LayerRelease = serde_json::from_value(r.clone()).map_err(|_| bad())?;
		let named = crate::execution_pod::claim_uid(r)?;
		if Some(request.task_generation) != p["task_generation"].as_u64() {
			return Err(stale());
		}
		let layer = id(&p["layer_id"])?;
		let claim = format!("task-layer-{layer}");
		let Some(volume) = self
			.kube
			.get_claim(&claim)
			.await
			.map_err(|_| unavailable())?
		else {
			return Ok(json!({"gone":true}));
		};
		let uid = volume.metadata.uid.as_deref().ok_or_else(unavailable)?;
		if named.is_some_and(|named| named != uid) {
			return Ok(json!({"gone":true}));
		}
		if !named_after(&json!(&volume), p) {
			return Err(unidentified(
				"Task Layer claim labels do not match placement",
			));
		}
		let pods = self.kube.list("").await.map_err(|_| unavailable())?;
		if pods
			.iter()
			.any(|pod| holds_layer(&json!(pod), layer, &claim))
		{
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::PurgeUnconfirmed,
				"Task Layer volume is still mounted",
			));
		}
		if let Some(name) = volume
			.spec
			.as_ref()
			.and_then(|spec| spec.volume_name.as_deref())
			.filter(|name| !name.is_empty())
			&& let Some(pv) = self.kube.volume(name).await.map_err(|_| unavailable())?
			&& json!(pv)["spec"]["persistentVolumeReclaimPolicy"] != "Delete"
		{
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::PurgeUnsupported,
				"Persistent volume reclaim policy must be Delete",
			));
		}
		// This request may have waited behind a Pod start of the next generation.
		self.purge_claim(&claim, uid, Some((r, Owner::Offline)))
			.await?;
		Ok(json!({"released":true}))
	}
	/// Remove reader Pods that no request uses: a failed deletion or a restart
	/// leaves them behind, and they keep the volume attached to their node.
	pub(super) async fn sweep_layer_readers(&self) -> Reply<()> {
		let pods = self
			.kube
			.list("aidash.run/checkpoint")
			.await
			.map_err(|_| unavailable())?;
		for pod in pods {
			let (Some(name), Some(uid)) = (pod.metadata.name, pod.metadata.uid) else {
				continue;
			};
			// A request registers its reader before it creates the Pod.
			if !name.starts_with(READER_PREFIX)
				|| self
					.layer_readers
					.lock()
					.map_err(|_| unavailable())?
					.contains(&name)
			{
				continue;
			}
			if let Err(error) = self.kube.delete(&name, &uid, Duration::from_secs(10)).await {
				tracing::warn!(%error, reader = name, "Task Layer reader sweep failed");
			}
		}
		Ok(())
	}
	/// Record a read of the volume `uid` while the request still owns the Layer,
	/// and return the claim as it was then.
	async fn begin_layer_read(
		&self,
		r: &V,
		owner: Owner,
		uid: Option<&str>,
	) -> Reply<(LayerRead, V)> {
		let layer = id(&r["placement"]["layer_id"])?;
		self.while_owner(r, owner, async {
			let volume = self
				.kube
				.get_claim(&format!("task-layer-{layer}"))
				.await
				.map_err(|_| unavailable())?
				.ok_or_else(gone)?;
			if volume.metadata.deletion_timestamp.is_some()
				|| uid.is_some() && volume.metadata.uid.as_deref() != uid
			{
				return Err(gone());
			}
			// The lease can end during the read above.
			self.check_owner(r, owner)?;
			let read = Uuid::new_v4();
			let (end, superseded) = oneshot::channel();
			self.layer_reads
				.lock()
				.map_err(|_| unavailable())?
				.insert(read, (layer.to_owned(), end));
			let read = LayerRead {
				id: read,
				active: self.layer_reads.clone(),
				superseded,
			};
			Ok((read, json!(volume)))
		})
		.await
	}
	/// Delete a reader that no exec used. The caller holds the Layer and the
	/// execution lock, and a deletion can take a minute, so it does not wait. The
	/// reader stays registered until then, and the sweep retries a failure.
	fn discard_reader(&self, reader: Reader) {
		let kube = self.kube.clone();
		tokio::spawn(async move { remove_reader(kube.as_ref(), &reader).await });
	}
	/// Prepare an exec on the volume `uid`. A reader Pod can take long to start,
	/// so the owner, its lease and the volume are checked again once it runs: its
	/// mount keeps the volume from being replaced afterwards.
	async fn open_layer(
		&self,
		r: &V,
		writable: bool,
		owner: Owner,
		uid: Option<&str>,
	) -> Reply<(PreparedLayerExec, LayerRead)> {
		let prepared = self.prepare_layer_exec(r, writable, owner, uid).await?;
		let volume = prepared.volume.as_deref().or(uid);
		let read = self.begin_layer_read(r, owner, volume).await;
		match read {
			Ok((read, _)) => Ok((prepared, read)),
			Err(error) => {
				if let Some(reader) = prepared.reader {
					self.discard_reader(reader);
				}
				Err(error)
			}
		}
	}
	async fn prepare_layer_exec(
		&self,
		r: &V,
		writable: bool,
		owner: Owner,
		uid: Option<&str>,
	) -> Reply<PreparedLayerExec> {
		let p = &r["placement"];
		let pod = name(p);
		let layer = id(&p["layer_id"])?;
		let claim = format!("task-layer-{layer}");
		let live = self.kube.get(&pod).await.map_err(|_| unavailable())?;
		let mut reader = None;
		let mut mounted = None;
		let mut input = vec![];
		let mut command = vec![HELPER.to_string(), "checkpoint".into()];
		let (target, container, cap) = if let Some(live) = live {
			if writable
				|| live
					.metadata
					.labels
					.as_ref()
					.and_then(|l| l.get("aidash.run/task-layer"))
					.map(String::as_str)
					!= Some(layer)
			{
				return Err(stale());
			}
			command = self.execution_scope(r)?.fence_exec(command)?;
			(
				pod,
				"execution",
				self.config["checkpoint_max_bytes"]
					.as_u64()
					.unwrap_or(256 << 20) as usize,
			)
		} else {
			if !self.admitted() {
				return Err(unavailable());
			}
			if writable {
				let pods = self.kube.list("").await.map_err(|_| unavailable())?;
				if pods.iter().any(|pod| {
					pod.metadata
						.labels
						.as_ref()
						.and_then(|l| l.get("aidash.run/task-layer"))
						.is_some_and(|s| s == layer)
						|| pod
							.spec
							.as_ref()
							.and_then(|s| s.volumes.as_ref())
							.is_some_and(|v| {
								v.iter().any(|v| {
									v.persistent_volume_claim
										.as_ref()
										.is_some_and(|c| c.claim_name == claim)
								})
							})
				}) {
					return Err(stale());
				}
			}
			let volume = self
				.kube
				.get_claim(&claim)
				.await
				.map_err(|_| unavailable())?
				.ok_or_else(|| {
					refusal(
						StatusCode::CONFLICT,
						Code::LayerGone,
						"Task Layer volume missing",
					)
				})?;
			if r["confirm_missing"] == true {
				return Err(refusal(
					StatusCode::CONFLICT,
					Code::LayerPresent,
					"Task Layer volume exists",
				));
			}
			if uid.is_some() && volume.metadata.uid.as_deref() != uid {
				return Err(gone());
			}
			mounted = volume.metadata.uid.clone();
			let labels = json!(volume.metadata.labels);
			let state = load(
				&self
					.execution_scope(r)?
					.root
					.join("execution-v2-spaces")
					.join(format!("{pod}.json")),
			)?;
			if labels["aidash.run/task-layer"] != layer
				|| labels["aidash.run/scratch-space"] != p["scratch_space_id"]
				|| volume.metadata.deletion_timestamp.is_some()
				|| volume.metadata.uid.is_none()
				|| (!state.is_null() && state["claim_uid"] != json!(volume.metadata.uid))
				|| writable && state.is_null()
			{
				return Err(refusal(
					StatusCode::CONFLICT,
					Code::UnconfirmedLayerVolume,
					"Layer identity unavailable",
				));
			}
			let unconfirmed = || {
				refusal(
					StatusCode::CONFLICT,
					Code::UnconfirmedLayerVolume,
					"Persistent volume binding changed",
				)
			};
			let name = volume
				.spec
				.as_ref()
				.and_then(|spec| spec.volume_name.as_deref())
				.filter(|n| !n.is_empty())
				.ok_or_else(unconfirmed)?;
			let pv = self
				.kube
				.volume(name)
				.await
				.map_err(|_| unavailable())?
				.ok_or_else(unconfirmed)?;
			let binding = pv
				.spec
				.and_then(|spec| spec.claim_ref)
				.ok_or_else(unconfirmed)?;
			if volume.status.and_then(|status| status.phase).as_deref() != Some("Bound")
				|| pv.metadata.deletion_timestamp.is_some()
				|| pv.metadata.name.as_deref() != Some(name)
				|| binding.uid != volume.metadata.uid
				|| binding.name.as_deref() != Some(&claim)
				|| binding.namespace.as_deref() != self.config["namespace"].as_str()
			{
				return Err(unconfirmed());
			}
			if writable {
				let dir = base_transfer::staging(&self.root, id(&p["scratch_space_id"])?)?;
				input = fs::read(dir.join(base_transfer::digest(
					r["digest"].as_str().ok_or_else(bad)?,
				)?))
				.map_err(|_| bad())?;
			}
			let mut own = Reader::register(&self.layer_readers)?;
			let n = own.name.clone();
			let manifest = p.to_string();
			let spec = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":n,"labels":{"aidash-sandbox":"true","aidash.run/checkpoint":r["stint_id"].as_str().unwrap_or(layer)},"annotations":{"aidash.run/task-placement":manifest}},"spec":{"runtimeClassName":self.config["runtime_class"].as_str().unwrap_or("runsc"),"restartPolicy":"Never","activeDeadlineSeconds":1860,"automountServiceAccountToken":false,"volumes":[{"name":"layer","persistentVolumeClaim":{"claimName":claim}}],"containers":[{"name":"reader","image":self.config["helper_image"].as_str().ok_or_else(unavailable)?,"command":[HELPER,"checkpoint","wait","1850"],"env":[{"name":"AIDASH_CHECKPOINT_PLACEMENT","value":manifest}],"resources":{"limits":{"cpu":"250m","memory":"128Mi"}},"securityContext":{"runAsUser":0,"readOnlyRootFilesystem":true,"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"],"add":if writable{vec!["DAC_OVERRIDE","FOWNER"]}else{vec!["DAC_READ_SEARCH"]}}},"volumeMounts":[{"name":"layer","mountPath":"/task-layer","readOnly":!writable}]}]}});
			let mut created = self
				.kube
				.create(&serde_json::from_value(spec).map_err(|_| bad())?)
				.await
				.map_err(|_| unavailable())?;
			let uid = created.metadata.uid.clone().ok_or_else(unavailable)?;
			own.uid = uid.clone();
			let ready = async {
				loop {
					// A new owner does not wait until this reader is ready.
					self.while_owner(r, owner, async { Ok(()) }).await?;
					if created.metadata.uid.as_ref() != Some(&uid)
						|| now() + 1 >= positive(&r["lease_expires_at"])?
					{
						return Err(stale());
					}
					if created
						.status
						.as_ref()
						.and_then(|s| s.conditions.as_ref())
						.is_some_and(|cs| {
							cs.iter().any(|c| c.type_ == "Ready" && c.status == "True")
						}) {
						break;
					}
					tokio::time::sleep(Duration::from_millis(200)).await;
					created = self
						.kube
						.get(&n)
						.await
						.map_err(|_| unavailable())?
						.ok_or_else(unavailable)?;
				}
				Ok(())
			}
			.await;
			if let Err(e) = ready {
				self.discard_reader(own);
				return Err(e);
			}
			reader = Some(own);
			command.extend([
				if writable {
					"prune-layer"
				} else {
					"read-layer"
				}
				.to_owned(),
				manifest,
				r["lease_expires_at"].to_string(),
			]);
			(
				n,
				"reader",
				if writable {
					4096
				} else {
					self.config["checkpoint_max_bytes"]
						.as_u64()
						.unwrap_or(256 << 20) as usize
				},
			)
		};
		Ok(PreparedLayerExec {
			target,
			container,
			command,
			input,
			cap,
			reader,
			volume: mounted,
		})
	}
	async fn layer_exec(&self, r: &V, writable: bool) -> Reply<Vec<u8>> {
		// The caller holds the execution lock, so no new Pod starts meanwhile.
		let named = crate::execution_pod::claim_uid(r)?;
		let (prepared, _read) = self.open_layer(r, writable, Owner::Offline, named).await?;
		let out = self
			.kube
			.exec(Exec {
				pod: prepared.target.clone(),
				container: prepared.container.into(),
				command: prepared.command,
				input: prepared.input,
				cap: prepared.cap,
				deadline: Duration::from_secs(1800),
			})
			.await;
		if let Some(reader) = prepared.reader {
			// An exec without an answer may still prune, so no Pod starts on the
			// volume before the reader is gone.
			self.kube
				.delete(&reader.name, &reader.uid, Duration::from_secs(60))
				.await
				.map_err(|_| unavailable())?
		}
		if out.stdout.truncated
			|| !matches!(out.outcome,Outcome::Remote(status) if status.status.as_deref()==Some("Success"))
		{
			return Err(unavailable());
		}
		Ok(out.stdout.data)
	}
	pub(super) async fn layer(&self, r: &V, route: &str) -> Reply<V> {
		let p = &r["placement"];
		let mut dir = self.task_folder(p)?.join("checkpoints");
		let _lock = self.execution_lock.lock().await;
		if route == "layer/quiesce" {
			if self.execution_scope(r)?.has_activity(r)? {
				return Ok(json!({"quiescent":false}));
			}
			self.execution_scope(r)?.stop_pod(r).await?;
			return Ok(json!({"quiescent":true}));
		}
		if route == "layer/prune" {
			if r["confirm_missing"] == true && r.get("digest").is_some() {
				return Err(bad());
			}
			return serde_json::from_slice(&self.layer_exec(r, true).await?)
				.map_err(|_| unavailable());
		}
		// A stored archive is named by its Stint and a volume by its claim.
		if route == "layer/release" {
			match (r.get("stint_id"), r.get("claim_uid")) {
				(None, Some(_)) => return self.release_claim(r).await,
				(Some(_), None) => {}
				_ => return Err(bad()),
			}
		}
		let stint = id(&r["stint_id"])?;
		let prior = route == "layer/prior";
		let route = if prior {
			if r["pod_id"] == p["pod_id"] {
				return Err(bad());
			}
			let generation = positive(&r["pod_generation"])?;
			let folder = self.task_folder(r)?;
			let target = match r["action"].as_str() {
				Some("inspect") => "layer/checkpoint",
				Some("read") if r["marker"].is_boolean() => "layer/read",
				_ => return Err(bad()),
			};
			match fs::symlink_metadata(&folder) {
				Err(e)
					if e.kind() == std::io::ErrorKind::NotFound && target == "layer/checkpoint" =>
				{
					return Ok(json!({"pod":"absent","data":null,"marker":null,"verified":false}));
				}
				Ok(meta) if meta.is_dir() => {}
				_ => return Err(bad()),
			}
			let previous = load(&folder.join("placement.json"))?;
			if !previous.is_null()
				&& (previous["layer_id"] != p["layer_id"]
					|| previous["scratch_space_id"] != p["scratch_space_id"]
					|| positive(&previous["pod_generation"])? < generation)
			{
				return Err(stale());
			}
			dir = folder.join("checkpoints");
			target
		} else {
			route
		};
		let data = dir.join(format!("{stint}.tar"));
		let marker = dir.join(format!("{stint}.json"));
		if !prior {
			crate::journal::mkdir(&dir).map_err(|_| unavailable())?;
		}
		match route {
			"layer/release" => {
				for target in [data, marker] {
					if target.exists() {
						fs::remove_file(target).map_err(|_| unavailable())?
					}
				}
				File::open(dir)
					.and_then(|d| d.sync_all())
					.map_err(|_| unavailable())?;
				Ok(json!({"released":true}))
			}
			"layer/read" => {
				let mut file = File::open(if r["marker"] == true { marker } else { data })
					.map_err(|_| bad())?;
				let at = r["offset"].as_u64().ok_or_else(bad)?;
				let limit = r.get("limit").map(positive).transpose()?.unwrap_or(1 << 20);
				if limit > 1 << 20 || at > file.metadata().map_err(|_| unavailable())?.len() {
					return Err(bad());
				}
				file.seek(SeekFrom::Start(at)).map_err(|_| bad())?;
				let mut raw = vec![];
				file.take(limit)
					.read_to_end(&mut raw)
					.map_err(|_| unavailable())?;
				Ok(json!({"data":STANDARD.encode(raw)}))
			}
			"layer/manifest" => {
				manifest(&data, r["offset"].as_u64().ok_or_else(bad)?).map_err(|_| bad())
			}
			"layer/checkpoint" => {
				if r["inspect_only"] == true && r["snapshot"] == true {
					return Err(bad());
				}
				let stored = load(&marker)?;
				let actual = stat(&data)?;
				let verified = !actual.is_null()
					&& stored["local"] == true
					&& stored["layer_id"] == p["layer_id"]
					&& stored["stint_id"] == stint
					&& stored["digest"] == actual["digest"]
					&& stored["bytes"] == actual["bytes"];
				if prior {
					let mut observation = json!({"pod":"present","data":actual,"marker":stat(&marker)?,"verified":verified});
					if verified && !stored["versions"].is_null() {
						observation["versions"] = stored["versions"].clone()
					}
					return Ok(observation);
				}
				if r["inspect_only"] == true {
					let claim = format!("task-layer-{}", id(&p["layer_id"])?);
					let volume = self
						.kube
						.get_claim(&claim)
						.await
						.map_err(|_| unavailable())?;
					let state = load(
						&self
							.execution_scope(r)?
							.root
							.join("execution-v2-spaces")
							.join(format!("{}.json", name(p))),
					)?;
					let status = if let Some(v) = volume {
						let v = json!(v);
						if v["metadata"]["labels"]["aidash.run/task-layer"] != p["layer_id"]
							|| v["metadata"]["labels"]["aidash.run/scratch-space"]
								!= p["scratch_space_id"]
							|| !v["metadata"]["deletionTimestamp"].is_null()
						{
							"unidentified"
						} else if v["status"]["phase"] == "Pending"
							&& v["spec"]["volumeName"].is_null()
						{
							"unbound"
						} else if v["status"]["phase"] != "Bound" || v["metadata"]["uid"].is_null()
						{
							"unidentified"
						} else if state.is_null() {
							"legacy"
						} else if state["claim_uid"] == v["metadata"]["uid"] {
							"original"
						} else {
							"unidentified"
						}
					} else {
						"missing"
					};
					let mut observation = json!({"claim":status,"data":actual,"marker":stat(&marker)?,"verified":verified});
					if verified && !stored["versions"].is_null() {
						observation["versions"] = stored["versions"].clone()
					}
					return Ok(observation);
				}
				if verified {
					return Ok(archive_reply(&stored));
				}
				if r["snapshot"] != true {
					let claim = format!("task-layer-{}", id(&p["layer_id"])?);
					if let Some(volume) = self
						.kube
						.get_claim(&claim)
						.await
						.map_err(|_| unavailable())?
						.filter(|volume| never_bound(&json!(volume)))
					{
						// This request may have waited for the lock, so the answer
						// comes from a read that also confirms its owner.
						let uid = volume.metadata.uid.as_deref();
						let (_read, v) = self.begin_layer_read(r, Owner::Offline, uid).await?;
						if never_bound(&v) && named_after(&v, p) {
							return Ok(json!({"local":false}));
						}
					}
				}
				let bytes = self.layer_exec(r, false).await?;
				let tmp = dir.join(format!(".{}", Uuid::new_v4()));
				let mut file = File::options()
					.create_new(true)
					.write(true)
					.mode(0o600)
					.open(&tmp)
					.map_err(|_| unavailable())?;
				file.write_all(&bytes)
					.and_then(|_| file.sync_all())
					.and_then(|_| fs::rename(&tmp, &data))
					.map_err(|_| unavailable())?;
				let mut m = json!({"local":true,"bytes":bytes.len(),"digest":hex::encode(Sha256::digest(bytes)),"layer_id":p["layer_id"],"stint_id":stint});
				if let Some(v) = r.get("versions") {
					m["versions"] = v.clone()
				}
				store(&marker, &m)?;
				Ok(archive_reply(&m))
			}
			_ => Err(bad()),
		}
	}
}
#[test]
fn file_ranges_point_into_archive() {
	let tmp = tempfile::NamedTempFile::new().unwrap();
	let mut archive = tar::Builder::new(tmp.reopen().unwrap());
	let mut header = tar::Header::new_gnu();
	header.set_mode(0o600);
	header.set_uid(10000);
	header.set_gid(10000);
	header.set_mtime(42);
	header.set_size(3);
	header.set_cksum();
	archive
		.append_data(&mut header, "out", &b"abc"[..])
		.unwrap();
	archive.finish().unwrap();
	let page = manifest(tmp.path(), 0).unwrap();
	let row = &page["entries"][0];
	assert_eq!(row["path"], "out");
	assert_eq!(row["size"], 3);
	assert_eq!(row["metadata"]["uid"], 10000);
	assert_eq!(row["metadata"]["mtime"], 42);
	let raw = fs::read(tmp.path()).unwrap();
	let at = row["offset"].as_u64().unwrap() as usize;
	assert_eq!(&raw[at..at + 3], b"abc");
}
