//! Placement and lease fences for server-owned Task Pods.
//!
//! The Runner keeps no Task Pod or Task Layer state (ADR 0217). The server
//! sends the placement and capacity on every call; Kubernetes labels, the
//! object UIDs and the in-Pod placement file carry the rest.
mod layer;
mod live;
mod observations;
mod reservation;
mod storage;
use crate::{
	Controller, ExecutionPodErrorCode as Code, Failure, Reply, bad, base_transfer,
	journal::{read, save},
	kube_transport::{Exec, Outcome},
	refusal, unavailable,
};
use aidash_runner_protocol::task::{PoolRequest, PoolResponse};
use axum::{
	Json,
	body::Bytes,
	http::{StatusCode, request::Parts},
	response::{IntoResponse, Response},
};
pub(crate) use live::Placed;
pub(crate) use observations::ObservationState;
pub(crate) use reservation::{memory_bytes, reservation};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
	fs,
	path::{Path, PathBuf},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
pub(crate) use storage::StorageSample;
use uuid::Uuid;

fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs()
}
fn stale() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::StaleGeneration,
		"Task placement or lease is stale",
	)
}
fn id(v: &V) -> Reply<&str> {
	let s = v.as_str().ok_or_else(bad)?;
	if Uuid::parse_str(s).map_err(|_| bad())?.to_string() != s {
		return Err(bad());
	}
	Ok(s)
}
fn positive(v: &V) -> Reply<u64> {
	v.as_u64()
		.filter(|&n| n > 0 && n <= i64::MAX as u64)
		.ok_or_else(bad)
}
fn load(p: &Path) -> Reply<V> {
	match read(p) {
		Ok(v) => Ok(v),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(V::Null),
		Err(_) => Err(unavailable()),
	}
}
fn store(p: &Path, v: &V) -> Reply<()> {
	save(p, v).map_err(|_| unavailable())
}
fn allocation(p: &V) -> String {
	format!(
		"task-{}-{}",
		p["pod_id"].as_str().unwrap_or_default(),
		p["pod_generation"]
	)
}
fn name(p: &V) -> String {
	format!(
		"scratch-{}",
		&hex::encode(Sha256::digest(allocation(p)))[..48]
	)
}
fn validate(p: &V, task: &str) -> Reply<()> {
	if p["task_id"] != task || positive(&p["manifest_bytes"])? < 2 {
		return Err(bad());
	}
	for k in ["pod_id", "task_id", "scratch_space_id", "layer_id"] {
		id(&p[k])?;
	}
	for k in ["pod_generation", "task_generation"] {
		positive(&p[k])?;
	}
	base_transfer::digest(p["base_manifest"].as_str().ok_or_else(bad)?)?;
	if let Some(c) = p.get("capacity") {
		if c.as_object().is_none_or(|m| m.len() != 3) {
			return Err(bad());
		}
		for k in ["cpu_millis", "memory_bytes", "storage_bytes"] {
			positive(&c[k])?;
		}
	}
	for k in ["patch", "inherited"] {
		if let Some(v) = p.get(k) {
			id(&v["id"])?;
			base_transfer::digest(v["digest"].as_str().ok_or_else(bad)?)?;
			if v.as_object().is_none_or(|m| m.len() != 3) || positive(&v["manifest_bytes"])? < 2 {
				return Err(bad());
			}
		}
	}
	if p.as_object().ok_or_else(bad)?.keys().any(|s| {
		!matches!(
			s.as_str(),
			"pod_id"
				| "pod_generation"
				| "task_id" | "task_generation"
				| "layer_id" | "scratch_space_id"
				| "base_manifest"
				| "manifest_bytes"
				| "capacity" | "patch"
				| "inherited"
		)
	}) {
		return Err(bad());
	}
	Ok(())
}
/// A lease the server granted for this call: at most 30 seconds ahead.
fn granted(expires: u64) -> Reply<()> {
	let t = now();
	if expires <= t || expires > t + 31 {
		return Err(stale());
	}
	Ok(())
}
fn renew(folder: &Path, gen_id: u64, expires: u64) -> Reply<()> {
	granted(expires)?;
	let f = folder.join(format!("lease-{gen_id}.json"));
	let old = load(&f)?.as_u64().unwrap_or(0);
	if old < expires || old > now() + 31 {
		store(&f, &expires.into())?
	}
	Ok(())
}
impl Controller {
	fn task_folder(&self, p: &V) -> Reply<PathBuf> {
		Ok(self.root.join("task-pods").join(id(&p["pod_id"])?))
	}
	/// Fence one Task call by what Kubernetes holds, renew its exec lease, and
	/// leave in the request the placement its Pod runs with.
	pub(crate) async fn bind_task(&self, r: &mut V, task: &str, route: &str) -> Reply<()> {
		let p = r["placement"].clone();
		validate(&p, task)?;
		if r.get("inspect_only")
			.is_some_and(|v| route != "layer/checkpoint" || !v.is_boolean())
			|| r.get("snapshot")
				.is_some_and(|v| route == "layer/checkpoint" && !v.is_boolean())
			|| r.get("scratch_space_id")
				.is_some_and(|v| v != &p["scratch_space_id"])
			|| route == "pods/ensure"
				&& p["capacity"].is_object()
				&& r.get("capacity_bytes")
					.is_some_and(|v| v != &p["capacity"]["storage_bytes"])
		{
			return Err(bad());
		}
		let generation = positive(&p["pod_generation"])?;
		let deadline = positive(&r["lease_expires_at"])?;
		granted(deadline)?;
		self.refuse_retired(id(&p["pod_id"])?, generation)?;
		// These only store the chunks the server sends for a later call.
		if !matches!(route, "base/has" | "base/chunk" | "layer/prune-chunk") {
			let inspecting = r["inspect_only"] == true;
			r["placement"] = self.live_placement(&p, route, inspecting).await?;
		}
		let _lock = self.task_lock.lock().await;
		renew(&self.task_folder(&p)?, generation, deadline)
	}
	async fn live_placement(&self, p: &V, route: &str, inspecting: bool) -> Reply<V> {
		let own = name(p);
		let claim_name = live::claim_name(id(&p["layer_id"])?);
		let (pod, claim) = tokio::try_join!(self.kube.get(&own), self.kube.get_claim(&claim_name))
			.map_err(|_| unavailable())?;
		let effective = match &pod {
			Some(pod) => live::effective(pod, p, route)?,
			None => p.clone(),
		};
		if route == "pods/stop" {
			return Ok(effective);
		}
		if let Some(claim) = &claim {
			live::check_claim(p, claim)?;
		}
		let ensure = route == "pods/ensure";
		// These read or drop what the Runner copied, or check for users themselves.
		let offline = inspecting
			|| matches!(
				route,
				"files/clear-status"
					| "files/usage" | "layer/read"
					| "layer/manifest"
					| "layer/release"
					| "layer/prior" | "layer/prune"
			);
		if ensure || pod.is_none() && !offline {
			self.refuse_other_writers(p).await?;
		}
		if ensure {
			if pod.is_none() && self.stop_recorded(p)? {
				return Err(stale());
			}
			if let Some(claim) = &claim {
				self.label_claim(p, claim).await?;
			}
			if let Some(pod) = &pod
				&& live::placement(pod).as_ref() != Some(&effective)
			{
				self.claim_warm_pod(p, pod).await?;
			}
		}
		Ok(effective)
	}
	pub(crate) async fn pool(&self, request: PoolRequest) -> Reply<PoolResponse> {
		let (pod_id, generation, space, settings) = match request {
			PoolRequest::Warm {
				pod_id,
				generation,
				scratch_space_id,
				settings,
			} => (pod_id, generation, scratch_space_id, Some(settings)),
			PoolRequest::Retire {
				pod_id,
				generation,
				scratch_space_id,
			} => (pod_id, generation, scratch_space_id, None),
		};
		if generation == 0 || generation > i64::MAX as u64 {
			return Err(bad());
		}
		let (pod_id, space) = (pod_id.to_string(), space.to_string());
		let placement = json!({"pod_id":pod_id,"layer_id":pod_id,"scratch_space_id":space,"pod_generation":generation,"task_id":null,"task_generation":null,"manifest_bytes":2,"base_manifest":hex::encode(Sha256::digest(b"{}"))});
		let own = name(&placement);
		let claim_name = live::claim_name(&pod_id);

		let _lock = self.execution_lock.lock().await;
		let pods = self.pods_of(&pod_id).await?;
		let claim = self
			.kube
			.get_claim(&claim_name)
			.await
			.map_err(|_| unavailable())?;
		// A Task that claimed the Pod owns both, and a newer request goes first.
		if pods
			.iter()
			.map(|pod| &pod.metadata)
			.chain(claim.iter().map(|claim| &claim.metadata))
			.any(|meta| {
				live::label(meta, live::TASK_GENERATION).is_some()
					|| live::label(meta, live::SPACE) != Some(&space)
					|| live::generation(meta, live::POD_GENERATION)
						.is_none_or(|held| held > generation)
			}) {
			return Err(stale());
		}
		let warm = pods
			.iter()
			.map(|pod| {
				live::placement(pod)
					.filter(|p| pod.metadata.name.as_deref() == Some(&name(p)))
					.ok_or_else(stale)
			})
			.collect::<Reply<Vec<V>>>()?;

		let Some(settings) = settings else {
			if self.retired_generation(&pod_id)? < generation {
				self.retire_warm_pods(warm, placement, &claim_name).await?;
				self.pool_retired
					.lock()
					.map_err(|_| unavailable())?
					.insert(pod_id, generation);
			}
			return Ok(PoolResponse {
				accepted: false,
				retired: true,
			});
		};
		self.refuse_retired(&pod_id, generation)?;
		if !self.admitted() {
			return Err(unavailable());
		}
		let (current, older): (Vec<V>, Vec<V>) = warm.into_iter().partition(|p| name(p) == own);
		if current.is_empty() && self.stop_recorded(&placement)? {
			return Err(stale());
		}
		for p in older {
			let request = json!({"placement":p});
			self.execution_scope(&request)?.stop_pod(&request).await?;
		}
		if let Some(claim) = &claim {
			self.label_claim(&placement, claim).await?;
		}
		let mut body = serde_json::to_value(settings).map_err(|_| bad())?;
		body["scratch_space_id"] = space.into();
		body["placement"] = placement;
		self.execution_scope(&body)?.ensure_pod(&body).await?;
		Ok(PoolResponse {
			accepted: true,
			retired: false,
		})
	}
	/// Delete the live Warm Pods of one row, the requested generation even if
	/// only its journal is left, and the volume no Task claimed.
	async fn retire_warm_pods(
		&self,
		mut warm: Vec<V>,
		requested: V,
		claim_name: &str,
	) -> Reply<()> {
		if !warm.iter().any(|p| name(p) == name(&requested))
			&& self.task_journal(&requested)?.is_dir()
		{
			warm.push(requested);
		}
		for p in warm {
			let request = json!({"placement":p});
			self.execution_scope(&request)?.delete_pod(&request).await?;
		}
		let held = || async {
			self.kube
				.get_claim(claim_name)
				.await
				.map_err(|_| unavailable())
		};
		if let Some(claim) = held().await? {
			let uid = claim.metadata.uid.ok_or_else(unavailable)?;
			self.kube
				.delete_claim(claim_name, &uid)
				.await
				.map_err(|_| unavailable())?;
			if held().await?.is_some() {
				return Err(unavailable());
			}
		}
		Ok(())
	}

