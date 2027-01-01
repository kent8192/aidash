//! Persistent allocation identity, receipt delivery, and constant-cost activity reads.
use crate::{
	Controller, Failure, Reply, bad, conflict,
	journal::{mkdir, read, save},
	refusal::unwritten,
	task_pods::Placed,
	unavailable,
};
use aidash_runner_proof::allocation_digest;
use aidash_runner_protocol::{
	control::*,
	task::{AllocationHealth, CapacityMetrics},
};
use anyhow::Context;
use k8s_openapi::api::core::v1::Pod;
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

/// Keeps a Pod readable until the evidence of its time is saved.
pub(crate) const RECEIPT_FINALIZER: &str = "aidash.dev/allocation-receipt";
/// How long a Pod may take to end once its writer is known to be stopped. The
/// monitor saves a later receipt.
const STOPPED_WAIT: Duration = Duration::from_secs(10);
const DELETE_WAIT: Duration = Duration::from_secs(70);

/// Whom the time of an isolated Pod is charged to.
#[derive(Clone)]
pub(crate) struct Origin {
	pub tenant: String,
	/// Identifies the request that the Pod runs.
	pub digest: String,
}
impl Origin {
	/// Write it on the Pod, where a Runner that restarts right after the creation
	/// still finds it.
	pub(crate) fn mark(self, operation: Uuid, pod: &mut Pod) {
		pod.metadata.annotations.get_or_insert_default().extend([
			("aidash/area".into(), operation.to_string()),
			("aidash/epoch".into(), "1".into()),
			("aidash/tenant".into(), self.tenant),
			("aidash/digest".into(), self.digest),
		]);
		pod.metadata
			.finalizers
			.get_or_insert_default()
			.push(RECEIPT_FINALIZER.into());
	}
}

/// Persisting the durable isolated create-intent failed because the Runner
/// state volume has no room left (ADR 0146 / #1824 / #2194).
#[derive(Debug, Clone)]
pub(crate) struct CreateIntentDiskFull(pub(crate) String);

impl std::fmt::Display for CreateIntentDiskFull {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.0)
	}
}

impl std::error::Error for CreateIntentDiskFull {}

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
	unconfirmed: BTreeSet<(Uuid, Uuid)>,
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

fn legacy(path: &Path) -> bool {
	path.file_stem()
		.and_then(|x| x.to_str())
		.is_some_and(|s| Uuid::parse_str(s).is_ok())
}

