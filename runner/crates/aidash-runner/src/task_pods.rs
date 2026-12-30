//! Placement and lease fences for server-owned Task Pods.
//!
//! The Runner keeps no Task Pod or Task Layer state (ADR 0217). The server
//! sends the placement and capacity on every call; Kubernetes labels, the
//! object UIDs and the in-Pod placement file carry the rest.
mod bound;
mod layer;
mod lifecycle;
mod live;
mod observations;
mod reservation;
mod storage;
mod thread_wipe;
use crate::{
	Controller, ExecutionPodErrorCode as Code, Failure, Reply, bad, base_transfer,
	execution_pod::CLAIM_WAIT,
	journal::{read, save},
	kube_transport::{Exec, Outcome},
	refusal,
	refusal::unwritten,
	unavailable,
};
use aidash_runner_protocol::task::{PoolRequest, PoolResponse, TaskRequest};
use axum::http::StatusCode;
pub(crate) use bound::{Bound, Gate};
pub(crate) use live::{Placed, Volume};
pub(crate) use observations::{ObservationState, out_of_memory, unschedulable};
pub(crate) use reservation::{memory_bytes, reservation};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
	fs,
	path::{Path, PathBuf},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
pub(crate) use storage::StorageSample;
pub(crate) use thread_wipe::{pod_thread_clears, thread_clears};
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
fn stale_placement(p: &V, reason: &'static str) -> Failure {
	tracing::warn!(%reason, pod_id = %p["pod_id"].as_str().unwrap_or_default(),
		pod_generation = %p["pod_generation"], task_generation = %p["task_generation"],
		"stale_generation refused");
	stale()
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
	save(p, v).map_err(unwritten)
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
fn granted(p: &V, expires: u64) -> Reply<()> {
	let t = now();
	if expires <= t || expires > t + 31 {
		return Err(stale_placement(p, "invalid_lease"));
	}
	Ok(())
}
/// Refuse a request whose lease ended while it waited for a lock.
fn still_granted(p: &V, expires: i64) -> Reply<()> {
	if expires.unsigned_abs() <= now() {
		return Err(stale_placement(p, "lease_expired_while_waiting"));
	}
	Ok(())
}
/// Check the envelope of one typed Task call and return its placement.
fn accept<T>(task: Uuid, request: &TaskRequest<T>) -> Reply<V> {
	let p = serde_json::to_value(&request.placement).map_err(|_| bad())?;
	validate(&p, &task.to_string())?;
	granted(
		&p,
		u64::try_from(request.lease_expires_at).map_err(|_| bad())?,
	)?;
	Ok(p)
}
/// Let `fenced-exec` start operations in this generation until `expires`.
fn renew(folder: &Path, gen_id: u64, expires: u64) -> Reply<()> {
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
	async fn renew_lease(&self, p: &V, deadline: u64) -> Reply<()> {
		let _lock = self.task_lock.lock().await;
		renew(
			&self.task_folder(p)?,
			positive(&p["pod_generation"])?,
			deadline,
		)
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
		let claim_name = live::claim_name(&own);

		let _lock = self.execution_lock.lock().await;
		let pods = if settings.is_some() {
			self.pods_of(&pod_id).await?
		} else {
			self.every_pod_of(&pod_id).await?
		};
		let claim = self
			.kube
			.get_claim(&claim_name)
			.await
			.map_err(|_| unavailable())?;
		// A Task that claimed the Pod owns both, and a newer request goes first.
		if pods.iter().map(|pod| &pod.metadata).any(|meta| {
			live::label(meta, live::TASK_GENERATION).is_some()
				|| live::label(meta, live::SPACE) != Some(&space)
				|| live::generation(meta, live::POD_GENERATION).is_none_or(|held| held > generation)
		}) || claim
			.as_ref()
			.is_some_and(|claim| live::label(&claim.metadata, live::SPACE) != Some(&space))
			|| self.newer_journal(&placement)?
		{
			return Err(stale_placement(&placement, "warm_placement_replaced"));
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
				self.retire_warm_pods(warm, placement).await?;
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
		self.refuse_retired(&placement)?;
		if !self.admitted() {
			return Err(unavailable());
		}
		let (current, older): (Vec<V>, Vec<V>) = warm.into_iter().partition(|p| name(p) == own);
		if current.is_empty() && self.stop_recorded(&placement)? {
			return Err(stale_placement(&placement, "warm_generation_stopped"));
		}
		for p in older {
			let request = json!({"placement":p});
			self.execution_scope(&request)?.stop_pod(&request).await?;
		}
		let mut body = serde_json::to_value(settings).map_err(|_| bad())?;
		body["scratch_space_id"] = space.into();
		body["placement"] = placement;
		self.execution_scope(&body)?
			.ensure_pod(&body, &Volume::New)
			.await?;
		Ok(PoolResponse {
			accepted: true,
			retired: false,
		})
	}
	/// Delete the Warm Pods of one row, ended ones too, the requested generation even if
	/// only its journal is left, and wait for their Pod-owned ephemeral volumes to go.
	async fn retire_warm_pods(&self, mut warm: Vec<V>, requested: V) -> Reply<()> {
		let placement_layer = requested["layer_id"].clone();
		let requested_name = name(&requested);
		if !warm.iter().any(|p| name(p) == requested_name)
			&& self.task_journal(&requested)?.is_dir()
		{
			warm.push(requested);
		}
		let mut claims = vec![live::claim_name(&requested_name)];
		for p in warm {
			let pod_name = name(&p);
			let claim_name = live::claim_name(&pod_name);
			if !claims.contains(&claim_name) {
				claims.push(claim_name);
			}
			let request = json!({"placement":p});
			self.execution_scope(&request)?.stop_pod(&request).await?;
		}
		// Another Pod on the volume belongs to a Task that took the Layer over.
		if self
			.layer_mounted(&requested_name, id(&placement_layer)?)
			.await?
		{
			return Err(stale());
		}
		for claim_name in claims {
			if let Some(claim) = self
				.kube
				.get_claim(&claim_name)
				.await
				.map_err(|_| unavailable())?
			{
				let uid = claim
					.metadata
					.uid
					.filter(|uid| !uid.is_empty())
					.ok_or_else(unavailable)?;
				self.kube
					.delete_claim(&claim_name, &uid)
					.await
					.map_err(|_| unavailable())?;
				if !self.claim_gone(&claim_name, &uid, CLAIM_WAIT).await {
					return Err(unavailable());
				}
			}
		}
		Ok(())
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
		// Two commands of one Pod can end together and would both warn.
		let key = hex::encode(Sha256::digest(r["pod_uid"].as_str().unwrap_or(pod)));
		let Ok(lock) = self.session_lock(format!("fold:{key}")) else {
			return;
		};
		let _warning = lock.lock().await;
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
		let Some(mut paths) = outside_fold_paths(&found, kind, own, r["duty_thread_id"].as_str())
		else {
			return;
		};
		if paths.is_empty() {
			return;
		}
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

fn outside_fold_paths(
	found: &V,
	kind: &str,
	own: &str,
	duty_thread: Option<&str>,
) -> Option<Vec<String>> {
	let mut paths = vec![];
	for section in ["root", "threads", "duties"] {
		let list = found[section].as_array()?;
		if section == "threads" && kind == "duties" && duty_thread.is_none() {
			continue;
		}
		for entry in list.iter().take(4096) {
			let n = entry[0].as_str()?;
			if matches!(
				n,
				"node_modules" | "target" | ".venv" | "__pycache__" | "dist" | "build" | ".cache"
			) || section == "root" && matches!(n, "threads" | "duties" | "shared" | ".aidash")
				|| section == kind && n == own
				|| kind == "duties" && section == "threads" && duty_thread == Some(n)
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
	Some(paths)
}

#[cfg(test)]
mod fold_tests {
	use super::*;

	#[test]
	fn a_duty_warns_only_for_another_threads_directory() {
		let found = json!({
			"root": [["shared", true]],
			"duties": [["daily", true]],
			"threads": [["own", true], ["other", true]]
		});
		assert_eq!(
			outside_fold_paths(&found, "duties", "daily", Some("own")).unwrap(),
			["/work/threads/other/"]
		);
		assert!(
			outside_fold_paths(&found, "duties", "daily", None)
				.unwrap()
				.is_empty()
		);
	}
}
