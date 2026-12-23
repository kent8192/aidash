//! Persistent allocation identity, receipt delivery, and constant-cost activity reads.
use crate::canonical::allocation_digest;
use crate::{
	Controller, Failure, Reply, bad,
	journal::{mkdir, read, save},
	unavailable,
};
use aidash_runner_protocol::control::*;
use axum::{
	Json,
	http::StatusCode,
	response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, BTreeSet},
	fs::{self, File},
	io,
	os::unix::fs::OpenOptionsExt,
	path::{Path, PathBuf},
	sync::{Arc, LazyLock, Mutex, Weak},
	time::Duration,
};
use uuid::Uuid;

pub(crate) struct Index {
	_owner: File,
	pub(crate) instance: Uuid,
	state: Arc<Mutex<State>>,
}
#[derive(Default)]
struct State {
	writers: BTreeSet<PathBuf>,
	completed: f64,
	pending: BTreeSet<Uuid>,
	incomplete: BTreeSet<Uuid>,
	watch: BTreeSet<Uuid>,
	cursor: Option<Uuid>,
}

// Saves made by every controller share the same commit hook. Weak references
// let tests and independent Runner instances own disjoint volumes.
type Registry = BTreeMap<PathBuf, Weak<Mutex<State>>>;
static VOLUMES: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

fn invalid() -> io::Error {
	io::Error::other("invalid Runner journal identity")
}
fn identity(value: &Value) -> io::Result<Uuid> {
	let id = value.as_str().ok_or_else(invalid)?;
	let parsed = Uuid::parse_str(id).map_err(|_| invalid())?;
	if parsed.to_string() != id {
		return Err(invalid());
	}
	Ok(parsed)
}

fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
	if !dir.try_exists()? {
		return Ok(Vec::new());
	}
	let mut entries = fs::read_dir(dir)?
		.map(|e| e.map(|entry| entry.path()))
		.collect::<io::Result<Vec<_>>>()?;
	entries.sort();
	Ok(entries)
}

fn tasks(root: &Path) -> io::Result<Vec<(PathBuf, Value)>> {
	let mut result = Vec::new();
	for dir in files(&root.join("task-pods"))? {
		let marker = dir.join("placement.json");
		if !dir.is_dir() || !marker.try_exists()? {
			continue;
		}
		let binding = read(&marker)?;
		let pod = binding["pod_id"].as_str().ok_or_else(invalid)?;
		if dir.file_name().and_then(|s| s.to_str()) != Some(pod) {
			return Err(invalid());
		}
		let generation = binding["pod_generation"].as_u64().ok_or_else(invalid)?;
		result.push((
			dir.join(format!("task-{pod}-{generation}")),
			binding["scratch_space_id"].clone(),
		));
	}
	Ok(result)
}

fn legacy(path: &Path) -> bool {
	path.file_stem()
		.and_then(|x| x.to_str())
		.is_some_and(|s| Uuid::parse_str(s).is_ok())
}

impl State {
	fn observe(&mut self, path: &Path, v: &Value) -> io::Result<()> {
		if path.extension().is_none_or(|s| s != "json") {
			return Ok(());
		}
		let parent = path.parent().ok_or_else(invalid)?;
		if parent == Path::new("allocations") {
			let id = identity(&v["allocation_id"])?;
			if path.file_stem().and_then(|s| s.to_str()) != Some(&id.to_string()) {
				return Err(invalid());
			}
			let pending = v["acknowledged"] != true;
			for (set, include) in [
				(&mut self.pending, pending),
				(
					&mut self.watch,
					v["released"] != true && v["quarantined"] != true,
				),
				(
					&mut self.incomplete,
					v["quarantined"] == true || (pending && !v["pending_reason"].is_null()),
				),
			] {
				if include {
					set.insert(id);
				} else {
					set.remove(&id);
				}
			}
			return Ok(());
		}
		let stopped = v["termination_confirmed"] == true || v["writer_frozen"] == true;
		let status = v["status"].as_str().unwrap_or_default();
		let settled = if parent == Path::new("") && legacy(path) {
			stopped && matches!(status, "completed" | "failed" | "cancelled" | "uncertain")
		} else if parent.ends_with("execution-v2-spaces") {
			v["unconfirmed_stop"] != true && v["stop_pending"] != true
		} else if parent.ends_with("execution-v2") {
			matches!(
				status,
				"completed"
					| "failed" | "cancelled"
					| "stopped" | "timed_out"
					| "refused" | "interrupted"
			) && v["stop_pending"] != true
				&& (v["termination_confirmed"] != false || stopped)
				&& (v["outcome"] != "unknown"
					|| v["pod_stop_confirmed"] == true
					|| v["run_stop_confirmed"] == true
					|| stopped || v["stop_pending"] == false)
		} else {
			return Ok(());
		};
		if settled {
			self.writers.remove(path);
		} else {
			self.writers.insert(path.to_owned());
		}
		for field in ["finished_at", "terminal_at"] {
			self.completed = self.completed.max(v[field].as_f64().unwrap_or(0.));
		}
		Ok(())
	}
}

