//! UID-fenced execution and durable command receipts.
mod acp;
mod control;
mod suspend;
use crate::runtime::SandboxRuntime;
use crate::{
	Controller, Failure, Reply, bad,
	journal::{read, save},
	kube_transport::{Exec, Outcome},
	now,
	refusal::{unreadable, unwritten},
	task_pods::thread_clears,
	unavailable,
};
use aidash_runner_proof::{request_identity, verify_receipt};
use aidash_runner_protocol::{
	CommandRequest, CommandResult, PodReceipt,
	task::{DELEGATED_AUTH_CPU_MILLIS, DELEGATED_AUTH_MEMORY_BYTES, Stopped},
	version::{HelperManifest, HelperProtocolVersion},
};
use axum::http::StatusCode;
use base64::{
	Engine,
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::PathBuf, time::Duration};
pub(crate) use suspend::discarded;
use uuid::Uuid;

mod script;

const HELPER: &str = "/.aidash-helpers/aidash-pod-helper";
const BASE: &str = "/opt/aidash/aidash-pod-helper";
/// What a helper must offer before its Pod runs work, one name for each family
/// of operations the Runner calls.
const HELPER_OPERATIONS: [&str; 18] = [
	"acp-control",
	"bootstrap",
	"checkpoint",
	"files",
	"guest-exec",
	"mcp_session",
	"network-canary",
	"packages",
	"scratch-archive",
	"scratch-fingerprint",
	"scratch-restore",
	"prepare",
	"probe",
	"rebind-task",
	"terminate-all",
	"stop",
	"stop-command",
	"supervise",
];

fn command_code(req: &CommandRequest, kind: &str) -> Reply<(String, bool)> {
	match &req.code {
		aidash_runner_protocol::CommandCode::Script(code) => Ok((code.clone(), false)),
		aidash_runner_protocol::CommandCode::Tests { isolated_tests }
			if kind == "shell"
				&& !req.background
				&& !req.notify_on_exit
				&& req.proxy_credential.is_none()
				&& req.duty_thread_id.is_none()
				&& req.expected_session_id.is_none()
				&& req.cwd.is_none()
				&& matches!(req.timeout_seconds, Some(1..=300)) =>
		{
			Ok((isolated_tests.command().to_owned(), true))
		}
		_ => Err(bad()),
	}
}

#[cfg(test)]
#[test]
fn investigation_rejects_proxy_sessions_and_background_execution() {
	let mut command:CommandRequest = serde_json::from_value(json!({"code":{"isolated_tests":"cargo"},"run_id":"fixture","operation_id":"test","scratch_space_id":"s","timeout_seconds":30})).unwrap();
	assert_eq!(
		command_code(&command, "shell").unwrap(),
		("cargo test --offline --locked".to_owned(), true)
	);
	assert!(command_code(&command, "python_cell").is_err());
	command.background = true;
	assert!(command_code(&command, "shell").is_err());
	command.background = false;
	command.proxy_credential = Some(aidash_runner_protocol::EgressCredential("synthetic".into()));
	assert!(command_code(&command, "shell").is_err());
}

fn compatible_helper(helper: &HelperManifest) -> bool {
	helper.protocol_version.is_supported()
		&& HELPER_OPERATIONS
			.iter()
			.all(|&s| helper.capabilities.contains(s))
}

/// How long a session's interpreter may take to end before its Pod is stopped.
const INTERPRETER_STOP: Duration = Duration::from_secs(15);
/// Seconds after which the Runner backs up the time limit of a Background process
/// (ADR 0148).
const BACKGROUND_GRACE: u64 = 60;
/// How long an interpreter that does not end keeps its Pod while another cell
/// there has no saved result.
const CELL_RESULT_GRACE: f64 = 60.;
/// The most output the Pod helper returns at once.
const OUTPUT_CHUNK: usize = 262144;
/// What an Agent reads about a command that ended with its Pod's memory.
const OUT_OF_MEMORY: &str = "The Task Pod ran out of memory and was stopped. \
	Files written after its last saved checkpoint are lost.";
/// How long a request waits for Kubernetes to finish the deletion of a claim.
pub(crate) const CLAIM_WAIT: Duration = Duration::from_secs(5);
fn fail(code: &str) -> Failure {
	crate::refusal(StatusCode::CONFLICT, code.into(), &code.replace('_', " "))
}
pub(crate) fn settings_mismatch() -> Failure {
	fail("settings_mismatch")
}
pub(crate) fn request_digest(b: &Value) -> String {
	request_identity(b)
}
pub(crate) fn validate_tenant(tenant: &str) -> Reply<&str> {
	named(tenant)
}
pub(crate) fn has_acp_auth_container(pod: &Pod) -> bool {
	pod.spec
		.as_ref()
		.is_some_and(|spec| spec.containers.iter().any(|c| c.name == "acp-auth"))
}

pub(crate) fn settings_hash(b: &Value, claim_name: &str, tenant: &Value) -> Reply<String> {
	let image = field(b, "image")?;
	let docker = b["docker_enabled"].as_bool().ok_or_else(bad)?;
	let memory = b["memory_bytes"].as_u64().ok_or_else(bad)?;
	let cpu = b["cpu_millis"]
		.as_u64()
		.or_else(|| b["cpu"].as_u64()?.checked_mul(1000))
		.ok_or_else(bad)?;
	let delegated_auth = b["delegated_auth"].as_bool().unwrap_or(false);
	let mut key = json!({
		"image": image,
		"docker": docker,
		"memory": memory,
		"cpu": cpu,
		"tenant": tenant,
		"claim": claim_name,
	});
	if let Some([arch]) = b["architectures"].as_array().map(Vec::as_slice) {
		key["arch"] = arch.clone();
	}
	if delegated_auth {
		key["delegated_auth"] = json!(true);
		key["delegated_auth_cpu_millis"] = json!(DELEGATED_AUTH_CPU_MILLIS);
		key["delegated_auth_memory_bytes"] = json!(DELEGATED_AUTH_MEMORY_BYTES);
	}
	Ok(request_identity(&key))
}
fn field<'a>(b: &'a Value, key: &str) -> Reply<&'a str> {
	named(b[key].as_str().unwrap_or_default())
}
fn named(s: &str) -> Reply<&str> {
	if s.is_empty() || s.contains('\0') {
		return Err(bad());
	}
	Ok(s)
}
fn canonical(s: &str) -> Reply<&str> {
	if Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s) {
		Ok(s)
	} else {
		Err(bad())
	}
}
pub(crate) fn allocation(b: &Value) -> Reply<String> {
	let p = &b["placement"];
	// Only the purge of a Space from before Task Pods has none.
	if p.is_null() {
		return Ok(field(b, "scratch_space_id")?.into());
	}
	Ok(format!(
		"task-{}-{}",
		canonical(field(p, "pod_id")?)?,
		p["pod_generation"].as_u64().ok_or_else(bad)?
	))
}
fn name(id: &str) -> String {
	format!("scratch-{}", &hex::encode(Sha256::digest(id))[..48])
}
pub(crate) fn pod_name(b: &Value) -> Reply<String> {
	Ok(name(&allocation(b)?))
}
pub(crate) fn active(r: &Value) -> bool {
	matches!(r["status"].as_str(), Some("queued" | "running")) || r["stop_pending"] == true
}
/// Whether an operation keeps its Pod from stopping as idle. What an ended
/// command left behind has no time limit and stops with the Pod (ADR 0181).
fn holds_pod(r: &Value) -> bool {
	active(r) && r["kind"] != "left"
}
/// Whether nothing proved yet how the process of an operation ended.
fn unproven(r: &Value) -> bool {
	matches!(r["status"].as_str(), Some("queued" | "running"))
}
/// Check identity and terminal phases even while the Pod is pending.
fn check_incarnation(pod: &Pod, uid: &str) -> Reply<()> {
	if pod_uid(pod)? != uid || crate::task_pods::live::ended(pod) {
		return Err(discarded());
	}
	if pod.metadata.deletion_timestamp.is_some() {
		return Err(fail("termination_unconfirmed"));
	}
	Ok(())
}

fn live_incarnation(pod: &Pod, uid: &str) -> Reply<()> {
	check_incarnation(pod, uid)?;
	if pod.status.as_ref().and_then(|s| s.phase.as_deref()) != Some("Running") {
		return Err(unavailable());
	}
	Ok(())
}
/// Whether the journal still proves the admission of the Pod `uid`.
#[cfg(test)]
fn guard_matches_command(state: &Value, record: &Value) -> bool {
	record["pod_uid"].as_str().is_some_and(|uid| {
		!uid.is_empty() && state["pod_uid"] == uid && state["guard"]["pod_uid"] == uid
	})
}

fn already_admitted(state: &Value, uid: &str, claim_uid: Option<&str>) -> bool {
	state["admitted"] == true
		&& state["admitted_pod_uid"] == uid
		&& state["pod_uid"] == uid
		&& claim_uid.is_some_and(|claim| state["claim_uid"] == claim)
		&& state["guard_terminated"] != true
		&& state["unconfirmed_stop"] != true
}
/// The reply about an operation of the Space `space`.
pub(crate) fn reply(space: &str, record: &Value) -> Reply<CommandResult> {
	let mut reply: CommandResult =
		serde_json::from_value(record.clone()).map_err(|_| unavailable())?;
	// The journal names the Pod incarnation there.
	reply.scratch_space_id = Some(space.to_owned());
	if record["kind"] == "python_cell" {
		reply.session_id = record["session_operation_id"]
			.as_str()
			.and_then(|id| Uuid::parse_str(id).ok());
		if record["status"] == "completed" && record["exit_code"] == 0 {
			let result = record["stdout"]
				.as_str()
				.and_then(|s| STANDARD.decode(s).ok())
				.and_then(|d| serde_json::from_slice(&d).ok());
			reply.python_result = Some(result.unwrap_or_else(
				|| json!({"status":"failed","code":"python_result_invalid","message":"Python result was unavailable or truncated"}),
			));
		}
	}
	Ok(reply)
}
/// What the helper of a Pod proves about the process of an operation.
#[derive(Debug, PartialEq)]
enum Proof {
	/// It ended, as this receipt says.
	Ended(Value),
	/// Its supervisor gave up on ending it.
	Unconfirmed,
	Missing,
}
fn proof(r: &Value, result: Value) -> Proof {
	let authentic =
		serde_json::from_value::<HelperProtocolVersion>(result["protocol_version"].clone())
			.is_ok_and(HelperProtocolVersion::is_supported)
			&& r["operation_id"] == result["operation_id"]
			&& r["run_id"] == result["run_id"]
			&& r["result_proof_key"]
				.as_str()
				.is_some_and(|k| !k.is_empty() && verify_receipt(&result, k.as_bytes()));
	match result["status"].as_str() {
		Some("timed_out" | "stopped" | "completed") if authentic => Proof::Ended(result),
		Some("termination_unconfirmed") if authentic => Proof::Unconfirmed,
		_ => Proof::Missing,
	}
}
/// A request to end an operation.
#[derive(Clone, Copy)]
pub(crate) struct Stop<'a> {
	reason: &'a str,
	/// It also ends what a command left running when it ended by itself.
	left: bool,
}
impl<'a> Stop<'a> {
	pub(crate) fn operation(reason: &'a str) -> Self {
		Self {
			reason,
			left: false,
		}
	}
	pub(crate) fn with_left(reason: &'a str) -> Self {
		Self { reason, left: true }
	}
	/// The request a record still has to carry out.
	fn recorded(r: &'a Value) -> Option<Self> {
		Some(Self {
			reason: r["requested_stop_reason"].as_str()?,
			left: r["stop_left"] == true,
		})
	}
	/// Add the request to a record. The first one names the reason, but the time
	/// limit gives way to anyone's request. What must end is never taken back.
	fn record(self, r: &mut Value) {
		r["stop_pending"] = json!(true);
		if matches!(
			r["requested_stop_reason"].as_str(),
			None | Some("timed_out")
		) {
			r["requested_stop_reason"] = json!(self.reason);
		}
		if self.left {
			r["stop_left"] = json!(true);
		}
	}
}
/// Bring the stop of the journal's `current` record into the `ended` one, which
/// may be older: a stop can arrive while the Pod answers.
fn keep_stop(current: &Value, ended: &mut Value) {
	for key in ["requested_stop_reason", "stop_left"] {
		if let Some(value) = current.get(key) {
			ended[key] = value.clone()
		}
	}
	if ended["status"] == "stopped" {
		ended["stop_reason"] = ended["requested_stop_reason"].clone()
	}
}
/// What one look at the Pod says about an operation.
enum Look {
	/// Nothing its record does not show.
	Recorded(Value),
	/// Its process ended, and the record does not show it yet.
	Ended { record: Value, receipt: Value },
	/// Only the end of the Pod still ends its process.
	Unconfirmed(Value),
}
fn verify_guest(
	runtime: &dyn SandboxRuntime,
	report: &Value,
	docker: bool,
	limit: u64,
) -> Reply<()> {
	let failed = || fail("admission_failed");
	if report["uid"] != 0
		|| !runtime.verify_kernel(report)
		|| report["no_new_privs"] != 1
		|| report["raw_socket"] != docker
		|| [
			"system_absent",
			"service_account_absent",
			"user_namespace_blocked",
			"proc_root_blocked",
			"control_environ_blocked",
			"helpers_read_only",
		]
		.iter()
		.any(|&k| report[k] != true)
		|| report["root_writable"] != true && report["root_full"] != true
	{
		return Err(failed());
	}
	if !docker
		&& (report["process_limit"] != json!([limit, limit])
			|| report["process_limit_locked"] != true
			|| report["process_limit_unraiseable"] != true
			|| limit <= 64 && report["fork_denied"] != true)
	{
		return Err(failed());
	}
	let control = (1 << 19) | (1 << 24);
	let special = (1 << 12) | (1 << 13) | (1 << 21);
	for key in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"] {
		let caps = report["caps"][key].as_u64().ok_or_else(failed)?;
		if caps & control != 0
			|| (!docker && caps & (special | (1 << 18)) != 0)
			|| (docker
				&& matches!(key, "CapPrm" | "CapEff" | "CapBnd")
				&& caps & special != special)
		{
			return Err(failed());
		}
	}
	Ok(())
}
fn token() -> String {
	format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}
