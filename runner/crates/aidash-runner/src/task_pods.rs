//! Placement and lease fences for server-owned Task Pods.
//!
//! The Runner keeps no Task Pod or Task Layer state (ADR 0217). The server
//! sends the placement and capacity on every call; Kubernetes labels, the
//! object UIDs and the in-Pod placement file carry the rest.
mod bound;
mod layer;
mod lifecycle;
pub(crate) mod live;
mod observations;
mod reservation;
mod scratch;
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
pub(crate) use observations::{ObservationState, out_of_memory, terminal_reason, unschedulable};
pub(crate) use reservation::{base_reservation, memory_bytes, reservation};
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
/// How far ahead a lease can end: the 30 seconds that the server grants by its own clock, and 10 for
/// how far that clock can be ahead of the one here.
const MAX_LEASE_SECONDS_WITH_SKEW: u64 = 30 + 10;
/// A lease the server granted for this call, which arrives at `t`.
fn granted(p: &V, expires: u64, t: u64) -> Reply<()> {
	if expires <= t || expires > t + MAX_LEASE_SECONDS_WITH_SKEW {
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
		now(),
	)?;
	Ok(p)
}
/// Let `fenced-exec` start operations in this generation until `expires`.
fn renew(folder: &Path, gen_id: u64, expires: u64) -> Reply<()> {
	let f = folder.join(format!("lease-{gen_id}.json"));
	let old = load(&f)?.as_u64().unwrap_or(0);
	if old < expires || old > now() + MAX_LEASE_SECONDS_WITH_SKEW {
		store(&f, &expires.into())?
	}
	Ok(())
}
impl Controller {
	fn task_folder(&self, p: &V) -> Reply<PathBuf> {
		Ok(self.global_root.join("task-pods").join(id(&p["pod_id"])?))
	}
	/// A different Pod row can claim the same layer. Serialize writer checks
	/// with creation and deletion, always after taking the Pod lock.
	fn layer_lock(&self, p: &V) -> Reply<crate::controller::Lock> {
		self.session_lock(format!("layer:{}", id(&p["layer_id"])?))
	}

	/// Operations also renew outside the Pod lock. Keep the check and write
	/// atomic with suspension, independently of storage and base transfers.
	pub(crate) fn lease_lock(&self, p: &V) -> Reply<crate::controller::Lock> {
		self.session_lock(format!("lease:{}", id(&p["pod_id"])?))
	}

	pub(crate) async fn renew_lease(&self, p: &V, deadline: u64) -> Reply<()> {
		let _lock = self.lease_lock(p)?.lock_owned().await;
		self.require_running(p)?;
		if deadline <= now() {
			return Err(stale());
		}
		renew(
			&self.task_folder(p)?,
			positive(&p["pod_generation"])?,
			deadline,
		)
	}
	/// The previous generation's later grant must not extend this one.
	pub(crate) async fn replace_lease(&self, p: &V, deadline: u64) -> Reply<()> {
		let _lock = self.lease_lock(p)?.lock_owned().await;
		if deadline <= now() {
			return Err(stale());
		}
		let generation = positive(&p["pod_generation"])?;
		store(
			&self
				.task_folder(p)?
				.join(format!("lease-{generation}.json")),
			&json!(deadline),
		)
	}
	/// Re-verify live placement, non-suspended state, and the latest renewed
	/// lease after a potentially slow archive upload finishes (ADR 0295).
	pub(super) async fn confirm_live_restore(&self, p: &V) -> Reply<()> {
		self.live_placement(p).await?;
		let _lease = self.lease_lock(p)?.lock_owned().await;
		self.require_running(p)?;
		let generation = positive(&p["pod_generation"])?;
		let stored = load(
			&self
				.task_folder(p)?
				.join(format!("lease-{generation}.json")),
		)?
		.as_u64()
		.unwrap_or(0);
		if stored <= now() {
			return Err(stale_placement(p, "lease_expired_while_waiting"));
		}
		Ok(())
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

		let _lock = self.pod_lock(&pod_id)?.lock_owned().await;
		let _layer = self.layer_lock(&placement)?.lock_owned().await;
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
		let runtime = self.runtime(settings.runtime)?;
		runtime.admit(&settings.accelerators)?;
		let mut body = serde_json::to_value(settings).map_err(|_| bad())?;
		body["scratch_space_id"] = space.into();
		body["placement"] = placement;
		self.execution_scope(&body)?
			.ensure_pod(&body, &Volume::New, runtime.as_ref(), None)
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

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Arc;

	/// Regression: a server whose clock was two seconds ahead had every full lease refused.
	#[test]
	fn a_lease_by_a_clock_somewhat_ahead_is_taken_and_one_far_ahead_is_not() {
		let folder = tempfile::tempdir().unwrap();
		let log = folder.path().join("log");
		let _subscriber = tracing::subscriber::set_default(
			tracing_subscriber::fmt()
				.with_ansi(false)
				.with_writer(Arc::new(fs::File::create(&log).unwrap()))
				.finish(),
		);
		let placement = json!({"pod_id": Uuid::new_v4(), "pod_generation": 1});
		let t = 1_800_000_000;
		for ahead in [1, 30, 32, 35, 40] {
			assert!(granted(&placement, t + ahead, t).is_ok(), "{ahead}");
		}
		assert_eq!(fs::read_to_string(&log).unwrap(), "");
		for (refusals, expires) in (1..).zip([t + 41, t + 3600, t, t - 1]) {
			let refused = granted(&placement, expires, t).unwrap_err();
			assert_eq!(refused.code(), &Code::StaleGeneration);
			let log = fs::read_to_string(&log).unwrap();
			assert_eq!(log.matches("invalid_lease").count(), refusals, "{log}");
		}
	}

	/// Regression: such a lease was taken for a broken one, so an older call could shorten it.
	#[test]
	fn an_older_call_shortens_only_a_lease_that_is_too_far_ahead() {
		let folder = tempfile::tempdir().unwrap();
		let file = folder.path().join("lease-1.json");
		let t = now();
		for (stored, kept) in [(t + 35, t + 35), (t + 3600, t + 20)] {
			store(&file, &stored.into()).unwrap();
			renew(folder.path(), 1, t + 20).unwrap();
			assert_eq!(load(&file).unwrap(), json!(kept));
		}
	}
}
