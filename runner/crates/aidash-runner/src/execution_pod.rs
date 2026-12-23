//! UID-fenced execution and durable command receipts.
use crate::{
	Controller, Failure, Reply, bad,
	journal::{read, save},
	kube_transport::{Exec, Execution, Outcome},
	task_pods::Owner,
	unavailable,
};
use aidash_runner_proof::{request_identity, verify_receipt};
use aidash_runner_protocol::{CommandRequest, version::HelperManifest};
use axum::{
	Json,
	body::Bytes,
	http::{Method, StatusCode, request::Parts},
	response::{IntoResponse, Response},
};
use base64::{
	Engine,
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
	path::PathBuf,
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const HELPER: &str = "/.aidash-helpers/aidash-pod-helper";
const BASE: &str = "/opt/aidash/aidash-pod-helper";
/// How long an interpreter that does not stop keeps its Pod while a cell there
/// has no saved result.
const CELL_RESULT_GRACE: Duration = Duration::from_secs(60);
fn now() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs_f64()
}
fn fail(code: &str) -> Failure {
	crate::refusal(StatusCode::CONFLICT, code.into(), &code.replace('_', " "))
}
fn field<'a>(b: &'a Value, key: &str) -> Reply<&'a str> {
	b[key]
		.as_str()
		.filter(|s| !s.is_empty() && !s.contains('\0'))
		.ok_or_else(bad)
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
fn active(r: &Value) -> bool {
	matches!(r["status"].as_str(), Some("queued" | "running")) || r["stop_pending"] == true
}
pub(crate) fn public(r: &Value) -> Value {
	let mut out = json!({});
	for k in [
		"operation_id",
		"scratch_space_id",
		"run_id",
		"status",
		"background",
		"pod_uid",
		"outcome",
		"exit_code",
		"stdout",
		"stderr",
		"truncated",
		"accepted_at",
		"running_at",
		"terminal_at",
		"error_code",
		"message",
		"session_replaced",
		"output_fetched_at",
		"left_running",
		"stop_reason",
		"output_tail",
		"stop_pending",
	] {
		if let Some(v) = r.get(k) {
			out[k] = v.clone()
		}
	}
	if r["kind"] == "python_cell" {
		out["session_id"] = r["session_operation_id"].clone();
		if r["status"] == "completed" && r["exit_code"] == 0 {
			out["python_result"]=r["stdout"].as_str().and_then(|s|STANDARD.decode(s).ok()).and_then(|d|serde_json::from_slice(&d).ok()).unwrap_or_else(||json!({"status":"failed","code":"python_result_invalid","message":"Python result was unavailable or truncated"}))
		}
	}
	out
}
/// Whether the supervisor of this exact command signed the result.
fn authentic(r: &Value, result: &Value) -> bool {
	result.get("protocol_version").is_none_or(|v| {
		serde_json::from_value::<aidash_runner_protocol::version::SemVer>(v.clone())
			.is_ok_and(|v| matches!(v.major, 1 | 2))
	}) && r["operation_id"] == result["operation_id"]
		&& r["run_id"] == result["run_id"]
		&& r["result_proof_key"]
			.as_str()
			.is_some_and(|k| !k.is_empty() && verify_receipt(result, k.as_bytes()))
}
/// An authentic result that also ends the command.
fn verified(r: &Value, result: &Value) -> bool {
	matches!(
		result["status"].as_str(),
		Some("timed_out" | "stopped" | "completed")
	) && authentic(r, result)
}
/// The volume incarnation a request names, when it names one.
pub(crate) fn claim_uid(b: &Value) -> Reply<Option<&str>> {
	match &b["claim_uid"] {
		Value::Null => Ok(None),
		v => v
			.as_str()
			.filter(|s| (1..=64).contains(&s.len()))
			.map(Some)
			.ok_or_else(bad),
	}
}
/// Refuse a Pod object that is no longer the running incarnation `uid`.
fn live_incarnation(pod: &Pod, uid: &str) -> Reply<()> {
	if pod.metadata.uid.as_deref() != Some(uid) {
		return Err(fail("stale_generation"));
	}
	if pod.metadata.deletion_timestamp.is_some() {
		return Err(fail("termination_unconfirmed"));
	}
	if pod.status.as_ref().and_then(|s| s.phase.as_deref()) != Some("Running") {
		return Err(fail("stale_generation"));
	}
	Ok(())
}
fn verify_guest(report: &Value, docker: bool, limit: u64) -> Reply<()> {
	let failed = || fail("admission_failed");
	if report["uid"] != 0
		|| !report["kernel"]
			.as_str()
			.is_some_and(|s| s.to_ascii_lowercase().contains("gvisor"))
		|| report["no_new_privs"] != 1
		|| report["raw_socket"] != docker
		|| [
			"system_absent",
			"service_account_absent",
			"user_namespace_blocked",
			"proc_root_blocked",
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
	let control = (1 << 6) | (1 << 7) | (1 << 19) | (1 << 24);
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
		let ["aidash-run-v1", _, tenant, _, _] = pieces.as_slice() else {
			return Err(bad());
		};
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
fn claim_matches_expected(
	volume: &PersistentVolumeClaim,
	expected: &Value,
	placement: &Value,
) -> bool {
	if volume.metadata.deletion_timestamp.is_some() {
		return false;
	}
	let actual = volume
		.metadata
		.labels
		.as_ref()
		.and_then(|labels| serde_json::to_value(labels).ok())
		.unwrap_or_else(|| json!({}));
	if !placement.is_null() {
		let Some(expected_map) = expected.as_object() else {
			return false;
		};
		return expected_map
			.iter()
			.all(|(key, value)| actual.get(key) == Some(value));
	}
	actual == *expected
}

fn is_already_admitted(
	state: &Value,
	uid: &str,
	phase: Option<&str>,
	deleting: bool,
	placement: &Value,
	warm: bool,
) -> bool {
	!warm
		&& !deleting
		&& state["admitted"] == true
		&& state["admitted_pod_uid"] == uid
		&& state["pod_uid"] == uid
		&& state["guard_terminated"] != true
		&& state["unconfirmed_stop"] != true
		&& phase == Some("Running")
		&& (placement.is_null() || state["placement"] == *placement)
}

impl Controller {
	pub(crate) fn execution_scope(&self, body: &Value) -> Reply<Self> {
		let mut scope = self.clone();
		let p = &body["placement"];
		if !p.is_null() {
			let id = canonical(field(p, "pod_id")?)?;
			scope.root = self
				.global_root
				.join("task-pods")
				.join(id)
				.join(allocation(body)?);
		}
		Ok(scope)
	}
	/// Recheck the placement and lease in the guest immediately before a new
	/// operation starts. Existing supervisors still allow result and stop calls.
	pub(crate) fn fence_exec(&self, command: Vec<String>) -> Reply<Vec<String>> {
		if self.root == self.global_root {
			return Ok(command);
		}
		let stale = || fail("stale_generation");
		let dir = self.root.parent().ok_or_else(stale)?;
		let placement = read(&dir.join("placement.json")).map_err(|_| stale())?;
		let allocation = allocation(&json!({"placement":placement}))?;
		if self.root.file_name().and_then(|s| s.to_str()) != Some(allocation.as_str()) {
			return Err(stale());
		}
		let generation = placement["pod_generation"].as_u64().ok_or_else(stale)?;
		let deadline = read(&dir.join(format!("lease-{generation}.json")))
			.map_err(|_| stale())?
			.as_u64()
			.ok_or_else(stale)?;
		if deadline <= now() as u64 {
			return Err(stale());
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
	fn touch(&self, pod: &str, uid: &str) -> Reply<()> {
		let path = self.space_file(pod);
		if path.try_exists().map_err(|_| unavailable())? {
			let mut s = read(&path).map_err(|_| unavailable())?;
			if s["pod_uid"] == uid && s["admitted"] == true {
				s["last_command_at"] =
					json!(s["last_command_at"].as_f64().unwrap_or(0.).max(now()));
				save(&path, &s).map_err(|_| unavailable())?;
			}
		}
		Ok(())
	}
	fn run_fence(&self, space: &str, run: &str) -> PathBuf {
		let key = hex::encode(Sha256::digest(format!(
			"[{}, {}]",
			json!(space),
			json!(run)
		)));
		self.root
			.join("execution-v2-python")
			.join(format!("{key}.stopped"))
	}
	fn command_file(&self, id: &str) -> Reply<PathBuf> {
		canonical(id.strip_suffix(".left").unwrap_or(id))?;
		Ok(self.root.join("execution-v2").join(format!("{id}.json")))
	}
	fn space_file(&self, pod: &str) -> PathBuf {
		self.root
			.join("execution-v2-spaces")
			.join(format!("{pod}.json"))
	}
	fn records(&self) -> Reply<Vec<Value>> {
		let dir = self.root.join("execution-v2");
		if !dir.try_exists().map_err(|_| unavailable())? {
			return Ok(vec![]);
		}
		let mut out = vec![];
		for file in std::fs::read_dir(dir).map_err(|_| unavailable())? {
			let path = file.map_err(|_| unavailable())?.path();
			if path.extension().is_some_and(|e| e == "json") {
				out.push(read(&path).map_err(|_| unavailable())?)
			}
		}
		Ok(out)
	}
	fn persist(&self, r: &Value) -> Reply<()> {
		save(&self.command_file(field(r, "operation_id")?)?, r).map_err(|_| unavailable())
	}
	async fn helper_exec(&self, pod: &str, args: &[&str]) -> Execution {
		self.kube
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
			.await
	}
	async fn helper(&self, pod: &str, args: &[&str]) -> Reply<Value> {
		let result = self.helper_exec(pod, args).await;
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
	/// The verified result that ends `r`, or `None` when the helper answered that
	/// there is none it can read. An unreadable or unverified result counts as
	/// none, so it cannot keep an expired command from being stopped. An error
	/// means that the helper gave no answer.
	async fn saved_result(&self, r: &Value, pod: &str) -> Reply<Option<Value>> {
		let id = field(r, "operation_id")?;
		let result = self.helper_exec(pod, &["result", id]).await;
		let Outcome::Remote(status) = result.outcome else {
			return Err(unavailable());
		};
		match (status.status.as_deref(), status.reason.as_deref()) {
			(Some("Success"), _) if !result.stdout.truncated => {
				Ok(serde_json::from_slice(&result.stdout.data)
					.ok()
					.filter(|v| verified(r, v)))
			}
			(Some("Failure"), Some("NonZeroExitCode")) => Ok(None),
			_ => Err(unavailable()),
		}
	}
	async fn pod(&self, name: &str) -> Reply<Option<Pod>> {
		self.kube.get(name).await.map_err(|_| unavailable())
	}
	/// Record how a command ended. With a `reason` it is stopped first, and so is
	/// the process that it left running.
	async fn settle(&self, r: &mut Value, reason: Option<&str>) -> Reply<()> {
		self.settle_command(r, reason).await?;
		if reason.is_some()
			&& let Some(mut left) = self.left_to_stop(r)?
		{
			self.settle_command(&mut left, reason).await?;
		}
		Ok(())
	}
	/// The process that `r` left running, while its stop is pending.
	fn left_to_stop(&self, r: &Value) -> Reply<Option<Value>> {
		let Some(left) = r["left_running"].as_str() else {
			return Ok(None);
		};
		match read(&self.command_file(left)?) {
			Ok(v) => Ok(Some(v).filter(|v| v["stop_pending"] == true)),
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
			Err(_) => Err(unavailable()),
		}
	}
	async fn settle_command(&self, r: &mut Value, reason: Option<&str>) -> Reply<()> {
		if !active(r) {
			return Ok(());
		}
		let pod = field(r, "pod")?.to_owned();
		let id = field(r, "operation_id")?.to_owned();
		let uid = field(r, "pod_uid")?.to_owned();
		if self
			.pod(&pod)
			.await?
			.and_then(|p| p.metadata.uid)
			.as_deref()
			!= Some(&uid)
		{
			return self.settle_lost(r);
		}
		// Only this path may end the Pod when the interpreter does not stop, and
		// it runs again after a restart.
		if r["interpreter_stopping"] == true {
			let ended = self.end_interpreter(r.clone(), &pod, &uid).await;
			*r = read(&self.command_file(&id)?).map_err(|_| unavailable())?;
			// A reader sees a session that still runs; only a stop fails.
			return if reason.is_some() { ended } else { Ok(()) };
		}
		// A command shares its supervisor with the process it left running, and that
		// process has no time limit. So an expired command is stopped only when it
		// has no result yet.
		let saved = if reason == Some("timed_out") {
			self.saved_result(r, &pod).await?
		} else {
			None
		};
		let mut stopping = Ok(());
		if saved.is_none()
			&& let Some(reason) = reason
		{
			r["stop_pending"] = json!(true);
			r["requested_stop_reason"] = json!(reason);
			self.persist(r)?;
			stopping = self
				.helper(&pod, &["stop", &id, &uid])
				.await
				.map(|_| ())
				.map_err(|_| fail("stop_failed"));
		}
		// The helper refuses to stop a command that already ended, so its saved
		// result counts even then. Without one the stop stays pending.
		let result = match saved {
			Some(result) => result,
			None => match self.saved_result(r, &pod).await {
				Ok(Some(result)) => result,
				_ => return stopping,
			},
		};
		for k in [
			"status",
			"outcome",
			"exit_code",
			"error_code",
			"message",
			"output_tail",
			"left_running",
		] {
			if let Some(v) = result.get(k) {
				r[k] = v.clone()
			}
		}
		if r["status"] == "stopped" {
			r["stop_reason"] = r["requested_stop_reason"].clone()
		}
		let mut remaining = self.config["output_bytes"].as_u64().unwrap_or(8388608) as usize;
		let mut truncated = result["output_truncated"] == true
			|| result["truncated"] == true
			|| result["output_incomplete"] == true;
		for stream in ["stdout", "stderr"] {
			let mut bytes = vec![];
			let saved = &result["saved_output"][stream];
			if let Some(expected) = saved["bytes"]
				.as_u64()
				.and_then(|n| usize::try_from(n).ok())
			{
				if expected <= remaining {
					while bytes.len() < expected {
						let n = (expected - bytes.len()).min(262144);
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
			} else if let Some(data) = result[stream]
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
		if let Some(left) = result["left_running"].as_str() {
			if left != format!("{id}.left") {
				return Err(fail("runner_protocol_mismatch"));
			}
			let path = self.command_file(left)?;
			let known = path.try_exists().map_err(|_| unavailable())?;
			let mut adopted = if known {
				read(&path).map_err(|_| unavailable())?
			} else {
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
					"helper_protocol",
					"persistent_stop",
				] {
					adopted[key] = r[key].clone()
				}
				adopted
			};
			// A pending stop moves to the process that still runs, before the command
			// itself ends. The time limit of the command does not apply to it, and
			// neither does a stop of the waiting commands alone (ADR 0148).
			let carried = r["stop_pending"] == true
				&& r["stop_waiting_only"] != true
				&& r["requested_stop_reason"] != "timed_out"
				&& active(&adopted);
			if carried {
				adopted["stop_pending"] = json!(true);
				adopted["requested_stop_reason"] = r["requested_stop_reason"].clone();
			}
			if carried || !known {
				self.persist(&adopted)?;
			}
			if !known {
				self.track_command(left.to_owned());
			}
		}
		// The intent to stop the interpreter goes to disk before the cell ends, so
		// a restart between the two still stops it.
		let aborted = r["kind"] == "python_cell"
			&& (matches!(r["status"].as_str(), Some("timed_out" | "stopped"))
				|| (r["status"] == "completed" && r["exit_code"].as_i64() != Some(0)));
		let interpreter = match r["session_operation_id"].as_str().filter(|_| aborted) {
			Some(session) => self.mark_interpreter_stopping(session)?,
			None => None,
		};
		if r["background"] == false
			&& r["kind"] == "shell"
			&& r["status"] == "completed"
			&& r["exit_code"] == 0
		{
			self.fold_notice(r).await;
		}
		// The verified result is durable before the fallback below may end the Pod,
		// which closes every command that is still active there.
		self.finish(r)?;
		if let Some(session) = interpreter {
			// The session stays active until this succeeds, and its follower retries.
			let _ = self.end_interpreter(session, &pod, &uid).await;
		}
		Ok(())
	}
	/// Stop the interpreter of an aborted cell, or else the Pod it runs in.
	async fn end_interpreter(&self, mut session: Value, pod: &str, uid: &str) -> Reply<()> {
		if session["interpreter_stop_failed"] != true {
			if self
				.stop_python_interpreter(session.clone(), pod, uid)
				.await
				.is_ok()
			{
				return Ok(());
			}
			// A retry goes straight to the Pod instead of waiting again.
			session["interpreter_stop_failed"] = json!(true);
			self.persist(&session)?;
		}
		// The end of the Pod closes every command there, so a cell that already
		// ended saves its result first. The session stays active meanwhile.
		if self.awaits_cell(&session)? {
			return Err(fail("stop_failed"));
		}
		self.remove_pod(
			&json!({"scratch_space_id": session["scratch_space_id"], "pod_uid": uid}),
			false,
		)
		.await?;
		self.cell_waits
			.lock()
			.map_err(|_| unavailable())?
			.remove(field(&session, "operation_id")?);
		Ok(())
	}
	/// Whether the Pod of a Python session must stay because a cell there has no
	/// saved result. The first question starts one grace period for every caller:
	/// the follower, a stop request and the end of another cell.
	fn awaits_cell(&self, session: &Value) -> Reply<bool> {
		let id = field(session, "operation_id")?;
		let unsaved = self.records()?.iter().any(|cell| {
			cell["session_operation_id"] == id
				&& cell["pod_uid"] == session["pod_uid"]
				&& active(cell)
		});
		let mut waits = self.cell_waits.lock().map_err(|_| unavailable())?;
		if !unsaved {
			waits.remove(id);
			return Ok(false);
		}
		let began = *waits
			.entry(id.to_owned())
			.or_insert_with(tokio::time::Instant::now);
		Ok(began.elapsed() < CELL_RESULT_GRACE)
	}
	/// Close a command whose Pod is confirmed gone. `remove_pod` ends its
	/// commands here, so stopping a Pod never runs the settlement that may
	/// itself stop the Pod.
	fn settle_lost(&self, r: &mut Value) -> Reply<()> {
		r["status"] = json!("interrupted");
		// Nobody saw how the command ended (ADR 0136, ADR 0181).
		r["outcome"] = json!("unknown");
		r["pod_stop_confirmed"] = json!(true);
		r["stop_reason"] = json!("pod_lost");
		self.finish(r)
	}
	fn finish(&self, r: &mut Value) -> Reply<()> {
		r["stop_pending"] = json!(false);
		r["terminal_at"] = json!(now());
		self.touch(field(r, "pod")?, field(r, "pod_uid")?)?;
		self.persist(r)
	}
	/// Record that a Python session must stop; `None` when it already ended.
	fn mark_interpreter_stopping(&self, session_op: &str) -> Reply<Option<Value>> {
		let mut session = match read(&self.command_file(session_op)?) {
			Ok(v) => v,
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
			Err(_) => return Err(unavailable()),
		};
		if !active(&session) {
			return Ok(None);
		}
		session["interpreter_stopping"] = json!(true);
		session["stop_pending"] = json!(true);
		session["requested_stop_reason"] = json!("python_cell_aborted");
		self.persist(&session)?;
		Ok(Some(session))
	}
	async fn stop_python_interpreter(&self, mut session: Value, pod: &str, uid: &str) -> Reply<()> {
		let session_op = field(&session, "operation_id")?.to_owned();
		// A refused stop can mean that the interpreter already ended, so its result
		// is read once.
		let accepted = self.helper(pod, &["stop", &session_op, uid]).await.is_ok();
		let wait = Duration::from_secs(if accepted { 15 } else { 0 });
		let deadline = tokio::time::Instant::now() + wait;
		loop {
			if let Ok(result) = self.helper(pod, &["result", &session_op]).await
				&& authentic(&session, &result)
			{
				match result["status"].as_str() {
					Some("completed" | "timed_out" | "stopped") => {
						session["status"] = result["status"].clone();
						if let Some(code) = result.get("exit_code") {
							session["exit_code"] = code.clone();
						}
						session["stop_pending"] = json!(false);
						session["terminal_at"] = json!(now());
						self.persist(&session)?;
						return Ok(());
					}
					Some("termination_unconfirmed") => return Err(fail("stop_failed")),
					_ => {}
				}
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(fail("stop_failed"));
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	}
	pub(crate) async fn submit_internal(
		&self,
		mut b: Value,
		kind: &str,
		client_digest: Option<String>,
	) -> Reply<Value> {
		if !b["placement"].is_null() {
			b["scratch_space_id"] = json!(allocation(&b)?);
			let map = b.as_object_mut().ok_or_else(bad)?;
			map.remove("placement");
			map.remove("lease_expires_at");
		}
		let req: CommandRequest = serde_json::from_value(b.clone()).map_err(|_| bad())?;
		let id = canonical(&req.operation_id)?;
		let path = self.command_file(id)?;
		for record in self.records()? {
			if record["scratch_space_id"] == req.scratch_space_id
				&& !active(&record)
				&& record["status"] != "interrupted"
				&& record["terminal_at"].as_f64().is_some_and(|t| {
					now() - t
						> if record["background"] == true || record["status"] == "refused" {
							604800.
						} else {
							87300.
						}
				}) {
				std::fs::remove_file(self.command_file(field(&record, "operation_id")?)?)
					.map_err(|_| unavailable())?;
			}
		}
		let digest = request_identity(&b);
		if path.try_exists().map_err(|_| unavailable())? {
			let prior = read(&path).map_err(|_| unavailable())?;
			if prior["status"] == "refused" {
				return Err(fail("command_refused"));
			}
			if prior["kind"] != kind
				|| if let Some(d) = &client_digest {
					prior["client_digest"].as_str() != Some(d)
				} else {
					prior["request_digest"] != digest
				} {
				return Err(fail("command_conflict"));
			}
			return Ok(public(&prior));
		}
		if !self.admitted() {
			return Err(fail("admission_unverified"));
		}
		let cwd = req.cwd.as_deref().unwrap_or(".");
		let timeout = req.timeout_seconds.unwrap_or(600);
		if req.run_id.is_empty()
			|| req.run_id.len() > 256
			|| req.run_id.contains('\0')
			|| req.code.contains('\0')
			|| req.code.len() > if kind == "shell" { 65536 } else { 131072 }
			|| cwd.starts_with('/')
			|| cwd.contains('\0')
			|| cwd.split('/').any(|p| p == "..")
			|| !(1..=86400).contains(&timeout)
			|| req.notify_on_exit && (!req.background || kind != "shell")
			|| b.get("env")
				.is_some_and(|v| v.as_object().is_none_or(|env| !env.is_empty()))
		{
			return Err(bad());
		}
		let name = pod_name(&b)?;
		let state = read(&self.space_file(&name)).map_err(|_| fail("admission_unverified"))?;
		let pod = self
			.pod(&name)
			.await?
			.ok_or_else(|| fail("pod_unavailable"))?;
		let uid = pod.metadata.uid.ok_or_else(unavailable)?;
		if state["pod_uid"] != uid
			|| state["admitted"] != true
			|| state["unconfirmed_stop"] == true
			|| pod.status.and_then(|s| s.phase).as_deref() != Some("Running")
		{
			return Err(fail("admission_unverified"));
		}
		let fence = self.run_fence(&req.scratch_space_id, &req.run_id);
		if fence.try_exists().map_err(|_| unavailable())?
			&& (matches!(kind, "python_cell" | "python_session" | "mcp_session")
				|| read(&fence).map_err(|_| unavailable())?["all_commands"] == true)
		{
			return Err(fail("command_refused"));
		}
		let room = self
			.helper(&name, &["room", &uid])
			.await
			.map_err(|_| fail("admission_unverified"))?;
		if room["pod_uid"] != uid {
			return Err(fail("admission_unverified"));
		}
		for (used, limit) in [
			("memory_bytes", "memory_limit"),
			("threads", "process_limit"),
		] {
			let used = room[used]
				.as_u64()
				.ok_or_else(|| fail("admission_unverified"))?;
			let limit = room[limit]
				.as_u64()
				.filter(|&n| n > 0)
				.ok_or_else(|| fail("admission_unverified"))?;
			if u128::from(used) * 5 >= u128::from(limit) * 4 {
				return Err(fail("queue_full"));
			}
		}
		let slots = state["command_slots"].as_u64().unwrap_or(8);
		if self
			.records()?
			.iter()
			.filter(|r| r["pod_uid"] == uid && active(r) && r["background"] == false)
			.count() as u64
			>= slots && !req.background
		{
			return Err(fail("queue_full"));
		}
		let proof = token();
		let docker = state["docker_enabled"] == true;
		let mut r = json!({"operation_id":id,"scratch_space_id":req.scratch_space_id,"run_id":req.run_id,"status":"running","background":req.background,"pod":name,"pod_uid":uid,"docker_enabled":docker,"kind":kind,"code":req.code,"cwd":cwd,"timeout_seconds":timeout,"request_digest":digest,"result_proof_key":proof,"accepted_at":now(),"running_at":now(),"time_limited":req.background&&kind=="shell","notify_on_exit":req.notify_on_exit,"persistent_stop":true,"helper_protocol":"2.1.0","command_slots":slots});
		if let Some(d) = client_digest {
			r["client_digest"] = json!(d)
		}
		for k in ["session_operation_id", "session_replaced"] {
			if let Some(v) = b.get(k) {
				r[k] = v.clone()
			}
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
			if docker {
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
			req.code,
			self.config["output_bytes"]
				.as_u64()
				.unwrap_or(8388608)
				.to_string(),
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
		let command = self.fence_exec(command)?;
		self.touch(&name, field(&r, "pod_uid")?)?;
		self.persist(&r)?;
		let exec = Exec {
			pod: name,
			container: "execution".into(),
			command,
			input: input.into_bytes(),
			cap: 65536,
			deadline: Duration::from_secs(u64::from(timeout) + 180),
		};
		let controller = self.clone();
		let id = id.to_owned();
		tokio::spawn(async move {
			controller.kube.exec(exec).await;
			controller.follow_command(&id).await;
		});
		Ok(public(&r))
	}
	async fn follow_command(&self, id: &str) {
		let mut claimed = false;
		let Ok(path) = self.command_file(id) else {
			return;
		};
		loop {
			let pause = {
				let _lock = self.execution_lock.lock().await;
				let Ok(mut r) = read(&path) else { return };
				if !active(&r) {
					return;
				}
				if !claimed
					&& let (Some(pod), Some(uid)) = (r["pod"].as_str(), r["pod_uid"].as_str())
					&& let Ok(result) = self.helper(pod, &["claim", id, uid, "recover"]).await
				{
					if result["created"] == true {
						r["status"] = json!("cancelled");
						r["outcome"] = json!("not_started");
						r["terminal_at"] = json!(now());
						r["stop_pending"] = json!(false);
						if self.persist(&r).is_ok() {
							return;
						}
					}
					claimed = result["created"] == false;
				}
				let timeout = r["timeout_seconds"].as_f64().unwrap_or(600.);
				let expired = (r["background"] != true || r["time_limited"] == true)
					&& now() > r["accepted_at"].as_f64().unwrap_or(0.) + timeout + 15.;
				let reason = r["requested_stop_reason"]
					.as_str()
					.map(str::to_owned)
					.or_else(|| expired.then(|| "timed_out".into()));
				let _ = self.settle(&mut r, reason.as_deref()).await;
				if !active(&r) {
					return;
				}
				// Each failed attempt to end the Pod can hold the lock for long. A
				// wait for a cell only reads the journal.
				if r["interpreter_stopping"] == true && !self.awaits_cell(&r).unwrap_or(false) {
					Duration::from_secs(10)
				} else {
					Duration::from_secs(2)
				}
			};
			tokio::time::sleep(pause).await;
		}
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
		if !tasks.try_exists().map_err(|_| unavailable())? {
			return Ok(());
		}
		for folder in std::fs::read_dir(tasks).map_err(|_| unavailable())? {
			let folder = folder.map_err(|_| unavailable())?;
			if !folder.file_type().map_err(|_| unavailable())?.is_dir() {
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
			for entry in std::fs::read_dir(folder.path()).map_err(|_| unavailable())? {
				let entry = entry.map_err(|_| unavailable())?;
				if !entry.file_type().map_err(|_| unavailable())?.is_dir() {
					continue;
				}
				if entry
					.file_name()
					.to_str()
					.and_then(|s| s.strip_prefix(&prefix))
					.and_then(|s| s.parse::<u64>().ok())
					.is_some()
				{
					let mut nested = self.clone();
					nested.root = entry.path();
					nested.recover_local_commands()?;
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
	pub(crate) async fn stop_internal(&self, operation: &str, kind: &str) -> Reply<Value> {
		let mut r = read(&self.command_file(operation)?).map_err(|_| fail("command_not_found"))?;
		if r["kind"] != kind {
			return Err(fail("command_conflict"));
		}
		self.settle(&mut r, Some("stopped")).await?;
		Ok(public(&r))
	}
	pub(crate) async fn stop_kind(&self, scratch: &str, run: &str, kind: &str) -> Reply<Value> {
		self.stop_matching(scratch, run, kind, "stopped").await
	}
	async fn stop_matching(
		&self,
		scratch: &str,
		run: &str,
		filter: &str,
		reason: &str,
	) -> Reply<Value> {
		let mut stopped = vec![];
		let mut failed = false;
		for mut r in self.records()? {
			if r["scratch_space_id"] != scratch || r["run_id"] != run || !active(&r) {
				continue;
			}
			let matches = match filter {
				"all" => true,
				"sessions" => matches!(
					r["kind"].as_str(),
					Some("python_session" | "python_cell" | "mcp_session")
				),
				"cancel" => r["background"] != true,
				k => r["kind"] == k,
			};
			if !matches {
				continue;
			}
			let id = field(&r, "operation_id")?.to_owned();
			// An earlier turn may have ended this record together with its own.
			r = read(&self.command_file(&id)?).map_err(|_| unavailable())?;
			// Recorded with the pending stop, which a restarted Runner repeats. It
			// never narrows a stop of everything that is still pending.
			r["stop_waiting_only"] = json!(
				filter == "cancel" && (r["stop_pending"] != true || r["stop_waiting_only"] == true)
			);
			if self.settle(&mut r, Some(reason)).await.is_err()
				|| active(&r)
				|| self.left_to_stop(&r)?.is_some()
			{
				failed = true
			} else {
				stopped.push(id)
			}
		}
		if failed {
			return Err(fail("stop_failed"));
		}
		stopped.sort();
		Ok(json!({"stopped":stopped}))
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
	async fn guarded(&self, p: &Pod, settings: &Value, init: bool) -> Reply<(String, Value)> {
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
		let mut input = json!({"action":"v2_limits","node_allocatable_bytes":allocatable,"cluster_node":node,"operation_id":area,"protocol":"aidash-runner/2","area_id":area,"pod_uid":p.metadata.uid,"pod_name":pod,"epoch":epoch,"container_name":container,"container_id":cid,"image":image,"cpu":settings["cpu"],"cpu_millis":settings["cpu_millis"],"memory_bytes":settings["memory_bytes"],"capacity_bytes":settings["capacity_bytes"]});
		let report = self.guard_call(&guard, &input).await?;
		let guest = report["guest_processes"].as_u64().ok_or_else(unavailable)?;
		if guest == 0
			|| report["swap_bytes"] != 0
			|| report["host_tasks"]
				.as_u64()
				.unwrap_or_default()
				.saturating_sub(64)
				/ 3 != guest
		{
			return Err(fail("admission_unverified"));
		}
		input["guest_processes"] = json!(guest);
		if init {
			input["action"] = json!("v2_ready");
			if self.guard_call(&guard, &input).await?["ready"] != true {
				return Err(fail("admission_unverified"));
			}
		}
		input["host_evidence"] = report;
		Ok((guard, input))
	}
	/// Settle the volume and the Pod of one placement while no other generation
	/// can bind: a successor that finds the old Pod absent must not see it
	/// appear afterwards.
	async fn place(
		&self,
		b: &Value,
		settings: &Value,
		name: &str,
	) -> Reply<(PersistentVolumeClaim, Value, Pod)> {
		let named = claim_uid(b)?;
		let claim = field(&settings["claim"]["metadata"], "name")?;
		self.while_owner(b, Owner::Recorded, async {
			let volume = self
				.kube
				.get_claim(claim)
				.await
				.map_err(|_| unavailable())?;
			// The named volume held this Layer; an empty one is not its replacement.
			if named.is_some()
				&& volume.as_ref().is_none_or(|v| {
					v.metadata.uid.as_deref() != named || v.metadata.deletion_timestamp.is_some()
				}) {
				return Err(fail("layer_gone"));
			}
			if volume.as_ref().is_some_and(|v| {
				!claim_matches_expected(
					v,
					&settings["claim"]["metadata"]["labels"],
					&b["placement"],
				)
			}) {
				return Err(fail("unconfirmed_layer_volume"));
			}
			let path = self.space_file(name);
			let state = if path.try_exists().map_err(|_| unavailable())? {
				read(&path).map_err(|_| unavailable())?
			} else {
				json!({})
			};
			if state["unconfirmed_stop"] == true {
				return Err(fail("termination_unconfirmed"));
			}
			let pod = self.pod(name).await?;
			// A generation has one Pod. Nothing could stop a second one, because
			// the journal names the first (ADR 0217).
			if pod.is_none()
				&& !b["placement"].is_null()
				&& (!state["pod_uid"].is_null()
					|| self
						.root
						.join("stopped.json")
						.try_exists()
						.map_err(|_| unavailable())?)
			{
				return Err(fail("stale_generation"));
			}
			let volume = match volume {
				Some(v) => v,
				None => {
					// The lease can end during the reads above.
					self.check_owner(b, Owner::Recorded)?;
					self.kube
						.create_claim(
							&serde_json::from_value(settings["claim"].clone())
								.map_err(|_| bad())?,
						)
						.await
						.map_err(|_| fail("volume_unprovisionable"))?
				}
			};
			let pod = match pod {
				Some(p) => p,
				None => {
					self.check_owner(b, Owner::Recorded)?;
					self.kube
						.create(
							&serde_json::from_value(settings["pod"].clone()).map_err(|_| bad())?,
						)
						.await
						.map_err(|_| fail("startup_failed"))?
				}
			};
			Ok((volume, state, pod))
		})
		.await
	}
	/// Whether the claim is still the bound volume `uid`. Once the first container
	/// of a Pod runs, its mount keeps the volume from being replaced.
	async fn mounts(&self, claim: &str, uid: Option<&str>) -> Reply<bool> {
		let volume = self
			.kube
			.get_claim(claim)
			.await
			.map_err(|_| unavailable())?;
		Ok(volume.is_some_and(|v| {
			v.metadata.uid.as_deref() == uid
				&& v.metadata.deletion_timestamp.is_none()
				&& v.spec
					.and_then(|s| s.volume_name)
					.is_some_and(|name| !name.is_empty())
				&& v.status.and_then(|s| s.phase).as_deref() == Some("Bound")
		}))
	}
	pub(crate) async fn ensure_pod(&self, b: &Value) -> Reply<Value> {
		if !self.admitted() {
			return Err(fail("admission_unverified"));
		}
		let name = pod_name(b)?;
		let lock = self.session_lock(format!("pod:{name}"))?;
		let _pod_guard = lock.lock().await;
		let resolved_source = self.image_source()?.to_owned();
		let settings = manifest(&self.config, b, &resolved_source)?;
		self.kube
			.apply_policy(&serde_json::from_value(policy(&self.config)?).map_err(|_| bad())?)
			.await
			.map_err(|_| fail("admission_unverified"))?;
		let claim = field(&settings["claim"]["metadata"], "name")?;
		let image = field(b, "image")?;
		let base = field(&settings["pod"]["spec"]["containers"][0], "image")?;
		let path = self.space_file(&name);
		let (volume, mut state, mut pod) = self.place(b, &settings, &name).await?;
		let uid = pod.metadata.uid.clone().ok_or_else(unavailable)?;
		if pod.metadata.deletion_timestamp.is_some() {
			return Err(fail("termination_unconfirmed"));
		}
		if !b["placement"].is_null() && !state["pod_uid"].is_null() && state["pod_uid"] != uid {
			return Err(fail("stale_generation"));
		}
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
		let placement = &b["placement"];
		let warm = !placement.is_null() && placement["task_id"].is_null();
		let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
		let deleting = pod.metadata.deletion_timestamp.is_some();
		if is_already_admitted(&state, &uid, phase, deleting, placement, warm) {
			// The Pod keeps its admission while its guest boots or is busy, but a
			// receipt promises that it can take a command now.
			self.helper(&name, &["ready"]).await?;
			let image_changed =
				self.helper(&name, &["image-status", image]).await?["image_changed"]
					.as_bool()
					.ok_or_else(|| fail("image_status_unavailable"))?;
			// Re-verify persisted state and live Kubernetes Pod status after
			// awaiting the guest helper so external deletion/eviction or stop
			// intent cannot be masked by a stale cached receipt.
			let mut current_state = if path.try_exists().map_err(|_| unavailable())? {
				read(&path).map_err(|_| unavailable())?
			} else {
				return Err(fail("stale_generation"));
			};
			if current_state["unconfirmed_stop"] == true
				|| current_state["guard_terminated"] == true
			{
				return Err(fail("termination_unconfirmed"));
			}
			let current_pod = self
				.pod(&name)
				.await?
				.ok_or_else(|| fail("stale_generation"))?;
			live_incarnation(&current_pod, &uid)?;
			let current_phase = current_pod.status.as_ref().and_then(|s| s.phase.as_deref());
			if !is_already_admitted(
				&current_state,
				&uid,
				current_phase,
				current_pod.metadata.deletion_timestamp.is_some(),
				placement,
				warm,
			) {
				return Err(fail("stale_generation"));
			}
			let slots = b["command_slots"].as_u64().unwrap_or(32);
			let recorded = current_state.clone();
			if current_state["command_slots"].as_u64() != Some(slots) {
				let patched = self
					.kube
					.patch(
						&name,
						json!({"metadata":{"uid":uid,"annotations":{"aidash.run/command-admission":"1","aidash.run/command-slots":slots.to_string()}}}),
					)
					.await
					.map_err(|_| unavailable())?;
				live_incarnation(&patched, &uid)?;
				current_state["command_slots"] = json!(slots);
				current_state["last_command_at"] = json!(now());
			}
			self.confirm_allocation(b).await?;
			// `pods/health` reports these from the journal.
			let compatible = current_state["compatible"].as_bool().unwrap_or(true);
			current_state["generation"] = placement["pod_generation"].clone();
			current_state["base_digest"] = json!(actual.rsplit_once('@').map(|p| p.1));
			current_state["compatible"] = json!(compatible);
			current_state["update_detected"] = json!(update);
			if current_state != recorded {
				save(&path, &current_state).map_err(|_| unavailable())?;
			}
			let observation = json!({
				"pod_uid": uid,
				"generation": placement["pod_generation"],
				"base_digest": current_state["base_digest"],
				"compatible": compatible,
				"update_detected": update,
				"live_processes": self
					.records()?
					.iter()
					.filter(|r| r["pod_uid"] == uid && active(r))
					.map(public)
					.collect::<Vec<_>>()
			});
			let mut receipt = json!({
				"protocol": if placement.is_null() { "aidash-runner/2" } else { "aidash-runner/3" },
				"pod": name,
				"claim": claim,
				"image_changed": image_changed
			});
			receipt
				.as_object_mut()
				.unwrap()
				.extend(observation.as_object().unwrap().clone());
			return Ok(receipt);
		}
		let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
		if state["pod_uid"] != uid {
			// The proof of an earlier Pod says nothing about this one.
			let old = state.as_object_mut().ok_or_else(unavailable)?;
			old.remove("guard");
			old.remove("guard_terminated");
		}
		state["pod_uid"] = json!(uid);
		state["pod"] = json!(name);
		state["claim"] = json!(claim);
		state["claim_uid"] = json!(volume.metadata.uid);
		state["scratch_space_id"] = json!(allocation(b)?);
		state["admitted"] = json!(false);
		state
			.as_object_mut()
			.ok_or_else(unavailable)?
			.remove("admitted_pod_uid");
		save(&path, &state).map_err(|_| unavailable())?;
		let mut prepared = false;
		loop {
			if pod.metadata.uid.as_ref() != Some(&uid) {
				return Err(fail("stale_generation"));
			}
			if pod.metadata.deletion_timestamp.is_some() {
				return Err(fail("termination_unconfirmed"));
			}
			if let Some(s) = pod.status.as_ref() {
				match s.phase.as_deref() {
					Some("Running") => break,
					Some("Failed" | "Succeeded") => return Err(fail("startup_failed")),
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
						// The Pod names its volume by name only, and the name can have
						// passed to another volume before the Pod mounted it. The init
						// container waits here before its first write, and the guest
						// deletes old output as soon as it starts, so nothing goes on
						// until the mounted volume is confirmed.
						if !self.mounts(claim, volume.metadata.uid.as_deref()).await? {
							self.end_pod(b, false).await?;
							return Err(fail("layer_gone"));
						}
						state["guard"] = self.guarded(&pod, b, true).await?.1;
						save(&path, &state).map_err(|_| unavailable())?;
						prepared = true
					}
				}
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(fail("startup_timeout"));
			}
			tokio::time::sleep(Duration::from_millis(250)).await;
			pod = self.pod(&name).await?.ok_or_else(unavailable)?;
		}
		let (guard, proof) = self.guarded(&pod, b, false).await?;
		state["guard"] = proof;
		state["guard_terminated"] = json!(false);
		save(&path, &state).map_err(|_| unavailable())?;
		// A Runner before this check can have let the Pod go on.
		if !self.mounts(claim, volume.metadata.uid.as_deref()).await? {
			self.end_pod(b, false).await?;
			return Err(fail("layer_gone"));
		}
		let helper: HelperManifest =
			serde_json::from_value(self.helper(&name, &["manifest"]).await?)
				.map_err(|_| fail("runner_protocol_mismatch"))?;
		let compatible = matches!(helper.protocol_version.0.major, 1 | 2)
			&& ["supervise", "stop"]
				.iter()
				.all(|&s| helper.capabilities.contains(s));
		let placement = &b["placement"];
		let warm = !placement.is_null() && placement["task_id"].is_null();
		if compatible && !placement.is_null() {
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
				// A Warm Pod was created without a Task. Observations and the
				// monitor read the owner from the Pod, so name it there first.
				let owner: Value = pod
					.metadata
					.annotations
					.as_ref()
					.and_then(|m| m.get("aidash.run/task-placement"))
					.and_then(|raw| serde_json::from_str(raw).ok())
					.unwrap_or_default();
				if ["task_id", "task_generation"]
					.iter()
					.any(|&k| owner[k] != placement[k])
				{
					let claimed = self
						.kube
						.patch(
							&name,
							json!({"metadata":{"uid":uid,"labels":settings["pod"]["metadata"]["labels"],"annotations":{"aidash.run/task-placement":placement.to_string()}}}),
						)
						.await
						.map_err(|_| unavailable())?;
					live_incarnation(&claimed, &uid)?;
				}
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
				if tokio::time::Instant::now() >= deadline {
					return Err(fail("startup_timeout"));
				}
				tokio::time::sleep(Duration::from_millis(250)).await;
			}
			let report = self.helper(&name, &["probe", mode, root, "user"]).await?;
			verify_guest(&report, docker, limit)?;
			if !docker && limit > 64 {
				verify_guest(
					&self
						.helper(&name, &["probe", mode, root, "user-fork"])
						.await?,
					false,
					64,
				)?;
			}
			state["guard"]["user_evidence"] = report;
			self.helper(&name, &["image-status", image]).await?["image_changed"]
				.as_bool()
				.ok_or_else(|| fail("image_status_unavailable"))?
		} else {
			false
		};
		let slots = b["command_slots"].as_u64().unwrap_or(32);
		let patched = self.kube.patch(&name,json!({"metadata":{"uid":uid,"annotations":{"aidash.run/command-admission":if compatible&&!warm{"1"}else{"0"},"aidash.run/command-slots":slots.to_string()}}})).await.map_err(|_|unavailable())?;
		live_incarnation(&patched, &uid)?;
		// A long startup can outlive the placement or its lease.
		self.confirm_allocation(b).await?;
		let digest = actual.rsplit_once('@').map(|p| p.1);
		let observation = json!({"pod_uid":uid,"generation":placement["pod_generation"],"base_digest":digest,"compatible":compatible,"update_detected":update,"live_processes":self.records()?.iter().filter(|r|r["pod_uid"]==uid&&active(r)).map(public).collect::<Vec<_>>()});
		let metadata = json!({"scratch_space_id":allocation(b)?,"pod":name,"claim":claim,"claim_uid":volume.metadata.uid,"last_command_at":now(),"docker_enabled":b["docker_enabled"],"command_slots":slots,"admitted":compatible&&!warm,"placement":placement});
		if compatible && !warm {
			state["admitted_pod_uid"] = json!(uid)
		}
		let map = state.as_object_mut().ok_or_else(unavailable)?;
		map.extend(metadata.as_object().unwrap().clone());
		map.extend(observation.as_object().unwrap().clone());
		save(&path, &state).map_err(|_| unavailable())?;
		let mut receipt = json!({"protocol":if placement.is_null(){"aidash-runner/2"}else{"aidash-runner/3"},"pod":name,"claim":claim,"image_changed":changed});
		receipt
			.as_object_mut()
			.unwrap()
			.extend(observation.as_object().unwrap().clone());
		Ok(receipt)
	}
	pub(crate) async fn delete_pod(&self, b: &Value) -> Reply<Value> {
		self.remove_pod(b, true).await
	}
	async fn remove_pod(&self, b: &Value, purge: bool) -> Reply<Value> {
		let lock = self.session_lock(format!("pod:{}", pod_name(b)?))?;
		let _pod_guard = lock.lock().await;
		self.end_pod(b, purge).await
	}
	/// The caller holds the Pod's session lock.
	async fn end_pod(&self, b: &Value, purge: bool) -> Reply<Value> {
		let name = pod_name(b)?;
		let path = self.space_file(&name);
		let mut state = if path.try_exists().map_err(|_| unavailable())? {
			read(&path).map_err(|_| unavailable())?
		} else {
			json!({"scratch_space_id":allocation(b)?})
		};
		let pod = self.pod(&name).await?;
		let absent = pod.is_none();
		if let Some(p) = &pod {
			let uid = p.metadata.uid.clone().ok_or_else(unavailable)?;
			if state["pod_uid"] != uid || (!b["pod_uid"].is_null() && b["pod_uid"] != uid) {
				return Err(fail("stale_generation"));
			}
		}
		if !state["guard"].is_null() && state["guard_terminated"] != true {
			state["unconfirmed_stop"] = json!(true);
			state["admitted"] = json!(false);
			state
				.as_object_mut()
				.ok_or_else(unavailable)?
				.remove("admitted_pod_uid");
			save(&path, &state).map_err(|_| unavailable())?;
			let mut proof = state["guard"].clone();
			if proof["pod_uid"] != state["pod_uid"] {
				return Err(fail("termination_unconfirmed"));
			}
			let guard = self.guard_name(field(&proof, "cluster_node")?).await?;
			proof["action"] = json!("terminate");
			if self.guard_call(&guard, &proof).await?["termination_confirmed"] != true {
				return Err(fail("termination_unconfirmed"));
			}
			state["guard_terminated"] = json!(true);
			save(&path, &state).map_err(|_| unavailable())?;
		}
		if let Some(p) = pod {
			let uid = p.metadata.uid.ok_or_else(unavailable)?;
			if state["pod_uid"] != uid || (!b["pod_uid"].is_null() && b["pod_uid"] != uid) {
				return Err(fail("stale_generation"));
			}
			state["unconfirmed_stop"] = json!(true);
			state["admitted"] = json!(false);
			state
				.as_object_mut()
				.ok_or_else(unavailable)?
				.remove("admitted_pod_uid");
			save(&path, &state).map_err(|_| unavailable())?;
			self.kube
				.delete(&name, &uid, Duration::from_secs(60))
				.await
				.map_err(|_| fail("termination_unconfirmed"))?;
		}
		// Commands of the Pod that is gone end here. A Pod recreated under the
		// same name keeps its own.
		let holder = self.pod(&name).await?.and_then(|p| p.metadata.uid);
		for mut r in self.records()? {
			if r["pod"] == name
				&& active(&r)
				&& holder
					.as_deref()
					.is_none_or(|uid| r["pod_uid"].as_str() != Some(uid))
			{
				self.settle_lost(&mut r)?
			}
		}
		state["unconfirmed_stop"] = json!(false);
		state["stopped_at"] = json!(now());
		if !b["placement"].is_null() {
			save(
				&self.root.join("stopped.json"),
				&json!({"reason":"stopped"}),
			)
			.map_err(|_| unavailable())?;
		}
		save(&path, &state).map_err(|_| unavailable())?;
		if !purge {
			return Ok(if absent && !b["placement"].is_null() {
				json!({"gone":true})
			} else {
				json!({"stopped":true})
			});
		}
		let claim = state["claim"].as_str().unwrap_or(&name);
		if let Some(volume) = self
			.kube
			.get_claim(claim)
			.await
			.map_err(|_| unavailable())?
		{
			let uid = volume.metadata.uid.ok_or_else(unavailable)?;
			if state["claim_uid"] != uid {
				return Err(fail("unconfirmed_layer_volume"));
			}
			self.purge_claim(claim, &uid, None).await?;
		}
		std::fs::remove_file(path).map_err(|_| unavailable())?;
		Ok(json!({"deleted":true}))
	}
	/// Delete one volume incarnation and wait until it is gone. One deadline
	/// covers the whole purge, so a call that never answers cannot extend it.
	/// With an `owner`, the deletion starts only while that request owns the Layer.
	pub(crate) async fn purge_claim(
		&self,
		claim: &str,
		uid: &str,
		owner: Option<(&Value, Owner)>,
	) -> Reply<()> {
		let limit = Duration::from_secs(self.config["claim_purge_seconds"].as_u64().unwrap_or(30));
		tokio::time::timeout(limit, async {
			let delete = async {
				self.kube
					.delete_claim(claim, uid)
					.await
					.map_err(|_| fail("purge_unconfirmed"))
			};
			match owner {
				Some((request, owner)) => {
					// A DELETE without an answer can still take effect.
					let late = || fail("purge_unconfirmed");
					self.while_owner_or(request, owner, late, delete).await?
				}
				None => delete.await?,
			}
			loop {
				// A failed read says nothing about the deletion, so it is repeated.
				if let Ok(current) = self.kube.get_claim(claim).await
					&& current.as_ref().and_then(|c| c.metadata.uid.as_deref()) != Some(uid)
				{
					return Ok(());
				}
				tokio::time::sleep(Duration::from_millis(250)).await;
			}
		})
		.await
		.unwrap_or_else(|_| Err(fail("purge_unconfirmed")))
	}
	pub(crate) async fn stop_pod(&self, b: &Value) -> Reply<Value> {
		self.remove_pod(b, false).await
	}
	pub(crate) fn has_activity(&self, b: &Value) -> Reply<bool> {
		let name = pod_name(b)?;
		Ok(self
			.records()?
			.iter()
			.any(|r| r["pod"] == name && active(r))
			|| read(&self.space_file(&name))
				.ok()
				.and_then(|s| s["last_command_at"].as_f64())
				.is_some_and(|t| t > now()))
	}
	pub(crate) async fn execution(&self, p: &Parts, body: Bytes) -> Reply<Response> {
		if p.method != Method::POST {
			return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
		}
		let b: Value = serde_json::from_slice(&body).map_err(|_| bad())?;
		let path = p.uri.path();
		let route = if let Some(s) = path.strip_prefix("/v3/tasks/") {
			let (task, route) = s.split_once('/').ok_or_else(bad)?;
			if self.admitted()
				|| !matches!(
					route,
					"commands/result"
						| "commands/stop" | "background/stop"
						| "runs/cancel" | "runs/stop"
						| "runs/stop_sessions"
						| "pods/stop" | "background/ended"
						| "background/log"
				) {
				self.bind_task(&b, task, route).await?
			} else if b["placement"]["task_id"] != task {
				return Err(bad());
			}
			route
		} else {
			if !b["placement"].is_null() {
				return Err(bad());
			}
			path.strip_prefix("/v2/").ok_or_else(bad)?
		};
		self.execution_scope(&b)?.dispatch_execution(b, route).await
	}
	async fn dispatch_execution(&self, b: Value, route: &str) -> Reply<Response> {
		let _guard = self.execution_lock.lock().await;
		let mut response = match route {
			"pods/ensure" => self.ensure_pod(&b).await?,
			// A Task's volume outlives its Pods: only `layer/release` or the end of a
			// Warm Pod removes it (ADR 0217).
			"pods/delete" if !b["placement"].is_null() => {
				let ended = self.stop_pod(&b).await?;
				if ended["gone"] == true {
					ended
				} else {
					json!({"deleted":true})
				}
			}
			"pods/delete" => self.delete_pod(&b).await?,
			"pods/stop" => self.stop_pod(&b).await?,
			"pods/request-system-reset" => return Err(fail("settings_mismatch")),
			"pods/health" => {
				let name = pod_name(&b)?;
				let pod = self.pod(&name).await?;
				let mut state = json!({"scratch_space_id":b["scratch_space_id"],"pod_uid":pod.and_then(|p|p.metadata.uid),"cause":null,"asked":null,"detail":null});
				if let Ok(r) = read(&self.space_file(&name))
					&& state["pod_uid"] == r["pod_uid"]
				{
					for k in ["generation", "base_digest", "compatible", "update_detected"] {
						state[k] = r[k].clone()
					}
				}
				state
			}
			"viewers/heartbeat" => {
				field(&b, "viewer_id")?;
				let path = self.space_file(&pod_name(&b)?);
				let mut state = read(&path).map_err(|_| unavailable())?;
				state["last_command_at"] =
					json!((now() + 60.).max(state["last_command_at"].as_f64().unwrap_or(0.)));
				save(&path, &state).map_err(|_| unavailable())?;
				json!({"active":true})
			}
			"commands/submit" => self.submit_internal(b.clone(), "shell", None).await?,
			"runs/cancel" | "runs/stop" | "runs/stop_sessions" => {
				let run = field(&b, "run_id")?;
				let filter = match route {
					"runs/cancel" => "cancel",
					"runs/stop_sessions" => "sessions",
					_ => "all",
				};
				let reason = b["reason"].as_str().unwrap_or("stopped");
				if !matches!(
					reason,
					"stopped" | "run_cancelled" | "run_authority_revoked"
				) {
					return Err(bad());
				}
				if filter != "cancel" {
					let scratch = allocation(&b)?;
					let path = self.run_fence(&scratch, run);
					let all = filter == "all"
						|| (path.try_exists().map_err(|_| unavailable())?
							&& read(&path).map_err(|_| unavailable())?["all_commands"] == true);
					save(
						&path,
						&json!({"scratch_space_id":scratch,"all_commands":all}),
					)
					.map_err(|_| unavailable())?;
				}
				let stopped = self
					.stop_matching(&allocation(&b)?, run, filter, reason)
					.await?;
				if filter == "cancel" {
					json!({"cancelled_waiting":true})
				} else {
					stopped
				}
			}
			"background/list" => {
				let scratch = allocation(&b)?;
				let mut processes = self
					.records()?
					.iter()
					.filter(|r| {
						r["scratch_space_id"] == scratch
							&& r["background"] == true
							&& r["kind"] != "python_session"
							&& r["terminal_at"]
								.as_f64()
								.is_none_or(|t| now() - t <= 604800.)
					})
					.map(public)
					.collect::<Vec<_>>();
				processes
					.sort_by(|a, b| a["operation_id"].as_str().cmp(&b["operation_id"].as_str()));
				for record in &mut processes {
					if let Some(m) = record.as_object_mut() {
						m.retain(|k, _| {
							matches!(
								k.as_str(),
								"operation_id"
									| "scratch_space_id" | "run_id"
									| "background" | "outcome" | "exit_code"
									| "truncated" | "error_code"
									| "message" | "stop_reason" | "status"
							)
						})
					}
				}
				json!({"processes":processes})
			}
			"changes" => {
				let offset = b
					.get("offset")
					.map_or(Some(0), Value::as_u64)
					.ok_or_else(bad)?;
				let n = b
					.get("limit")
					.map_or(Some(65536), Value::as_u64)
					.filter(|v| (1..=262144).contains(v))
					.ok_or_else(bad)?;
				self.helper(
					&pod_name(&b)?,
					&["changes", &offset.to_string(), &n.to_string()],
				)
				.await
				.map_err(|_| fail("change_log_unavailable"))?
			}
			"commands/refuse" | "commands/result" | "commands/stop" | "background/log"
			| "background/stop" | "background/ended" => {
				let id = field(&b, "operation_id")?;
				let path = self.command_file(id)?;
				let mut record = match read(&path) {
					Ok(v) => v,
					Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
						if route == "commands/refuse" {
							canonical(id)?;
							let r = json!({"operation_id":id,"scratch_space_id":allocation(&b)?,"run_id":field(&b,"run_id")?,"status":"refused","terminal_at":now()});
							self.persist(&r)?;
							r
						} else if route == "background/ended" {
							return Ok(Json(json!({"ended":false})).into_response());
						} else {
							return Err(fail("command_not_found"));
						}
					}
					Err(_) => return Err(unavailable()),
				};
				if (!b["placement"].is_null() || !b["scratch_space_id"].is_null())
					&& record["scratch_space_id"] != allocation(&b)?
					|| !b["run_id"].is_null() && record["run_id"] != b["run_id"]
				{
					return Err(fail("command_conflict"));
				}
				if matches!(route, "background/stop" | "background/log")
					&& record["background"] != true
				{
					return Err(fail("not_background"));
				}
				match route {
					"commands/refuse" => {
						if record["status"] == "refused" {
							json!({"refused":true})
						} else {
							json!({"refused":false,"status":record["status"]})
						}
					}
					"background/log" => {
						let stream = field(&b, "stream")?;
						if !matches!(stream, "stdout" | "stderr") {
							return Err(bad());
						}
						let offset = if b["offset"].is_null() {
							"tail".into()
						} else {
							b["offset"].as_u64().ok_or_else(bad)?.to_string()
						};
						let n = b["limit"]
							.as_u64()
							.filter(|v| (1..=262144).contains(v))
							.ok_or_else(bad)?;
						let pod = field(&record, "pod")?;
						if self.pod(pod).await?.and_then(|p| p.metadata.uid).as_deref()
							!= record["pod_uid"].as_str()
						{
							return Err(fail("log_unavailable"));
						}
						self.helper(pod, &["output", id, stream, &offset, &n.to_string()])
							.await?
					}
					_ => {
						if route == "commands/stop" && record["background"] == true {
							return Err(bad());
						}
						self.settle(&mut record, route.ends_with("/stop").then_some("stopped"))
							.await?;
						if route == "background/ended" {
							if let Some(left) = record["left_running"].as_str() {
								let mut child =
									read(&self.command_file(left)?).map_err(|_| unavailable())?;
								self.settle(&mut child, None).await?;
								record = child
							}
							json!({"ended":!active(&record)&&(record["status"]!="interrupted"||record["pod_stop_confirmed"]==true)&&(b["pod_uid"].is_null()||b["pod_uid"]==record["pod_uid"])})
						} else {
							public(&record)
						}
					}
				}
			}
			_ => return Ok(StatusCode::NOT_FOUND.into_response()),
		};
		if !b["placement"].is_null() && response["scratch_space_id"] == allocation(&b)? {
			response["scratch_space_id"] = b["placement"]["scratch_space_id"].clone()
		}
		Ok(Json(response).into_response())
	}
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
fn manifest(cfg: &Value, b: &Value, resolved_source: &str) -> Reply<Value> {
	let name = pod_name(b)?;
	let image = field(b, "image")?;
	let base = cfg["pod_image"]
		.as_str()
		.or_else(|| cfg["helper_image"].as_str())
		.ok_or_else(unavailable)?;
	for i in [base, image] {
		if !i.rsplit_once("@sha256:").is_some_and(|(repo, d)| {
			!repo.is_empty()
				&& d.len() == 64
				&& d.bytes()
					.all(|v| v.is_ascii_hexdigit() && !v.is_ascii_uppercase())
		}) {
			return Err(bad());
		}
	}
	let placement = &b["placement"];
	let mut labels = json!({});
	let mut claim_labels = json!({});
	let claim_name = if placement.is_null() {
		name.clone()
	} else {
		let layer = canonical(field(placement, "layer_id")?)?;
		let space = canonical(field(placement, "scratch_space_id")?)?;
		let pod_id = canonical(field(placement, "pod_id")?)?;
		let pod_gen = placement["pod_generation"]
			.as_u64()
			.filter(|&n| n > 0)
			.ok_or_else(bad)?;
		claim_labels = json!({
			"aidash.run/task-layer": layer,
			"aidash.run/scratch-space": space,
		});
		labels = json!({
			"aidash.run/task-layer": layer,
			"aidash.run/scratch-space": space,
			"aidash.run/pod": pod_id,
			"aidash.run/pod-generation": pod_gen.to_string(),
		});
		if let Some(task_gen) = placement["task_generation"].as_u64().filter(|&n| n > 0) {
			labels["aidash.run/task-generation"] = json!(task_gen.to_string());
		}
		format!("task-layer-{layer}")
	};
	let memory = b["memory_bytes"].as_u64().ok_or_else(bad)?;
	let storage = b["capacity_bytes"].as_u64().ok_or_else(bad)?;
	let cpu = b["cpu_millis"]
		.as_u64()
		.or_else(|| b["cpu"].as_u64()?.checked_mul(1000))
		.ok_or_else(bad)?;
	let slots = b["command_slots"].as_u64().unwrap_or(32);
	if cpu == 0
		|| cpu > cfg["max_cpu"].as_u64().unwrap_or(256).saturating_mul(1000)
		|| memory == 0
		|| memory > cfg["max_memory_bytes"].as_u64().unwrap_or(1 << 40)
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
	let mut claim = json!({"metadata":{"name":claim_name,"labels":claim_labels},"spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":storage.to_string()}}}});
	if let Some(class) = cfg["storage_class"].as_str() {
		claim["spec"]["storageClassName"] = json!(class)
	}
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
	let runtime = if docker {
		if cfg["allow_docker"] != true || cfg["docker_runtime_class"] == cfg["runtime_class"] {
			return Err(fail("admission_unverified"));
		}
		caps.extend(["NET_ADMIN", "NET_RAW"]);
		selector["aidash.run/tenant"] = json!(format!(
			"tenant-{}",
			&hex::encode(Sha256::digest(field(b, "tenant_id")?))[..48]
		));
		field(cfg, "docker_runtime_class")?
	} else {
		field(cfg, "runtime_class")?
	};
	let reservation = crate::task_pods::reservation(b)?;
	let capacity = json!({"cpu":format!("{cpu}m"),"memory":memory.to_string()});
	let requests = json!({"cpu":format!("{}m",reservation["start_cpu_millis"]),"memory":reservation["start_memory_bytes"].to_string()});
	let mut env = vec![
		json!({"name":"AIDASH_POD_UID","valueFrom":{"fieldRef":{"fieldPath":"metadata.uid"}}}),
		json!({"name":"AIDASH_DOCKER_ENABLED","value":docker.to_string()}),
		json!({"name":"AIDASH_IMAGE_ID","value":image}),
	];
	let mut volumes =
		vec![json!({"name":"scratch","persistentVolumeClaim":{"claimName":claim_name}})];
	let mut mounts = vec![json!({"name":"scratch","mountPath":"/scratch-system"})];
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
		if !placement.is_null() {
			let identity = json!({"pod_id":placement["pod_id"],"pod_generation":placement["pod_generation"],"layer_id":placement["layer_id"],"scratch_space_id":placement["scratch_space_id"]});
			env.push(json!({"name":"AIDASH_POD_PLACEMENT","value":identity.to_string()}));
			let space = field(placement, "scratch_space_id")?;
			for (key, folder, dir, ro) in [
				("package-cache", "packages", "/task-packages", false),
				("space-base", "spaces", "/space-base", true),
			] {
				volumes.push(json!({"name":key,"hostPath":{"path":format!("{root}/{folder}/{space}"),"type":"DirectoryOrCreate"}}));
				mounts.push(json!({"name":key,"mountPath":dir,"readOnly":ro}));
			}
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
	let helpers = json!({"name":"helpers","image":base,"command":[BASE,"prepare"],"securityContext":security,"volumeMounts":[{"name":"helpers","mountPath":"/helpers"},{"name":"scratch","mountPath":"/scratch-system"}]});
	let init = json!({"name":"image-root","image":image,"command":[HELPER,"image-environment"],"securityContext":security,"volumeMounts":[{"name":"helpers","mountPath":"/.aidash-helpers","readOnly":true},{"name":"image-env","mountPath":"/run/aidash-image"}]});
	let execution = json!({"name":"execution","image":base,"command":[BASE,"bootstrap"],"readinessProbe":{"exec":{"command":[BASE,"ready"]},"periodSeconds":2,"timeoutSeconds":5},"securityContext":sec,"env":env,"volumeMounts":mounts});
	labels["aidash-v2"] = json!("true");
	labels["aidash-sandbox"] = json!("true");
	let hash = request_identity(
		&json!({"image":image,"docker":docker,"memory":memory,"cpu":cpu,"tenant":b["tenant_id"],"claim":claim_name}),
	);
	let mut metadata = json!({"name":name,"labels":labels,"annotations":{"aidash.run/settings":hash,"aidash.run/task-reservation":reservation.to_string(),"aidash.run/epoch":(now() as u64).to_string()}});
	if !placement.is_null() {
		metadata["annotations"]["aidash.run/task-placement"] = json!(placement.to_string())
	}
	let spec = json!({"runtimeClassName":runtime,"nodeSelector":selector,"tolerations":cfg["tolerations"],"restartPolicy":"Never","automountServiceAccountToken":false,"enableServiceLinks":false,"hostNetwork":false,"hostPID":false,"hostIPC":false,"volumes":volumes,"containers":[execution],"initContainers":[helpers,init],"resources":{"requests":requests,"limits":capacity}});
	Ok(json!({"claim":claim,"pod":{"metadata":metadata,"spec":spec}}))
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn result_requires_authentication_and_matching_operation_and_run() {
		let key = "secret";
		let record = json!({"operation_id":"a","run_id":"b","result_proof_key":key});
		let mut result =
			json!({"operation_id":"a","run_id":"b","status":"completed","exit_code":0});
		result["auth"] = json!(aidash_runner_proof::sign_receipt(&result, key.as_bytes()));
		assert!(verified(&record, &result));
		// An authentic answer that the process did not stop never ends the command.
		let mut unconfirmed =
			json!({"operation_id":"a","run_id":"b","status":"termination_unconfirmed"});
		unconfirmed["auth"] = json!(aidash_runner_proof::sign_receipt(
			&unconfirmed,
			key.as_bytes()
		));
		assert!(authentic(&record, &unconfirmed));
		assert!(!verified(&record, &unconfirmed));
		result["exit_code"] = json!(1);
		assert!(!verified(&record, &result));
		result["run_id"] = json!("another");
		result["auth"] = json!(aidash_runner_proof::sign_receipt(&result, key.as_bytes()));
		assert!(!verified(&record, &result));
		assert!(public(&record).get("result_proof_key").is_none());
	}

	#[test]
	fn already_admitted_requires_running_matching_uid_and_placement() {
		let placement = json!({"pod_id": "0d6ac82d-e8a0-48d0-bd1b-0ec45954e066", "pod_generation": 1, "task_id": "c5c14b9d-d4f0-4e9a-a990-2676428663cd"});
		let state = json!({
			"admitted": true,
			"admitted_pod_uid": "uid-1",
			"pod_uid": "uid-1",
			"guard_terminated": false,
			"unconfirmed_stop": false,
			"placement": placement
		});
		assert!(is_already_admitted(
			&state,
			"uid-1",
			Some("Running"),
			false,
			&placement,
			false
		));
		assert!(!is_already_admitted(
			&state,
			"uid-1",
			Some("Running"),
			true,
			&placement,
			false
		));
		assert!(!is_already_admitted(
			&state,
			"uid-1",
			Some("Running"),
			false,
			&placement,
			true
		));
		assert!(!is_already_admitted(
			&state,
			"uid-2",
			Some("Running"),
			false,
			&placement,
			false
		));
		assert!(!is_already_admitted(
			&state,
			"uid-1",
			Some("Pending"),
			false,
			&placement,
			false
		));
		let mut terminated = state.clone();
		terminated["guard_terminated"] = json!(true);
		assert!(!is_already_admitted(
			&terminated,
			"uid-1",
			Some("Running"),
			false,
			&placement,
			false
		));
		let other_placement = json!({"pod_id": "0d6ac82d-e8a0-48d0-bd1b-0ec45954e066", "pod_generation": 2, "task_id": "c5c14b9d-d4f0-4e9a-a990-2676428663cd"});
		assert!(!is_already_admitted(
			&state,
			"uid-1",
			Some("Running"),
			false,
			&other_placement,
			false
		));
	}
}