/// The credentials the server issues to commands and sessions in a Task Pod, all
/// written as `KIND.space.tenant.id.random` (its `egress_credentials`).
const POD_CREDENTIALS: [&str; 6] = [
	"aidash-run-v1",
	"aidash-harness-v1",
	"aidash-preparation-v1",
	"aidash-browser-v1",
	"aidash-script-v1",
	"aidash-inline-script-v1",
];
fn proxy(config: &Value, c: &str) -> Reply<String> {
	if !(1..=512).contains(&c.len())
		|| !c
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
	{
		return Err(bad());
	}
	let mut endpoint = &config["proxy_endpoint"];
	if let Some(map) = config["tenant_proxy_endpoints"]
		.as_object()
		.filter(|m| !m.is_empty())
	{
		let pieces = c.split('.').collect::<Vec<_>>();
		let [kind, _, tenant, _, _] = pieces.as_slice() else {
			return Err(bad());
		};
		if !POD_CREDENTIALS.contains(kind) {
			return Err(bad());
		}
		let tenant = String::from_utf8(URL_SAFE_NO_PAD.decode(tenant).map_err(|_| bad())?)
			.map_err(|_| bad())?;
		endpoint = map.get(&tenant).unwrap_or(endpoint)
	}
	let host = endpoint
		.as_str()
		.and_then(|e| e.strip_prefix("http://"))
		.filter(|s| !s.is_empty() && !s.contains(['@', '\r', '\n']))
		.ok_or_else(unavailable)?;
	Ok(format!("http://aidash:{c}@{host}"))
}
/// What the journal keeps about a command besides its request.
pub(crate) struct Start {
	pub(crate) kind: &'static str,
	/// Identifies the caller's request when the Runner rewrote it.
	pub(crate) client_digest: Option<String>,
	/// The interpreter session a cell runs in.
	pub(crate) session: Option<String>,
	/// What a script runs from.
	pub(crate) staged: Option<Staged>,
}
/// The files of a script, put into its Pod before it starts.
pub(crate) struct Staged {
	pub(crate) folder: String,
	/// The digest of the image the script runs in.
	pub(crate) image: String,
	/// Whether it neither sees nor leaves files in the Pod.
	pub(crate) private_files: bool,
}
impl Controller {
	/// The controller of one Pod incarnation: its journal and the placement
	/// every exec in it is fenced with.
	pub(crate) fn execution_scope(&self, body: &Value) -> Reply<Self> {
		let mut scope = self.clone();
		let p = &body["placement"];
		if !p.is_null() {
			let id = canonical(field(p, "pod_id")?)?;
			scope.journal_lock = self.pod_lock(id)?;
			scope.root = self
				.global_root
				.join("task-pods")
				.join(id)
				.join(allocation(body)?);
			scope.placement = Some(p.clone());
		}
		Ok(scope)
	}
	/// What `pods/ensure` proved and `pods/stop` confirmed about the Pod of a
	/// placement; null when this Runner started none.
	pub(crate) fn space_record(&self, placement: &Value) -> Reply<Value> {
		let body = json!({"placement":placement});
		let path = self.execution_scope(&body)?.space_file(&pod_name(&body)?);
		match read(&path) {
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
			record => record.map_err(|_| unavailable()),
		}
	}
	/// Recheck the placement and lease in the guest immediately before a new
	/// operation starts. Existing supervisors still allow result and stop calls.
	pub(crate) fn fence_exec(&self, command: Vec<String>) -> Reply<Vec<String>> {
		let (placement, deadline) = self.open_lease()?;
		if self.read_deadline.is_none() {
			self.require_running(placement)?;
		}
		let mut guarded = vec![
			BASE.into(),
			"fenced-exec".into(),
			placement.to_string(),
			deadline.to_string(),
		];
		guarded.extend(command);
		Ok(guarded)
	}
	/// The output a command may keep. A script's has a frame around it.
	fn output_limit(&self, kind: &Value) -> u64 {
		if kind == crate::script::KIND {
			crate::script::OUTPUT_BYTES as u64
		} else {
			self.config["output_bytes"].as_u64().unwrap_or(8388608)
		}
	}
	/// The placement of this scope and the deadline of its lease, which must not
	/// have ended.
	fn open_lease(&self) -> Reply<(&Value, u64)> {
		let stale = || fail("stale_generation");
		let placement = self.placement.as_ref().ok_or_else(stale)?;
		if let Some(deadline) = self.read_deadline {
			if deadline <= now() as u64 {
				return Err(stale());
			}
			return Ok((placement, deadline));
		}
		let dir = self.root.parent().ok_or_else(stale)?;
		let generation = placement["pod_generation"].as_u64().ok_or_else(stale)?;
		let deadline = read(&dir.join(format!("lease-{generation}.json")))
			.map_err(|_| stale())?
			.as_u64()
			.ok_or_else(stale)?;
		if deadline <= now() as u64 {
			return Err(stale());
		}
		Ok((placement, deadline))
	}
	pub(crate) fn touch(&self, pod: &str, uid: &str) -> Reply<()> {
		let path = self.space_file(pod);
		if path.try_exists().map_err(|_| unavailable())? {
			let mut s = read(&path).map_err(|_| unavailable())?;
			if s["pod_uid"] == uid && s["admitted"] == true {
				s["last_command_at"] =
					json!(s["last_command_at"].as_f64().unwrap_or(0.).max(now()));
				save(&path, &s).map_err(unwritten)?;
			}
		}
		Ok(())
	}
	pub(crate) fn run_fence(&self, space: &str, run: &str) -> PathBuf {
		let key = hex::encode(Sha256::digest(format!(
			"[{}, {}]",
			json!(space),
			json!(run)
		)));
		self.root
			.join("execution-v2-python")
			.join(format!("{key}.stopped"))
	}
	pub(crate) fn command_file(&self, id: &str) -> Reply<PathBuf> {
		canonical(id.strip_suffix(".left").unwrap_or(id))?;
		Ok(self.root.join("execution-v2").join(format!("{id}.json")))
	}
	pub(crate) fn space_file(&self, pod: &str) -> PathBuf {
		self.root
			.join("execution-v2-spaces")
			.join(format!("{pod}.json"))
	}
	/// Task operation journals are scoped to an incarnation. Allocation receipts
	/// are shared with the other Pod families and use the Runner's global index.
	fn allocation_owner(&self) -> Self {
		let mut owner = self.clone();
		owner.root.clone_from(&self.global_root);
		owner.placement = None;
		owner
	}
	fn guard_file(&self, uid: &str) -> PathBuf {
		let key = hex::encode(Sha256::digest(uid.as_bytes()));
		self.root
			.join("execution-v2-guards")
			.join(format!("{key}.json"))
	}
	fn guard_phase(guard: &Value) -> u8 {
		match guard["container_name"].as_str() {
			Some("execution") => 2,
			Some("helpers") => 1,
			_ => 0,
		}
	}
	fn guard_identity_matches(a: &Value, b: &Value) -> bool {
		a["pod_uid"].as_str().is_some_and(|u| !u.is_empty())
			&& a["pod_uid"] == b["pod_uid"]
			&& a["container_name"] == b["container_name"]
			&& a["container_id"] == b["container_id"]
	}
	/// Immutable positive termination-proof marker keyed by exact physical
	/// container identity `(uid, container_name, container_id)` so neither a
	/// concurrent stale binding save nor an earlier init-phase proof can ever
	/// downgrade or spoof the execution container's stop proof.
	fn guard_terminated_file(&self, uid: &str, guard: &Value) -> PathBuf {
		let container_name = guard["container_name"].as_str().unwrap_or("");
		let container_id = guard["container_id"].as_str().unwrap_or("");
		let mut hasher = Sha256::new();
		hasher.update(uid.as_bytes());
		hasher.update(b"\0");
		hasher.update(container_name.as_bytes());
		hasher.update(b"\0");
		hasher.update(container_id.as_bytes());
		let key = hex::encode(hasher.finalize());
		self.root
			.join("execution-v2-guards")
			.join(format!("{key}.terminated.json"))
	}
	/// Record the node-guard binding (advancing monotonically across
	/// `helpers` -> `execution`) and, when `terminated == true`, the disjoint
	/// immutable termination-proof marker for that exact physical container
	/// identity.
	fn save_pod_guard(&self, uid: &str, guard: &Value, terminated: bool) -> Reply<()> {
		if uid.is_empty() || guard["pod_uid"] != uid {
			return Ok(());
		}
		let binding_path = self.guard_file(uid);
		let should_write_binding = if binding_path.try_exists().map_err(|_| unavailable())? {
			match read(&binding_path) {
				Ok(existing)
					if existing["pod_uid"] == uid && existing["guard"]["pod_uid"] == uid =>
				{
					Self::guard_phase(guard) > Self::guard_phase(&existing["guard"])
				}
				_ => true,
			}
		} else {
			true
		};
		if should_write_binding {
			save(
				&binding_path,
				&json!({
					"pod_uid": uid,
					"guard": guard,
				}),
			)
			.map_err(unwritten)?;
		}
		if terminated {
			let proof_path = self.guard_terminated_file(uid, guard);
			if !proof_path.try_exists().map_err(|_| unavailable())? {
				save(
					&proof_path,
					&json!({
						"pod_uid": uid,
						"container_name": guard["container_name"],
						"container_id": guard["container_id"],
						"terminated": true,
					}),
				)
				.map_err(unwritten)?;
			}
		}
		Ok(())
	}
	fn preserve_space_guard(&self, state: &Value) -> Reply<()> {
		if let Some(uid) = state["pod_uid"].as_str().filter(|u| !u.is_empty())
			&& state["guard"]["pod_uid"] == uid
		{
			self.save_pod_guard(uid, &state["guard"], state["guard_terminated"] == true)?;
		}
		Ok(())
	}
	/// Look up the highest-phase guard binding (`execution` over `helpers`) and
	/// durable stop proof bound to that exact physical container identity for
	/// Pod `uid`.
	fn read_pod_guard(&self, pod: &str, uid: &str) -> Reply<Option<(Value, bool)>> {
		if uid.is_empty() {
			return Ok(None);
		}
		let archived = {
			let path = self.guard_file(uid);
			if path.try_exists().map_err(|_| unavailable())? {
				let entry = read(&path).map_err(|_| unavailable())?;
				if entry["pod_uid"] == uid && entry["guard"]["pod_uid"] == uid {
					Some((entry["guard"].clone(), entry["terminated"] == true))
				} else {
					None
				}
			} else {
				None
			}
		};
		let from_space = {
			let space_path = self.space_file(pod);
			if space_path.try_exists().map_err(|_| unavailable())? {
				let state = read(&space_path).map_err(|_| unavailable())?;
				if state["pod_uid"] == uid && state["guard"]["pod_uid"] == uid {
					Some((state["guard"].clone(), state["guard_terminated"] == true))
				} else {
					None
				}
			} else {
				None
			}
		};
		let chosen = match (&archived, &from_space) {
			(Some((a, _)), Some((s, _))) => {
				if Self::guard_phase(s) > Self::guard_phase(a) {
					s.clone()
				} else {
					a.clone()
				}
			}
			(Some((a, _)), None) => a.clone(),
			(None, Some((s, _))) => s.clone(),
			(None, None) => return Ok(None),
		};
		let proof_path = self.guard_terminated_file(uid, &chosen);
		let marked_terminated = proof_path.try_exists().map_err(|_| unavailable())?
			&& read(&proof_path).map_err(|_| unavailable()).is_ok_and(|p| {
				p["terminated"] == true && Self::guard_identity_matches(&p, &chosen)
			});
		let inline_archived = archived
			.as_ref()
			.is_some_and(|(g, t)| *t && Self::guard_identity_matches(g, &chosen));
		let inline_space = from_space
			.as_ref()
			.is_some_and(|(g, t)| *t && Self::guard_identity_matches(g, &chosen));
		Ok(Some((
			chosen,
			marked_terminated || inline_archived || inline_space,
		)))
	}
	pub(crate) fn records(&self) -> Reply<Vec<Value>> {
		let dir = self.root.join("execution-v2");
		if !dir.try_exists().map_err(unreadable)? {
			return Ok(vec![]);
		}
		let mut out = vec![];
		for file in std::fs::read_dir(dir).map_err(unreadable)? {
			let path = file.map_err(unreadable)?.path();
			if path.extension().is_some_and(|e| e == "json") {
				out.push(read(&path).map_err(unreadable)?)
			}
		}
		Ok(out)
	}
	pub(crate) fn record(&self, id: &str) -> Reply<Value> {
		read(&self.command_file(id)?).map_err(|e| match e.kind() {
			std::io::ErrorKind::NotFound => fail("command_not_found"),
			_ => unavailable(),
		})
	}
	fn persist(&self, r: &Value) -> Reply<()> {
		save(&self.command_file(field(r, "operation_id")?)?, r).map_err(unwritten)
	}
	async fn helper(&self, pod: &str, args: &[&str]) -> Reply<Value> {
		let result = self
			.kube
			.exec(Exec {
				pod: pod.into(),
				container: "execution".into(),
				command: std::iter::once(HELPER)
					.chain(args.iter().copied())
					.map(String::from)
					.collect(),
				input: vec![],
				cap: 1024 * 1024,
				deadline: Duration::from_secs(15),
			})
			.await;
		if !matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
			|| result.stdout.truncated
		{
			return Err(unavailable());
		}
		if result.stdout.data.is_empty() {
			return Ok(Value::Null);
		}
		serde_json::from_slice(&result.stdout.data).map_err(|_| unavailable())
	}
	/// Terminate every process inside the `acp-auth` container and verify
	/// its memory-backed credential directories were wiped (ADR 0298 Q8).
	pub(super) async fn terminate_acp_auth(&self, pod: &str) -> Reply<u32> {
		let result = tokio::time::timeout(
			Duration::from_secs(15),
			self.kube.exec(Exec {
				pod: pod.into(),
				container: "acp-auth".into(),
				command: vec!["/usr/local/bin/aidash-acp".into(), "terminate-all".into()],
				input: vec![],
				cap: 1024 * 1024,
				deadline: Duration::from_secs(15),
			}),
		)
		.await
		.map_err(|_| fail("stop_failed"))?;
		if !matches!(result.outcome, Outcome::Remote(s) if s.status.as_deref() == Some("Success"))
			|| result.stdout.truncated
		{
			return Err(fail("stop_failed"));
		}
		let receipt: Value =
			serde_json::from_slice(&result.stdout.data).map_err(|_| fail("stop_failed"))?;
		let count = receipt["terminated"]
			.as_u64()
			.and_then(|n| u32::try_from(n).ok())
			.ok_or_else(|| fail("stop_failed"))?;
		if receipt["confirmed"] != true {
			return Err(fail("stop_failed"));
		}
		Ok(count)
	}