pub(crate) fn commit(
	path: &Path,
	value: &Value,
	publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
	let registry = VOLUMES.lock().map_err(|_| invalid())?;
	for root in path.ancestors() {
		if let Some(state) = registry.get(root).and_then(Weak::upgrade) {
			drop(registry);
			let relative = path.strip_prefix(root).map_err(|_| invalid())?;
			let mut state = state.lock().map_err(|_| invalid())?;
			if let Err(error) = publish() {
				state.writers.insert(relative.to_owned());
				return Err(error);
			}
			return state.observe(relative, value);
		}
	}
	drop(registry);
	publish()
}

fn confirm(root: &Path, id: Uuid) -> io::Result<()> {
	for name in ["instance", "allocation-journal", "allocations/instance"] {
		if identity(&read(&root.join(name))?)? != id {
			return Err(invalid());
		}
	}
	Ok(())
}

fn initialize(root: &Path) -> io::Result<Index> {
	mkdir(root)?;
	let owner = File::options()
		.append(true)
		.create(true)
		.mode(0o600)
		.open(root.join("owner.lock"))?;
	owner.try_lock().map_err(io::Error::from)?;
	let dir = root.join("allocations");
	if !root.join("instance").try_exists()? {
		if dir.try_exists()? || root.join("allocation-journal").try_exists()? {
			return Err(invalid());
		}
		let id = json!(Uuid::new_v4());
		for name in ["instance", "allocation-journal", "allocations/instance"] {
			save(&root.join(name), &id)?;
		}
	}
	let instance = identity(&read(&root.join("instance"))?)?;
	confirm(root, instance)?;
	let mut state = State::default();
	let mut dirs = vec![
		root.to_owned(),
		dir.clone(),
		root.join("execution-v2"),
		root.join("execution-v2-spaces"),
	];
	for pod in files(&root.join("task-pods"))?
		.into_iter()
		.filter(|d| d.is_dir())
	{
		for generation in files(&pod)?.into_iter().filter(|d| d.is_dir()) {
			dirs.push(generation.join("execution-v2"));
			dirs.push(generation.join("execution-v2-spaces"));
		}
	}
	for directory in dirs {
		for path in files(&directory)? {
			if path.extension().is_none_or(|x| x != "json") || (directory == root && !legacy(&path))
			{
				continue;
			}
			let value = read(&path)?;
			if directory == dir && identity(&value["runner_instance"])? != instance {
				return Err(invalid());
			}
			state.observe(path.strip_prefix(root).map_err(|_| invalid())?, &value)?;
		}
	}
	let state = Arc::new(Mutex::new(state));
	let mut volumes = VOLUMES.lock().map_err(|_| invalid())?;
	volumes.retain(|_, v| v.strong_count() > 0);
	volumes.insert(root.to_owned(), Arc::downgrade(&state));
	Ok(Index {
		_owner: owner,
		instance,
		state,
	})
}

fn mismatch() -> Failure {
	let mut failure = bad();
	failure.0 = StatusCode::CONFLICT;
	failure.1.message = "allocation receipt identity mismatch".into();
	failure
}

