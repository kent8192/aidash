//! Placement and lease fences for server-owned Task Pods.
mod layer;
mod reservation;
mod storage;
use crate::{
	Controller, ExecutionPodErrorCode as Code, Failure, Reply, bad, base_transfer,
	journal::{read, save},
	kube_transport::{Exec, Outcome},
	refusal, unavailable,
};
use axum::{
	Json,
	body::Bytes,
	http::{StatusCode, request::Parts},
	response::{IntoResponse, Response},
};
pub(crate) use reservation::{memory_bytes, reservation};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
	collections::{HashMap, HashSet},
	fs,
	path::{Path, PathBuf},
	sync::{Arc, Mutex},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;
use uuid::Uuid;

const OBSERVATION_EVENT_LIMIT: usize = 10_000;
const BASE_UPDATE_GRACE_SECONDS: i64 = 86_400;
const OBSERVATION_LEASE_SECONDS: u64 = 30;
/// How long one start may hold the lock that lease renewals need.
const OWNER_TIMEOUT: Duration = Duration::from_secs(20);

/// The Layer and the end signal of every read in progress, by read.
pub(crate) type LayerReads = Arc<Mutex<HashMap<Uuid, (String, oneshot::Sender<()>)>>>;

/// Which recorded owner lets a request act on a Layer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
	/// The request's own placement, which it recorded when it was bound.
	Recorded,
	/// Any owner that the request may replace. A volume is released or pruned
	/// after its Pod ended, and such a request records no placement.
	Offline,
}

pub(crate) struct ObservationState {
	boot: Uuid,
	sequence: u64,
	events: Vec<(u64, V)>,
	ended_uids: HashSet<String>,
	tracked_pods: HashMap<String, V>,
}

impl ObservationState {
	pub(crate) fn new() -> Self {
		Self {
			boot: Uuid::new_v4(),
			sequence: 0,
			events: Vec::new(),
			ended_uids: HashSet::new(),
			tracked_pods: HashMap::new(),
		}
	}

	fn emit(&mut self, event: V) {
		self.sequence += 1;
		self.events.push((self.sequence, event));
		if self.events.len() > OBSERVATION_EVENT_LIMIT {
			let drop_n = self.events.len() - OBSERVATION_EVENT_LIMIT;
			self.events.drain(..drop_n);
		}
	}
}

fn rfc3339_utc(secs: i64) -> String {
	chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
		.unwrap_or_default()
		.format("%Y-%m-%dT%H:%M:%SZ")
		.to_string()
}

fn extract_sha256_digest(raw: &str) -> Option<String> {
	let cleaned = raw
		.strip_prefix("containerd://")
		.or_else(|| raw.strip_prefix("docker-pullable://"))
		.or_else(|| raw.strip_prefix("docker://"))
		.unwrap_or(raw);
	let candidate = cleaned.rsplit('@').next().unwrap_or("");
	let hex_part = candidate.strip_prefix("sha256:")?;
	if hex_part.len() == 64
		&& hex_part
			.bytes()
			.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
	{
		Some(candidate.to_owned())
	} else {
		None
	}
}

fn pod_ended(v: &V) -> bool {
	if matches!(v["status"]["phase"].as_str(), Some("Failed" | "Succeeded")) {
		return true;
	}
	v["status"]["containerStatuses"]
		.as_array()
		.into_iter()
		.flatten()
		.any(|c| c["name"] == "execution" && !c["state"]["terminated"].is_null())
}

fn pod_end_reason(v: &V, recorded_stop: Option<&str>) -> &'static str {
	let mut evicted = v["status"]["reason"].as_str() == Some("Evicted");
	for key in ["initContainerStatuses", "containerStatuses"] {
		for c in v["status"][key].as_array().into_iter().flatten() {
			let reason = c["state"]["terminated"]["reason"].as_str();
			if reason == Some("OOMKilled") && c["name"] == "execution" {
				return "oom";
			}
			if matches!(reason, Some("OOMKilled" | "Evicted")) {
				evicted = true;
			}
		}
	}
	if evicted {
		return "evicted";
	}
	match recorded_stop {
		Some("pod_oom") => "oom",
		Some("pod_evicted") => "evicted",
		Some("pod_lost" | "startup_failed") => "lost",
		Some(_) => "stopped",
		None => "lost",
	}
}