	async fn pod(&self, name: &str) -> Reply<Option<Pod>> {
		self.kube.get(name).await.map_err(|_| unavailable())
	}
	/// Bring an operation to its end once its Pod proves one, and first ask its
	/// process to end when there is a `stop`. Returns its record.
	///
	/// The stop is recorded before anything is waited for. Whoever settles the
	/// operation then carries it out, also after the Runner restarts.
	///
	/// A lock of its own lets one caller at a time settle an operation, because
	/// its Pod can take seconds to answer. `journal_lock` is held only to
	/// write the journal, or to stop the Pod. The locks are taken in this
	/// order: a cell, its session, `journal_lock`.
	pub(crate) async fn settle(&self, id: &str, stop: Option<Stop<'_>>) -> Reply<Value> {
		if let Some(stop) = stop {
			self.amend(id, |r| {
				stop.record(r);
				self.persist(r)
			})
			.await?;
		}
		let lock = self.settling(id)?;
		let _settling = lock.lock().await;
		let (mut ended, receipt) = match self.look(id, stop.is_some()).await? {
			Look::Recorded(record) => return Ok(record),
			Look::Unconfirmed(record) if stop.is_none() => return Ok(record),
			Look::Unconfirmed(_) => return Err(fail("stop_failed")),
			Look::Ended { record, receipt } => (record, receipt),
		};
		self.collect(&mut ended, &receipt).await?;
		let aborted = ended["kind"] == "python_cell"
			&& (ended["status"] != "completed" || ended["exit_code"].as_i64() != Some(0));
		let interpreter_ended = match ended["session_operation_id"].as_str() {
			Some(session) if aborted => self.stop_interpreter(session).await.is_ok(),
			_ => true,
		};
		if ended["status"] != "completed"
			&& let Some(folder) = ended["staged"].as_str()
		{
			// A stop or monitor may only have the journal. Fence cleanup with
			// the placement that staged the files, even after a Runner restart.
			self.execution_scope(&ended)?
				.unstage(field(&ended, "pod")?, folder)
				.await;
		}
		let _lock = self.journal_lock.lock().await;
		let current = self.record(id)?;
		if !active(&current) {
			return Ok(current);
		}
		keep_stop(&current, &mut ended);
		if !interpreter_ended {
			// An interpreter that did not end stops with its Pod. The end of the Pod
			// closes every operation there, so what is proven goes to disk first.
			ended["stop_pending"] = json!(true);
			let since = current["interpreter_unstopped_at"]
				.as_f64()
				.unwrap_or_else(now);
			ended["interpreter_unstopped_at"] = json!(since);
			self.persist(&ended)?;
			if now() - since < CELL_RESULT_GRACE && self.awaits_cell(&ended)? {
				return Ok(ended);
			}
			let body = json!({
				"placement": self.placement,
				"pod_uid": ended["pod_uid"],
				"reason": "pod_lost",
			});
			if let Err(error) = self.stop_pod(&body).await {
				tracing::warn!(
					operation = id,
					code = ?error.code(),
					"Pod of an unconfirmed interpreter still runs"
				);
				// `follow_command` settles the cell again, and so stops the Pod.
				return Ok(ended);
			}
		}
		self.adopt_left(&ended)?;
		self.finish(&mut ended)?;
		Ok(ended)
	}
	/// Whether another cell of the same session can still save its result.
	fn awaits_cell(&self, ended: &Value) -> Reply<bool> {
		Ok(self.records()?.iter().any(|cell| {
			cell["kind"] == "python_cell"
				&& cell["operation_id"] != ended["operation_id"]
				&& cell["session_operation_id"] == ended["session_operation_id"]
				&& cell["pod_uid"] == ended["pod_uid"]
				&& unproven(cell)
		}))
	}
	fn settling(&self, id: &str) -> Reply<std::sync::Arc<tokio::sync::Mutex<()>>> {
		self.session_lock(format!("settle:{id}"))
	}
	/// Ask the Pod about an active operation, and first carry out its recorded stop
	/// when `stop` is set. The caller holds its `settling` lock.
	async fn look(&self, id: &str, stop: bool) -> Reply<Look> {
		let mut record = self.record(id)?;
		if !active(&record) {
			return Ok(Look::Recorded(record));
		}
		let pod = field(&record, "pod")?.to_owned();
		let uid = field(&record, "pod_uid")?.to_owned();
		let running = self.pod(&pod).await?.and_then(|p| p.metadata.uid);
		if running.as_ref() != Some(&uid) {
			// API deletion or same-name replacement does not prove the old
			// sandbox ended. Confirm with the recorded node guard for this exact
			// Pod UID and persist the proof per-UID before settling.
			if self.confirm_uid_stopped(&pod, &uid, None).await.is_err() {
				return Ok(Look::Unconfirmed(record));
			}
			let lost = self
				.amend(id, |r| {
					if r["pod_uid"] != uid {
						return Err(fail("termination_unconfirmed"));
					}
					self.settle_lost(r)
				})
				.await?;
			return Ok(Look::Recorded(lost));
		}
		let delegated_acp = record["kind"] == "acp" && record["delegated_auth"] == true;
		let mut asked = true;
		if stop {
			// It may reach more by now, or the operation ended with its Pod.
			record = self.record(id)?;
			if !active(&record) {
				return Ok(Look::Recorded(record));
			}
			// A command shares its supervisor with what it leaves running, which a
			// `stop` always ends. Only the supervisor knows whether the command still
			// runs, so a stop of the command alone is for it to decide.
			let operation =
				if delegated_acp || record["background"] == true || record["stop_left"] == true {
					"stop"
				} else {
					"stop-command"
				};
			// It also fails for a process that has just ended by itself.
			asked = self.helper(&pod, &[operation, id, &uid]).await.is_ok();
			if delegated_acp {
				if self.terminate_acp_auth(&pod).await.is_err() {
					return Ok(Look::Unconfirmed(record));
				}
				record = self
					.amend(id, |r| {
						r["acp_auth_stopped"] = json!(true);
						self.persist(r)
					})
					.await?;
			}
		}
		let proof = match self.helper(&pod, &["result", id]).await {
			Ok(result) => proof(&record, result),
			Err(_) => Proof::Missing,
		};
		match proof {
			Proof::Ended(receipt) => {
				if delegated_acp && record["acp_auth_stopped"] != true {
					if self.terminate_acp_auth(&pod).await.is_err() {
						return Ok(Look::Unconfirmed(record));
					}
					record = self
						.amend(id, |r| {
							r["acp_auth_stopped"] = json!(true);
							self.persist(r)
						})
						.await?;
				}
				Ok(Look::Ended { record, receipt })
			}
			Proof::Unconfirmed => Ok(Look::Unconfirmed(record)),
			Proof::Missing if asked => Ok(Look::Recorded(record)),
			Proof::Missing => Err(fail("stop_failed")),
		}
	}
	/// Stop the interpreter of a session, until a receipt proves that it ended.
	async fn stop_interpreter(&self, session: &str) -> Reply<()> {
		let lock = self.settling(session)?;
		let _settling = lock.lock().await;
		if !self
			.command_file(session)?
			.try_exists()
			.map_err(|_| unavailable())?
		{
			return Ok(());
		}
		self.amend(session, |r| {
			// No new cell may use it from here on.
			r["interpreter_stopping"] = json!(true);
			Stop::operation("python_cell_aborted").record(r);
			self.persist(r)
		})
		.await?;
		let deadline = tokio::time::Instant::now() + INTERPRETER_STOP;
		let mut stop = true;
		loop {
			match self.look(session, std::mem::take(&mut stop)).await? {
				Look::Recorded(record) if !active(&record) => return Ok(()),
				Look::Recorded(_) => {}
				Look::Ended {
					mut record,
					receipt,
				} => {
					self.collect(&mut record, &receipt).await?;
					self.amend(session, |r| {
						keep_stop(r, &mut record);
						*r = record;
						self.finish(r)
					})
					.await?;
					return Ok(());
				}
				// The supervisor has given up, so waiting proves nothing more.
				Look::Unconfirmed(_) => return Err(fail("stop_failed")),
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(fail("stop_failed"));
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	}
	/// Copy what a receipt says about an ended operation, and its saved output.
	async fn collect(&self, r: &mut Value, receipt: &Value) -> Reply<()> {
		let (pod, id) = (
			field(r, "pod")?.to_owned(),
			field(r, "operation_id")?.to_owned(),
		);
		if r["isolated_tests"] == true || r["kind"] == "acp" {
			// Never persist or forward streams, error text or a surviving process.
			if !receipt["left_running"].is_null() {
				return Err(fail("runner_protocol_mismatch"));
			}
			for field in ["status", "exit_code", "active_ms"] {
				r[field] = receipt[field].clone();
			}
			return Ok(());
		}
		if let Some(left) = receipt["left_running"].as_str()
			&& left != format!("{id}.left")
		{
			return Err(fail("runner_protocol_mismatch"));
		}
		for k in [
			"status",
			"outcome",
			"exit_code",
			"error_code",
			"message",
			"output_tail",
			"left_running",
		] {
			if let Some(v) = receipt.get(k) {
				r[k] = v.clone()
			}
		}
		let mut remaining = self.output_limit(&r["kind"]) as usize;
		let mut truncated = receipt["output_truncated"] == true
			|| receipt["truncated"] == true
			|| receipt["output_incomplete"] == true;
		for stream in ["stdout", "stderr"] {
			let mut bytes = vec![];
			let saved = &receipt["saved_output"][stream];
			if let Some(expected) = saved["bytes"]
				.as_u64()
				.and_then(|n| usize::try_from(n).ok())
			{
				if expected <= remaining {
					while bytes.len() < expected {
						let n = (expected - bytes.len()).min(OUTPUT_CHUNK);
						let Ok(chunk) = self
							.helper(
								&pod,
								&[
									"output",
									&id,
									stream,
									&bytes.len().to_string(),
									&n.to_string(),
								],
							)
							.await
						else {
							break;
						};
						let Some(data) =
							chunk["data"].as_str().and_then(|s| STANDARD.decode(s).ok())
						else {
							break;
						};
						if data.is_empty()
							|| data.len() > n || chunk["next_offset"] != bytes.len() + data.len()
						{
							break;
						}
						bytes.extend_from_slice(&data);
					}
				}
				if bytes.len() != expected || saved["sha256"] != hex::encode(Sha256::digest(&bytes))
				{
					bytes.clear();
					truncated = true
				}
			} else if let Some(data) = receipt[stream]
				.as_str()
				.and_then(|s| STANDARD.decode(s).ok())
				.filter(|v| v.len() <= remaining)
			{
				bytes = data
			} else {
				truncated = true
			}
			remaining -= bytes.len();
			r[stream] = json!(STANDARD.encode(bytes));
		}
		r["truncated"] = json!(truncated);
		Ok(())
	}
	/// Add what a running shell command printed so far to its record. Only its
	/// stdout, which grows at its end alone, so that a reader can go on from
	/// where it stopped. A record without it says nothing about the output.
	pub(crate) async fn show_output(&self, r: &mut Value) -> Reply<()> {
		if !unproven(r) || r["kind"] != "shell" || r["isolated_tests"] == true {
			return Ok(());
		}
		let (pod, id) = (field(r, "pod")?, field(r, "operation_id")?);
		let limit = self.output_limit(&r["kind"]) as usize;
		loop {
			let from = self.printed()?.get(id).map_or(0, Vec::len);
			let room = limit.saturating_sub(from).min(OUTPUT_CHUNK);
			if room == 0 {
				break;
			}
			let args = ["output", id, "stdout", &from.to_string(), &room.to_string()];
			let Ok(chunk) = self.helper(pod, &args).await else {
				return Ok(());
			};
			let Some(data) = chunk["data"].as_str().and_then(|s| STANDARD.decode(s).ok()) else {
				return Ok(());
			};
			if data.len() > room || chunk["next_offset"] != from + data.len() {
				return Ok(());
			}
			let mut printed = self.printed()?;
			let seen = printed.entry(id.to_owned()).or_default();
			// Another reader may have added the same bytes meanwhile.
			if seen.len() == from {
				seen.extend_from_slice(&data);
			}
			if chunk["eof"] != false || data.is_empty() {
				break;
			}
		}
		// The command may have ended meanwhile, and its record holds everything.
		let ended = !unproven(&self.record(id)?);
		let mut printed = self.printed()?;
		let seen = if ended {
			printed.remove(id)
		} else {
			printed.get(id).cloned()
		};
		drop(printed);
		if let Some(seen) = seen {
			r["stdout"] = json!(STANDARD.encode(seen));
		}
		Ok(())
	}
	fn printed(
		&self,
	) -> Reply<std::sync::MutexGuard<'_, std::collections::HashMap<String, Vec<u8>>>> {
		self.printed.lock().map_err(|_| unavailable())
	}
	/// Track the processes an ended command left behind as an operation of its
	/// own. It takes over a stop that must reach them, so the stop outlives the
	/// Runner. Runs under `journal_lock`.
	fn adopt_left(&self, r: &Value) -> Reply<()> {
		let Some(left) = r["left_running"].as_str() else {
			return Ok(());
		};
		let path = self.command_file(left)?;
		let stop = Stop::recorded(r).filter(|stop| stop.left);
		if path.try_exists().map_err(|_| unavailable())? {
			let Some(stop) = stop else { return Ok(()) };
			let mut adopted = self.record(left)?;
			if active(&adopted) {
				stop.record(&mut adopted);
			} else if adopted["status"] == "stopped" && adopted["stop_reason"].is_null() {
				// The stop of the command ended both, and this record was first.
				adopted["stop_reason"] = json!(stop.reason);
			}
			return self.persist(&adopted);
		}
		let mut adopted = json!({"operation_id":left,"status":"running","kind":"left","background":true,"accepted_at":now(),"running_at":now()});
		for key in [
			"scratch_space_id",
			"run_id",
			"pod",
			"pod_uid",
			"docker_enabled",
			"cwd",
			"result_proof_key",
			"command_slots",
			"persistent_stop",
		] {
			adopted[key] = r[key].clone()
		}
		if let Some(stop) = stop {
			stop.record(&mut adopted);
		}
		if r["kind"] == crate::script::KIND {
			// Nothing of a script outlives it.
			Stop::operation("stopped").record(&mut adopted);
		}
		self.persist(&adopted)?;
		self.track_command(left.to_owned());
		Ok(())
	}
	/// Close a command whose Pod is confirmed gone. `stop_pod` ends its
	/// commands here, so stopping a Pod never runs the settlement that may
	/// itself stop the Pod.
	fn settle_lost(&self, r: &mut Value) -> Reply<()> {
		// A cell whose receipt was read waits only for the end of its interpreter.
		if unproven(r) {
			// Nobody saw how the command ended (ADR 0136, ADR 0181).
			r["outcome"] = json!("unknown");
			match self.lost_stop_reason(r)?.as_deref() {
				Some("pod_oom") => {
					// But Kubernetes saw what ended every process of the Pod.
					r["status"] = json!("failed");
					r["exit_code"] = json!(137);
					r["stop_reason"] = json!("pod_oom");
					r["error_code"] = json!("memory_limit_exceeded");
					r["message"] = json!(OUT_OF_MEMORY);
				}
				Some("pod_evicted") => {
					r["status"] = json!("interrupted");
					r["stop_reason"] = json!("pod_evicted");
				}
				_ => {
					r["status"] = json!("interrupted");
					r["stop_reason"] = json!("pod_lost");
				}
			}
			let seen = self.printed()?.remove(field(r, "operation_id")?);
			if r["isolated_tests"] != true
				&& let Some(seen) = seen
			{
				r["stdout"] = json!(STANDARD.encode(seen));
				r["truncated"] = json!(true);
			}
		}
		r["pod_stop_confirmed"] = json!(true);
		self.finish(r)
	}
	/// Confirmed terminal stop reason (`pod_oom` / `pod_evicted`) observed for the exact
	/// `pod_uid` of `r` before it went away (ADR 0295 M-R2-02).
	fn lost_stop_reason(&self, r: &Value) -> Reply<Option<String>> {
		let path = self.space_file(field(r, "pod")?);
		if !path.try_exists().map_err(|_| unavailable())? {
			return Ok(None);
		}
		let state = read(&path).map_err(|_| unavailable())?;
		if state["pod_uid"] != r["pod_uid"] {
			return Ok(None);
		}
		if state["out_of_memory"] == true
			|| matches!(
				state["terminal_reason"].as_str(),
				Some("pod_oom" | "out_of_memory")
			) || matches!(
			state["stop_reason"].as_str(),
			Some("pod_oom" | "out_of_memory")
		) {
			return Ok(Some("pod_oom".into()));
		}
		if matches!(
			state["terminal_reason"].as_str(),
			Some("pod_evicted" | "evicted")
		) || matches!(
			state["stop_reason"].as_str(),
			Some("pod_evicted" | "evicted")
		) {
			return Ok(Some("pod_evicted".into()));
		}
		Ok(None)
	}
	fn finish(&self, r: &mut Value) -> Reply<()> {
		self.printed()?.remove(field(r, "operation_id")?);
		r["stop_pending"] = json!(false);
		r["terminal_at"] = json!(now());
		self.touch(field(r, "pod")?, field(r, "pod_uid")?)?;
		self.persist(r)
	}
	/// Let `change` write a record that is still active. Its operation may have
	/// ended with its Pod since the caller read it.
	async fn amend(&self, id: &str, change: impl FnOnce(&mut Value) -> Reply<()>) -> Reply<Value> {
		let _lock = self.journal_lock.lock().await;
		let mut record = self.record(id)?;
		if active(&record) {
			change(&mut record)?;
		}
		Ok(record)
	}
	/// Accept a command for the Pod `name` and start it, or answer for the one
	/// already accepted under its id. Runs under `journal_lock`.
	// An admission predating this Runner may cover fewer operations.
	// The helper is immutable for a Pod UID. Older receipts need a
	// manifest read, never another guest resource probe. When a real
	// manifest proves incompatibility for this exact live UID, persist
	// `compatible = false` atomically so observations trigger immediate
	// replacement without marking transient RPC outages or replacements.
	async fn require_current_helper(&self, name: &str, uid: &str, state: &mut Value) -> Reply<()> {
		let cached = state["admitted_pod_uid"] == uid && !state["admitted_helper"].is_null();
		let manifest = if cached {
			state["admitted_helper"].clone()
		} else {
			self.helper(name, &["manifest"]).await?
		};
		let is_compatible = serde_json::from_value::<HelperManifest>(manifest.clone())
			.is_ok_and(|m| compatible_helper(&m));
		if !cached {
			let current = self.pod(name).await?.ok_or_else(discarded)?;
			live_incarnation(&current, uid)?;
		}
		if is_compatible {
			if !cached && state["pod_uid"] == uid {
				let path = self.space_file(name);
				let mut persisted = if path.try_exists().map_err(|_| unavailable())? {
					read(&path).map_err(|_| unavailable())?
				} else {
					state.clone()
				};
				if persisted["pod_uid"] == uid {
					persisted["admitted_helper"] = manifest;
					save(&path, &persisted).map_err(unwritten)?;
					*state = persisted;
				}
			}
			return Ok(());
		}
		let path = self.space_file(name);
		let mut persisted = if path.try_exists().map_err(|_| unavailable())? {
			read(&path).map_err(|_| unavailable())?
		} else {
			state.clone()
		};
		if persisted["pod_uid"] == uid {
			persisted["admitted_helper"] = manifest;
			persisted["compatible"] = json!(false);
			persisted["admitted"] = json!(false);
			if let Some(map) = persisted.as_object_mut() {
				map.remove("admitted_pod_uid");
			}
			save(&path, &persisted).map_err(unwritten)?;
			*state = persisted;
		}
		Err(fail("runner_protocol_mismatch"))
	}

	pub(crate) fn expire_commands(&self) -> Reply<()> {
		for record in self.records()? {
			if !active(&record)
				&& record["status"] != "interrupted"
				&& record["terminal_at"].as_f64().is_some_and(|t| {
					now() - t
						> if record["background"] == true || record["status"] == "refused" {
							604800.
						} else {
							87300.
						}
				}) {
				// Discard the output only after reserving the identity for the
				// lifetime of this Pod generation. A crash may leave both files.
				let expired = self.command_file(field(&record, "operation_id")?)?;
				save(
					&expired.with_extension("expired"),
					&json!({
						"status": record["status"],
						"kind": record["kind"],
						"request_digest": record["request_digest"],
						"client_digest": record["client_digest"],
					}),
				)
				.map_err(unwritten)?;
				match crate::journal::remove(&expired) {
					Ok(()) => {}
					Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
					Err(_) => return Err(unavailable()),
				}
			}
		}
		Ok(())
	}

	async fn admit_operation(
		&self,
		name: &str,
		allocation: &str,
		run: &str,
		kind: &str,
		background: bool,
	) -> Reply<(Value, String, u64)> {
		let mut state = read(&self.space_file(name)).map_err(|_| fail("admission_unverified"))?;
		let pod = self
			.pod(name)
			.await?
			.ok_or_else(|| fail("pod_unavailable"))?;
		let uid = pod.metadata.uid.ok_or_else(unavailable)?;
		if state["pod_uid"] == uid
			&& state["compatible"] == false
			&& state["unconfirmed_stop"] != true
			&& pod.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running")
		{
			return Err(fail("runner_protocol_mismatch"));
		}
		if state["pod_uid"] != uid
			|| state["admitted"] != true
			|| state["unconfirmed_stop"] == true
			|| pod.status.and_then(|s| s.phase).as_deref() != Some("Running")
		{
			return Err(fail("admission_unverified"));
		}
		self.require_current_helper(name, &uid, &mut state).await?;
		let fence = self.run_fence(allocation, run);
		if fence.try_exists().map_err(|_| unavailable())?
			&& (matches!(kind, "python_cell" | "python_session" | "mcp_session")
				|| read(&fence).map_err(|_| unavailable())?["all_commands"] == true)
		{
			return Err(fail("command_refused"));
		}
		let room = self
			.helper(name, &["room", &uid])
			.await
			.map_err(|_| fail("admission_unverified"))?;
		if room["pod_uid"] != uid {
			return Err(fail("admission_unverified"));
		}
		let busy = |resource: &str, used: u64, limit: u64| {
			crate::refusal(
				StatusCode::CONFLICT,
				"queue_full".into(),
				&format!("Scratch Space busy: {resource} {used}/{limit}"),
			)
		};
		// The guard's ceiling was verified by the guest probe for this Pod UID.
		// PID 1's own rlimit does not describe commands in the guest.
		for (resource, ceiling) in [
			("memory_bytes", &room["memory_limit"]),
			("threads", &state["guard"]["guest_processes"]),
		] {
			let used = room[resource]
				.as_u64()
				.ok_or_else(|| fail("admission_unverified"))?;
			let limit = ceiling
				.as_u64()
				.filter(|&n| n > 0)
				.ok_or_else(|| fail("admission_unverified"))?;
			if u128::from(used) * 5 >= u128::from(limit) * 4 {
				return Err(busy(resource, used, limit));
			}
		}
		let slots = state["command_slots"].as_u64().unwrap_or(8);
		if !background {
			let running = self
				.records()?
				.iter()
				.filter(|r| r["pod_uid"] == uid && active(r) && r["background"] == false)
				.count() as u64;
			if running >= slots {
				return Err(busy("commands", running, slots));
			}
		}
		Ok((state, uid, slots))
	}

	async fn accept_command(&self, name: &str, req: CommandRequest, start: Start) -> Reply<Value> {
		self.require_running(self.placement.as_ref().ok_or_else(bad)?)?;
		let Start {
			kind,
			client_digest,
			session,
			staged,
		} = start;
		let id = canonical(&req.operation_id)?;
		let path = self.command_file(id)?;
		self.expire_commands()?;
		let digest = request_identity(&json!(req));
		let expired = path.with_extension("expired");
		let retained = path.try_exists().map_err(|_| unavailable())?;
		if retained || expired.try_exists().map_err(|_| unavailable())? {
			let prior = read(if retained { &path } else { &expired }).map_err(|_| unavailable())?;
			if prior["status"] == "refused" {
				return Err(fail("command_refused"));
			}
			// Reserve `command_refused` strictly for durable pre-start refusal
			// tombstones. An expired executed command returns `command_conflict`
			// so the Server reconciles conservatively instead of certifying no
			// effects (#2233 item 4, #1822).
			if !retained
				|| prior["kind"] != kind
				|| if let Some(d) = &client_digest {
					prior["client_digest"].as_str() != Some(d)
				} else {
					prior["request_digest"] != digest
				} {
				return Err(fail("command_conflict"));
			}
			return Ok(prior);
		}
		self.require_admission()?;
		let (code, isolated) = command_code(&req, kind)?;
		let cwd = req.cwd.as_deref().unwrap_or(".");
		let timeout = req.timeout_seconds.unwrap_or(600);
		if req.run_id.is_empty()
			|| req.run_id.len() > 256
			|| req.run_id.contains('\0')
			|| code.contains('\0')
			|| code.len() > if kind == "shell" { 65536 } else { 131072 }
			|| cwd.starts_with('/')
			|| cwd.contains('\0')
			|| cwd.split('/').any(|p| p == "..")
			|| !(1..=86400).contains(&timeout)
			|| req.notify_on_exit && (!req.background || kind != "shell")
		{
			return Err(bad());
		}
		let (state, uid, slots) = self
			.admit_operation(
				name,
				&req.scratch_space_id,
				&req.run_id,
				kind,
				req.background,
			)
			.await?;
		let proof = token();
		let docker = state["docker_enabled"] == true;
		if isolated
			&& (docker
				|| !state["admitted_helper"]["capabilities"]
					.as_array()
					.is_some_and(|caps| caps.iter().any(|c| c == "isolated_tests_v1")))
		{
			return Err(fail("runner_protocol_mismatch"));
		}
		let mut r = json!({"operation_id":id,"scratch_space_id":req.scratch_space_id,"run_id":req.run_id,"status":"running","background":req.background,"pod":name,"pod_uid":uid,"docker_enabled":docker,"kind":kind,"code":code,"cwd":cwd,"timeout_seconds":timeout,"request_digest":digest,"result_proof_key":proof,"accepted_at":now(),"running_at":now(),"time_limited":req.background&&kind=="shell","notify_on_exit":req.notify_on_exit,"persistent_stop":true,"command_slots":slots});
		if isolated {
			r["isolated_tests"] = json!(true);
		}
		if r["time_limited"] == true {
			// A base update waits for this process until then.
			r["deadline"] = json!(now() + f64::from(timeout));
		}
		if let Some(d) = client_digest {
			r["client_digest"] = json!(d)
		}
		if let Some(id) = session {
			r["session_operation_id"] = json!(id)
		}
		let mut private_files = None;
		if let Some(staged) = staged {
			r["placement"] = json!(self.placement);
			r["staged"] = json!(staged.folder);
			r["image_digest"] = json!(staged.image);
			private_files = staged.private_files.then_some(staged.folder);
		}
		let role = if kind == "python_session" {
			"session"
		} else if req.background {
			"background"
		} else {
			"command"
		};
		let deadline = if req.background && kind != "shell" {
			"background".into()
		} else {
			timeout.to_string()
		};
		let mut command = vec![
			HELPER.into(),
			"supervise".into(),
			if isolated {
				"investigation".into()
			} else if docker {
				"docker".into()
			} else {
				"normal".into()
			},
			role.into(),
			id.into(),
			req.run_id,
			cwd.into(),
			deadline,
			uid,
			code,
			self.output_limit(&r["kind"]).to_string(),
			"proof-stdin".into(),
		];
		let mut input = String::new();
		if docker && role != "background" {
			input.push_str(&token());
			input.push('\n')
		}
		input.push_str(&proof);
		input.push('\n');
		if let Some(c) = req.proxy_credential {
			command.push("proxy-stdin".into());
			input.push_str(&proxy(&self.config, &c.0)?);
			input.push('\n')
		}
		if req.inspect_downloads {
			command.push("inspect-downloads".into());
		}
		if let Some(folder) = private_files {
			command.extend(["private-files".into(), folder]);
		}
		let command = self.fence_exec(command)?;
		self.touch(name, field(&r, "pod_uid")?)?;
		self.persist(&r)?;
		let exec = Exec {
			pod: name.into(),
			container: "execution".into(),
			command,
			input: input.into_bytes(),
			cap: 65536,
			// The Runner backs up the time limit only once this call is over.
			deadline: Duration::from_secs(
				u64::from(timeout)
					+ if role == "background" {
						BACKGROUND_GRACE
					} else {
						180
					},
			),
		};
		let controller = self.clone();
		let id = id.to_owned();
		tokio::spawn(async move {
			controller.kube.exec(exec).await;
			controller.follow_command(&id).await;
		});
		Ok(r)
	}
	/// Supervise an accepted operation until its record shows an end.
	async fn follow_command(&self, id: &str) {
		let mut claimed = false;
		loop {
			let Ok(r) = self.record(id) else { return };
			if !active(&r) {
				return;
			}
			if !claimed {
				claimed = self.claim_unstarted(id).await.unwrap_or(false);
			}
			let timeout = r["timeout_seconds"].as_f64().unwrap_or(600.);
			let background = r["background"] == true;
			// The supervisor enforces the limit. This only backs it up (ADR 0148).
			let grace = if background {
				BACKGROUND_GRACE as f64
			} else {
				15.
			};
			let expired = (!background || r["time_limited"] == true)
				&& now() > r["accepted_at"].as_f64().unwrap_or(0.) + timeout + grace;
			let stop = Stop::recorded(&r).or_else(|| expired.then(|| Stop::operation("timed_out")));
			if self.settle(id, stop).await.is_ok_and(|r| !active(&r)) {
				return;
			}
			tokio::time::sleep(Duration::from_secs(2)).await;
		}
	}
	/// Record that an operation never started, once its helper promised that it
	/// never will. True when it did start.
	async fn claim_unstarted(&self, id: &str) -> Reply<bool> {
		let lock = self.settling(id)?;
		let _settling = lock.lock().await;
		let r = self.record(id)?;
		let args = ["claim", id, field(&r, "pod_uid")?, "recover"];
		let claim = self.helper(field(&r, "pod")?, &args).await?;
		if claim["created"] == true {
			self.amend(id, |r| {
				r["status"] = json!("cancelled");
				r["outcome"] = json!("not_started");
				r["terminal_at"] = json!(now());
				r["stop_pending"] = json!(false);
				self.persist(r)
			})
			.await?;
		}
		Ok(claim["created"] == false)
	}
	fn track_command(&self, id: String) {
		let controller = self.clone();
		tokio::spawn(async move {
			controller.follow_command(&id).await;
		});
	}
	pub(crate) fn recover_commands(&self) -> Reply<()> {
		self.recover_local_commands()?;
		let tasks = self.global_root.join("task-pods");
		if !tasks.try_exists().map_err(unreadable)? {
			return Ok(());
		}
		for folder in std::fs::read_dir(tasks).map_err(unreadable)? {
			let folder = folder.map_err(unreadable)?;
			if !folder.file_type().map_err(unreadable)?.is_dir() {
				continue;
			}
			let pod = folder
				.file_name()
				.into_string()
				.map_err(|_| unavailable())?;
			if canonical(&pod).is_err() {
				continue;
			}
			let prefix = format!("task-{pod}-");
			for entry in std::fs::read_dir(folder.path()).map_err(unreadable)? {
				let entry = entry.map_err(unreadable)?;
				if !entry.file_type().map_err(unreadable)?.is_dir() {
					continue;
				}
				if let Some(generation) = entry
					.file_name()
					.to_str()
					.and_then(|s| s.strip_prefix(&prefix))
					.and_then(|s| s.parse::<u64>().ok())
				{
					// Enough to supervise and stop the Pod, not to start anything in it.
					let incarnation = json!({"pod_id":pod,"pod_generation":generation});
					self.execution_scope(&json!({"placement":incarnation}))?
						.recover_local_commands()?;
				}
			}
		}
		Ok(())
	}
	fn recover_local_commands(&self) -> Reply<()> {
		for r in self.records()?.into_iter().filter(active) {
			self.track_command(field(&r, "operation_id")?.to_owned());
		}
		Ok(())
	}
	/// Stop one operation of `kind`.
	pub(crate) async fn stop_operation(&self, id: &str, kind: &str) -> Reply<Value> {
		if self.record(id)?["kind"] != kind {
			return Err(fail("command_conflict"));
		}
		self.settle(id, Some(Stop::operation("stopped"))).await
	}
	/// Stop the active operations of a Run that `matches` picks. Every one of
	/// them must end. What a command left running when it ended by itself is one
	/// more operation for `matches`.
	pub(crate) async fn stop_matching(
		&self,
		run: &str,
		reason: &str,
		matches: impl Fn(&Value) -> bool,
	) -> Reply<Stopped> {
		let mut stopped = BTreeSet::new();
		let mut failed = false;
		// Under the lock, a command that has ended is never read without what it
		// left running.
		let mut found = {
			let _lock = self.journal_lock.lock().await;
			self.records()?
		};
		while let Some(r) = found.pop() {
			if r["run_id"] != run || !active(&r) || !matches(&r) {
				continue;
			}
			let id = field(&r, "operation_id")?;
			let stop = Stop {
				reason,
				left: matches(&json!({"kind":"left","background":true})),
			};
			match self.settle(id, Some(stop)).await {
				Ok(ended) if !active(&ended) => {
					stopped.insert(id.to_owned());
					if let Some(left) = ended["left_running"].as_str() {
						found.push(self.record(left)?);
					}
				}
				_ => failed = true,
			}
		}
		if failed {
			return Err(fail("stop_failed"));
		}
		Ok(Stopped {
			stopped: stopped.into_iter().collect(),
		})
	}
	pub(crate) async fn guard_name(&self, node: &str) -> Reply<String> {
		let cfg = &self.config["node_guard"];
		let kube = self
			.kube
			.namespace(field(cfg, "namespace")?)
			.unwrap_or_else(|| self.kube.clone());
		let mut guards = kube
			.list(field(cfg, "selector")?)
			.await
			.map_err(|_| unavailable())?
			.into_iter()
			.filter(|g| {
				g.spec.as_ref().and_then(|s| s.node_name.as_deref()) == Some(node)
					&& g.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running")
			});
		let guard = guards
			.next()
			.and_then(|g| g.metadata.name)
			.ok_or_else(unavailable)?;
		if guards.next().is_some() {
			return Err(unavailable());
		}
		Ok(guard)
	}
	pub(crate) async fn guard_call(&self, guard: &str, input: &Value) -> Reply<Value> {
		let cfg = &self.config["node_guard"];
		let kube = self
			.kube
			.namespace(field(cfg, "namespace")?)
			.unwrap_or_else(|| self.kube.clone());
		let result = kube
			.exec(Exec {
				pod: guard.into(),
				container: cfg["container"].as_str().unwrap_or("guard").into(),
				command: vec!["/opt/aidash/aidash-node-guard".into()],
				input: input.to_string().into_bytes(),
				cap: 65536,
				deadline: Duration::from_secs(45),
			})
			.await;
		if !matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
			|| result.stdout.truncated
		{
			return Err(unavailable());
		}
		let report: Value =
			serde_json::from_slice(&result.stdout.data).map_err(|_| unavailable())?;
		Ok(report)
	}
	async fn guarded(
		&self,
		runtime: &dyn SandboxRuntime,
		p: &Pod,
		settings: &Value,
		init: bool,
	) -> Reply<(String, Value)> {
		let node = p
			.spec
			.as_ref()
			.and_then(|s| s.node_name.as_ref())
			.ok_or_else(unavailable)?;
		let guard = self.guard_name(node).await?;
		let status = p.status.as_ref().ok_or_else(unavailable)?;
		let container = if init { "helpers" } else { "execution" };
		let cid = if init {
			&status.init_container_statuses
		} else {
			&status.container_statuses
		}
		.as_ref()
		.and_then(|v| v.iter().find(|s| s.name == container))
		.and_then(|s| s.container_id.as_deref())
		.and_then(|s| s.strip_prefix("containerd://"))
		.filter(|s| s.len() == 64)
		.ok_or_else(unavailable)?;
		let pod = p.metadata.name.as_deref().ok_or_else(unavailable)?;
		let area = Uuid::parse_str(pod.get(8..40).ok_or_else(bad)?).map_err(|_| bad())?;
		let epoch = p
			.metadata
			.annotations
			.as_ref()
			.and_then(|m| m.get("aidash.run/epoch"))
			.and_then(|s| s.parse::<u64>().ok())
			.ok_or_else(unavailable)?;
		let image = p
			.spec
			.as_ref()
			.and_then(|s| s.containers.first())
			.and_then(|c| c.image.as_ref())
			.ok_or_else(unavailable)?;
		let allocatable = self
			.kube
			.node_memory(node)
			.await
			.map_err(|_| unavailable())?;
		let delegated_auth = settings["delegated_auth"].as_bool().unwrap_or(false);
		let (v2_cpu, v2_cpu_millis, v2_memory_bytes) = if delegated_auth {
			let base_cpu = settings["cpu_millis"]
				.as_u64()
				.or_else(|| settings["cpu"].as_u64()?.checked_mul(1000))
				.ok_or_else(bad)?;
			let total_cpu = base_cpu
				.checked_add(u64::from(DELEGATED_AUTH_CPU_MILLIS))
				.ok_or_else(bad)?;
			let base_memory = settings["memory_bytes"].as_u64().ok_or_else(bad)?;
			let total_memory = base_memory
				.checked_add(DELEGATED_AUTH_MEMORY_BYTES)
				.ok_or_else(bad)?;
			if total_memory > allocatable {
				return Err(fail("admission_failed"));
			}
			(
				json!(total_cpu as f64 / 1000.0),
				json!(total_cpu),
				json!(total_memory),
			)
		} else {
			(
				settings["cpu"].clone(),
				settings["cpu_millis"].clone(),
				settings["memory_bytes"].clone(),
			)
		};
		let mut input = json!({"action":"v2_limits","node_allocatable_bytes":allocatable,"cluster_node":node,"operation_id":area,"protocol":"aidash-runner/2","area_id":area,"pod_uid":p.metadata.uid,"pod_name":pod,"epoch":epoch,"container_name":container,"container_id":cid,"image":image,"cpu":v2_cpu,"cpu_millis":v2_cpu_millis,"memory_bytes":v2_memory_bytes,"capacity_bytes":settings["capacity_bytes"]});
		let report = self.guard_call(&guard, &input).await?;
		let guest = runtime.guest_processes(&report)?;
		input["guest_processes"] = json!(guest);
		if init {
			input["action"] = json!("v2_ready");
			if self.guard_call(&guard, &input).await?["ready"] != true {
				return Err(fail("admission_unverified"));
			}
		}
		input["runtime"] = json!(runtime.kind());
		input["host_evidence"] = report;
		Ok((guard, input))
	}
	/// The startup admission Pod has a read-only root. Prove installation in
	/// the first writable guest of each runtime class before admitting work.
	async fn verify_packages(
		&self,
		name: &str,
		runtime: &dyn SandboxRuntime,
		docker: bool,
	) -> Reply<()> {
		let class = runtime.class(docker)?;
		if self
			.package_runtimes
			.lock()
			.map_err(|_| unavailable())?
			.contains(class)
		{
			return Ok(());
		}
		// Concurrent first admissions can each prove their own guest. Never
		// make an unrelated Pod wait for this exec.
		let mode = if docker { "docker" } else { "normal" };
		let report = self
			.helper(
				name,
				&[
					"probe",
					mode,
					"/scratch-system/image-root/rootfs",
					"packages",
				],
			)
			.await?;
		if ["installed", "user_created", "user_switch"]
			.iter()
			.any(|&key| report[key] != true)
		{
			return Err(fail("admission_failed"));
		}
		self.package_runtimes
			.lock()
			.map_err(|_| unavailable())?
			.insert(class.to_owned());
		Ok(())
	}

	/// Start the Pod `b` describes with a Pod-owned CSI Generic Ephemeral Volume
	/// (or size-bounded disk `emptyDir` fallback when no storage class is
	/// configured, ADR 0278), or prove the one that already runs.
	pub(crate) async fn ensure_pod(
		&self,
		b: &Value,
		volume: &crate::task_pods::Volume,
		runtime: &dyn SandboxRuntime,
		lease: Option<u64>,
	) -> Reply<PodReceipt> {
		if !self.admitted() {
			return Err(fail("admission_unverified"));
		}
		let name = pod_name(b)?;
		let resolved_source = self.image_source()?.to_owned();
		let settings = manifest(&self.config, b, &resolved_source, runtime)?;
		self.kube
			.apply_policy(&serde_json::from_value(policy(&self.config)?).map_err(|_| bad())?)
			.await
			.map_err(|_| fail("admission_unverified"))?;
		if b["delegated_auth"] == true {
			self.kube
				.apply_policy(
					&serde_json::from_value(delegated_auth_policy(&self.config)?)
						.map_err(|_| bad())?,
				)
				.await
				.map_err(|_| fail("admission_unverified"))?;
		}
		let claim = field(&settings, "claim_name")?;
		let uses_csi = settings["uses_csi"] == true;
		let image = field(b, "image")?;
		let base = field(&settings["pod"]["spec"]["containers"][0], "image")?;
		// The lease can end while the request waits or reads.
		let placement = &b["placement"];
		let warm = placement["task_id"].is_null();
		let open = || {
			if warm {
				return Ok(());
			}
			self.open_lease().map(|_| ())
		};
		let existing_pod = self.pod(&name).await?;
		if let Some(deadline) = lease
			&& existing_pod.is_none()
		{
			if !self.space_record(placement)?["pod_uid"].is_null() {
				return Err(discarded());
			}
			self.renew_lease(placement, deadline).await?;
		}
		let existing_claim = if uses_csi {
			self.kube
				.get_claim(claim)
				.await
				.map_err(|_| unavailable())?
		} else {
			None
		};
		if uses_csi {
			volume.admit(existing_claim.as_ref())?;
		} else {
			volume.admit_ephemeral(existing_pod.as_ref())?;
		}
		// A Pod that does not run yet took no command, so its journal can still begin.
		let unused = existing_pod.as_ref().is_none_or(|pod| {
			let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
			matches!(phase, None | Some("Pending"))
		});
		let mut pod = match existing_pod {
			Some(p) => p,
			None => {
				open()?;
				let mut pod: Pod =
					serde_json::from_value(settings["pod"].clone()).map_err(|_| bad())?;
				if let Some(tenant) = b["tenant_id"].as_str() {
					let origin = crate::allocation::Origin {
						tenant: named(tenant)?.into(),
						digest: request_identity(b),
					};
					origin.mark(
						Uuid::parse_str(field(placement, "pod_id")?).map_err(|_| bad())?,
						&mut pod,
					);
					pod.metadata.annotations.get_or_insert_default().insert(
						"aidash/epoch".into(),
						placement["pod_generation"].to_string(),
					);
				}
				self.kube
					.create(&pod)
					.await
					.map_err(|_| fail("startup_failed"))?
			}
		};
		let uid = pod_uid(&pod)?.to_owned();
		let path = self.space_file(&name);
		let mut state = if path.try_exists().map_err(|_| unavailable())? {
			read(&path).map_err(|_| unavailable())?
		} else {
			json!({})
		};
		if state["unconfirmed_stop"] == true {
			return Err(fail("termination_unconfirmed"));
		}
		if !state["pod_uid"].is_null() && state["pod_uid"] != uid {
			return Err(discarded());
		}
		// Remember this incarnation before waiting for CSI. Even if the
		// initial ensure loses its response the UID cannot be issued twice.
		if state["pod_uid"].is_null() {
			state["journal_complete"] = json!(unused);
			state["pod_uid"] = json!(uid);
			state["pod"] = json!(name);
			state["scratch_space_id"] = json!(allocation(b)?);
			save(&path, &state).map_err(unwritten)?;
		}
		self.allocation_owner()
			.register_allocation(&pod)
			.await
			.map_err(|_| unavailable())?;
		check_incarnation(&pod, &uid)?;
		let mounted = if uses_csi {
			let claim_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
			let found = loop {
				if let Some(v) = self
					.kube
					.get_claim(claim)
					.await
					.map_err(|_| unavailable())?
				{
					break v;
				}
				if tokio::time::Instant::now() >= claim_deadline {
					let current = self.pod(&name).await?.ok_or_else(discarded)?;
					check_incarnation(&current, &uid)?;
					return Err(fail("volume_unprovisionable"));
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			};
			// Verify CSI Generic Ephemeral claim labels match our template.
			let held = json!(found.metadata.labels);
			let wanted = settings["claim_labels"].as_object();
			if !wanted.is_some_and(|wanted| wanted.iter().all(|(key, value)| held[key] == *value)) {
				return Err(fail("unconfirmed_layer_volume"));
			}
			Some(found)
		} else {
			None
		};
		let mounted_uid = if let Some(ref c) = mounted {
			c.metadata.uid.clone()
		} else {
			Some(format!("ephemeral-{uid}"))
		};
		let actual = pod
			.spec
			.as_ref()
			.and_then(|s| s.containers.iter().find(|c| c.name == "execution"))
			.and_then(|c| c.image.clone())
			.ok_or_else(unavailable)?;
		let update = actual != base;
		if pod
			.metadata
			.annotations
			.as_ref()
			.and_then(|m| m.get("aidash.run/settings"))
			!= settings["pod"]["metadata"]["annotations"]["aidash.run/settings"]
				.as_str()
				.map(String::from)
				.as_ref()
		{
			return Err(fail("settings_mismatch"));
		}
		let slots = b["command_slots"].as_u64().unwrap_or(32);
		if let Some(deadline) = lease {
			self.rebind_if_needed(&pod, placement, deadline, &mut state, runtime, slots)
				.await?;
		}
		let running = pod.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running");
		if !warm && running && state["pod_uid"] == uid && state["compatible"] == false {
			return Err(fail("runner_protocol_mismatch"));
		}
		if !warm && running && already_admitted(&state, &uid, mounted_uid.as_deref()) {
			self.require_current_helper(&name, &uid, &mut state).await?;
			// The Pod keeps its admission while its guest is busy, but a receipt
			// promises that it can take a command now.
			self.helper(&name, &["ready"]).await?;
			self.verify_packages(&name, runtime, state["docker_enabled"] == true)
				.await?;
			let image_changed =
				self.helper(&name, &["image-status", image]).await?["image_changed"]
					.as_bool()
					.ok_or_else(|| fail("image_status_unavailable"))?;
			let current = self.pod(&name).await?.ok_or_else(discarded)?;
			live_incarnation(&current, &uid)?;
			let recorded = state.clone();
			if state["command_slots"] != slots {
				self.allow_commands(&name, &uid, true, slots).await?;
				state["command_slots"] = json!(slots);
			}
			state["base_digest"] = json!(actual.rsplit_once('@').map(|p| p.1));
			state["update_detected"] = json!(update);
			state["task_generation"] = b["placement"]["task_generation"].clone();
			if state != recorded {
				save(&path, &state).map_err(unwritten)?;
			}
			return pod_receipt(
				name,
				claim,
				mounted.as_ref(),
				&current,
				mounted_uid,
				image_changed,
				// An already-admitted Pod incarnation is always reused (whether re-ensured
				// within the same execution generation or rebound to a higher generation).
				true,
			);
		}
		let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
		state["claim"] = json!(claim);
		state["claim_uid"] = json!(mounted_uid);
		state["task_generation"] = b["placement"]["task_generation"].clone();
		state["admitted"] = json!(false);
		state
			.as_object_mut()
			.ok_or_else(unavailable)?
			.remove("admitted_pod_uid");
		save(&path, &state).map_err(unwritten)?;
		let mut prepared = false;
		loop {
			check_incarnation(&pod, &uid)?;
			if let Some(s) = pod.status.as_ref() {
				match s.phase.as_deref() {
					// Keep an unschedulable spare for retry.
					Some("Pending") if warm && crate::task_pods::unschedulable(&pod) => {
						return Err(unavailable());
					}
					Some("Running") => break,
					_ => {}
				}
				if !prepared
					&& s.init_container_statuses.iter().flatten().any(|c| {
						c.name == "helpers" && c.state.as_ref().is_some_and(|s| s.running.is_some())
					}) {
					let waiting = self
						.kube
						.exec(Exec {
							pod: name.clone(),
							container: "helpers".into(),
							command: vec![BASE.into(), "prepare".into(), "guard-waiting".into()],
							input: vec![],
							cap: 256,
							deadline: Duration::from_secs(5),
						})
						.await;
					if matches!(waiting.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
					{
						if uses_csi {
							self.confirm_mount(b, claim, mounted_uid.as_deref()).await?;
						}
						state["guard"] = self.guarded(runtime, &pod, b, true).await?.1;
						self.save_pod_guard(&uid, &state["guard"], false)?;
						save(&path, &state).map_err(unwritten)?;
						prepared = true
					}
				}
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(fail("startup_timeout"));
			}
			tokio::time::sleep(Duration::from_millis(250)).await;
			pod = self.pod(&name).await?.ok_or_else(discarded)?;
		}
		let (guard, proof) = self.guarded(runtime, &pod, b, false).await?;
		state["guard"] = proof;
		state["guard_terminated"] = json!(false);
		self.save_pod_guard(&uid, &state["guard"], false)?;
		save(&path, &state).map_err(unwritten)?;
		if uses_csi {
			// This Runner may not have seen the init container wait.
			self.confirm_mount(b, claim, mounted_uid.as_deref()).await?;
		}
		let helper: HelperManifest =
			serde_json::from_value(self.helper(&name, &["manifest"]).await?)
				.map_err(|_| fail("runner_protocol_mismatch"))?;
		let compatible = compatible_helper(&helper);
		state["admitted_helper"] = json!(helper);
		if compatible {
			let space = field(placement, "scratch_space_id")?;
			let mut request = json!({"uid":uid,"space":space,"version":placement["base_manifest"],"source":resolved_source,"image":image});
			for extra in ["patch", "inherited"] {
				if let Some(d) = placement[extra]["digest"].as_str() {
					request[format!("{extra}_version")] = json!(d)
				}
			}
			let cfg = &self.config["node_guard"];
			let guards = self
				.kube
				.namespace(field(cfg, "namespace")?)
				.unwrap_or_else(|| self.kube.clone());
			for op in ["pin", "image"] {
				if op == "image" && resolved_source != "nodeCache" {
					continue;
				}
				let result = guards
					.exec(Exec {
						pod: guard.clone(),
						container: cfg["container"].as_str().unwrap_or("guard").into(),
						command: vec![
							"/opt/aidash/aidash-node-guard".into(),
							"node-cache".into(),
							op.into(),
						],
						input: request.to_string().into_bytes(),
						cap: 8192,
						deadline: Duration::from_secs(if op == "pin" { 45 } else { 1800 }),
					})
					.await;
				if !matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
				{
					return Err(fail("node_cache_full"));
				}
			}
			for version in [
				&placement["base_manifest"],
				&placement["patch"]["digest"],
				&placement["inherited"]["digest"],
			]
			.into_iter()
			.filter_map(Value::as_str)
			{
				if version != hex::encode(Sha256::digest(b"{}")) {
					request["version"] = json!(version);
					self.materialize(&guard, space, request.clone()).await?;
				}
			}
			if !warm {
				self.helper(&name, &["claim-task", &placement.to_string()])
					.await?;
			}
		}
		let changed = if compatible && !warm {
			let limit = state["guard"]["guest_processes"]
				.as_u64()
				.ok_or_else(unavailable)?;
			let docker = b["docker_enabled"] == true;
			let mode = if docker { "docker" } else { "normal" };
			let root = "/scratch-system/image-root/rootfs";
			let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
			while self.helper(&name, &["ready"]).await.is_err() {
				let current = self.pod(&name).await?.ok_or_else(discarded)?;
				live_incarnation(&current, &uid)?;
				if tokio::time::Instant::now() >= deadline {
					return Err(fail("startup_timeout"));
				}
				tokio::time::sleep(Duration::from_millis(250)).await;
			}
			let mut report = self.helper(&name, &["probe", mode, root, "user"]).await?;
			verify_guest(runtime, &report, docker, limit)?;
			if !docker && limit > 64 {
				verify_guest(
					runtime,
					&self
						.helper(&name, &["probe", mode, root, "user-fork"])
						.await?,
					false,
					64,
				)?;
				// A gVisor exec may share its limit set with the container.
				// Check what the next exec inherits before opening admission.
				report = self.helper(&name, &["probe", mode, root, "user"]).await?;
				verify_guest(runtime, &report, false, limit)?;
			}
			self.verify_packages(&name, runtime, docker).await?;
			state["guard"]["user_evidence"] = report;
			self.helper(&name, &["image-status", image]).await?["image_changed"]
				.as_bool()
				.ok_or_else(|| fail("image_status_unavailable"))?
		} else {
			false
		};
		self.allow_commands(&name, &uid, compatible && !warm, slots)
			.await?;
		let digest = actual.rsplit_once('@').map(|p| p.1);
		let observation = json!({"pod_uid":uid,"generation":placement["pod_generation"],"base_digest":digest,"compatible":compatible,"update_detected":update});
		let metadata = json!({"scratch_space_id":allocation(b)?,"pod":name,"claim":claim,"claim_uid":mounted_uid,"last_command_at":now(),"docker_enabled":b["docker_enabled"],"command_slots":slots,"admitted":compatible&&!warm});
		if compatible && !warm {
			state["admitted_pod_uid"] = json!(uid)
		}
		let map = state.as_object_mut().ok_or_else(unavailable)?;
		map.extend(metadata.as_object().unwrap().clone());
		map.extend(observation.as_object().unwrap().clone());
		save(&path, &state).map_err(unwritten)?;
		pod_receipt(
			name,
			claim,
			mounted.as_ref(),
			&pod,
			mounted_uid,
			changed,
			false,
		)
	}
	/// Persist a closed command-admission gate under the same `journal_lock`
	/// used by `accept_command`, keeping new submissions refused through final
	/// checkpoint capture (ADR 0278).
	pub(crate) async fn close_command_admission(&self, pod: &str, uid: &str) -> Reply<()> {
		let _lock = self.journal_lock.lock().await;
		let path = self.space_file(pod);
		let mut state = read(&path).map_err(|_| unavailable())?;
		let placement = self.placement.as_ref().ok_or_else(bad)?;
		if state["task_generation"] != placement["task_generation"] {
			return Err(fail("stale_generation"));
		}
		// Suspension already closes writes. Keep the sandbox proof for reads.
		if state["pod_uid"] == uid && state["suspended_generation"].is_null() {
			state["admitted"] = json!(false);
			if let Some(map) = state.as_object_mut() {
				map.remove("admitted_pod_uid");
			}
			save(&path, &state).map_err(unwritten)?;
		}
		Ok(())
	}
	/// Tell the guest whether it may take commands, and how many at a time.
	pub(crate) async fn allow_commands(
		&self,
		pod: &str,
		uid: &str,
		open: bool,
		slots: u64,
	) -> Reply<()> {
		let patch = json!({"metadata":{"uid":uid,"annotations":{
			"aidash.run/command-admission": if open { "1" } else { "0" },
			"aidash.run/command-slots": slots.to_string(),
		}}});
		let patched = self
			.kube
			.patch(pod, patch)
			.await
			.map_err(|_| unavailable())?;
		live_incarnation(&patched, uid)
	}
	/// Stop the Pod unless its claim is still the bound volume `uid`. Once the
	/// first container of a Pod runs, its mount keeps the volume from being
	/// replaced.
	async fn confirm_mount(&self, b: &Value, claim: &str, uid: Option<&str>) -> Reply<()> {
		let volume = self
			.kube
			.get_claim(claim)
			.await
			.map_err(|_| unavailable())?;
		if volume.is_some_and(|v| {
			v.metadata.uid.as_deref() == uid
				&& v.metadata.deletion_timestamp.is_none()
				&& v.spec
					.and_then(|s| s.volume_name)
					.is_some_and(|name| !name.is_empty())
				&& v.status.and_then(|s| s.phase).as_deref() == Some("Bound")
		}) {
			return Ok(());
		}
		self.stop_pod(b).await?;
		Err(fail("layer_gone"))
	}
	/// Whether the claim `uid` was gone before `wait` ended. Kubernetes keeps a
	/// claim until its volume is unmounted everywhere.
	pub(crate) async fn claim_gone(&self, claim: &str, uid: &str, wait: Duration) -> bool {
		let gone = async {
			// A failed read says nothing about the deletion, so it is repeated.
			while self.kube.get_claim(claim).await.map_or(true, |held| {
				held.is_some_and(|claim| {
					claim
						.metadata
						.uid
						.as_deref()
						.is_none_or(|seen| seen.is_empty() || seen == uid)
				})
			}) {
				tokio::time::sleep(Duration::from_millis(250)).await;
			}
		};
		tokio::time::timeout(wait, gone).await.is_ok()
	}
	async fn confirm_guard_proof(&self, uid: &str, guard_binding: &Value) -> Reply<()> {
		let mut proof = guard_binding.clone();
		if uid.is_empty() || proof["pod_uid"] != uid {
			return Err(fail("termination_unconfirmed"));
		}
		let guard = self.guard_name(field(&proof, "cluster_node")?).await?;
		// Only gVisor bindings predate the runtime field.
		let kind = proof
			.as_object_mut()
			.and_then(|fields| fields.remove("runtime"))
			.map(serde_json::from_value)
			.transpose()
			.map_err(|_| unavailable())?
			.unwrap_or_default();
		proof["action"] = json!(self.runtime(kind)?.stop_action());
		if self.guard_call(&guard, &proof).await?["termination_confirmed"] != true {
			return Err(fail("termination_unconfirmed"));
		}
		Ok(())
	}

	/// Confirm physical termination of exact Pod `uid` with its recorded node
	/// guard and persist the per-UID proof so restarts and same-name
	/// replacements retain it without ever applying it to another UID.
	async fn confirm_uid_stopped(
		&self,
		pod: &str,
		uid: &str,
		current_state: Option<&mut Value>,
	) -> Reply<()> {
		let Some((guard_binding, already_terminated)) = self.read_pod_guard(pod, uid)? else {
			return Err(fail("termination_unconfirmed"));
		};
		if !already_terminated {
			self.confirm_guard_proof(uid, &guard_binding).await?;
			self.save_pod_guard(uid, &guard_binding, true)?;
		}
		if let Some(state) = current_state {
			if state["pod_uid"] == uid {
				state["guard_terminated"] = json!(true);
			}
		} else {
			let _lock = self.journal_lock.lock().await;
			let path = self.space_file(pod);
			if path.try_exists().map_err(|_| unavailable())? {
				let mut state = read(&path).map_err(|_| unavailable())?;
				if state["pod_uid"] == uid && state["guard_terminated"] != true {
					state["guard_terminated"] = json!(true);
					save(&path, &state).map_err(unwritten)?;
				}
			}
		}
		Ok(())
	}

	/// Stop the Pod of `b` with the node guard's proof, and settle its journal.
	/// Its volume stays.
	pub(crate) async fn stop_pod(&self, b: &Value) -> Reply<()> {
		let name = pod_name(b)?;
		let path = self.space_file(&name);
		let mut state = if path.try_exists().map_err(|_| unavailable())? {
			read(&path).map_err(|_| unavailable())?
		} else {
			json!({"scratch_space_id":allocation(b)?})
		};
		let mut out_of_memory = false;
		let mut terminal_reason = None;
		let held = self.pod(&name).await?;
		let uid = match &held {
			Some(pod) => {
				out_of_memory = crate::task_pods::out_of_memory(pod);
				terminal_reason = crate::task_pods::terminal_reason(pod);
				Some(pod.metadata.uid.clone().ok_or_else(unavailable)?)
			}
			None => None,
		};
		if let Some(uid) = &uid {
			if !b["pod_uid"].is_null() && b["pod_uid"] != *uid {
				return Err(fail("stale_generation"));
			}
			if state["pod_uid"] != *uid {
				if b["placement"].is_null() {
					return Err(fail("stale_generation"));
				}
				// Preserve the previous Pod's guard binding before switching
				// the space record to the replacement Pod occupying `name`.
				self.preserve_space_guard(&state)?;
				// Kubernetes, not this journal, says which Pod a placement
				// names (ADR 0217). No guard record of an older UID proves
				// anything about this replacement.
				let task = &b["placement"]["task_generation"];
				state = json!({"scratch_space_id":allocation(b)?,"pod":name.as_str(),"pod_uid":uid,"task_generation":task});
				if let Some((guard_binding, terminated)) = self.read_pod_guard(&name, uid)? {
					state["guard"] = guard_binding;
					state["guard_terminated"] = json!(terminated);
				}
			}
			if out_of_memory {
				// `closing` saves it before the Pod and its status go away.
				state["out_of_memory"] = json!(true);
			}
			if let Some(terminal) = terminal_reason {
				state["terminal_reason"] = json!(terminal);
			}
		}
		if matches!(
			b["reason"].as_str(),
			Some("pod_oom" | "out_of_memory" | "pod_evicted" | "evicted")
		) && state["terminal_reason"].is_null()
			&& (b["pod_uid"].is_null() || state["pod_uid"] == b["pod_uid"])
		{
			state["terminal_reason"] = b["reason"].clone();
		}
		if !state["terminal_reason"].is_null() || state["out_of_memory"] == true {
			save(&path, &state).map_err(unwritten)?;
		}
		if !state["guard"].is_null() && state["guard_terminated"] != true {
			self.closing(&path, &mut state, b)?;
			let state_uid = state["pod_uid"]
				.as_str()
				.filter(|u| !u.is_empty())
				.ok_or_else(|| fail("termination_unconfirmed"))?
				.to_owned();
			self.preserve_space_guard(&state)?;
			self.confirm_uid_stopped(&name, &state_uid, Some(&mut state))
				.await?;
			save(&path, &state).map_err(unwritten)?;
		}
		if let Some(pod) = held {
			self.closing(&path, &mut state, b)?;
			self.allocation_owner()
				.dispose(&pod, state["guard_terminated"] == true)
				.await
				.map_err(|error| {
					tracing::warn!(%error, %name, "Pod deletion or allocation release failed");
					if crate::task_pods::live::ended(&pod) {
						unavailable()
					} else {
						fail("termination_unconfirmed")
					}
				})?;
		}
		// Its generation never starts again. A Pod that already took over the name
		// keeps its own commands; any older Pod's active commands settle only once
		// that exact older UID's physical stop is proven by its own node guard.
		let holder = json!(self.pod(&name).await?.as_ref().map(pod_uid).transpose()?);
		if let Some(uid) = state["pod_uid"].as_str() {
			if holder == uid {
				return Err(fail("termination_unconfirmed"));
			}
			if !b["placement"].is_null() {
				self.allocation_owner()
					.reconcile_absent_allocation(&name, uid, state["guard_terminated"] == true)
					.await?;
			}
		}
		for mut r in self.records()? {
			if r["pod"] == name
				&& (active(&r) || (r["status"] == "interrupted" && r["pod_stop_confirmed"] != true))
				&& (holder.is_null() || r["pod_uid"] != holder)
			{
				let Some(record_uid) = r["pod_uid"].as_str().filter(|u| !u.is_empty()) else {
					return Err(fail("termination_unconfirmed"));
				};
				self.confirm_uid_stopped(&name, record_uid, Some(&mut state))
					.await?;
				if active(&r) {
					self.settle_lost(&mut r)?;
				} else {
					r["pod_stop_confirmed"] = json!(true);
					self.persist(&r)?;
				}
			}
		}
		state["unconfirmed_stop"] = json!(false);
		state["suspend_pending"] = json!(false);
		state["stopped_at"] = json!(now());
		if !b["placement"].is_null() {
			let reason = if self.was_discarded(&b["placement"])? {
				"termination_unconfirmed"
			} else {
				b["reason"].as_str().unwrap_or("stopped")
			};
			save(&self.root.join("stopped.json"), &json!({"reason":reason})).map_err(unwritten)?;
		}
		save(&path, &state).map_err(unwritten)
	}
	/// Record that a stop began and why, so that `monitor_tasks` finishes it.
	fn closing(&self, path: &std::path::Path, state: &mut Value, b: &Value) -> Reply<()> {
		state["unconfirmed_stop"] = json!(true);
		if state["stop_reason"] != "termination_unconfirmed" {
			state["stop_reason"] = b["reason"].clone();
		}
		state["admitted"] = json!(false);
		state
			.as_object_mut()
			.ok_or_else(unavailable)?
			.remove("admitted_pod_uid");
		save(path, state).map_err(unwritten)
	}
	/// Stop the Pod of a Space from before Task Pods and delete its volume.
	pub(crate) async fn purge_legacy_space(&self, space: &str) -> Reply<()> {
		let b = json!({"scratch_space_id":canonical(space)?});
		let _guard = self
			.session_lock(format!("legacy:{space}"))?
			.lock_owned()
			.await;
		self.stop_pod(&b).await?;
		let name = pod_name(&b)?;
		let path = self.space_file(&name);
		let state = read(&path).map_err(|_| unavailable())?;
		let claim = state["claim"].as_str().unwrap_or(&name);
		if let Some(volume) = self
			.kube
			.get_claim(claim)
			.await
			.map_err(|_| unavailable())?
		{
			let uid = volume
				.metadata
				.uid
				.filter(|uid| !uid.is_empty())
				.ok_or_else(unavailable)?;
			if state["claim_uid"] != uid {
				return Err(fail("unconfirmed_layer_volume"));
			}
			self.kube
				.delete_claim(claim, &uid)
				.await
				.map_err(|_| fail("purge_unconfirmed"))?;
			if !self.claim_gone(claim, &uid, CLAIM_WAIT).await {
				return Err(fail("purge_unconfirmed"));
			}
		}
		crate::journal::remove(&path).map_err(|_| unavailable())
	}
	/// How long the Pod incarnation `uid` has run no command, 0 while one holds
	/// it. `None` while no command can run on it.
	pub(crate) fn idle_seconds(&self, b: &Value, uid: &str) -> Reply<Option<u64>> {
		let name = pod_name(b)?;
		let state = match read(&self.space_file(&name)) {
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
			state => state.map_err(|_| unavailable())?,
		};
		let Some(last) = state["last_command_at"]
			.as_f64()
			.filter(|_| state["pod_uid"] == uid && state["admitted"] == true)
		else {
			return Ok(None);
		};
		if self.is_held(b)? {
			return Ok(Some(0));
		}
		Ok(Some((now() - last).max(0.) as u64))
	}
	/// Whether a command, a timed process or a viewer keeps the Pod.
	pub(crate) fn is_held(&self, b: &Value) -> Reply<bool> {
		self.is_busy(b, holds_pod)
	}
	/// Whether anything still runs in the Pod, what a command left included.
	fn has_activity(&self, b: &Value) -> Reply<bool> {
		self.is_busy(b, active)
	}
	fn is_busy(&self, b: &Value, counts: fn(&Value) -> bool) -> Reply<bool> {
		let name = pod_name(b)?;
		Ok(self
			.records()?
			.iter()
			.any(|r| r["pod"] == name && counts(r))
			|| read(&self.space_file(&name))
				.ok()
				.and_then(|s| s["last_command_at"].as_f64())
				.is_some_and(|t| t > now()))
	}

	/// Stop any active commands (and background children they spawned) on the
	/// live Pod before capturing a final Task Layer checkpoint so no writer
	/// races verification or disappears between verification and `StopPod`
	/// (ADR 0278). Keeps the owning Pod and its ephemeral volume alive.
	pub(crate) async fn quiesce_active_commands(
		&self,
		pod_name: &str,
		pod_uid: &str,
		placement: &Value,
	) -> Reply<()> {
		let active_records: Vec<Value> = self
			.records()?
			.into_iter()
			.filter(|r| r["pod"] == pod_name && active(r))
			.collect();
		let has_delegated_acp = active_records
			.iter()
			.any(|r| r["kind"] == "acp" && r["delegated_auth"] == true);
		let active_ids: Vec<String> = active_records
			.into_iter()
			.filter_map(|r| r["operation_id"].as_str().map(str::to_owned))
			.collect();
		for id in &active_ids {
			// Use `stop` (not `stop-command`) so background processes started by
			// the command are halted as well while retaining the Pod.
			if let Err(err) = self.helper(pod_name, &["stop", id, pod_uid]).await {
				tracing::warn!(
					code = ?err.code(),
					message = err.message(),
					pod = pod_name,
					operation = id,
					"helper stop before final checkpoint failed"
				);
			}
		}
		if has_delegated_acp && let Err(err) = self.terminate_acp_auth(pod_name).await {
			tracing::warn!(
				code = ?err.code(),
				message = err.message(),
				pod = pod_name,
				"acp-auth terminate-all before final checkpoint failed"
			);
		}
		if active_ids.is_empty() {
			return Ok(());
		}
		let body = json!({"placement": placement});
		let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
		loop {
			if !self.has_activity(&body)? {
				return Ok(());
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(crate::refusal(
					StatusCode::CONFLICT,
					aidash_runner_protocol::ExecutionPodErrorCode::CommandConflict,
					"Task Layer still has active writers; refusing racing final checkpoint",
				));
			}
			tokio::time::sleep(Duration::from_millis(200)).await;
		}
	}
}
fn pod_uid(pod: &Pod) -> Reply<&str> {
	pod.metadata
		.uid
		.as_deref()
		.filter(|uid| !uid.trim().is_empty())
		.ok_or_else(unavailable)
}

/// What `pods/ensure` answers. The UID of the Pod-owned ephemeral volume and
/// its Thread wipes identify the volume behind the Pod (#2188, ADR 0278).
fn pod_receipt(
	pod_name: String,
	claim: &str,
	volume: Option<&PersistentVolumeClaim>,
	pod: &Pod,
	claim_uid: Option<String>,
	image_changed: bool,
	reused: bool,
) -> Reply<PodReceipt> {
	let clears = match volume {
		Some(volume) => thread_clears(volume)?,
		None => crate::task_pods::pod_thread_clears(pod)?,
	};
	Ok(PodReceipt {
		protocol: "aidash-runner/3".into(),
		pod: pod_name,
		claim: claim.into(),
		pod_uid: pod_uid(pod)?.to_owned(),
		node: pod
			.spec
			.as_ref()
			.and_then(|spec| spec.node_name.clone())
			.filter(|node| !node.trim().is_empty())
			.ok_or_else(unavailable)?,
		reused,
		reset: false,
		image_changed,
		claim_uid,
		clears,
	})
}
fn policy(cfg: &Value) -> Reply<Value> {
	let peer = |namespace: &str, selector: &str| -> Reply<Value> {
		let ns = field(cfg, namespace)?;
		let labels = cfg[selector]
			.as_object()
			.filter(|m| !m.is_empty() && m.values().all(Value::is_string))
			.ok_or_else(bad)?;
		Ok(
			json!({"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":ns}},"podSelector":{"matchLabels":labels}}),
		)
	};
	let mut ingress = vec![];
	let mut egress = vec![];
	if let Some(endpoint) = cfg["proxy_endpoint"].as_str() {
		let host = endpoint
			.strip_prefix("http://")
			.ok_or_else(bad)?
			.trim_end_matches('/');
		let address = host.parse::<std::net::SocketAddr>().map_err(|_| bad())?;
		if address.port() == 0
			|| address.ip().is_loopback()
			|| address.ip().is_multicast()
			|| address.ip().is_unspecified()
		{
			return Err(bad());
		}
		egress.push(json!({"to":[peer("proxy_namespace","proxy_selector")?],"ports":[{"protocol":"TCP","port":address.port()}]}));
	}
	let acp = &cfg["external_agent_jobs"];
	if acp["image"].is_string() {
		egress.extend(crate::external_agent::turn_egress(
			acp,
			cfg["namespace"].as_str(),
		)?);
	}
	if cfg["preview_port"].is_u64() {
		let mut ports = vec![];
		for k in ["preview_port", "handover_port"] {
			if let Some(port) = cfg[k].as_u64() {
				if !(1..=65535).contains(&port) {
					return Err(bad());
				}
				let entry = json!({"protocol":"TCP","port":port});
				if !ports.contains(&entry) {
					ports.push(entry)
				}
			}
		}
		ingress.push(json!({"from":[peer("preview_namespace","preview_selector")?],"ports":ports}));
	}
	Ok(
		json!({"metadata":{"name":"aidash-v2-egress"},"spec":{"podSelector":{"matchLabels":{"aidash-sandbox":"true","aidash-v2":"true"}},"policyTypes":["Ingress","Egress"],"ingress":ingress,"egress":egress}}),
	)
}
fn delegated_auth_policy(cfg: &Value) -> Reply<Value> {
	let acp = &cfg["external_agent_jobs"];
	let egress =
		crate::external_agent::delegated_turn_egress(None, acp, cfg["namespace"].as_str())?;
	Ok(json!({
		"metadata": {"name": "aidash-v2-delegated-auth-egress"},
		"spec": {
			"podSelector": {
				"matchLabels": {
					"aidash-sandbox": "true",
					"aidash-v2": "true",
					"aidash.run/delegated-auth": "true",
				}
			},
			"policyTypes": ["Egress"],
			"egress": egress,
		}
	}))
}
fn pinned_image(reference: &str) -> bool {
	reference.rsplit_once("@sha256:").is_some_and(|(repo, d)| {
		!repo.is_empty()
			&& d.len() == 64
			&& d.bytes()
				.all(|v| v.is_ascii_hexdigit() && !v.is_ascii_uppercase())
	})
}
fn manifest(
	cfg: &Value,
	b: &Value,
	resolved_source: &str,
	sandbox: &dyn SandboxRuntime,
) -> Reply<Value> {
	let name = pod_name(b)?;
	let image = field(b, "image")?;
	let base = cfg["pod_image"]
		.as_str()
		.or_else(|| cfg["helper_image"].as_str())
		.ok_or_else(unavailable)?;
	let delegated_auth = b["delegated_auth"].as_bool().unwrap_or(false);
	let acp_image = cfg["external_agent_jobs"]["image"].as_str();
	for i in [base, image] {
		if !pinned_image(i) {
			return Err(bad());
		}
	}
	let delegated_acp_image = if delegated_auth {
		let img = acp_image
			.filter(|i| pinned_image(i))
			.ok_or_else(unavailable)?;
		Some(img)
	} else {
		if let Some(i) = acp_image
			&& !pinned_image(i)
		{
			return Err(bad());
		}
		None
	};
	let placement = &b["placement"];
	let layer = canonical(field(placement, "layer_id")?)?;
	let space = canonical(field(placement, "scratch_space_id")?)?;
	let pod_id = canonical(field(placement, "pod_id")?)?;
	let pod_gen = placement["pod_generation"]
		.as_u64()
		.filter(|&n| n > 0)
		.ok_or_else(bad)?;
	// Pod-owned CSI Generic Ephemeral Volume labels (ADR 0278).
	let claim_labels = json!({
		"aidash.run/task-layer": layer,
		"aidash.run/scratch-space": space,
	});
	let mut labels = claim_labels.clone();
	labels["aidash.run/pod"] = json!(pod_id);
	labels["aidash.run/pod-generation"] = json!(pod_gen.to_string());
	if let Some(task_gen) = placement["task_generation"].as_u64().filter(|&n| n > 0) {
		labels["aidash.run/task-generation"] = json!(task_gen.to_string());
	}
	let claim_name = format!("{name}-scratch");
	let memory = b["memory_bytes"].as_u64().ok_or_else(bad)?;
	let storage = b["capacity_bytes"].as_u64().ok_or_else(bad)?;
	let cpu = b["cpu_millis"]
		.as_u64()
		.or_else(|| b["cpu"].as_u64()?.checked_mul(1000))
		.ok_or_else(bad)?;
	let total_cpu = if delegated_auth {
		cpu.checked_add(u64::from(DELEGATED_AUTH_CPU_MILLIS))
			.ok_or_else(bad)?
	} else {
		cpu
	};
	let total_memory = if delegated_auth {
		memory
			.checked_add(DELEGATED_AUTH_MEMORY_BYTES)
			.ok_or_else(bad)?
	} else {
		memory
	};
	let slots = b["command_slots"].as_u64().unwrap_or(32);
	if cpu == 0
		|| total_cpu > cfg["max_cpu"].as_u64().unwrap_or(256).saturating_mul(1000)
		|| memory == 0
		|| total_memory > cfg["max_memory_bytes"].as_u64().unwrap_or(1 << 40)
		|| storage == 0
		|| cfg["max_capacity_bytes"]
			.as_u64()
			.is_some_and(|max| max > 0 && storage > max)
		|| slots == 0
		|| slots > cfg["max_command_slots"].as_u64().unwrap_or(32)
		|| b["shared_pod"] == true
	{
		return Err(bad());
	}
	let storage_class = cfg["storage_class"]
		.as_str()
		.filter(|class| !class.is_empty());
	let uses_csi = storage_class.is_some();
	let scratch_volume = if let Some(class) = storage_class {
		json!({
			"name": "scratch",
			"ephemeral": {
				"volumeClaimTemplate": {
					"metadata": { "labels": claim_labels },
					"spec": {
						"accessModes": ["ReadWriteOnce"],
						"storageClassName": class,
						"resources": { "requests": { "storage": storage.to_string() } }
					}
				}
			}
		})
	} else {
		// Clusters without CSI ephemeral volume support fall back to a
		// size-bounded disk emptyDir (never memory-backed, ADR 0278).
		json!({
			"name": "scratch",
			"emptyDir": { "sizeLimit": storage.to_string() }
		})
	};
	let docker = b["docker_enabled"].as_bool().ok_or_else(bad)?;
	let mut caps = vec![
		"SYS_ADMIN",
		"SYS_CHROOT",
		"SETPCAP",
		"CHOWN",
		"DAC_OVERRIDE",
		"FOWNER",
		"FSETID",
		"SETGID",
		"SETUID",
		"MKNOD",
		"SETFCAP",
		"KILL",
	];
	let mut selector = cfg.get("node_selector").cloned().unwrap_or(json!({}));
	if let Some(archs) = b.get("architectures").and_then(Value::as_array) {
		for arch in archs {
			if !matches!(arch.as_str(), Some("amd64" | "arm64")) {
				return Err(bad());
			}
		}
		if let [single] = archs.as_slice() {
			selector["kubernetes.io/arch"] = single.clone();
		}
	}
	let runtime = sandbox.class(docker)?;
	if docker {
		caps.extend(["NET_ADMIN", "NET_RAW"]);
		selector["aidash.run/tenant"] = json!(format!(
			"tenant-{}",
			&hex::encode(Sha256::digest(field(b, "tenant_id")?))[..48]
		));
	}
	let base_reservation = crate::task_pods::base_reservation(b)?;
	let reservation = crate::task_pods::reservation(b)?;
	let capacity = json!({"cpu":format!("{total_cpu}m"),"memory":total_memory.to_string()});
	let requests = json!({"cpu":format!("{}m",reservation["start_cpu_millis"]),"memory":reservation["start_memory_bytes"].to_string()});
	let mut env = vec![
		json!({"name":"AIDASH_POD_UID","valueFrom":{"fieldRef":{"fieldPath":"metadata.uid"}}}),
		json!({"name":"AIDASH_DOCKER_ENABLED","value":docker.to_string()}),
		json!({"name":"AIDASH_IMAGE_ID","value":image}),
	];
	if cfg["proxy_endpoint"]
		.as_str()
		.is_some_and(|endpoint| !endpoint.is_empty())
	{
		env.push(json!({"name":"AIDASH_PROXY_ENABLED","value":"true"}));
	}
	let mut volumes = vec![scratch_volume];
	let mut mounts = vec![json!({"name":"scratch","mountPath":"/scratch-system"})];
	if delegated_auth {
		volumes
			.push(json!({"name":"acp-context","emptyDir":{"medium":"Memory","sizeLimit":"512Mi"}}));
		volumes.push(json!({"name":"acp-exec","emptyDir":{"medium":"Memory","sizeLimit":"4Mi"}}));
		volumes.push(
			json!({"name":"acp-auth-state","emptyDir":{"medium":"Memory","sizeLimit":"16Mi"}}),
		);
		volumes.push(
			json!({"name":"acp-auth-home","emptyDir":{"medium":"Memory","sizeLimit":"128Mi"}}),
		);
		volumes
			.push(json!({"name":"acp-auth-tmp","emptyDir":{"medium":"Memory","sizeLimit":"64Mi"}}));
		mounts.push(
			json!({"name":"scratch","mountPath":"/run/aidash-acp-stage","subPath":"acp-stage"}),
		);
		mounts.push(json!({"name":"acp-context","mountPath":"/context","readOnly":true}));
		mounts.push(json!({"name":"acp-exec","mountPath":"/run/aidash-acp-exec"}));
	} else if let Some(bundle) = acp_image {
		volumes.push(
			json!({"name":"acp-tools","image":{"reference":bundle,"pullPolicy":"IfNotPresent"}}),
		);
		mounts.push(json!({"name":"acp-tools","mountPath":"/opt/aidash-acp","readOnly":true}));
		// Mount points in the read-only trusted image. Bootstrap binds the
		// live Scratch tree over /work. Each turn mounts fresh guest state.
		for (key, dir) in [
			("acp-state", "/run/aidash-acp"),
			("acp-work", "/work"),
			("acp-guest", "/var/lib/aidash-acp"),
			("acp-bridge", "/tmp/aidash-acp"),
			("acp-context", "/context"),
		] {
			volumes.push(json!({"name":key,"emptyDir":{"medium":"Memory","sizeLimit":"1Mi"}}));
			mounts.push(json!({"name":key,"mountPath":dir}));
		}
	}
	for (key, dir, limit) in [
		("helpers", "/.aidash-helpers", 67108864),
		("operations", "/scratch-system/operations", 67108864),
		("tmp", "/tmp", memory.min(1 << 30)),
		("shm", "/dev/shm", 536870912),
		("image-env", "/run/aidash-image", 262144),
		("docker", "/docker-storage", memory),
	] {
		if key == "docker" && !docker {
			continue;
		}
		volumes
			.push(json!({"name":key,"emptyDir":{"medium":"Memory","sizeLimit":limit.to_string()}}));
		mounts.push(
			json!({"name":key,"mountPath":dir,"readOnly":matches!(key,"helpers"|"image-env")}),
		);
	}
	{
		let root = cfg["node_cache"]
			.as_str()
			.unwrap_or("/var/lib/aidash-node-cache");
		env.push(json!({"name":"AIDASH_IMAGE_SOURCE","value":resolved_source}));
		let identity = json!({"pod_id":pod_id,"pod_generation":pod_gen,"layer_id":layer,"scratch_space_id":space});
		env.push(json!({"name":"AIDASH_POD_PLACEMENT","value":identity.to_string()}));
		for (key, folder, dir, ro) in [
			("package-cache", "packages", "/task-packages", false),
			("space-base", "spaces", "/space-base", true),
		] {
			volumes.push(json!({"name":key,"hostPath":{"path":format!("{root}/{folder}/{space}"),"type":"DirectoryOrCreate"}}));
			mounts.push(json!({"name":key,"mountPath":dir,"readOnly":ro}));
		}
		if resolved_source == "nodeCache" {
			let digest = image.rsplit_once("@sha256:").ok_or_else(bad)?.1;
			volumes.push(json!({"name":"task-image","hostPath":{"path":format!("{root}/images/{digest}"),"type":"DirectoryOrCreate"}}));
		} else {
			volumes.push(
				json!({"name":"task-image","image":{"reference":image,"pullPolicy":"IfNotPresent"}}),
			);
		}
		mounts.push(json!({"name":"task-image","mountPath":"/task-image","readOnly":true}));
	}
	let security = json!({"runAsUser":0,"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]},"seccompProfile":{"type":"RuntimeDefault"}});
	let mut sec = security.clone();
	sec["capabilities"]["add"] = json!(caps);
	sec["readOnlyRootFilesystem"] = json!(true);
	let mut helpers = json!({"name":"helpers","image":base,"command":[BASE,"prepare"],"securityContext":security,"volumeMounts":[{"name":"helpers","mountPath":"/helpers"},{"name":"scratch","mountPath":"/scratch-system"}]});
	if !delegated_auth && acp_image.is_some() {
		helpers["volumeMounts"]
			.as_array_mut()
			.unwrap()
			.push(json!({"name":"acp-tools","mountPath":"/opt/aidash-acp","readOnly":true}));
	}
	let init = json!({"name":"image-root","image":image,"command":[HELPER,"image-environment"],"securityContext":security,"volumeMounts":[{"name":"helpers","mountPath":"/.aidash-helpers","readOnly":true},{"name":"image-env","mountPath":"/run/aidash-image"}]});
	let mut execution = json!({"name":"execution","image":base,"command":[BASE,"bootstrap"],"readinessProbe":{"exec":{"command":[BASE,"ready"]},"periodSeconds":2,"timeoutSeconds":5},"securityContext":sec,"env":env,"volumeMounts":mounts});
	let mut containers = Vec::new();
	if let Some(acp_img) = delegated_acp_image {
		execution["resources"] = json!({
			"requests": {
				"cpu": format!("{}m", base_reservation["start_cpu_millis"]),
				"memory": base_reservation["start_memory_bytes"].to_string(),
			},
			"limits": {
				"cpu": format!("{cpu}m"),
				"memory": memory.to_string(),
			},
		});
		containers.push(execution);
		containers.push(json!({
			"name": "acp-auth",
			"image": acp_img,
			"imagePullPolicy": "IfNotPresent",
			"command": ["/usr/local/bin/aidash-acp", "idle"],
			"resources": {
				"requests": {
					"cpu": format!("{DELEGATED_AUTH_CPU_MILLIS}m"),
					"memory": DELEGATED_AUTH_MEMORY_BYTES.to_string(),
				},
				"limits": {
					"cpu": format!("{DELEGATED_AUTH_CPU_MILLIS}m"),
					"memory": DELEGATED_AUTH_MEMORY_BYTES.to_string(),
				},
			},
			"securityContext": {
				"runAsNonRoot": true,
				"runAsUser": 10000,
				"runAsGroup": 10000,
				"allowPrivilegeEscalation": false,
				"readOnlyRootFilesystem": true,
				"capabilities": {"drop": ["ALL"]},
				"seccompProfile": {"type": "RuntimeDefault"},
			},
			"volumeMounts": [
				{"name": "scratch", "mountPath": "/work", "subPath": "scratch"},
				{"name": "scratch", "mountPath": "/run/aidash-acp-stage", "subPath": "acp-stage"},
				{"name": "acp-context", "mountPath": "/context"},
				{"name": "acp-exec", "mountPath": "/run/aidash-acp-exec"},
				{"name": "acp-auth-state", "mountPath": "/run/aidash-acp"},
				{"name": "acp-auth-home", "mountPath": "/var/lib/aidash-acp"},
				{"name": "acp-auth-tmp", "mountPath": "/tmp"},
			],
		}));
		labels["aidash.run/delegated-auth"] = json!("true");
	} else {
		containers.push(execution);
	}
	labels["aidash-v2"] = json!("true");
	labels["aidash-sandbox"] = json!("true");
	let hash = settings_hash(b, &claim_name, &b["tenant_id"])?;
	let metadata = json!({"name":name,"labels":labels,"annotations":{"aidash.run/settings":hash,"aidash.run/task-reservation":reservation.to_string(),"aidash.run/epoch":(now() as u64).to_string(),"aidash.run/task-placement":placement.to_string()}});
	let mut spec = json!({"runtimeClassName":runtime,"nodeSelector":selector,"tolerations":cfg["tolerations"],"restartPolicy":"Never","automountServiceAccountToken":false,"enableServiceLinks":false,"hostNetwork":false,"hostPID":false,"hostIPC":false,"volumes":volumes,"containers":containers,"initContainers":[helpers,init],"resources":{"requests":requests,"limits":capacity}});
	if delegated_auth {
		spec["shareProcessNamespace"] = json!(false);
	}
	if let Some(secrets) = cfg
		.get("image_pull_secrets")
		.and_then(Value::as_array)
		.filter(|s| !s.is_empty())
	{
		spec["imagePullSecrets"] = json!(secrets);
	} else if let Some(secret) = cfg
		.get("image_pull_secret")
		.and_then(Value::as_str)
		.filter(|s| !s.is_empty())
	{
		spec["imagePullSecrets"] = json!([{"name": secret}]);
	}
	Ok(
		json!({"claim_name":claim_name,"claim_labels":claim_labels,"uses_csi":uses_csi,"pod":{"metadata":metadata,"spec":spec}}),
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn a_missing_or_replaced_pod_is_not_a_command_stop_proof() {
		let record = json!({"pod_uid":"old"});
		assert!(!guard_matches_command(&json!({}), &record));
		assert!(!guard_matches_command(&json!({"pod_uid":"old"}), &record));
		assert!(!guard_matches_command(
			&json!({"pod_uid":"old","guard":{"pod_uid":"new"}}),
			&record
		));
		assert!(!guard_matches_command(
			&json!({"pod_uid":"new","guard":{"pod_uid":"old"}}),
			&record
		));
		assert!(guard_matches_command(
			&json!({"pod_uid":"old","guard":{"pod_uid":"old"}}),
			&record
		));
	}

	#[test]
	fn single_architecture_custom_image_sets_node_selector_and_deployment_pull_secret() {
		let cfg = json!({
			"pod_image": "registry.internal/pod-base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
			"image_pull_secret": "deployment-registry-pull",
			"tolerations": [],
			"runtime": "gvisor",
			"gvisor_runtime_class": "aidash-gvisor",
		});
		let sandbox = crate::runtime::configured(&cfg).unwrap();
		let make_req = |img: &str, archs: Value| {
			json!({
				"image": img,
				"architectures": archs,
				"tenant_id": "00000000-0000-0000-0000-000000000001",
				"cpu_millis": 1000,
				"memory_bytes": 1073741824u64,
				"capacity_bytes": 2147483648u64,
				"docker_enabled": false,
				"placement": {
					"pod_id": "00000000-0000-0000-0000-000000000010",
					"pod_generation": 1,
					"layer_id": "00000000-0000-0000-0000-000000000020",
					"scratch_space_id": "00000000-0000-0000-0000-000000000030"
				}
			})
		};
		let custom_arm = make_req(
			"registry.internal/tenants/t1/img1@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
			json!(["arm64"]),
		);
		let built_arm = manifest(&cfg, &custom_arm, "imageVolume", sandbox.as_ref()).unwrap();
		assert_eq!(
			built_arm["pod"]["spec"]["nodeSelector"]["kubernetes.io/arch"],
			json!("arm64")
		);
		assert_eq!(
			built_arm["pod"]["spec"]["imagePullSecrets"],
			json!([{"name": "deployment-registry-pull"}])
		);

		let multi_arch = make_req(
			"registry.internal/tenants/t1/img2@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
			json!(["amd64", "arm64"]),
		);
		let built_multi = manifest(&cfg, &multi_arch, "imageVolume", sandbox.as_ref()).unwrap();
		assert!(built_multi["pod"]["spec"]["nodeSelector"]["kubernetes.io/arch"].is_null());
	}

	#[tokio::test]
	async fn stale_old_uid_stop_pod_refuses_without_deleting_replacement_pod() {
		use crate::kube_transport::{Exec, Execution, KubeTransport, Watch};
		use aidash_runner_protocol::ExecutionPodErrorCode;
		use k8s_openapi::api::core::v1::Pod;
		use std::sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		};

		#[derive(Clone)]
		struct ReplacementKube {
			pod: Pod,
			deletes: Arc<AtomicUsize>,
		}
		#[async_trait::async_trait]
		impl KubeTransport for ReplacementKube {
			async fn get(&self, name: &str) -> anyhow::Result<Option<Pod>> {
				Ok((self.pod.metadata.name.as_deref() == Some(name)).then(|| self.pod.clone()))
			}
			async fn list(&self, _: &str) -> anyhow::Result<Vec<Pod>> {
				Ok(vec![self.pod.clone()])
			}
			async fn create(&self, _: &Pod) -> anyhow::Result<Pod> {
				unimplemented!()
			}
			async fn delete(&self, _: &str, _: &str, _: Duration) -> anyhow::Result<()> {
				self.deletes.fetch_add(1, Ordering::SeqCst);
				Ok(())
			}
			async fn patch(&self, _: &str, _: Value) -> anyhow::Result<Pod> {
				unimplemented!()
			}
			async fn resize(&self, _: &str, _: Value) -> anyhow::Result<Pod> {
				unimplemented!()
			}
			fn watch(&self, _: &str) -> Watch {
				unimplemented!()
			}
			async fn exec(&self, _: Exec) -> Execution {
				unimplemented!()
			}
		}

		let pod_id = "00000000-0000-0000-0000-000000000005";
		let space_id = "00000000-0000-0000-0000-000000000001";
		let placement = json!({
			"pod_id": pod_id,
			"pod_generation": 1,
			"task_generation": 1,
			"scratch_space_id": space_id,
		});
		let body = json!({
			"placement": placement,
			"pod_uid": "old-admitted-uid",
			"reason": "pod_lost",
		});
		let pod: Pod = serde_json::from_value(json!({
			"metadata": {
				"name": pod_name(&body).unwrap(),
				"uid": "new-replacement-uid",
			}
		}))
		.unwrap();
		let deletes = Arc::new(AtomicUsize::new(0));
		let kube = ReplacementKube {
			pod,
			deletes: deletes.clone(),
		};
		let root = tempfile::tempdir().unwrap();
		let controller = Controller::new(Arc::new(kube), root.path().to_path_buf(), json!({}));
		let err = controller
			.execution_scope(&body)
			.unwrap()
			.stop_pod(&body)
			.await
			.unwrap_err();
		assert_eq!(err.code(), &ExecutionPodErrorCode::StaleGeneration);
		assert_eq!(deletes.load(Ordering::SeqCst), 0);
	}

	#[tokio::test]
	async fn concurrent_stale_preserve_cannot_downgrade_confirmed_pod_guard_proof() {
		use crate::kube_transport::{Exec, Execution, KubeTransport, Outcome, Output, Watch};
		use k8s_openapi::api::core::v1::Pod;
		use k8s_openapi::apimachinery::pkg::apis::meta::v1::Status;
		use std::sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		};
		use tokio::sync::Barrier;

		#[derive(Clone)]
		struct GuardKube {
			replacement: Pod,
			pod_present: Arc<AtomicBool>,
			guard_available: Arc<AtomicBool>,
			namespace_self: bool,
		}
		#[async_trait::async_trait]
		impl KubeTransport for GuardKube {
			fn namespace(&self, _: &str) -> Option<Arc<dyn KubeTransport>> {
				let mut cloned = self.clone();
				cloned.namespace_self = true;
				Some(Arc::new(cloned))
			}
			async fn get(&self, name: &str) -> anyhow::Result<Option<Pod>> {
				Ok((self.pod_present.load(Ordering::SeqCst)
					&& self.replacement.metadata.name.as_deref() == Some(name))
				.then(|| self.replacement.clone()))
			}
			async fn list(&self, _: &str) -> anyhow::Result<Vec<Pod>> {
				if self.namespace_self {
					if !self.guard_available.load(Ordering::SeqCst) {
						return Ok(vec![]);
					}
					let guard_pod: Pod = serde_json::from_value(json!({
						"metadata": {"name": "guard-node-a"},
						"spec": {"nodeName": "node-a"},
						"status": {"phase": "Running"},
					}))?;
					return Ok(vec![guard_pod]);
				}
				Ok(vec![self.replacement.clone()])
			}
			async fn create(&self, _: &Pod) -> anyhow::Result<Pod> {
				unimplemented!()
			}
			async fn delete(&self, _: &str, _: &str, _: Duration) -> anyhow::Result<()> {
				Ok(())
			}
			async fn patch(&self, _: &str, _: Value) -> anyhow::Result<Pod> {
				unimplemented!()
			}
			async fn resize(&self, _: &str, _: Value) -> anyhow::Result<Pod> {
				unimplemented!()
			}
			fn watch(&self, _: &str) -> Watch {
				unimplemented!()
			}
			async fn exec(&self, r: Exec) -> Execution {
				assert!(
					self.guard_available.load(Ordering::SeqCst),
					"guard RPC must not be required after durable proof"
				);
				let req: Value = serde_json::from_slice(&r.input).unwrap();
				assert_eq!(req["action"], "terminate");
				assert_eq!(req["pod_uid"], "old-uid");
				assert_eq!(req["container_name"], "execution");
				assert_eq!(req["container_id"], "cid-exec");
				Execution {
					stdout: Output {
						data: serde_json::to_vec(&json!({"termination_confirmed": true})).unwrap(),
						truncated: false,
					},
					stderr: Output::default(),
					outcome: Outcome::Remote(Box::new(Status {
						status: Some("Success".into()),
						..Default::default()
					})),
				}
			}
		}

		let pod_id = "00000000-0000-0000-0000-000000000005";
		let space_id = "00000000-0000-0000-0000-000000000001";
		let placement = json!({
			"pod_id": pod_id,
			"pod_generation": 1,
			"task_generation": 1,
			"scratch_space_id": space_id,
		});
		let body = json!({"placement": placement});
		let pname = pod_name(&body).unwrap();
		let replacement: Pod = serde_json::from_value(json!({
			"metadata": {
				"name": pname,
				"uid": "new-uid",
			}
		}))
		.unwrap();
		let pod_present = Arc::new(AtomicBool::new(true));
		let guard_available = Arc::new(AtomicBool::new(true));
		let kube = GuardKube {
			replacement,
			pod_present: pod_present.clone(),
			guard_available: guard_available.clone(),
			namespace_self: false,
		};
		let config = json!({
			"node_guard": {
				"namespace": "guard",
				"selector": "app=node-guard",
				"container": "guard",
			}
		});
		let root = tempfile::tempdir().unwrap();
		let controller = Controller::new(
			Arc::new(kube.clone()),
			root.path().to_path_buf(),
			config.clone(),
		);
		let scope = controller.execution_scope(&body).unwrap();

		// Seed an init-phase (`helpers`) binding (and even a prior init-phase
		// termination proof) followed by the Running `execution` binding:
		// `save_pod_guard` must advance monotonically from `helpers` -> `execution`,
		// a stale `helpers` preserve must not revert it, and an init-phase proof
		// must NOT satisfy termination for the `execution` container.
		let init_guard = json!({
			"pod_uid": "old-uid",
			"cluster_node": "node-a",
			"container_name": "helpers",
			"container_id": "cid-init",
		});
		scope.save_pod_guard("old-uid", &init_guard, true).unwrap();
		let old_guard = json!({
			"pod_uid": "old-uid",
			"cluster_node": "node-a",
			"container_name": "execution",
			"container_id": "cid-exec",
		});
		scope.save_pod_guard("old-uid", &old_guard, false).unwrap();
		// Stale helpers preserve cannot revert execution binding or spoof proof.
		scope.save_pod_guard("old-uid", &init_guard, false).unwrap();
		let (active_guard, active_terminated) =
			scope.read_pod_guard(&pname, "old-uid").unwrap().unwrap();
		assert_eq!(active_guard["container_name"], "execution");
		assert_eq!(active_guard["container_id"], "cid-exec");
		assert!(
			!active_terminated,
			"helpers init proof must not satisfy execution container termination"
		);
		let space_path = scope.space_file(&pname);
		let old_space = json!({
			"scratch_space_id": allocation(&body).unwrap(),
			"pod": pname,
			"pod_uid": "old-uid",
			"guard": old_guard,
			"guard_terminated": false,
		});
		save(&space_path, &old_space).unwrap();
		let op_old_1 = "00000000-0000-0000-0000-000000000101";
		let op_old_2 = "00000000-0000-0000-0000-000000000102";
		let op_new_1 = "00000000-0000-0000-0000-000000000103";
		for (op, uid) in [
			(op_old_1, "old-uid"),
			(op_old_2, "old-uid"),
			(op_new_1, "new-uid"),
		] {
			save(
				&scope.command_file(op).unwrap(),
				&json!({
					"operation_id": op,
					"run_id": "run-1",
					"pod": pname,
					"pod_uid": uid,
					"status": "running",
					"background": true,
				}),
			)
			.unwrap();
		}

		// Barrier interleaving: Task A reads stale `guard_terminated = false` from
		// space_file and pauses before calling `preserve_space_guard`; Task B
		// confirms physical stop for `old-uid` and publishes `true`; Task A then
		// releases and executes `preserve_space_guard` + overwrites space_file to `new-uid`.
		let before_preserve = Arc::new(Barrier::new(2));
		let after_confirm = Arc::new(Barrier::new(2));

		let scope_a = scope.clone();
		let space_path_a = space_path.clone();
		let pname_a = pname.clone();
		let alloc_a = allocation(&body).unwrap();
		let b1 = before_preserve.clone();
		let b2 = after_confirm.clone();
		let preserve_task = tokio::spawn(async move {
			let stale_state = read(&space_path_a).unwrap();
			assert_eq!(stale_state["guard_terminated"], false);
			b1.wait().await;
			b2.wait().await;
			scope_a.preserve_space_guard(&stale_state).unwrap();
			save(
				&space_path_a,
				&json!({
					"scratch_space_id": alloc_a,
					"pod": pname_a,
					"pod_uid": "new-uid",
				}),
			)
			.unwrap();
		});

		let scope_b = scope.clone();
		let pname_b = pname.clone();
		let confirm_task = tokio::spawn(async move {
			before_preserve.wait().await;
			scope_b
				.confirm_uid_stopped(&pname_b, "old-uid", None)
				.await
				.unwrap();
			after_confirm.wait().await;
		});

		preserve_task.await.unwrap();
		confirm_task.await.unwrap();

		// Remove the old node guard and restart a fresh Controller over the same journal.
		guard_available.store(false, Ordering::SeqCst);
		let restarted = Controller::new(Arc::new(kube), root.path().to_path_buf(), config);
		let restarted_scope = restarted.execution_scope(&body).unwrap();

		let (_, archived_terminated) = restarted_scope
			.read_pod_guard(&pname, "old-uid")
			.unwrap()
			.expect("old-uid guard record must remain archived");
		assert!(
			archived_terminated,
			"stale preserve must not downgrade confirmed termination proof"
		);

		// Both original old-UID commands settle using the durable proof without the guard.
		for op in [op_old_1, op_old_2] {
			let settled = restarted_scope.look(op, false).await.unwrap();
			match settled {
				Look::Recorded(rec) => {
					assert_eq!(rec["status"], "interrupted");
					assert_eq!(rec["pod_stop_confirmed"], true);
				}
				other => panic!(
					"expected settled record for {op}, got {:?}",
					matches!(other, Look::Unconfirmed(_))
				),
			}
		}

		// Replacement-UID command never acquires old-UID's proof, even once
		// the replacement Pod itself is gone from Kubernetes.
		pod_present.store(false, Ordering::SeqCst);
		assert!(
			restarted_scope
				.read_pod_guard(&pname, "new-uid")
				.unwrap()
				.is_none()
		);
		assert!(matches!(
			restarted_scope.look(op_new_1, false).await.unwrap(),
			Look::Unconfirmed(_)
		));
	}

	#[test]
	fn result_requires_authentication_and_matching_operation_and_run() {
		let key = "secret";
		let record =
			json!({"operation_id":"a","run_id":"b","status":"running","result_proof_key":key});
		let receipt = |version: Value| {
			let mut result =
				json!({"operation_id":"a","run_id":"b","status":"completed","exit_code":0});
			if !version.is_null() {
				result["protocol_version"] = version;
			}
			result["auth"] = json!(aidash_runner_proof::sign_receipt(&result, key.as_bytes()));
			result
		};
		let ended = |result: &Value| matches!(proof(&record, result.clone()), Proof::Ended(r) if r == *result);
		// An authentic receipt still needs a version this Runner understands.
		for version in [Value::Null, json!("1.0.0"), json!("3.0.0")] {
			assert!(!ended(&receipt(version)));
		}
		let mut result = receipt(json!("2.9.0"));
		assert!(ended(&result));
		result["exit_code"] = json!(1);
		assert!(!ended(&result));
		let sign = |result: &mut Value, key: &str| {
			result["auth"] = json!(aidash_runner_proof::sign_receipt(result, key.as_bytes()));
		};
		result["run_id"] = json!("another");
		sign(&mut result, key);
		assert!(!ended(&result));
		// A supervisor that gave up says so in a receipt of its own.
		result["run_id"] = json!("b");
		result["status"] = json!("termination_unconfirmed");
		for (signer, want) in [(key, Proof::Unconfirmed), ("forged", Proof::Missing)] {
			sign(&mut result, signer);
			assert_eq!(proof(&record, result.clone()), want);
		}
		let admitted =
			json!({"admitted":true,"admitted_pod_uid":"p","pod_uid":"p","claim_uid":"v"});
		assert!(already_admitted(&admitted, "p", Some("v")));
		for (key, value) in [
			("admitted", json!(false)),
			("admitted_pod_uid", json!("q")),
			("pod_uid", json!("q")),
			("claim_uid", json!("w")),
			("guard_terminated", json!(true)),
			("unconfirmed_stop", json!(true)),
		] {
			let mut changed = admitted.clone();
			changed[key] = value;
			assert!(!already_admitted(&changed, "p", Some("v")), "{key}");
		}
		let reply = reply("space", &record).unwrap();
		assert_eq!(reply.scratch_space_id.as_deref(), Some("space"));
		assert!(json!(reply).get("result_proof_key").is_none());
	}
	#[test]
	fn a_tenants_own_proxy_takes_every_task_pod_credential() {
		let config = json!({"proxy_endpoint":"http://192.0.2.1:1",
			"tenant_proxy_endpoints":{"acme":"http://192.0.2.2:2"}});
		let tenant = URL_SAFE_NO_PAD.encode("acme");
		for kind in POD_CREDENTIALS {
			let credential = format!("{kind}.space.{tenant}.id.random");
			let Ok(url) = proxy(&config, &credential) else {
				panic!("{kind} was refused")
			};
			assert_eq!(url, format!("http://aidash:{credential}@192.0.2.2:2"));
		}
		for credential in [
			format!("aidash-ea-gw-v1.space.{tenant}.id.random"),
			format!("aidash-script-v1.{tenant}.id.random"),
		] {
			assert!(proxy(&config, &credential).is_err());
		}
	}
}
