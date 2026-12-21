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
	fs,
	path::{Path, PathBuf},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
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
				return store(&marker, p);
			}
		}
		renew(&dir, generation, deadline)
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
			if last >= generation {
				return Ok(json!({"retired":true}));
			}
			if !old.is_null() {
				self.execution_scope(&json!({"placement":old}))?
					.delete_pod(&json!({"placement":old,"scratch_space_id":space}))
					.await?;
			}
			store(&tombstone, &generation.into())?;
			if marker.exists() {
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
		self.execution_scope(&body)?.ensure_pod(&body).await?;
		Ok(json!({"accepted":true}))
	}
	pub(crate) async fn task(&self, parts: &Parts, body: Bytes) -> Reply<Response> {
		let path = parts.uri.path();
		let segments = path.split('/').collect::<Vec<_>>();
		if let ["", "v3", "spaces", space, "base", "blobs", digest] = segments.as_slice() {
			return self.tus(parts, body, space, digest).await;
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