fn parse_pod_identity(v: &V) -> Option<(String, u64, Option<String>, Option<u64>)> {
	let labels = v["metadata"]["labels"].as_object()?;
	if labels.get("aidash.run/admission").and_then(V::as_str) == Some("true") {
		return None;
	}
	let placement_ann = v["metadata"]["annotations"]["aidash.run/task-placement"]
		.as_str()
		.and_then(|s| serde_json::from_str::<V>(s).ok());
	let pod_id = labels
		.get("aidash.run/pod")
		.and_then(V::as_str)
		.or_else(|| placement_ann.as_ref().and_then(|p| p["pod_id"].as_str()))
		.filter(|s| Uuid::parse_str(s).is_ok_and(|u| u.to_string() == *s))?
		.to_owned();
	let pod_generation = labels
		.get("aidash.run/pod-generation")
		.and_then(V::as_str)
		.and_then(|s| s.parse::<u64>().ok())
		.or_else(|| {
			placement_ann
				.as_ref()
				.and_then(|p| p["pod_generation"].as_u64())
		})
		.filter(|&n| n >= 1 && n <= i64::MAX as u64)?;
	let layer = labels
		.get("aidash.run/task-layer")
		.and_then(V::as_str)
		.or_else(|| placement_ann.as_ref().and_then(|p| p["layer_id"].as_str()))
		.filter(|s| Uuid::parse_str(s).is_ok_and(|u| u.to_string() == *s))?
		.to_owned();
	let task_generation = labels
		.get("aidash.run/task-generation")
		.and_then(V::as_str)
		.and_then(|s| s.parse::<u64>().ok())
		.or_else(|| {
			placement_ann
				.as_ref()
				.and_then(|p| p["task_generation"].as_u64())
		})
		.filter(|&n| n >= 1 && n <= i64::MAX as u64);
	let task_layer_id = task_generation.map(|_| layer);
	Some((pod_id, pod_generation, task_layer_id, task_generation))
}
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
fn renew(folder: &Path, gen_id: u64, expires: u64) -> Reply<()> {
	let t = now();
	if expires <= t || expires > t + 31 {
		return Err(stale());
	}
	let f = folder.join(format!("lease-{gen_id}.json"));
	let old = load(&f)?.as_u64().unwrap_or(0);
	if old < expires || old > t + 31 {
		store(&f, &expires.into())?
	}
	Ok(())
}
impl Controller {
	fn task_folder(&self, p: &V) -> Reply<PathBuf> {
		Ok(self.root.join("task-pods").join(id(&p["pod_id"])?))
	}
	pub(crate) async fn bind_task(&self, r: &V, task: &str, route: &str) -> Reply<()> {
		let p = &r["placement"];
		validate(p, task)?;
		if r.get("inspect_only")
			.is_some_and(|v| route != "layer/checkpoint" || !v.is_boolean())
			|| r.get("snapshot")
				.is_some_and(|v| route == "layer/checkpoint" && !v.is_boolean())
		{
			return Err(bad());
		}
		if r.get("scratch_space_id")
			.is_some_and(|v| v != &p["scratch_space_id"])
		{
			return Err(bad());
		}
		let _lock = self.task_lock.lock().await;
		let dir = self.task_folder(p)?;
		let marker = dir.join("placement.json");
		let old = load(&marker)?;
		let generation = positive(&p["pod_generation"])?;
		if load(&dir.join("retired.json"))?
			.as_u64()
			.unwrap_or_default()
			>= generation
		{
			return Err(stale());
		}
		let deadline = positive(&r["lease_expires_at"])?;
		let t = now();
		if deadline <= t || deadline > t + 31 {
			return Err(stale());
		}
		if !old.is_null() && old["capacity"].is_object() && p["capacity"].is_object() {
			let mut updated = old.clone();
			let wanted = positive(&p["capacity"]["storage_bytes"])?;
			updated["capacity"]["storage_bytes"] = wanted.into();
			if updated == *p {
				let record = dir.join(allocation(p)).join("storage.json");
				let current = load(&record)?
					.as_u64()
					.unwrap_or(positive(&old["capacity"]["storage_bytes"])?);
				if wanted < current || wanted > current && route != "pods/ensure" {
					return Err(stale());
				}
				if route == "pods/ensure"
					&& (r
						.get("capacity_bytes")
						.is_some_and(|v| v.as_u64() != Some(wanted))
						|| wanted > current && r.get("capacity_bytes").is_none())
				{
					return Err(bad());
				}
				if wanted > current {
					store(&record, &wanted.into())?
				}
				return renew(&dir, generation, deadline);
			}
		}
		let adoption = matches!(
			route,
			"pods/ensure"
				| "pods/delete"
				| "runs/stop"
				| "runs/stop_sessions"
				| "layer/checkpoint"
				| "layer/quiesce"
		) && r["inspect_only"] != true;
		let offline =
			matches!(
				route,
				"layer/read"
					| "layer/manifest"
					| "layer/release"
					| "layer/prune" | "layer/prune-chunk"
					| "layer/prior" | "files/clear-status"
					| "files/usage" | "base/has"
					| "base/chunk"
			) || r["inspect_only"] == true;
		if old != *p {
			if !adoption && !offline {
				return Err(stale());
			}
			if !old.is_null() {
				let pool = old["task_id"].is_null() && old["pod_generation"] == p["pod_generation"];
				let owner = json!({"fence":{"task_id":task,"task_generation":p["task_generation"],"pod_id":p["pod_id"],"pod_generation":generation},"layer_id":p["layer_id"],"scratch_space_id":p["scratch_space_id"],"expires_at":deadline});
				let successor = generation > positive(&old["pod_generation"])?
					&& positive(&p["task_generation"])?
						> old["task_generation"].as_u64().unwrap_or(0)
					&& (old["task_id"] == task
						|| old["task_id"].is_null()
						|| r["confirmed_layer_owner"] == owner);
				if ["scratch_space_id", "layer_id", "pod_id"]
					.iter()
					.any(|&k| p[k] != old[k])
					|| !(pool || successor)
				{
					return Err(stale());
				}
				if adoption
					&& !pool && self
					.kube
					.get(&name(&old))
					.await
					.map_err(|_| unavailable())?
					.is_some()
				{
					return Err(stale());
				}
			}
			if adoption {
				renew(&dir, generation, deadline)?;
				store(&marker, p)?;
				// The new owner may write to the volume from now on.
				let layer = id(&p["layer_id"])?;
				self.layer_reads
					.lock()
					.map_err(|_| unavailable())?
					.retain(|_, (read, _)| read.as_str() != layer);
				return Ok(());
			}
		}
		renew(&dir, generation, deadline)
	}
	/// Run `start` while the request owns its Layer. `bind_task` records a new
	/// owner under the same lock, so no other generation can bind between the
	/// check and the start of a Pod, a read or a deletion. Every step that acts
	/// on a Layer after a wait starts here; the long work that follows does not
	/// hold the lock, because every lease renewal waits for it. A slow
	/// Kubernetes API gives up for the same reason.
	pub(crate) async fn while_owner<T>(
		&self,
		b: &V,
		owner: Owner,
		start: impl Future<Output = Reply<T>>,
	) -> Reply<T> {
		self.while_owner_or(b, owner, unavailable, start).await
	}
	/// `while_owner` with its own answer for a start that took too long. A caller
	/// whose start may have taken effect without an answer says so.
	pub(crate) async fn while_owner_or<T>(
		&self,
		b: &V,
		owner: Owner,
		late: fn() -> Failure,
		start: impl Future<Output = Reply<T>>,
	) -> Reply<T> {
		let _lock = if b["placement"].is_null() {
			None
		} else {
			Some(self.task_lock.lock().await)
		};
		tokio::time::timeout(OWNER_TIMEOUT, async {
			self.check_owner(b, owner)?;
			start.await
		})
		.await
		.unwrap_or_else(|_| Err(late()))
	}
	/// Refuse a request whose owner, generation or lease ended. The caller holds
	/// `task_lock`, which keeps the owner but not the lease: a step that follows a
	/// slow read under the lock checks again. A grown volume does not change the
	/// owner, and its size is recorded apart from the placement.
	pub(crate) fn check_owner(&self, b: &V, owner: Owner) -> Reply<()> {
		if b["placement"].is_null() {
			return Ok(());
		}
		let mut wanted = b["placement"].clone();
		let dir = self
			.global_root
			.join("task-pods")
			.join(id(&wanted["pod_id"])?);
		let generation = positive(&wanted["pod_generation"])?;
		let mut current = load(&dir.join("placement.json"))?;
		for p in [&mut wanted, &mut current] {
			if let Some(capacity) = p.get_mut("capacity").and_then(V::as_object_mut) {
				capacity.remove("storage_bytes");
			}
		}
		let recorded = current["pod_generation"].as_u64();
		// The same owners that `bind_task` lets this request follow.
		let replaceable = current.is_null()
			|| recorded.is_some_and(|last| last < generation)
			|| recorded == Some(generation) && current["task_id"].is_null();
		if current != wanted && !(owner == Owner::Offline && replaceable)
			|| load(&dir.join("retired.json"))?
				.as_u64()
				.is_some_and(|last| last >= generation)
			|| owner == Owner::Recorded
				&& !load(&dir.join(allocation(&wanted)).join("retire.json"))?.is_null()
		{
			return Err(stale());
		}
		// A Warm Pod has no Task and no lease.
		if !wanted["task_id"].is_null() {
			self.open_lease(b)?;
		}
		Ok(())
	}
	/// The deadline of the placement's lease; an ended lease is refused.
	fn open_lease(&self, b: &V) -> Reply<u64> {
		let p = &b["placement"];
		let file = self
			.global_root
			.join("task-pods")
			.join(id(&p["pod_id"])?)
			.join(format!("lease-{}.json", positive(&p["pod_generation"])?));
		load(&file)?
			.as_u64()
			.filter(|&end| end > now())
			.ok_or_else(stale)
	}
	/// Recheck the owner right before a receipt says that it holds the Pod: the
	/// server may have retired the generation while the Pod was examined.
	pub(crate) async fn confirm_allocation(&self, b: &V) -> Reply<()> {
		self.while_owner(b, Owner::Recorded, async { Ok(()) }).await
	}
	fn placements(&self) -> Reply<Vec<(PathBuf, V)>> {
		let dir = self.root.join("task-pods");
		if !dir.exists() {
			return Ok(vec![]);
		}
		let mut out = vec![];
		for f in fs::read_dir(dir).map_err(|_| unavailable())? {
			let path = f.map_err(|_| unavailable())?.path();
			if !path.is_dir() {
				continue;
			}
			let p = load(&path.join("placement.json"))?;
			if !p.is_null() && self.task_folder(&p)? == path {
				out.push((path, p))
			}
		}
		Ok(out)
	}
	fn capacity_metrics(&self) -> Reply<V> {
		let mut m = json!({"unavailable":{},"oldest_seconds":{},"crashes_last_hour":{},"max_crashes_last_hour":0,"sampled":0,"over_memory":0,"orphans_deleted":0});
		let t = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default()
			.as_secs_f64();
		m["orphans_deleted"] = load(&self.root.join("task-pods/orphans-deleted.json"))?
			.as_u64()
			.unwrap_or(0)
			.into();
		let mut roots = vec![self.root.join("execution-v2-spaces")];
		for (dir, p) in self.placements()? {
			let journal = dir.join(allocation(&p));
			roots.push(journal.join("execution-v2-spaces"));
			let state = load(
				&journal
					.join("execution-v2-spaces")
					.join(format!("{}.json", name(&p))),
			)?;
			let sample = load(&journal.join("samples.json"))?;
			if state["pod_uid"] != sample["pod_uid"]
				|| sample["pod_uid"].is_null()
				|| !state["stopped_at"].is_null()
			{
				continue;
			}
			if let Some(row) = sample["rows"].as_array().and_then(|a| a.last())
				&& row[0]
					.as_f64()
					.is_some_and(|at| (0.0..=15.0).contains(&(t - at)))
				&& let Some(mem) = row[1].as_u64()
			{
				m["sampled"] = (m["sampled"].as_u64().unwrap() + 1).into();
				if p["capacity"]["memory_bytes"]
					.as_u64()
					.is_some_and(|limit| u128::from(mem) * 5 >= u128::from(limit) * 4)
				{
					m["over_memory"] = (m["over_memory"].as_u64().unwrap() + 1).into()
				}
			}
		}
		for dir in roots {
			if !dir.is_dir() {
				continue;
			}
			for entry in fs::read_dir(dir).map_err(|_| unavailable())? {
				let file = entry.map_err(|_| unavailable())?.path();
				if file.extension().is_none_or(|s| s != "json") {
					continue;
				}
				let state = load(&file)?;
				let problem = &state["startup_problem"];
				if let Some(cause) = problem["cause"].as_str() {
					m["unavailable"][cause] =
						(m["unavailable"][cause].as_u64().unwrap_or(0) + 1).into();
					let age = t - problem["since"].as_f64().unwrap_or(t);
					m["oldest_seconds"][cause] = age
						.max(m["oldest_seconds"][cause].as_f64().unwrap_or(0.))
						.into();
				}
				let mut recent = 0u64;
				for crash in state["pod_crashes"].as_array().into_iter().flatten() {
					if crash["at"].as_f64().is_some_and(|at| at >= t - 3600.)
						&& let Some(cause) = crash["cause"].as_str()
					{
						recent += 1;
						m["crashes_last_hour"][cause] =
							(m["crashes_last_hour"][cause].as_u64().unwrap_or(0) + 1).into();
					}
				}
				m["max_crashes_last_hour"] = recent
					.max(m["max_crashes_last_hour"].as_u64().unwrap())
					.into();
			}
		}
		Ok(m)
	}
	async fn observe_tasks(&self, metrics: bool) -> Reply<V> {
		let mut rows = vec![];
		if metrics {
			return self.capacity_metrics();
		}
		for (dir, p) in self.placements()? {
			let pod = self.kube.get(&name(&p)).await.map_err(|_| unavailable())?;
			let journal = dir.join(allocation(&p));
			let stopped = load(&journal.join("stopped.json"))?;
			let retired = load(&journal.join("retire.json"))?;
			let mut row =
				json!({"pod_id":p["pod_id"],"generation":p["pod_generation"],"ready":false});
			if let Some(live) = &pod {
				let v = json!(live);
				if !matches!(v["status"]["phase"].as_str(), Some("Running" | "Pending"))
					|| !v["metadata"]["deletionTimestamp"].is_null()
				{
					continue;
				}
				if let Some(q) = reservation::resources(&v["spec"]["resources"]["requests"]) {
					row["reservation"] = json!({"cpu_millis":q.0,"memory_bytes":q.1})
				}
				for c in v["status"]["conditions"].as_array().into_iter().flatten() {
					match (
						c["type"].as_str(),
						c["status"].as_str(),
						c["reason"].as_str(),
					) {
						(Some("Ready"), Some("True"), _) => row["ready"] = true.into(),
						(Some("PodScheduled"), Some("False"), Some("Unschedulable")) => {
							row["capacity"] = "unschedulable".into()
						}
						(Some("PodResizePending"), Some("True"), Some("Deferred")) => {
							row["capacity"] = "resize_deferred".into()
						}
						_ => {}
					}
				}
			}
			if !retired.is_null() || !stopped.is_null() {
				row["ready"] = false.into();
				row["ended"] = match retired["reason"].as_str().or(stopped["reason"].as_str()) {
					Some("startup_failed") => "startup_failed",
					Some("pod_oom" | "pod_evicted" | "pod_lost") => "lost",
					_ => "stopped",
				}
				.into();
				if pod.is_none() {
					row["gone"] = true.into()
				}
			} else if pod.is_none() {
				continue;
			}
			rows.push(row)
		}

		Ok(
			json!({"observed_at":now(),"pods":rows,"warm_pool_size":self.config["warm_pool_size"].as_u64().unwrap_or(2)}),
		)
	}
	async fn confirm_leases(&self, r: &V) -> Reply<V> {
		let _lock = self.task_lock.lock().await;
		for row in r["pods"].as_array().ok_or_else(bad)? {
			renew(
				&self.task_folder(row)?,
				positive(&row["generation"])?,
				positive(&r["expires_at"])?,
			)?;
		}
		for row in r
			.get("retire")
			.map(|v| v.as_array().ok_or_else(bad))
			.transpose()?
			.into_iter()
			.flatten()
		{
			let dir = self.task_folder(row)?;
			let p = load(&dir.join("placement.json"))?;
			let generation = positive(&row["generation"])?;
			if p["pod_generation"] == generation && p["pod_id"] == row["pod_id"] {
				let j = dir.join(allocation(&p));
				let state = load(
					&j.join("execution-v2-spaces")
						.join(format!("{}.json", name(&p))),
				)?;
				if let Some(uid) = state["pod_uid"]
					.as_str()
					.map(String::from)
					.or_else(|| fs::read_to_string(j.join("incarnation")).ok())
				{
					store(
						&j.join("retire.json"),
						&json!({"uid":uid,"generation":generation,"reason":"pod_lost"}),
					)?;
				}
				store(&dir.join(format!("lease-{generation}.json")), &0.into())?;
			}
		}
		Ok(json!({"confirmed":true}))
	}
	async fn pool(&self, r: &V) -> Reply<V> {
		let _lock = self.execution_lock.lock().await;
		// A Task that takes this Warm Pod writes the same marker.
		let marking = self.task_lock.lock().await;
		let dir = self.task_folder(r)?;
		let generation = positive(&r["generation"])?;
		let space = id(&r["scratch_space_id"])?;
		let marker = dir.join("placement.json");
		let tombstone = dir.join("retired.json");
		let last = load(&tombstone)?.as_u64().unwrap_or(0);
		let old = load(&marker)?;
		if !old.is_null()
			&& (!old["task_id"].is_null()
				|| old["scratch_space_id"] != space
				|| positive(&old["pod_generation"])? > generation)
		{
			return Err(stale());
		}
		if r["action"] == "retire" {
			// A marker that is left shows a retirement that did not finish.
			if last >= generation && old.is_null() {
				return Ok(json!({"retired":true}));
			}
			// No Task can take this generation from here on, and a restart
			// continues its removal.
			if last < generation {
				store(&tombstone, &generation.into())?;
			}
			drop(marking);
			if !old.is_null() {
				self.execution_scope(&json!({"placement":old}))?
					.delete_pod(&json!({"placement":old,"scratch_space_id":space}))
					.await?;
			}
			// A later generation may have bound once the Pod was gone.
			let _marking = self.task_lock.lock().await;
			if !old.is_null() && load(&marker)? == old {
				fs::remove_file(marker).map_err(|_| unavailable())?;
			}
			return Ok(json!({"retired":true}));
		}
		if r["action"] != "warm" || !r["settings"].is_object() {
			return Err(bad());
		}
		if last >= generation {
			return Err(stale());
		}
		if !self.admitted() {
			return Err(unavailable());
		}
		let mut body = r["settings"].clone();
		body["scratch_space_id"] = space.into();
		body["placement"] = json!({"pod_id":r["pod_id"],"layer_id":r["pod_id"],"scratch_space_id":space,"pod_generation":generation,"task_id":null,"task_generation":null,"manifest_bytes":2,"base_manifest":hex::encode(Sha256::digest(b"{}"))});
		store(&marker, &body["placement"])?;
		drop(marking);
		self.execution_scope(&body)?.ensure_pod(&body).await?;
		Ok(json!({"accepted":true}))
	}
	async fn task_pod_observations(&self, req_boot: Option<Uuid>, req_after: u64) -> Reply<V> {
		let observed_at = now() as i64;
		let observed_rfc = rfc3339_utc(observed_at);
		let pods = self
			.kube
			.list("aidash.run/task-layer")
			.await
			.map_err(|_| unavailable())?;
		let claims = self
			.kube
			.list_claims("aidash.run/task-layer")
			.await
			.map_err(|_| unavailable())?;
		let nodes = self.kube.list_nodes().await.unwrap_or_default();

		let mut claims_by_name: HashMap<String, V> = HashMap::new();
		let mut volumes = Vec::new();
		for claim in claims {
			let cv = json!(claim);
			if cv["metadata"]["labels"]["aidash.run/admission"].as_str() == Some("true") {
				continue;
			}
			if let Some(cname) = cv["metadata"]["name"].as_str() {
				claims_by_name.insert(cname.to_owned(), cv.clone());
			}
			if let (Some(layer), Some(uid)) = (
				cv["metadata"]["labels"]["aidash.run/task-layer"]
					.as_str()
					.filter(|s| Uuid::parse_str(s).is_ok_and(|u| u.to_string() == *s)),
				cv["metadata"]["uid"].as_str(),
			) {
				let bytes = cv["status"]["capacity"]["storage"]
					.as_str()
					.and_then(memory_bytes);
				volumes.push(json!({
					"task_layer_id": layer,
					"claim_uid": uid,
					"bytes": bytes,
				}));
			}
		}

		let mut node_rows = Vec::new();
		for node in nodes {
			if let Some(nname) = node["metadata"]["name"].as_str() {
				node_rows.push(json!({
					"name": nname,
					"uid": node["metadata"]["uid"],
					"boot_id": node["status"]["nodeInfo"]["bootID"],
				}));
			}
		}

		let mut snapshot_pods = Vec::new();
		let mut live_uids = HashSet::new();
		let mut newly_ended: Vec<(String, V, &'static str)> = Vec::new();
		let mut tracked_updates: Vec<(String, V)> = Vec::new();

		for pod in pods {
			let v = json!(pod);
			let Some((pod_id, pod_generation, task_layer_id, task_generation)) =
				parse_pod_identity(&v)
			else {
				continue;
			};
			let Some(uid) = v["metadata"]["uid"].as_str().map(str::to_owned) else {
				continue;
			};
			let pod_name = v["metadata"]["name"]
				.as_str()
				.unwrap_or_default()
				.to_owned();
			let dir = self.root.join("task-pods").join(&pod_id);
			let alloc = format!("task-{pod_id}-{pod_generation}");
			let journal = dir.join(&alloc);
			let stopped_rec = load(&journal.join("stopped.json"))?;
			let retired_rec = load(&journal.join("retire.json"))?;
			let recorded_stop = retired_rec["reason"]
				.as_str()
				.or_else(|| stopped_rec["reason"].as_str());
			let ids = json!({
				"pod_id": pod_id,
				"pod_generation": pod_generation,
				"task_layer_id": task_layer_id,
				"task_generation": task_generation,
			});

			if pod_ended(&v) {
				let reason = pod_end_reason(&v, recorded_stop);
				newly_ended.push((uid, ids, reason));
				continue;
			}

			live_uids.insert(uid.clone());
			tracked_updates.push((uid.clone(), ids));

			let deleting = !v["metadata"]["deletionTimestamp"].is_null();
			let cond_ready = v["status"]["conditions"]
				.as_array()
				.into_iter()
				.flatten()
				.any(|c| c["type"] == "Ready" && c["status"] == "True");
			let pool_ready =
				v["metadata"]["annotations"]["aidash.run/pool-ready"].as_str() == Some(&uid);
			let mut ready = if task_generation.is_none() {
				(pool_ready || cond_ready) && !deleting
			} else {
				cond_ready && !deleting
			};

			let mut capacity = V::Null;
			for c in v["status"]["conditions"].as_array().into_iter().flatten() {
				match (
					c["type"].as_str(),
					c["status"].as_str(),
					c["reason"].as_str(),
				) {
					(Some("PodScheduled"), Some("False"), Some("Unschedulable")) => {
						capacity = json!("unschedulable");
					}
					(Some("PodResizePending"), Some("True"), Some("Deferred")) => {
						capacity = json!("resize_deferred");
					}
					_ => {}
				}
			}
			let reservation = reservation::resources(&v["spec"]["resources"]["requests"])
				.map(|(cpu, mem)| json!({"cpu_millis": cpu, "memory_bytes": mem}))
				.unwrap_or(V::Null);

			let claim_uid = v["spec"]["volumes"]
				.as_array()
				.into_iter()
				.flatten()
				.find(|vol| vol["name"] == "scratch")
				.and_then(|vol| vol["persistentVolumeClaim"]["claimName"].as_str())
				.and_then(|cname| claims_by_name.get(cname))
				.and_then(|c| c["metadata"]["uid"].as_str())
				.map(str::to_owned);

			let base =
				self.build_base_observation(&v, &uid, &pod_name, &journal, ready, observed_at)?;
			if let Some(ref b) = base
				&& b["compatible"] == false
			{
				ready = false;
			}

			// Renew the exec lease for every live Pod reported to the server (#1731).
			if dir.is_dir() {
				let _ = renew(
					&dir,
					pod_generation,
					(observed_at as u64).saturating_add(OBSERVATION_LEASE_SECONDS),
				);
			}

			let mut row = json!({
				"pod_id": pod_id,
				"task_layer_id": task_layer_id,
				"pod_generation": pod_generation,
				"task_generation": task_generation,
				"uid": uid,
				"node": v["spec"]["nodeName"],
				"ready": ready,
				"claim_uid": claim_uid,
				"reservation": reservation,
				"capacity": capacity,
			});
			if let Some(b) = base {
				row["base"] = b;
			}
			snapshot_pods.push(row);
		}

		let (boot, next, events) = {
			let mut state = self.observations.lock().map_err(|_| unavailable())?;
			for (uid, ids) in tracked_updates {
				state.tracked_pods.insert(uid, ids);
			}
			let disappeared: Vec<(String, V)> = state
				.tracked_pods
				.keys()
				.filter(|uid| !live_uids.contains(*uid))
				.cloned()
				.collect::<Vec<_>>()
				.into_iter()
				.filter_map(|uid| state.tracked_pods.remove(&uid).map(|ids| (uid, ids)))
				.collect();
			for (uid, ids) in disappeared {
				if state.ended_uids.insert(uid.clone()) {
					let pid = ids["pod_id"].as_str().unwrap_or_default();
					let pgen = ids["pod_generation"].as_u64().unwrap_or(0);
					let journal = self
						.root
						.join("task-pods")
						.join(pid)
						.join(format!("task-{pid}-{pgen}"));
					let retired_rec = load(&journal.join("retire.json")).unwrap_or(V::Null);
					let stopped_rec = load(&journal.join("stopped.json")).unwrap_or(V::Null);
					let reason = match retired_rec["reason"]
						.as_str()
						.or_else(|| stopped_rec["reason"].as_str())
					{
						Some("pod_oom") => "oom",
						Some("pod_evicted") => "evicted",
						Some("pod_lost" | "startup_failed") => "lost",
						Some(_) => "stopped",
						None => "lost",
					};
					state.emit(json!({
						"pod_id": ids["pod_id"],
						"task_layer_id": ids["task_layer_id"],
						"pod_generation": ids["pod_generation"],
						"task_generation": ids["task_generation"],
						"observed_at": observed_rfc,
						"kind": "pod_gone",
						"uid": uid,
						"reason": reason,
					}));
				}
			}
			for (uid, ids, reason) in newly_ended {
				state.tracked_pods.remove(&uid);
				if state.ended_uids.insert(uid.clone()) {
					state.emit(json!({
						"pod_id": ids["pod_id"],
						"task_layer_id": ids["task_layer_id"],
						"pod_generation": ids["pod_generation"],
						"task_generation": ids["task_generation"],
						"observed_at": observed_rfc,
						"kind": "pod_gone",
						"uid": uid,
						"reason": reason,
					}));
				}
			}
			let cursor = if req_boot == Some(state.boot) {
				req_after
			} else {
				0
			};
			let out_events: Vec<V> = state
				.events
				.iter()
				.filter(|(seq, _)| *seq > cursor)
				.map(|(_, ev)| ev.clone())
				.collect();
			(state.boot, state.sequence, out_events)
		};

		let warm_pool_size = self.config["warm_pool_size"]
			.as_u64()
			.unwrap_or(2)
			.min(u8::MAX as u64);
		Ok(json!({
			"boot": boot,
			"next": next,
			"observed_at": observed_at,
			"settled_at": observed_at,
			"complete": true,
			"snapshot": {
				"pods": snapshot_pods,
				"volumes": volumes,
				"nodes": node_rows,
			},
			"observations": events,
			"warm_pool_size": warm_pool_size,
		}))
	}

	fn build_base_observation(
		&self,
		pod: &V,
		uid: &str,
		pod_name: &str,
		journal: &Path,
		ready: bool,
		observed_at: i64,
	) -> Reply<Option<V>> {
		if Uuid::parse_str(uid).is_err() {
			return Ok(None);
		}
		let exec_status = pod["status"]["containerStatuses"]
			.as_array()
			.into_iter()
			.flatten()
			.find(|c| c["name"] == "execution");
		let exec_spec = pod["spec"]["containers"]
			.as_array()
			.into_iter()
			.flatten()
			.find(|c| c["name"] == "execution");
		let digest = exec_status
			.and_then(|s| s["imageID"].as_str())
			.and_then(extract_sha256_digest)
			.or_else(|| {
				exec_spec
					.and_then(|s| s["image"].as_str())
					.and_then(extract_sha256_digest)
			});
		let Some(base_digest) = digest else {
			return Ok(None);
		};
		let configured_helper = self.config["helper_image"].as_str();
		let actual_image = exec_spec.and_then(|s| s["image"].as_str());
		let update_pending = configured_helper.is_some() && actual_image != configured_helper;
		let compatible = ready;

		let mut live_processes = Vec::new();
		let cmd_dir = journal.join("execution-v2");
		if cmd_dir.is_dir() {
			for entry in fs::read_dir(&cmd_dir).map_err(|_| unavailable())? {
				let path = entry.map_err(|_| unavailable())?.path();
				if path.extension().is_none_or(|e| e != "json") {
					continue;
				}
				let rec = load(&path)?;
				if rec["pod_uid"].as_str() == Some(uid)
					&& matches!(rec["status"].as_str(), Some("queued" | "running"))
					&& let Some(op) = rec["operation_id"]
						.as_str()
						.filter(|s| Uuid::parse_str(s).is_ok())
				{
					live_processes.push(json!({
						"operation_id": op,
						"background": rec["background"] == true,
						"deadline": rec["deadline"].as_f64().map(|t| t as i64),
					}));
				}
			}
		}

		let mut first_detected: Option<i64> = None;
		let mut update_deadline: Option<i64> = None;
		if update_pending || !compatible {
			let space_path = journal
				.join("execution-v2-spaces")
				.join(format!("{pod_name}.json"));
			let mut space = load(&space_path)?;
			if !space.is_object() {
				space = json!({});
			}
			let first = if space["base_update_uid"].as_str() == Some(uid)
				&& let Some(since) = space["base_update_since"].as_i64()
			{
				since
			} else {
				space["base_update_uid"] = json!(uid);
				space["base_update_since"] = json!(observed_at);
				let _ = store(&space_path, &space);
				observed_at
			};
			first_detected = Some(first);
			update_deadline = Some(first.saturating_add(BASE_UPDATE_GRACE_SECONDS));
		}

		Ok(Some(json!({
			"pod_uid": uid,
			"base_digest": base_digest,
			"compatible": compatible,
			"compatibility_status": if compatible { "compatible" } else { "incompatible" },
			"update_pending": update_pending,
			"first_update_detected_at": first_detected,
			"update_deadline": update_deadline,
			"immediate_update_requested": self.config["base_apply_immediately"] == true,
			"live_processes": live_processes,
		})))
	}

	pub(crate) async fn task(&self, parts: &Parts, body: Bytes) -> Reply<Response> {
		let path = parts.uri.path();
		let segments = path.split('/').collect::<Vec<_>>();
		if let ["", "v3", "spaces", space, "base", "blobs", digest] = segments.as_slice() {
			return self.tus(parts, body, space, digest).await;
		}
		if parts.method == "GET" && path == "/v3/task-pods/observations" {
			let query = parts.uri.query().unwrap_or("");
			let mut boot = None;
			let mut after = 0u64;
			for pair in query.split('&').filter(|s| !s.is_empty()) {
				if let Some((k, v)) = pair.split_once('=') {
					match k {
						"boot" => boot = Uuid::parse_str(v).ok(),
						"after" => after = v.parse::<u64>().unwrap_or(0),
						_ => {}
					}
				}
			}
			return Ok(Json(self.task_pod_observations(boot, after).await?).into_response());
		}
		if parts.method == "GET" && matches!(path, "/v3/task-pods/leases" | "/v2/capacity-metrics")
		{
			return Ok(
				Json(self.observe_tasks(path == "/v2/capacity-metrics").await?).into_response(),
			);
		}
		if parts.method != "POST" {
			return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
		}
		let r: V = serde_json::from_slice(&body).map_err(|_| bad())?;
		let out = match path {
			"/v3/task-pods/leases/confirm" => self.confirm_leases(&r).await?,
			"/v3/task-pods/expand" if body.len() <= 8192 => self.expand_task_pod(&r).await?,
			"/v3/task-pool/reconcile" if body.len() <= 8192 => self.pool(&r).await?,
			"/v3/legacy-spaces/purge" if body.len() <= 512 => {
				id(&r["scratch_space_id"])?;
				self.delete_pod(&json!({"scratch_space_id":r["scratch_space_id"]}))
					.await?
			}
			_ => {
				let route = if let Some(t) = path.strip_prefix("/v3/tasks/") {
					let (task, route) = t.split_once('/').ok_or_else(bad)?;
					self.bind_task(&r, task, route).await?;
					route
				} else {
					let route = path.strip_prefix("/v2/").ok_or_else(bad)?;
					if route.starts_with("layer/") {
						self.bind_task(&r, id(&r["placement"]["task_id"])?, route)
							.await?;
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
					// `inspect_only` and `snapshot` ask about an archive kept on the
					// Runner. Everything else streams the volume (ADR 0217).
					"layer/checkpoint"
						if r["inspect_only"] != true && r.get("snapshot").is_none() =>
					{
						return self.stream_layer_checkpoint(&r).await;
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
