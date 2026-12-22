use super::*;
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

struct PreparedLayerExec {
	target: String,
	container: &'static str,
	command: Vec<String>,
	input: Vec<u8>,
	cap: usize,
	reader: Option<String>,
}

impl Controller {
	pub(super) async fn stream_layer_checkpoint(&self, r: &V) -> Reply<Response> {
		use futures::StreamExt as _;
		if r.get("stint_id").is_some() || r["inspect_only"] == true {
			return Err(bad());
		}
		let p = &r["placement"];
		let ident = checkpoint_ident(p, &r["checkpoint"])?;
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
		let prepared = {
			let _exec_lock = self.execution_lock.lock().await;
			let Some(volume) = self
				.kube
				.get_claim(&claim)
				.await
				.map_err(|_| unavailable())?
			else {
				return Err(refusal(
					StatusCode::CONFLICT,
					Code::LayerGone,
					"Task Layer volume no longer exists",
				));
			};
			if volume.metadata.deletion_timestamp.is_some() {
				return Err(refusal(
					StatusCode::CONFLICT,
					Code::LayerGone,
					"Task Layer volume no longer exists",
				));
			}
			let v = json!(&volume);
			if v["spec"]["volumeName"].is_null() {
				let never_bound = v["status"]["phase"] == "Pending"
					&& v["metadata"]["annotations"]
						.get("pv.kubernetes.io/bind-completed")
						.is_none() && v["metadata"]["labels"]["aidash.run/task-layer"]
					== p["layer_id"]
					&& v["metadata"]["labels"]["aidash.run/scratch-space"] == p["scratch_space_id"];
				if never_bound {
					return Ok(axum::response::Response::builder()
						.status(StatusCode::OK)
						.header(axum::http::header::CONTENT_TYPE, "application/x-tar")
						.body(axum::body::Body::from(vec![0u8; 10240]))
						.unwrap());
				}
				return Err(unavailable());
			}
			if v["metadata"]["labels"]["aidash.run/task-layer"] != p["layer_id"]
				|| v["metadata"]["labels"]["aidash.run/scratch-space"] != p["scratch_space_id"]
			{
				return Err(refusal(
					StatusCode::CONFLICT,
					Code::UnconfirmedLayerVolume,
					"Task Layer claim labels do not match placement",
				));
			}
			let mut req = r.clone();
			req["stint_id"] = json!(ident);
			self.prepare_layer_exec(&req, false).await?
		};
		let (tx, mut rx) = tokio::sync::mpsc::channel::<std::io::Result<axum::body::Bytes>>(8);
		let kube = self.kube.clone();
		tokio::spawn(async move {
			let _layer_lock = layer_lock;
			let outcome = kube
				.exec_stdout_stream(
					Exec {
						pod: prepared.target.clone(),
						container: prepared.container.into(),
						command: prepared.command,
						input: prepared.input,
						cap: 8192,
						deadline: Duration::from_secs(1800),
					},
					tx.clone(),
				)
				.await;
			if let Some(uid) = prepared.reader {
				let _ = kube
					.delete(&prepared.target, &uid, Duration::from_secs(60))
					.await;
			}
			if !matches!(outcome, Outcome::Remote(status) if status.status.as_deref() == Some("Success"))
			{
				let _ = tx
					.send(Err(std::io::Error::other("Task Layer archive read failed")))
					.await;
			}
		});
		let first = match rx.recv().await {
			Some(Ok(chunk)) if !chunk.is_empty() => chunk,
			_ => return Err(unavailable()),
		};
		let body_stream = futures::stream::once(async move { Ok::<_, std::io::Error>(first) })
			.chain(futures::stream::unfold(rx, |mut rx| async move {
				rx.recv().await.map(|item| (item, rx))
			}));
		Ok(axum::response::Response::builder()
			.status(StatusCode::OK)
			.header(axum::http::header::CONTENT_TYPE, "application/x-tar")
			.body(axum::body::Body::from_stream(body_stream))
			.unwrap())
	}
	async fn prepare_layer_exec(&self, r: &V, writable: bool) -> Reply<PreparedLayerExec> {
		let p = &r["placement"];
		let pod = name(p);
		let layer = id(&p["layer_id"])?;
		let claim = format!("task-layer-{layer}");
		let live = self.kube.get(&pod).await.map_err(|_| unavailable())?;
		let mut reader = None;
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
			let n = format!("layer-read-{}", Uuid::new_v4());
			let manifest = p.to_string();
			let spec = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":n,"labels":{"aidash-sandbox":"true","aidash.run/checkpoint":r["stint_id"].as_str().unwrap_or(layer)},"annotations":{"aidash.run/task-placement":manifest}},"spec":{"runtimeClassName":self.config["runtime_class"].as_str().unwrap_or("runsc"),"restartPolicy":"Never","activeDeadlineSeconds":1860,"automountServiceAccountToken":false,"volumes":[{"name":"layer","persistentVolumeClaim":{"claimName":claim}}],"containers":[{"name":"reader","image":self.config["helper_image"].as_str().ok_or_else(unavailable)?,"command":[HELPER,"checkpoint","wait","1850"],"env":[{"name":"AIDASH_CHECKPOINT_PLACEMENT","value":manifest}],"resources":{"limits":{"cpu":"250m","memory":"128Mi"}},"securityContext":{"runAsUser":0,"readOnlyRootFilesystem":true,"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"],"add":if writable{vec!["DAC_OVERRIDE","FOWNER"]}else{vec!["DAC_READ_SEARCH"]}}},"volumeMounts":[{"name":"layer","mountPath":"/task-layer","readOnly":!writable}]}]}});
			let mut created = self
				.kube
				.create(&serde_json::from_value(spec).map_err(|_| bad())?)
				.await
				.map_err(|_| unavailable())?;
			let uid = created.metadata.uid.clone().ok_or_else(unavailable)?;
			let ready = async {
				loop {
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
				self.kube
					.delete(&n, &uid, Duration::from_secs(60))
					.await
					.map_err(|_| unavailable())?;
				return Err(e);
			}
			reader = Some(uid);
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
		})
	}
	async fn layer_exec(&self, r: &V, writable: bool) -> Reply<Vec<u8>> {
		let prepared = self.prepare_layer_exec(r, writable).await?;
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
		if let Some(uid) = prepared.reader {
			self.kube
				.delete(&prepared.target, &uid, Duration::from_secs(60))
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
					{
						let v = json!(volume);
						if v["status"]["phase"] == "Pending"
							&& v["spec"]["volumeName"].is_null()
							&& v["metadata"]["deletionTimestamp"].is_null()
							&& v["metadata"]["annotations"]
								.get("pv.kubernetes.io/bind-completed")
								.is_none() && v["metadata"]["labels"]["aidash.run/task-layer"]
							== p["layer_id"] && v["metadata"]["labels"]["aidash.run/scratch-space"]
							== p["scratch_space_id"]
						{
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