	pub(crate) async fn task(&self, parts: &Parts, body: Bytes) -> Reply<Response> {
		let path = parts.uri.path();
		let segments = path.split('/').collect::<Vec<_>>();
		if let ["", "v3", "spaces", space, "base", "blobs", digest] = segments.as_slice() {
			return self.tus(parts, body, space, digest).await;
		}
		if parts.method != "POST" {
			return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
		}
		let mut r: V = serde_json::from_slice(&body).map_err(|_| bad())?;
		let out = match path {
			"/v3/legacy-spaces/purge" if body.len() <= 512 => {
				id(&r["scratch_space_id"])?;
				self.delete_pod(&json!({"scratch_space_id":r["scratch_space_id"]}))
					.await?
			}
			_ => {
				let route = if let Some(t) = path.strip_prefix("/v3/tasks/") {
					let (task, route) = t.split_once('/').ok_or_else(bad)?;
					self.bind_task(&mut r, task, route).await?;
					route
				} else {
					let route = path.strip_prefix("/v2/").ok_or_else(bad)?;
					if route.starts_with("layer/") {
						let task = id(&r["placement"]["task_id"])?.to_owned();
						self.bind_task(&mut r, &task, route).await?;
					}
					route
				};
				match route {
					"base/has" | "base/chunk" | "layer/prune-chunk" => {
						let _lock = self.task_lock.lock().await;
						let space = r["placement"]
							.get("scratch_space_id")
							.unwrap_or(&r["scratch_space_id"]);
						let dir = base_transfer::staging(&self.root, id(space)?)?;
						let hash = base_transfer::digest(r["digest"].as_str().ok_or_else(bad)?)?;
						if route == "base/has" {
							dir.join(hash).is_file().into()
						} else {
							base_transfer::chunk(&dir, &r)?.into()
						}
					}
					_ if route.starts_with("layer/") => self.layer(&r, route).await?,
					_ => return Ok(StatusCode::NOT_FOUND.into_response()),
				}
			}
		};
		Ok(Json(out).into_response())
	}
}