fn receipt(record: &Value, id: Uuid, instance: Uuid) -> Reply<Option<AllocationReceipt>> {
	if identity(&record["runner_instance"]).ok() != Some(instance)
		|| identity(&record["allocation_id"]).ok() != Some(id)
	{
		return Err(mismatch());
	}
	let value = &record["receipt"];
	if value.is_null() || record["quarantined"] == true || !record["pending_reason"].is_null() {
		return Ok(None);
	}
	let receipt: AllocationReceipt =
		serde_json::from_value(value.clone()).map_err(|_| unavailable())?;
	if receipt.allocation_id != id
		|| receipt.runner_instance != instance
		|| receipt.evidence.pod_uid != id
		|| receipt.protocol != "aidash-allocation/1"
		|| receipt.digest != allocation_digest(value)
	{
		return Err(mismatch());
	}
	Ok(Some(receipt))
}

impl Controller {
	pub(crate) fn index(&self) -> Reply<&Index> {
		if let Some(index) = self.index.get() {
			return Ok(index);
		}
		static INIT: Mutex<()> = Mutex::new(());
		let _lock = INIT.lock().map_err(|_| unavailable())?;
		if self.index.get().is_none() {
			self.index
				.set(initialize(&self.root).map_err(|_| unavailable())?)
				.map_err(|_| unavailable())?;
		}
		self.index.get().ok_or_else(unavailable)
	}

	pub(crate) async fn get_activity(&self) -> Reply<Activity> {
		let index = self.index()?;
		let (external, last) = self.external_activity().await;
		let (isolated, end) = self.isolated_activity().await;
		let state = index.state.lock().map_err(|_| unavailable())?;
		let count = (state.writers.len() + external + isolated) as u64;
		let completed = state.completed.max(last).max(end);
		Ok(Activity {
			protocol: "aidash-runner-activity/1".into(),
			counts: BTreeMap::from([("runner".into(), count)]),
			busy: count > 0,
			last_work_completed: if completed == 0. {
				0.into()
			} else {
				serde_json::Number::from_f64(completed).ok_or_else(unavailable)?
			},
		})
	}

	fn allocation_path(&self, id: Uuid) -> PathBuf {
		self.root.join("allocations").join(format!("{id}.json"))
	}

	pub(crate) async fn get_receipts(&self, q: ReceiptQuery) -> Reply<ReceiptPage> {
		if !(1..=64).contains(&q.limit) {
			return Err(bad());
		}
		let after = if q.after.is_empty() {
			None
		} else {
			Some(identity(&json!(q.after)).map_err(|_| bad())?)
		};
		let _lock = self.allocation_lock.lock().await;
		let index = self.index()?;
		let instance = index.instance;
		confirm(&self.root, instance).map_err(|_| unavailable())?;
		let state = index.state.lock().map_err(|_| unavailable())?;
		use std::ops::Bound::*;
		let ids: Vec<_> = state
			.pending
			.range((after.map_or(Unbounded, Excluded), Unbounded))
			.take(q.limit as usize)
			.copied()
			.collect();
		let pending_evidence = state.incomplete.len() as u64;
		drop(state);
		let mut receipts = Vec::new();
		for id in &ids {
			let record = read(&self.allocation_path(*id)).map_err(|_| unavailable())?;
			if let Some(r) = receipt(&record, *id, instance)? {
				receipts.push(r)
			}
		}
		let next_after = if ids.len() == q.limit as usize {
			ids[ids.len() - 1].to_string()
		} else {
			String::new()
		};
		Ok(ReceiptPage {
			instance,
			receipts,
			next_after,
			pending_evidence,
		})
	}