fn has_verified_terminal_receipt(v: &Value, operation: Uuid) -> bool {
	if v["released"] != true
		|| v["quarantined"] == true
		|| v["evidence_lost"] == true
		|| !v["pending_reason"].is_null()
	{
		return false;
	}
	let receipt = &v["receipt"];
	let Ok(id) = identity(&v["allocation_id"]) else {
		return false;
	};
	let Ok(instance) = identity(&v["runner_instance"]) else {
		return false;
	};
	let Ok(parsed) = serde_json::from_value::<AllocationReceipt>(receipt.clone()) else {
		return false;
	};
	parsed.allocation_id == id
		&& parsed.runner_instance == instance
		&& parsed.operation_id == operation
		&& parsed.evidence.pod_uid == id
		&& parsed.protocol == "aidash-allocation/1"
		&& parsed.digest == allocation_digest(receipt)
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
			// `unconfirmed` tracks ephemeral isolated Pods (`isolated_stop_pending`),
			// never long-lived `scratch-*` Execution Pods that survive restarts.
			let is_execution_pod = v["pod_name"]
				.as_str()
				.is_some_and(|name| name.starts_with("scratch-"));
			if !is_execution_pod && let Ok(operation) = identity(&v["operation_id"]) {
				let key = (operation, id);
				if v["writer_stopped"] == true
					|| v["unused"] == true
					|| has_verified_terminal_receipt(v, operation)
				{
					self.unconfirmed.remove(&key);
				} else {
					self.unconfirmed.insert(key);
				}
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

/// Kubernetes API status codes on `POST .../pods` that definitively prove
/// the API server rejected creation before persisting a Pod in etcd.
///
/// Explicitly excludes `408` (RequestTimeout), `409` (Conflict/AlreadyExists,
/// which may indicate an existing Pod), `429`, all `5xx` responses, and all
/// non-API transport errors so ambiguous outcomes stay fail-closed.
fn is_definitive_pod_create_refusal_code(code: u16) -> bool {
	matches!(code, 400 | 401 | 403 | 404 | 405 | 413 | 415 | 422)
}

pub(crate) fn definitive_pod_create_refusal(error: &anyhow::Error) -> Option<(u16, String)> {
	match error.downcast_ref::<kube::Error>() {
		Some(kube::Error::Api(status)) if is_definitive_pod_create_refusal_code(status.code) => {
			let reason = if !status.reason.is_empty() {
				status.reason.clone()
			} else {
				status.message.clone()
			};
			Some((status.code, reason))
		}
		_ => None,
	}
}

/// An intent file is resolved only when it holds a valid durable
/// `refused_no_create` proof with a definitive Kubernetes API status code.
/// Any pending, legacy, corrupt, or mismatched intent fails closed.
fn intent_file_unresolved(path: &Path, expected_op: Option<Uuid>) -> bool {
	let Ok(record) = read(path) else {
		return true;
	};
	if record["state"] != "refused_no_create" {
		return true;
	}
	let valid_code = record["kube_status_code"]
		.as_u64()
		.and_then(|code| u16::try_from(code).ok())
		.is_some_and(is_definitive_pod_create_refusal_code);
	let valid_attempt = record["attempt_id"]
		.as_str()
		.and_then(|s| Uuid::parse_str(s).ok())
		.is_some();
	let valid_op = match expected_op {
		Some(op) => record["operation_id"] == op.to_string(),
		None => record["operation_id"]
			.as_str()
			.and_then(|s| Uuid::parse_str(s).ok())
			.is_some(),
	};
	!(valid_code && valid_attempt && valid_op)
}

fn mismatch() -> Failure {
	conflict("allocation receipt identity mismatch")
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
	pub(crate) fn reset_index(&self) {
		if let Ok(mut guard) = self.index.lock() {
			*guard = None;
		}
	}

	pub(crate) fn index(&self) -> Reply<Arc<Index>> {
		let mut guard = self.index.lock().map_err(|_| unavailable())?;
		if let Some(index) = guard.as_ref() {
			return Ok(index.clone());
		}
		let initialized = Arc::new(initialize(&self.root).map_err(|_| unavailable())?);
		*guard = Some(initialized.clone());
		Ok(initialized)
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
		save(&path, &record).map_err(unwritten)?;
		Ok(AllocationAcknowledgement {
			instance,
			allocation_id: id,
			digest: ack.digest,
			acknowledged: true,
		})
	}

	/// The Task Pods in Kubernetes whose start this Runner proved or saw fail.
	pub(crate) async fn allocation_health(&self) -> Reply<Vec<AllocationHealth>> {
		let mut rows = Vec::new();
		let now = chrono::Utc::now().timestamp();
		let text = |v: &Value| v.as_str().map(str::to_owned);
		for Placed { placement, .. } in self.placed_pods().await? {
			let v = self.space_record(&placement)?;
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
			let pod_uid = [
				&v["admitted_pod_uid"],
				if stopped { &Value::Null } else { &v["pod_uid"] },
				&problem["uid"],
				&problem["failed_uid"],
			]
			.into_iter()
			.find_map(text);
			let cause = text(&problem["cause"]);
			if pod_uid.is_none() && cause.is_none() {
				continue;
			}
			rows.push(AllocationHealth {
				scratch_space_id: identity(&placement["scratch_space_id"])
					.map_err(|_| unavailable())?,
				pod_uid,
				cause,
				asked: text(&problem["asked"]),
				detail: text(&problem["detail"]),
				memory_bytes: None,
				memory_limit: None,
				threads: None,
				process_limit: None,
				commands: None,
			});
		}
		Ok(rows)
	}

	pub(crate) async fn capacity(&self) -> Reply<CapacityMetrics> {
		let mut m = CapacityMetrics {
			unavailable: Default::default(),
			oldest_seconds: Default::default(),
			crashes_last_hour: Default::default(),
			max_crashes_last_hour: 0,
			sampled: 0,
			over_memory: 0,
			// This Runner deletes none (ADR 0217).
			orphans_deleted: 0,
		};
		let t = chrono::Utc::now().timestamp_micros() as f64 / 1e6;
		let mut records = Vec::new();
		for file in files(&self.root.join("execution-v2-spaces")).map_err(|_| unavailable())? {
			if file.extension().is_some_and(|x| x == "json") {
				records.push(read(&file).map_err(|_| unavailable())?);
			}
		}
		for Placed { uid, placement } in self.placed_pods().await? {
			records.push(self.space_record(&placement)?);
			let samples = self.task_journal(&placement)?.join("samples.json");
			let sample = match read(&samples) {
				Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
				sample => sample.map_err(|_| unavailable())?,
			};
			let Some(row) = sample["rows"]
				.as_array()
				.and_then(|rows| rows.last())
				.filter(|_| sample["pod_uid"] == uid)
			else {
				continue;
			};
			if let (Some(at), Some(memory)) = (row[0].as_f64(), row[1].as_u64())
				&& (0.0..=15.0).contains(&(t - at))
			{
				m.sampled += 1;
				m.over_memory += u64::from(
					placement["capacity"]["memory_bytes"]
						.as_u64()
						.is_some_and(|limit| u128::from(memory) * 5 >= u128::from(limit) * 4),
				);
			}
		}
		for record in records {
			let problem = &record["startup_problem"];
			if let Some(cause) = problem["cause"].as_str() {
				*m.unavailable.entry(cause.into()).or_default() += 1;
				let oldest = m.oldest_seconds.entry(cause.into()).or_default();
				*oldest = oldest.max(t - problem["since"].as_f64().unwrap_or(t));
			}
			let mut recent = 0;
			for crash in record["pod_crashes"].as_array().into_iter().flatten() {
				if let Some(cause) = crash["cause"].as_str()
					&& crash["at"].as_f64().is_some_and(|at| at >= t - 3600.)
				{
					recent += 1;
					*m.crashes_last_hour.entry(cause.into()).or_default() += 1;
				}
			}
			m.max_crashes_last_hour = m.max_crashes_last_hour.max(recent);
		}
		Ok(m)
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
	let over = over(pod);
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
			// The kubelet ended the Pod before this container started.
			if over && never_started(s) {
				continue;
			}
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

/// Whether the kubelet ended this Pod, so that no container can start any more.
fn over(pod: &Value) -> bool {
	matches!(
		pod["status"]["phase"].as_str(),
		Some("Failed" | "Succeeded")
	)
}

/// Whether the status proves that this container never started. The kubelet
/// also reports `ContainerStatusUnknown` for one that ran and that it lost.
fn never_started(container: &Value) -> bool {
	let absent = |field: &str| container["state"][field].is_null();
	container["containerID"].as_str().is_none_or(str::is_empty)
		&& container["restartCount"] == 0
		&& container["started"] != true
		&& container["lastState"]["terminated"].is_null()
		&& absent("running")
		&& container["state"]["terminated"]["reason"] != "ContainerStatusUnknown"
}

/// Whether Kubernetes gave up this Pod because its Node is gone. Nothing runs
/// there any more, and nothing will report when its containers ended.
pub(crate) fn node_lost(pod: &Value) -> bool {
	pod["status"]["conditions"]
		.as_array()
		.into_iter()
		.flatten()
		.any(|c| {
			c["type"] == "DisruptionTarget"
				&& c["status"] == "True"
				&& c["reason"] == "DeletionByPodGC"
		})
}

/// A missing runtime ID does not erase evidence that a container started.
pub(crate) fn has_start_evidence(pod: &Value) -> bool {
	["initContainerStatuses", "containerStatuses"]
		.into_iter()
		.flat_map(|group| pod["status"][group].as_array().into_iter().flatten())
		.any(|c| !never_started(c))
}

/// Whether no container of a Pod that is being deleted ever started, or can still
/// start: the scheduler skips the Pod, or its kubelet has ended it.
fn never_ran(pod: &Value) -> bool {
	!has_start_evidence(pod)
		&& (pod["spec"]["nodeName"].as_str().is_none_or(str::is_empty) || over(pod))
}

fn quarantine(v: &mut Value, reason: &str) {
	v["quarantined"] = json!(true);
	v["pending_reason"] = json!(reason);
	v["cleanup_blocker"] = json!("provider evidence quarantined; manual recovery required");
}

impl Controller {
	/// Recover Pods carrying `aidash.dev/allocation-receipt` whose finalizer
	/// kept them alive in Kubernetes across a PostgreSQL or Runner outage
	/// (ADR 0278). Commits each receipt and removes its finalizer with UID
	/// preconditions.
	pub(crate) async fn recover_finalized_allocations(&self) {
		let Ok(pods) = self.kube.list("").await else {
			return;
		};
		for pod in pods {
			let has_finalizer = pod
				.metadata
				.finalizers
				.iter()
				.flatten()
				.any(|held| held == RECEIPT_FINALIZER);
			if !has_finalizer {
				continue;
			}
			let Ok(Some(id)) = self.register_allocation(&pod).await else {
				continue;
			};
			if (pod.metadata.deletion_timestamp.is_some()
				|| pod
					.status
					.as_ref()
					.and_then(|s| s.phase.as_deref())
					.is_some_and(|p| matches!(p, "Failed" | "Succeeded")))
				&& let Ok(index) = self.index()
			{
				let _ = self.observe_provider(id, index.instance).await;
			}
		}
	}

	pub(crate) async fn observe_allocations(&self) {
		self.recover_finalized_allocations().await;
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

	/// Record whose time an isolated Pod takes. `None` when nobody is charged.
	pub(crate) async fn register_allocation(&self, pod: &Pod) -> anyhow::Result<Option<Uuid>> {
		let meta = &pod.metadata;
		if !meta
			.finalizers
			.iter()
			.flatten()
			.any(|held| held == RECEIPT_FINALIZER)
		{
			return Ok(None);
		}
		let id = identity(&json!(meta.uid))?;
		let name = meta.name.as_deref().context("missing Pod name")?;
		let noted = |key: &str| {
			meta.annotations
				.as_ref()
				.and_then(|notes| notes.get(key))
				.context("missing allocation origin")
		};
		let _lock = self.allocation_lock.lock().await;
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing instance"))?
			.instance;
		confirm(&self.root, instance)?;
		let path = self.allocation_path(id);
		let attempt_id = meta
			.annotations
			.as_ref()
			.and_then(|notes| notes.get("aidash/attempt"))
			.and_then(|s| Uuid::parse_str(s).ok());
		if !path.try_exists()? {
			let operation = if name.starts_with("scratch-") {
				noted("aidash/area")?.as_str()
			} else {
				name.strip_prefix("operation-")
					.or_else(|| name.strip_prefix("acp-job-"))
					.context("unknown allocation Pod")?
			};
			let record = json!({
				"allocation_id": id,
				"runner_instance": instance,
				"pod_name": name,
				"operation_id": operation,
				"attempt_id": attempt_id,
				"tenant": noted("aidash/tenant")?,
				"area_id": noted("aidash/area")?,
				"epoch": noted("aidash/epoch")?.parse::<u64>()?,
				"wire_digest": noted("aidash/digest")?,
				"resource_version": meta.resource_version,
				"finalizers": meta.finalizers,
			});
			save(&path, &record)?;
		}
		if let Some(op) = name
			.strip_prefix("operation-")
			.and_then(|s| Uuid::parse_str(s).ok())
		{
			self.clear_isolated_create_intent_for_attempt(op, attempt_id)?;
		}
		Ok(Some(id))
	}

	fn isolated_intent_dir(&self) -> PathBuf {
		self.root.join("isolated-intents")
	}

	fn isolated_intent_path(&self, operation: Uuid) -> PathBuf {
		self.isolated_intent_dir().join(format!("{operation}.json"))
	}

	/// Persist a durable may-create intent before issuing Kubernetes `create()`
	/// for an isolated Pod, so a crash before `register_allocation()` cannot
	/// interpret missing allocation + missing Pod as proof that nothing started
	/// (ADR 0237 / #2194).
	///
	/// Fails closed if an older unresolved intent already exists for this
	/// operation so a later attempt can never overwrite or clear it.
	pub(crate) async fn record_isolated_create_intent(
		&self,
		operation: Uuid,
	) -> anyhow::Result<Uuid> {
		#[cfg(test)]
		crate::isolated::pause_create_intent(operation).await;
		let _lock = self.allocation_lock.lock().await;
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing instance"))?
			.instance;
		let path = self.isolated_intent_path(operation);
		if path.try_exists()? && intent_file_unresolved(&path, Some(operation)) {
			anyhow::bail!("unresolved isolated create intent already exists for {operation}");
		}
		let attempt_id = Uuid::new_v4();
		let write = || -> io::Result<()> {
			#[cfg(test)]
			crate::isolated::check_test_space(&path)?;
			save(
				&path,
				&json!({
					"operation_id": operation.to_string(),
					"attempt_id": attempt_id.to_string(),
					"runner_instance": instance.to_string(),
					"pod_name": format!("operation-{operation}"),
					"state": "pending",
				}),
			)
		};
		if let Err(error) = write() {
			let refusal = crate::refusal::unwritten(error);
			if *refusal.code() == aidash_runner_protocol::ExecutionPodErrorCode::RunnerDiskFull {
				return Err(anyhow::Error::new(CreateIntentDiskFull(
					refusal.message().to_owned(),
				)));
			}
			return Err(anyhow::anyhow!("{}", refusal.message()));
		}
		Ok(attempt_id)
	}

	/// Persist durable proof that Kubernetes definitively rejected creation
	/// for this exact create attempt without creating a Pod.
	pub(crate) async fn record_isolated_create_refusal(
		&self,
		operation: Uuid,
		attempt_id: Uuid,
		status_code: u16,
		reason: &str,
	) -> anyhow::Result<()> {
		anyhow::ensure!(
			is_definitive_pod_create_refusal_code(status_code),
			"HTTP status {status_code} is not a definitive no-create refusal"
		);
		let _lock = self.allocation_lock.lock().await;
		let path = self.isolated_intent_path(operation);
		let existing = read(&path)?;
		anyhow::ensure!(
			existing["operation_id"] == operation.to_string()
				&& existing["attempt_id"] == attempt_id.to_string()
				&& existing["state"] == "pending",
			"isolated create intent does not match active attempt"
		);
		save(
			&path,
			&json!({
				"operation_id": operation.to_string(),
				"attempt_id": attempt_id.to_string(),
				"pod_name": format!("operation-{operation}"),
				"state": "refused_no_create",
				"kube_status_code": status_code,
				"kube_reason": reason,
			}),
		)?;
		Ok(())
	}

	pub(crate) fn clear_isolated_create_intent(&self, operation: Uuid) -> anyhow::Result<()> {
		let dir = self.isolated_intent_dir();
		crate::journal::remove(&self.isolated_intent_path(operation))?;
		if let Ok(handle) = File::open(&dir) {
			handle.sync_all()?;
		}
		Ok(())
	}

	/// Clear a create-intent file only when the registered allocation's
	/// `attempt_id` matches the pending intent's `attempt_id`, preventing an
	/// older Pod from clearing a newer attempt's create intent.
	pub(crate) fn clear_isolated_create_intent_for_attempt(
		&self,
		operation: Uuid,
		attempt_id: Option<Uuid>,
	) -> anyhow::Result<()> {
		let path = self.isolated_intent_path(operation);
		if !path.try_exists()? {
			return Ok(());
		}
		let Ok(intent) = read(&path) else {
			return Ok(());
		};
		if let Ok(intent_attempt) = identity(&intent["attempt_id"])
			&& attempt_id != Some(intent_attempt)
		{
			return Ok(());
		}
		self.clear_isolated_create_intent(operation)
	}

	/// Reconcile a stale create-intent file only when a durable allocation
	/// record on disk matches the exact `(operation, attempt_id, runner_instance)`
	/// of this intent (e.g. after power loss between saving the allocation record
	/// and syncing the intent directory unlink). Never clears a pending attempt
	/// using an older allocation from a prior attempt or instance.
	fn allocation_recorded_for_intent(&self, intent_path: &Path, operation: Uuid) -> Reply<bool> {
		let Ok(intent) = read(intent_path) else {
			return Ok(false);
		};
		let Ok(attempt_id) = identity(&intent["attempt_id"]) else {
			return Ok(false);
		};
		let instance = self.index()?.instance;
		if !intent["runner_instance"].is_null()
			&& identity(&intent["runner_instance"]).ok() != Some(instance)
		{
			return Ok(false);
		}
		let dir = self.root.join("allocations");
		if !dir.try_exists().map_err(|_| unavailable())? {
			return Ok(false);
		}
		for path in files(&dir).map_err(|_| unavailable())? {
			if path.extension().is_none_or(|ext| ext != "json") {
				continue;
			}
			if let Ok(record) = read(&path)
				&& identity(&record["operation_id"]).ok() == Some(operation)
				&& identity(&record["attempt_id"]).ok() == Some(attempt_id)
				&& identity(&record["runner_instance"]).ok() == Some(instance)
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// A missing Pod is not a proof for an allocation still awaiting retirement,
	/// nor for an unresolved isolated create intent.
	pub(crate) fn isolated_stop_pending(&self, operation: Option<Uuid>) -> Reply<bool> {
		let intent_pending = match operation {
			Some(op) => {
				let path = self.isolated_intent_path(op);
				if path.try_exists().map_err(|_| unavailable())?
					&& intent_file_unresolved(&path, Some(op))
				{
					if self.allocation_recorded_for_intent(&path, op)? {
						let _ = self.clear_isolated_create_intent(op);
						false
					} else {
						true
					}
				} else {
					false
				}
			}
			None => {
				let dir = self.isolated_intent_dir();
				if dir.try_exists().map_err(|_| unavailable())? {
					let mut any_pending = false;
					for path in files(&dir).map_err(|_| unavailable())? {
						if path.extension().is_none_or(|ext| ext != "json") {
							continue;
						}
						if !intent_file_unresolved(&path, None) {
							continue;
						}
						let op = read(&path)
							.ok()
							.and_then(|v| identity(&v["operation_id"]).ok());
						if let Some(op) = op
							&& self.allocation_recorded_for_intent(&path, op)?
						{
							let _ = self.clear_isolated_create_intent(op);
							continue;
						}
						any_pending = true;
						break;
					}
					any_pending
				} else {
					false
				}
			}
		};
		if intent_pending {
			return Ok(true);
		}
		let index = self.index()?;
		let state = index.state.lock().map_err(|_| unavailable())?;
		Ok(match operation {
			Some(op) => state
				.unconfirmed
				.range((op, Uuid::nil())..=(op, Uuid::max()))
				.next()
				.is_some(),
			None => !state.unconfirmed.is_empty(),
		})
	}

	/// Whether the stop of a Pod's writer was proved before.
	pub(crate) fn stop_recorded_for(&self, uid: &str) -> bool {
		identity(&json!(uid))
			.and_then(|id| read(&self.allocation_path(id)))
			.is_ok_and(|record| record["writer_stopped"] == true)
	}

	/// A forced deletion can remove the finalizer and the provider's times.
	/// Keep missing billing evidence visible, even after a node proof lets us
	/// stop watching this UID. Never substitute a locally estimated receipt.
	pub(crate) async fn reconcile_absent_allocation(
		&self,
		name: &str,
		uid: &str,
		stopped: bool,
	) -> Reply<()> {
		let Ok(id) = Uuid::parse_str(uid) else {
			return Ok(());
		};
		let _lock = self.allocation_lock.lock().await;
		let path = self.allocation_path(id);
		let mut record = match read(&path) {
			Ok(record) => record,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
			Err(_) => return Err(unavailable()),
		};
		if record["pod_name"] != name || record["allocation_id"] != uid {
			return Err(unavailable());
		}
		if record["released"] == true {
			return Ok(());
		}
		confirm(&self.root, self.index()?.instance).map_err(|_| unavailable())?;
		record["cleanup_ready"] = json!(true);
		record["stop_requested"] = json!(true);
		record["writer_stopped"] = json!(stopped || record["writer_stopped"] == true);
		if record["receipt"].is_null() && record["unused"] != true {
			record["pending_reason"] = json!("allocation provider identity/evidence lost");
			record["evidence_lost"] = json!(true);
		}
		record["released"] = json!(true);
		save(&path, &record).map_err(unwritten)
	}

	/// Delete an isolated Pod. A Pod whose time is charged first gives its
	/// receipt, so this also works before the monitor runs. `stopped` says that
	/// its writer has proved to be stopped; the end of the Pod then only matters
	/// for the receipt, which may come later.
	pub(crate) async fn dispose(&self, pod: &Pod, stopped: bool) -> anyhow::Result<()> {
		let name = pod.metadata.name.as_deref().context("missing Pod name")?;
		let uid = pod.metadata.uid.as_deref().context("missing Pod UID")?;
		let Some(id) = self.register_allocation(pod).await? else {
			return self.kube.delete(name, uid, DELETE_WAIT).await;
		};
		{
			let _lock = self.allocation_lock.lock().await;
			let path = self.allocation_path(id);
			let mut record = read(&path)?;
			record["cleanup_ready"] = json!(true);
			record["stop_requested"] = json!(true);
			record["writer_stopped"] = json!(stopped || record["writer_stopped"] == true);
			save(&path, &record)?;
		}
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing instance"))?
			.instance;
		let execution = name.starts_with("scratch-");
		let wait = if stopped { STOPPED_WAIT } else { DELETE_WAIT };
		let deadline = tokio::time::Instant::now() + wait;
		// The finalizer keeps the Pod, so this times out after the request was accepted.
		let mut asked = self.kube.delete(name, uid, Duration::from_secs(1)).await;
		loop {
			let held = self
				.kube
				.get(name)
				.await?
				.filter(|held| held.metadata.uid.as_deref() == Some(uid));
			if let Some(held) = &held
				&& held.metadata.deletion_timestamp.is_none()
			{
				// Only a request without an answer is worth another try here.
				if let Err(error) = &asked
					&& !error.is::<tokio::time::error::Elapsed>()
				{
					return asked;
				}
				anyhow::ensure!(
					tokio::time::Instant::now() < deadline,
					"Kubernetes did not accept the Pod deletion"
				);
				asked = self.kube.delete(name, uid, Duration::from_secs(5)).await;
				tokio::time::sleep(Duration::from_millis(250)).await;
				continue;
			}
			if let Err(error) = self.observe_provider(id, instance).await {
				if execution {
					return Err(error);
				}
				tracing::warn!(%id, %error, "allocation provider unavailable");
			}
			if held.is_none() {
				if execution {
					let record = read(&self.allocation_path(id))?;
					anyhow::ensure!(record["released"] == true, "allocation release unconfirmed");
				}
				let confirmed = stopped
					|| read(&self.allocation_path(id)).is_ok_and(|r| {
						r["writer_stopped"] == true
							|| r["unused"] == true
							|| identity(&r["operation_id"])
								.is_ok_and(|op| has_verified_terminal_receipt(&r, op))
					});
				anyhow::ensure!(confirmed, "isolated Pod disappeared without stop proof");
				return Ok(());
			}
			if tokio::time::Instant::now() >= deadline {
				anyhow::ensure!(stopped && !execution, "the Pod has not ended");
				return Ok(());
			}
			tokio::time::sleep(Duration::from_millis(250)).await;
		}
	}

	async fn observe_provider(&self, id: Uuid, instance: Uuid) -> anyhow::Result<()> {
		let path = self.allocation_path(id);
		let previous = read(&path)?;
		let name = previous["pod_name"].as_str().ok_or_else(invalid)?;
		let operation = identity(&previous["operation_id"])?;
		anyhow::ensure!(
			name == format!("operation-{operation}")
				|| name == format!("acp-job-{operation}")
				|| (previous["area_id"] == previous["operation_id"]
					&& crate::execution_pod::pod_name(
						&json!({"placement":{"pod_id":operation, "pod_generation":previous["epoch"]}})
					)
					.is_ok_and(|expected| name == expected)),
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
			if v["receipt"].is_null() && v["unused"] != true {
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
		if node_lost(&pod) {
			v["writer_stopped"] = json!(true);
		}
		let draining = !metadata["deletionTimestamp"].is_null();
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
				.remove("evidence_lost");
			if over(&pod) {
				v["writer_stopped"] = json!(true);
			}
			v.as_object_mut()
				.ok_or_else(invalid)?
				.remove("pending_reason");
		} else if v["receipt"].is_null() && draining && never_ran(&pod) {
			// Nothing ran, so there is nothing to charge and no receipt to deliver.
			v["unused"] = json!(true);
			v["acknowledged"] = json!(true);
			v.as_object_mut()
				.ok_or_else(invalid)?
				.remove("pending_reason");
		} else if draining && (node_lost(&pod) || over(&pod)) {
			// The Pod's status is final, so waiting longer brings no evidence.
			v["evidence_lost"] = json!(true);
			v["pending_reason"] = json!("the Pod ended without the times of its containers");
		} else if v["stop_requested"] == true || over(&pod) {
			v["pending_reason"] = json!("provider start/stop evidence unavailable");
		}
		let lost = v["evidence_lost"] == true;
		let cleanup = v["cleanup_ready"] == true
			&& (v["idle_cleanup_ready"] != true
				|| draining || v["stop_requested"] == true
				|| !v["receipt"].is_null());
		if cleanup || (lost && v["writer_stopped"] == true) {
			v["stop_requested"] = json!(true);
		}
		save(&path, &v)?;
		drop(lock);
		if lost && name.starts_with("scratch-") && !node_lost(&pod) {
			// Keep the finalizer while Kubernetes still owes this Execution
			// Pod's terminal timestamps. The next observation can retry.
			anyhow::bail!("Execution Pod allocation evidence is incomplete");
		}
		if !(cleanup || lost && v["writer_stopped"] == true) {
			return Ok(());
		}
		if !draining {
			// The receipt finalizer intentionally keeps the Pod visible until the next pass.
			self.kube
				.delete(name, &id.to_string(), Duration::from_secs(2))
				.await?;
		} else if lost || !v["receipt"].is_null() || v["unused"] == true {
			let mut finalizers = metadata["finalizers"]
				.as_array()
				.cloned()
				.unwrap_or_default();
			finalizers.retain(|s| s != RECEIPT_FINALIZER);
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

	/// A container the kubelet never started leaves no evidence, and the one
	/// that ran is still charged.
	#[test]
	fn a_receipt_covers_the_containers_that_ran() {
		let status = |name: &str, id: &str, finished: Value| {
			json!({"name": name, "containerID": id, "restartCount": 0,
				"state": {"terminated": {"exitCode": 137, "finishedAt": finished}}})
		};
		let pod = |phase: &str| {
			json!({
				"spec": {"nodeName": "test", "containers": [{"name": "execution"}, {"name": "stage"}]},
				"status": {
					"phase": phase,
					"startTime": "2026-12-01T00:00:00Z",
					"containerStatuses": [
						status("execution", "", Value::Null),
						status("stage", "containerd://a", json!("2026-12-01T00:00:07Z")),
					]
				}
			})
		};
		let receipt = provider_receipt(&json!({}), &pod("Failed")).unwrap();
		assert_eq!(receipt["ended_at"], "2026-12-01T00:00:07Z");
		assert_eq!(
			receipt["evidence"]["containers"].as_array().unwrap().len(),
			1
		);
		assert!(!never_ran(&pod("Failed")));
		// The kubelet lost track of the other container, so its time is unknown.
		let mut unknown = pod("Failed");
		unknown["status"]["containerStatuses"][0]["state"]["terminated"]["reason"] =
			json!("ContainerStatusUnknown");
		assert!(provider_receipt(&json!({}), &unknown).is_none());
		// The other container may still start.
		assert!(provider_receipt(&json!({}), &pod("Running")).is_none());
	}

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
	fn provider_evidence_matches_the_fixed_vector_and_rejects_restarts() {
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

	#[tokio::test]
	async fn older_unresolved_intent_cannot_be_cleared_by_subsequent_refusal() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let _ = initialize(root).unwrap();
		let op = Uuid::new_v4();
		let path = root.join("isolated-intents").join(format!("{op}.json"));
		let attempt_1 = Uuid::new_v4();
		save(
			&path,
			&json!({
				"operation_id": op.to_string(),
				"attempt_id": attempt_1.to_string(),
				"pod_name": format!("operation-{op}"),
				"state": "pending",
			}),
		)
		.unwrap();
		assert!(intent_file_unresolved(&path, Some(op)));

		// A forged or non-definitive status code (409) stays unresolved.
		let bad_409 = root.join("isolated-intents").join("bad-409.json");
		save(
			&bad_409,
			&json!({
				"operation_id": op.to_string(),
				"attempt_id": attempt_1.to_string(),
				"pod_name": format!("operation-{op}"),
				"state": "refused_no_create",
				"kube_status_code": 409,
				"kube_reason": "AlreadyExists",
			}),
		)
		.unwrap();
		assert!(intent_file_unresolved(&bad_409, Some(op)));

		// A valid definitive 422 refusal proof resolves only that operation's intent.
		let good_422 = root.join("isolated-intents").join("good-422.json");
		save(
			&good_422,
			&json!({
				"operation_id": op.to_string(),
				"attempt_id": attempt_1.to_string(),
				"pod_name": format!("operation-{op}"),
				"state": "refused_no_create",
				"kube_status_code": 422,
				"kube_reason": "Invalid",
			}),
		)
		.unwrap();
		assert!(!intent_file_unresolved(&good_422, Some(op)));
		assert!(intent_file_unresolved(&good_422, Some(Uuid::new_v4())));
	}

	#[test]
	fn upgraded_released_allocation_with_verified_terminal_receipt_is_confirmed_stopped() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let index = initialize(root).unwrap();
		let instance = index.instance;
		drop(index);

		let id = Uuid::new_v4();
		let op = Uuid::new_v4();
		let mut receipt = json!({
			"protocol": "aidash-allocation/1",
			"allocation_id": id,
			"runner_instance": instance,
			"tenant": "tenant-a",
			"area_id": op,
			"epoch": 1,
			"operation_id": op,
			"started_at": "2026-12-01T00:00:00Z",
			"ended_at": "2026-12-01T00:00:07Z",
			"evidence": {
				"pod_uid": id,
				"start_time": "2026-12-01T00:00:00Z",
				"containers": [{
					"name": "stage",
					"finished_at": "2026-12-01T00:00:07Z"
				}]
			}
		});
		receipt["digest"] = json!(allocation_digest(&receipt));

		// Pre-upgrade released stage-only allocation: no `writer_stopped`, valid receipt.
		let path = root.join("allocations").join(format!("{id}.json"));
		save(
			&path,
			&json!({
				"allocation_id": id,
				"runner_instance": instance,
				"pod_name": format!("operation-{op}"),
				"operation_id": op,
				"released": true,
				"acknowledged": true,
				"receipt": receipt,
			}),
		)
		.unwrap();

		let recovered = initialize(root).unwrap();
		assert!(
			recovered.state.lock().unwrap().unconfirmed.is_empty(),
			"verified terminal receipt on released allocation must prove stop on upgrade"
		);
		drop(recovered);

		// Without a verified receipt (or if evidence_lost), released allocation stays unconfirmed.
		let bad_id = Uuid::new_v4();
		let bad_op = Uuid::new_v4();
		save(
			&root.join("allocations").join(format!("{bad_id}.json")),
			&json!({
				"allocation_id": bad_id,
				"runner_instance": instance,
				"pod_name": format!("operation-{bad_op}"),
				"operation_id": bad_op,
				"released": true,
				"cleanup_ready": true,
			}),
		)
		.unwrap();
		let recovered_bad = initialize(root).unwrap();
		assert!(
			recovered_bad
				.state
				.lock()
				.unwrap()
				.unconfirmed
				.contains(&(bad_op, bad_id)),
			"released allocation without verified receipt or writer_stopped must stay unconfirmed"
		);
	}
}