impl Controller {
	pub(crate) async fn fold_notice(&self, r: &mut V) {
		use base64::{Engine, engine::general_purpose::STANDARD};
		let Some(cwd) = r["cwd"].as_str() else { return };
		let Some(pod) = r["pod"].as_str() else { return };
		let mut parts = cwd.split('/');
		let (Some(kind @ ("threads" | "duties")), Some(own)) = (parts.next(), parts.next()) else {
			return;
		};
		if matches!(own, "" | ".") {
			return;
		}
		let result = self
			.kube
			.exec(Exec {
				pod: pod.into(),
				container: "execution".into(),
				command: vec!["/opt/aidash/aidash-pod-helper".into(), "foldscope".into()],
				input: vec![],
				cap: 4 << 20,
				deadline: Duration::from_secs(5),
			})
			.await;
		if result.stdout.truncated
			|| !matches!(result.outcome,Outcome::Remote(status) if status.status.as_deref()==Some("Success"))
		{
			return;
		}
		let Ok(found) = serde_json::from_slice::<V>(&result.stdout.data) else {
			return;
		};
		let mut paths = vec![];
		for section in ["root", "threads", "duties"] {
			let Some(list) = found[section].as_array() else {
				return;
			};
			if section == "threads" && kind == "duties" {
				continue;
			}
			for entry in list.iter().take(4096) {
				let Some(n) = entry[0].as_str() else { return };
				if matches!(
					n,
					"node_modules"
						| "target" | ".venv"
						| "__pycache__" | "dist"
						| "build" | ".cache"
				) || section == "root"
					&& matches!(n, "threads" | "duties" | "shared" | ".aidash")
					|| section == kind && n == own
				{
					continue;
				}
				let prefix = if section == "root" {
					String::new()
				} else {
					format!("{section}/")
				};
				let suffix = if entry[1] == true { "/" } else { "" };
				paths.push(format!("/work/{prefix}{n}{suffix}"));
			}
		}
		if paths.is_empty() {
			return;
		}
		let key = hex::encode(Sha256::digest(r["pod_uid"].as_str().unwrap_or(pod)));
		let file = self.root.join("fold-warnings").join(key);
		let mut warned = load(&file)
			.ok()
			.and_then(|v| v.as_array().cloned())
			.unwrap_or_default();
		paths.retain(|p| !warned.iter().any(|v| v == p.as_str()));
		if paths.is_empty() {
			return;
		}
		let Ok(mut stdout) = STANDARD.decode(r["stdout"].as_str().unwrap_or("")) else {
			return;
		};
		if !stdout.is_empty() && !stdout.ends_with(b"\n") {
			stdout.push(b'\n')
		}
		for path in paths.iter().take(10) {
			let safe = path.replace(|c: char| c.is_ascii_control(), "?");
			stdout.extend_from_slice(format!("Not in the Fold Scope, so it will not survive this Task: {safe}. Move it into {kind}/{own}/ or /work/shared.\n").as_bytes());
			warned.push(path.clone().into());
		}
		if paths.len() > 10 {
			stdout.extend_from_slice(
				format!(
					"and {} more paths are not in the Fold Scope.\n",
					paths.len() - 10
				)
				.as_bytes(),
			)
		}
		let _ = store(&file, &V::Array(warned));
		r["stdout"] = STANDARD.encode(stdout).into();
	}
}