	pub(crate) async fn ack_receipt(
		&self,
		id: Uuid,
		ack: AllocationAck,
	) -> Reply<AllocationAcknowledgement> {
		let _lock = self.allocation_lock.lock().await;
		let instance = self.index()?.instance;
		confirm(&self.root, instance).map_err(|_| unavailable())?;
		let path = self.allocation_path(id);
		let mut record = read(&path).map_err(|_| mismatch())?;
		if ack.instance != instance
			|| receipt(&record, id, instance)?.is_none_or(|r| r.digest != ack.digest)
		{
			return Err(mismatch());
		}
		record["acknowledged"] = json!(true);
		save(&path, &record).map_err(|_| unavailable())?;
		Ok(AllocationAcknowledgement {
			instance,
			allocation_id: id,
			digest: ack.digest,
			acknowledged: true,
		})
	}

	pub(crate) async fn allocations(&self) -> Reply<Response> {
		let mut rows = Vec::new();
		let now = chrono::Utc::now().timestamp();
		for (dir, space) in tasks(&self.root).map_err(|_| unavailable())? {
			let mut records = files(&dir.join("execution-v2-spaces")).map_err(|_| unavailable())?;
			if records.is_empty() {
				let key = dir
					.file_name()
					.and_then(|s| s.to_str())
					.ok_or_else(unavailable)?;
				let pod = crate::execution_pod::pod_name(&json!({"scratch_space_id":key}))?;
				let current = self
					.root
					.join("execution-v2-spaces")
					.join(format!("{pod}.json"));
				if current.try_exists().map_err(|_| unavailable())? {
					records.push(current);
				}
			}
			for file in records {
				if file.extension().is_none_or(|x| x != "json") {
					continue;
				}
				let v = read(&file).map_err(|_| unavailable())?;
				let problem = ["startup_problem", "image_fallback", "crash_action"]
					.into_iter()
					.filter(|k| {
						*k != "crash_action"
							|| v[*k]["cause"] == "broken_system"
							|| v[*k]["at"].as_f64().unwrap_or_default() > (now - 3600) as f64
					})
					.map(|k| &v[k])
					.find(|x| x.is_object())
					.unwrap_or(&Value::Null);
				let stopped = v["admitted"] == false
					&& v["unconfirmed_stop"] == false
					&& v["stopped_at"].is_number();
				let uid = [
					&v["admitted_pod_uid"],
					if stopped { &Value::Null } else { &v["pod_uid"] },
					&problem["uid"],
					&problem["failed_uid"],
				]
				.into_iter()
				.find(|x| x.is_string());
				if uid.is_some() || !problem["cause"].is_null() {
					rows.push(json!({"scratch_space_id":space,"pod_uid":uid,"cause":problem["cause"],"asked":problem["asked"],"detail":problem["detail"]}));
				}
			}
		}
		Ok(Json(rows).into_response())
	}
}

fn instant(v: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
	chrono::DateTime::parse_from_rfc3339(v.as_str()?)
		.ok()
		.filter(|t| t.timestamp() >= 31536000)
}

fn provider_receipt(record: &Value, pod: &Value) -> Option<Value> {
	let start = &pod["status"]["startTime"];
	let began = instant(start)?;
	let entries = |v: &Value| v.as_array().map(Vec::len).unwrap_or_default();
	let mut containers = Vec::new();
	let mut last = None;
	for (spec, group) in [
		("initContainers", "initContainerStatuses"),
		("containers", "containerStatuses"),
	] {
		let expected = &pod["spec"][spec];
		let statuses = &pod["status"][group];
		if entries(expected) != entries(statuses) {
			return None;
		}
		for c in expected.as_array().into_iter().flatten() {
			let name = c["name"].as_str()?;
			let s = statuses.as_array()?.iter().find(|s| s["name"] == name)?;
			if s["restartCount"] != 0 {
				return None;
			}
			let finish = &s["state"]["terminated"]["finishedAt"];
			let end = instant(finish)?;
			if end < began {
				return None;
			}
			if last.is_none_or(|(t, _)| end > t) {
				last = Some((end, finish));
			}
			containers.push(json!({"name":name,"finished_at":finish}));
		}
	}
	containers.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
	let mut r = json!({"protocol":"aidash-allocation/1","started_at":start,"ended_at":last?.1,
        "evidence":{"pod_uid":record["allocation_id"],"start_time":start,"containers":containers}});
	for k in [
		"allocation_id",
		"runner_instance",
		"tenant",
		"area_id",
		"epoch",
		"operation_id",
	] {
		r[k] = record[k].clone();
	}
	r["digest"] = json!(allocation_digest(&r));
	Some(r)
}

fn quarantine(v: &mut Value, reason: &str) {
	v["quarantined"] = json!(true);
	v["pending_reason"] = json!(reason);
	v["cleanup_blocker"] = json!("provider evidence quarantined; manual recovery required");
}

impl Controller {
	pub(crate) async fn register_isolated_allocation(
		&self,
		pod_uid: Uuid,
		pod_name: &str,
		operation_id: Uuid,
		tenant: &str,
		area_id: &str,
		epoch: u64,
		wire_digest: &str,
		resource_version: Option<&str>,
	) -> anyhow::Result<()> {
		let _lock = self.allocation_lock.lock().await;
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing runner instance"))?
			.instance;
		confirm(&self.root, instance)?;
		let path = self.allocation_path(pod_uid);
		if path.try_exists()? {
			return Ok(());
		}
		let record = json!({
			"allocation_id": pod_uid,
			"runner_instance": instance,
			"pod_name": pod_name,
			"operation_id": operation_id,
			"tenant": tenant,
			"area_id": area_id,
			"epoch": epoch,
			"wire_digest": wire_digest,
			"acknowledged": false,
			"released": false,
			"quarantined": false,
			"cleanup_ready": false,
			"stop_requested": false,
			"resource_version": resource_version,
			"finalizers": ["aidash.dev/allocation-receipt"],
		});
		save(&path, &record)?;
		Ok(())
	}

	pub(crate) async fn mark_allocation_cleanup_ready(&self, pod_uid: Uuid) -> anyhow::Result<()> {
		let _lock = self.allocation_lock.lock().await;
		let path = self.allocation_path(pod_uid);
		if !path.try_exists()? {
			return Ok(());
		}
		let mut record = read(&path)?;
		record["cleanup_ready"] = json!(true);
		record["stop_requested"] = json!(true);
		save(&path, &record)?;
		Ok(())
	}

	pub(crate) async fn observe_allocation_once(&self, pod_uid: Uuid) {
		let Ok(index) = self.index() else { return };
		let _ = self.observe_provider(pod_uid, index.instance).await;
	}

	/// Retire an isolated Pod cleanly, reconciling its allocation receipt and
	/// clearing the `aidash.dev/allocation-receipt` finalizer before waiting
	/// for Pod disappearance. Works even during startup recovery (before the
	/// background allocation monitor starts) and even if a prior process
	/// crashed between `kube.create` and `register_isolated_allocation`.
	pub(crate) async fn retire_isolated_pod(
		&self,
		pod: &k8s_openapi::api::core::v1::Pod,
	) -> anyhow::Result<()> {
		use anyhow::Context;
		let name = pod
			.metadata
			.name
			.as_deref()
			.context("missing isolated pod name")?;
		let uid = pod
			.metadata
			.uid
			.as_deref()
			.context("missing isolated pod UID")?;
		let has_receipt_finalizer = pod
			.metadata
			.finalizers
			.as_ref()
			.is_some_and(|list| list.iter().any(|f| f == "aidash.dev/allocation-receipt"));
		if has_receipt_finalizer && let Ok(pod_uid) = Uuid::parse_str(uid) {
			if !self.allocation_path(pod_uid).try_exists()?
				&& let Some(op_str) = name.strip_prefix("operation-")
				&& let Ok(operation_id) = Uuid::parse_str(op_str)
			{
				let annotations = pod.metadata.annotations.as_ref();
				let area_id = annotations
					.and_then(|a| a.get("aidash/area"))
					.map(String::as_str)
					.unwrap_or(op_str);
				let wire_digest = annotations
					.and_then(|a| a.get("aidash/digest"))
					.map(String::as_str)
					.unwrap_or("");
				let epoch = annotations
					.and_then(|a| a.get("aidash/epoch"))
					.and_then(|s| s.parse::<u64>().ok())
					.unwrap_or(1);
				let tenant = annotations
					.and_then(|a| a.get("aidash/tenant"))
					.map(String::as_str)
					.unwrap_or("");
				self.register_isolated_allocation(
					pod_uid,
					name,
					operation_id,
					tenant,
					area_id,
					epoch,
					wire_digest,
					pod.metadata.resource_version.as_deref(),
				)
				.await?;
			}
			self.mark_allocation_cleanup_ready(pod_uid).await?;
			let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
			loop {
				self.observe_allocation_once(pod_uid).await;
				let path = self.allocation_path(pod_uid);
				let released = path.try_exists().unwrap_or(false)
					&& read(&path).is_ok_and(|rec| rec["released"] == true);
				if released {
					break;
				}
				if self.kube.get(name).await?.is_none() {
					return Ok(());
				}
				if tokio::time::Instant::now() >= deadline {
					anyhow::bail!(
						"isolated pod {name} ({uid}) allocation receipt finalizer did not clear in time"
					);
				}
				tokio::time::sleep(Duration::from_millis(200)).await;
			}
		}
		self.kube.delete(name, uid, Duration::from_secs(70)).await?;
		Ok(())
	}

	pub(crate) async fn observe_allocations(&self) {
		let Ok(index) = self.index() else { return };
		let ids = {
			let Ok(mut state) = index.state.lock() else {
				return;
			};
			use std::ops::Bound::{Excluded, Unbounded};
			let ids = state
				.watch
				.range((state.cursor.map_or(Unbounded, Excluded), Unbounded))
				.copied()
				.take(16)
				.collect::<Vec<_>>();
			state.cursor = if ids.len() == 16 {
				ids.last().copied()
			} else {
				None
			};
			ids
		};
		for id in ids {
			if self.observe_provider(id, index.instance).await.is_err() {
				tracing::warn!(%id,"allocation provider unavailable");
			}
		}
	}

	async fn observe_provider(&self, id: Uuid, instance: Uuid) -> anyhow::Result<()> {
		let path = self.allocation_path(id);
		let previous = read(&path)?;
		let name = previous["pod_name"].as_str().ok_or_else(invalid)?;
		let operation = identity(&previous["operation_id"])?;
		anyhow::ensure!(
			name == format!("operation-{operation}"),
			"allocation pod mismatch"
		);
		let pod = serde_json::to_value(self.kube.get(name).await?)?;
		let metadata = &pod["metadata"];
		let lock = self.allocation_lock.lock().await;
		confirm(&self.root, instance)?;
		let mut v = read(&path)?;
		if v["released"] == true
			|| v["quarantined"] == true
			|| v["resource_version"] != previous["resource_version"]
		{
			return Ok(());
		}
		v["observation_attempts"] = json!(
			v["observation_attempts"]
				.as_u64()
				.unwrap_or_default()
				.saturating_add(1)
		);
		if identity(&metadata["uid"]).ok() != Some(id) {
			if v["receipt"].is_null() {
				v["pending_reason"] = json!("allocation provider identity/evidence lost");
				v["evidence_lost"] = json!(true);
			} else {
				v["released"] = json!(true);
			}
			return Ok(save(&path, &v)?);
		}
		let annotations = &metadata["annotations"];
		let start = &pod["status"]["startTime"];
		if metadata["name"] != name
			|| annotations["aidash/area"] != v["area_id"]
			|| annotations["aidash/digest"] != v["wire_digest"]
			|| annotations["aidash/epoch"].as_str()
				!= v["epoch"].as_u64().map(|n| n.to_string()).as_deref()
			|| !v["epoch"].is_u64()
			|| (!v["started_at"].is_null() && instant(start).is_some() && start != &v["started_at"])
		{
			quarantine(&mut v, "allocation origin identity changed");
			return Ok(save(&path, &v)?);
		}
		v["resource_version"] = metadata["resourceVersion"].clone();
		v["finalizers"] = metadata["finalizers"].clone();
		if instant(start).is_some() {
			v["started_at"] = start.clone();
		}
		let observed = provider_receipt(&v, &pod);
		if !v["receipt"].is_null() && observed.as_ref() != Some(&v["receipt"]) {
			quarantine(
				&mut v,
				"allocation terminal evidence changed or unavailable",
			);
			return Ok(save(&path, &v)?);
		}
		if let Some(receipt) = observed {
			v["receipt"] = receipt;
			v.as_object_mut()
				.ok_or_else(invalid)?
				.remove("pending_reason");
		} else if v["stop_requested"] == true
			|| matches!(
				pod["status"]["phase"].as_str(),
				Some("Failed" | "Succeeded")
			) {
			v["pending_reason"] = json!("provider start/stop evidence unavailable");
		}
		let draining = !metadata["deletionTimestamp"].is_null();
		let cleanup = v["cleanup_ready"] == true
			&& (v["idle_cleanup_ready"] != true
				|| draining || v["stop_requested"] == true
				|| !v["receipt"].is_null());
		if cleanup {
			v["stop_requested"] = json!(true);
		}
		save(&path, &v)?;
		drop(lock);
		if !cleanup {
			return Ok(());
		}
		if !draining {
			// The receipt finalizer intentionally keeps the Pod visible until the next pass.
			self.kube
				.delete(name, &id.to_string(), Duration::from_secs(2))
				.await?;
		} else if !v["receipt"].is_null() {
			let mut finalizers = metadata["finalizers"]
				.as_array()
				.cloned()
				.unwrap_or_default();
			finalizers.retain(|s| s != "aidash.dev/allocation-receipt");
			let revision = metadata["resourceVersion"].as_str().ok_or_else(invalid)?;
			self.kube
				.patch(
					name,
					json!({"metadata":{"uid":id,"resourceVersion":revision,"finalizers":finalizers}}),
				)
				.await?;
			let _lock = self.allocation_lock.lock().await;
			let mut latest = read(&path)?;
			latest["released"] = json!(true);
			save(&path, &latest)?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn identity_and_activity_survive_restart() -> io::Result<()> {
		let dir = tempfile::tempdir()?;
		let root = dir.path();
		let index = initialize(root)?;
		assert!(initialize(root).is_err());
		let id = Uuid::new_v4();
		let path = root.join("execution-v2").join(format!("{id}.json"));
		save(
			&path,
			&json!({"operation_id":id,"status":"failed","stop_pending":true,"terminal_at":12.5}),
		)?;
		assert_eq!(index.state.lock().unwrap().writers.len(), 1);
		let instance = index.instance;
		drop(index);
		let recovered = initialize(root)?;
		assert_eq!(recovered.instance, instance);
		assert_eq!(recovered.state.lock().unwrap().writers.len(), 1);
		save(
			&path,
			&json!({"operation_id":id,"status":"failed","stop_pending":false,"terminal_at":12.5}),
		)?;
		assert_eq!(recovered.state.lock().unwrap().completed, 12.5);
		assert!(recovered.state.lock().unwrap().writers.is_empty());
		drop(recovered);
		fs::remove_file(root.join("allocations/instance"))?;
		assert!(initialize(root).is_err());
		Ok(())
	}

	#[test]
	fn provider_evidence_matches_python_and_rejects_restarts() {
		let fixture: Value =
			serde_json::from_str(include_str!("../../../fixtures/wire-parity-golden.json"))
				.unwrap();
		let example = &fixture["allocation"];
		let r = &example["receipt"];
		let mut pod = json!({"spec":{"containers":[{"name":"execution"}]},"status":{"startTime":r["started_at"],"containerStatuses":[{"name":"execution","restartCount":0,"state":{"terminated":{"finishedAt":r["ended_at"]}}}]}});
		let mut result = provider_receipt(r, &pod).unwrap();
		assert_eq!(
			result.as_object_mut().unwrap().remove("digest").unwrap(),
			example["sha256"]
		);
		assert_eq!(&result, r);
		pod["status"]["containerStatuses"][0]["restartCount"] = json!(1);
		assert!(provider_receipt(r, &pod).is_none());
	}
}
