//! Durable private ACP jobs. A dispatching record is never dispatched twice.
use crate::{
	Controller, ExternalAgentControl, Reply, absent, bad, changed, conflict, journal,
	kube_transport::{Exec, KubeTransport, Outcome},
	refusal,
	refusal::unwritten,
	unavailable,
};
use aidash_runner_protocol::{
	ExecutionPodErrorCode as Code,
	canonical::canonical_json,
	job::{
		Acknowledged, AuthCallback, AuthChallenge, CHUNK_BYTES, Call, Chunk, Delivered,
		File as Material, Gateway, InputData, JobCapabilities, JobHealth, JobRequest, JobResponse,
		Manifest, PermissionAnswer, ProfileMode, Received, SnapshotStrategy,
	},
};
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::STANDARD};
use k8s_openapi::api::core::v1::Pod;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
	collections::HashMap,
	fs::{self, File},
	io::{Read, Seek, SeekFrom, Write},
	os::unix::fs::OpenOptionsExt,
	path::{Path, PathBuf},
	sync::Arc,
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;
use uuid::Uuid;

mod history;
mod snapshot;
use snapshot::{Barrier, Mount, Settings};

type ProfileQueue = tokio::sync::mpsc::UnboundedSender<(String, bool)>;
#[derive(Default)]
pub(crate) struct State {
	profiles: Mutex<HashMap<String, ProfileQueue>>,
	gateways: Mutex<HashMap<String, Gateway>>,
	permission_senders: Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<Vec<u8>>>>,
}
#[derive(Clone)]
struct Jobs {
	config: Value,
	root: PathBuf,
	kube: Arc<dyn KubeTransport>,
	lock: Arc<Mutex<()>>,
	state: Arc<State>,
	disposable_profiles: bool,
}
const ACP: &str = "/usr/local/bin/aidash-acp";
fn now() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs_f64()
}
fn missing() -> crate::Failure {
	absent("unknown External Agent job")
}
fn mismatch() -> crate::Failure {
	conflict("The External Agent job does not match this request")
}
/// The job is not waiting for a sign-in, or its challenge is not written yet.
fn no_challenge() -> crate::Failure {
	refusal(
		StatusCode::SERVICE_UNAVAILABLE,
		Code::PodUnavailable,
		"The External Agent sign-in is not ready",
	)
}
fn io<T>(_: T) -> crate::Failure {
	unavailable()
}
fn uuid(id: &str) -> Reply<&str> {
	if Uuid::parse_str(id).is_ok_and(|x| x.to_string() == id) {
		Ok(id)
	} else {
		Err(bad())
	}
}
fn terminal(r: &Value) -> bool {
	matches!(
		r["status"].as_str(),
		Some("cancelled" | "failed" | "completed" | "uncertain")
	)
}
fn valid_permission_id(s: &str) -> bool {
	(1..=64).contains(&s.len())
		&& s.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
fn permission_frame(line: &[u8]) -> Option<Value> {
	if !line.starts_with(b"{\"permission_request\":") {
		return None;
	}
	let parsed: Value = serde_json::from_slice(line).ok()?;
	let frame = parsed.get("permission_request")?.as_object()?;
	let id = frame.get("id")?.as_str()?;
	if !valid_permission_id(id) {
		return None;
	}
	let kind = match frame.get("kind") {
		None | Some(Value::Null) => Value::Null,
		Some(Value::String(s)) if s.len() <= 64 => Value::String(s.clone()),
		_ => return None,
	};
	let title = match frame.get("title") {
		None | Some(Value::Null) => Value::Null,
		Some(Value::String(s)) if s.len() <= 1024 => Value::String(s.clone()),
		_ => return None,
	};
	let locations = match frame.get("locations") {
		None => vec![],
		Some(Value::Array(items))
			if items.len() <= 16
				&& items
					.iter()
					.all(|v| v.as_str().is_some_and(|s| s.len() <= 4096)) =>
		{
			items.clone()
		}
		_ => return None,
	};
	let wait = frame.get("wait_seconds")?.as_u64()?;
	if wait > 3600 {
		return None;
	}
	Some(json!({
		"id": id,
		"kind": kind,
		"title": title,
		"locations": locations,
		"wait_seconds": wait,
	}))
}
fn parse_final_reply(stdout: &[u8]) -> Option<Value> {
	let mut receipt = None;
	for line in stdout.split(|&b| b == b'\n') {
		if line.is_empty() || line.starts_with(b"{\"permission_request\":") {
			continue;
		}
		let Ok(frame) = serde_json::from_slice::<Value>(line) else {
			return None;
		};
		if frame.is_object() && frame["status"].is_string() {
			if receipt.is_some() {
				return None;
			}
			receipt = Some(frame);
		} else if receipt.is_some() {
			return None;
		}
	}
	receipt
}
/// What the server may know about a job.
fn public(r: &Value) -> Reply<JobResponse> {
	let mut v = json!({});
	for k in [
		"operation_id",
		"status",
		"error",
		"reply",
		"artifacts",
		"artifacts_error",
		"artifacts_state",
		"exit_code",
		"effective_profile_mode",
		"credential_generation",
		"unknown",
	] {
		if let Some(x) = r.get(k) {
			v[k] = x.clone();
		}
	}
	if !terminal(r)
		&& let Some(entries) = r.get("permissions").and_then(Value::as_array)
	{
		let pending: Vec<Value> = entries
			.iter()
			.filter(|entry| entry["state"] == "pending")
			.cloned()
			.collect();
		if !pending.is_empty() {
			v["permissions"] = Value::Array(pending);
		}
	}
	serde_json::from_value(v).map_err(io)
}
fn digest(v: &Value) -> String {
	hex::encode(Sha256::digest(canonical_json(v, true)))
}
fn valid_digest(s: &str) -> bool {
	s.len() == 64 && s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}
fn manifest(r: &Value, k: &str) -> Reply<Vec<Material>> {
	match r.get(k) {
		Some(v) => Ok(serde_json::from_value::<Manifest>(v.clone())
			.map_err(|_| bad())?
			.files()
			.to_vec()),
		None => Ok(vec![]),
	}
}
fn verified(path: &Path, m: &Material) -> Reply<File> {
	let mut f = File::open(path).map_err(|_| mismatch())?;
	let mut hash = Sha256::new();
	if f.metadata().map_err(io)?.len() != m.size
		|| std::io::copy(&mut f, &mut hash).map_err(io)? != m.size
		|| hex::encode(hash.finalize()) != m.digest
	{
		return Err(mismatch());
	}
	f.rewind().map_err(io)?;
	Ok(f)
}
/// ACP sessions live on the profile, so a snapshot loses them with its Pod.
/// Neither snapshot capability may be advertised until sessions have storage
/// that outlives the Pod and is separate from credentials (ADR 0252).
fn capabilities(snapshot_strategy: SnapshotStrategy) -> JobCapabilities {
	JobCapabilities {
		profile_modes: vec![ProfileMode::MasterSerialized],
		snapshot_strategy,
		structured_failures: true,
		credential_generation: true,
		gateway_ephemeral_profile: false,
	}
}
/// Check what the types of a job request leave open.
fn validate(request: &JobRequest, config: &Value) -> Reply<()> {
	let job = &request.job;
	let prompt = matches!(job.request, Call::Prompt { .. });
	let staged = request
		.files
		.as_ref()
		.is_some_and(|files| !files.files().is_empty());
	if !valid_digest(&request.profile_id)
		|| !matches!(
			job.harness.as_str(),
			"claude_code" | "codex" | "antigravity"
		) || !(1..=3600).contains(&job.timeout_seconds)
		|| job
			.permission_wait_seconds
			.is_some_and(|wait| !prompt || !(1..=3600).contains(&wait))
		|| (staged && !prompt)
		// Signing in changes the master credentials.
		|| (matches!(job.request, Call::Authenticate { .. })
			&& request.profile_mode == Some(ProfileMode::EphemeralSnapshot))
	{
		return Err(bad());
	}
	if serde_json::to_vec(job).map_err(|_| bad())?.len() > 1 << 20 {
		return Err(refusal(
			StatusCode::PAYLOAD_TOO_LARGE,
			Code::RequestTooLarge,
			"The External Agent job exceeds 1 MiB",
		));
	}
	let Some(gateway) = &job.gateway else {
		return Ok(());
	};
	let url = gateway.base_url.as_str();
	let uri = url.parse::<axum::http::Uri>().map_err(|_| bad())?;
	let extra = config["extra_gateways"].as_array().into_iter().flatten();
	let origins = config["gateway_origin"]
		.as_str()
		.into_iter()
		.chain(extra.filter_map(|entry| entry["origin"].as_str()))
		.collect::<Vec<_>>();
	let known = |origin: &&str| url.starts_with(&format!("{}/", origin.trim_end_matches('/')));
	if job.harness != "claude_code"
		|| !matches!(
			job.request,
			Call::Prompt { .. } | Call::RecoverHistory { .. }
		) || !matches!(uri.scheme_str(), Some("https" | "http"))
		|| uri.host().is_none()
		|| uri.authority().is_none_or(|a| a.as_str().contains('@'))
		|| uri.port_u16() == Some(0)
		|| url.len() > 2048
		|| url.contains('#')
		|| (!origins.is_empty() && !origins.iter().any(known))
		|| !(1..=8).contains(&gateway.headers.len())
		|| gateway.headers.iter().any(|(name, value)| {
			name.len() > 128
				|| axum::http::HeaderName::from_bytes(name.as_bytes()).is_err()
				|| value.len() > 4096
				|| value.chars().any(char::is_control)
		}) {
		return Err(bad());
	}
	Ok(())
}
impl Controller {
	fn jobs(&self) -> Jobs {
		Jobs {
			config: self.config.clone(),
			root: self.root.join("external-agent-jobs"),
			kube: self.kube.clone(),
			lock: self.external_lock.clone(),
			state: self.external_state.clone(),
			disposable_profiles: self.disposable_profiles,
		}
	}
	pub(crate) async fn external_activity(&self) -> (usize, f64) {
		let _guard = self.external_lock.lock().await;
		let Ok(records) = self.jobs().records() else {
			return (1, 0.);
		};
		records.iter().fold((0, 0f64), |(n, t), r| {
			(
				n + usize::from(!terminal(r)),
				t.max(r["finished_at"].as_f64().unwrap_or_default()),
			)
		})
	}
	pub(crate) async fn recover_external(&self, proven: bool) -> Reply<()> {
		let jobs = self.jobs();
		let _guard = self.external_lock.lock().await;
		let mut records = jobs.records()?;
		let active = records
			.iter()
			.filter(|r| !terminal(r))
			.filter_map(|r| r["operation_id"].as_str().map(str::to_owned))
			.collect();
		if jobs.remove_orphans(&active).await.is_err() {
			tracing::error!("orphaned External Agent profile copies may remain");
		}
		records.sort_by(|a, b| {
			(a["status"] == "accepted")
				.cmp(&(b["status"] == "accepted"))
				.then_with(|| {
					a["accepted_at"]
						.as_f64()
						.partial_cmp(&b["accepted_at"].as_f64())
						.unwrap_or(std::cmp::Ordering::Equal)
				})
		});
		for r in records {
			if !terminal(&r) && r["status"] != "awaiting_files" {
				jobs.launch(&r, proven).await?
			}
		}
		Ok(())
	}
	/// The jobs of a Runner that serves External Agents.
	fn served_jobs(&self) -> Reply<Jobs> {
		if !self.config["external_agent_jobs"].is_object() {
			return Err(crate::missing_route());
		}
		Ok(self.jobs())
	}
}
#[async_trait::async_trait]
impl ExternalAgentControl for Controller {
	async fn job_health(&self) -> Reply<JobHealth> {
		let jobs = self.served_jobs()?;
		let settings = Settings::parse(&jobs.config["external_agent_jobs"])?;
		Ok(JobHealth {
			protocol: "aidash-external-agent-jobs/1".into(),
			verified: self.admitted(),
			sign_in: true,
			capabilities: Some(capabilities(settings.strategy())),
		})
	}
	async fn submit_job(&self, request: JobRequest) -> Reply<JobResponse> {
		// Another instance may already have run this job, and only its journal knows.
		if let Some(expected) = request.instance
			&& expected != self.index()?.instance
		{
			return Err(conflict(
				"the External Agent job was sent to another Runner instance",
			));
		}
		self.served_jobs()?.accept(request, self.admitted()).await
	}
	async fn job(&self, job: Uuid) -> Reply<JobResponse> {
		let jobs = self.served_jobs()?;
		let _guard = jobs.lock.lock().await;
		public(&jobs.read(&job.to_string())?)
	}
	async fn cancel_job(&self, job: Uuid) -> Reply<JobResponse> {
		self.served_jobs()?.cancel(&job.to_string()).await
	}
	async fn acknowledge_job(&self, job: Uuid) -> Reply<Acknowledged> {
		self.served_jobs()?.acknowledge(&job.to_string()).await?;
		Ok(Acknowledged { acknowledged: true })
	}
	async fn start_job(&self, job: Uuid) -> Reply<JobResponse> {
		let jobs = self.served_jobs()?;
		jobs.start(&job.to_string(), self.admitted()).await
	}
	async fn auth_challenge(&self, job: Uuid) -> Reply<AuthChallenge> {
		self.served_jobs()?.challenge(&job.to_string()).await
	}
	async fn deliver_callback(&self, job: Uuid, callback: AuthCallback) -> Reply<Delivered> {
		if !(1..=8192).contains(&callback.callback_url.len()) {
			return Err(bad());
		}
		let jobs = self.served_jobs()?;
		let r = jobs.signing_in(&job.to_string()).await?;
		let input = serde_json::to_vec(&callback).map_err(io)?;
		jobs.sign_in(&r, "--deliver-callback", input).await?;
		Ok(Delivered { delivered: true })
	}
	async fn answer_permission(
		&self,
		job: Uuid,
		permission: &str,
		answer: PermissionAnswer,
	) -> Reply<JobResponse> {
		if !valid_permission_id(permission) {
			return Err(bad());
		}
		if !matches!(answer.answer.as_str(), "allow_once" | "reject_once") {
			return Err(bad());
		}
		let jobs = self.served_jobs()?;
		jobs.answer(&job.to_string(), permission, &answer.answer)
			.await
	}
	async fn stage_input(
		&self,
		job: Uuid,
		file: Uuid,
		offset: u64,
		input: InputData,
	) -> Reply<Received> {
		let jobs = self.served_jobs()?;
		let data = STANDARD.decode(input.data).map_err(|_| bad())?;
		let _guard = jobs.lock.lock().await;
		jobs.stage(&jobs.read(&job.to_string())?, file, offset, &data)
	}
	async fn artifact(&self, job: Uuid, file: Uuid, offset: u64) -> Reply<Chunk> {
		let jobs = self.served_jobs()?;
		let _guard = jobs.lock.lock().await;
		jobs.artifact(&jobs.read(&job.to_string())?, file, offset)
	}
}
impl Jobs {
	fn records(&self) -> Reply<Vec<Value>> {
		if !self.root.try_exists().map_err(io)? {
			return Ok(vec![]);
		}
		let mut records = vec![];
		for entry in fs::read_dir(&self.root).map_err(io)? {
			let path = entry.map_err(io)?.path();
			if path.extension().is_some_and(|e| e == "json") {
				records.push(
					self.read(
						path.file_stem()
							.and_then(|s| s.to_str())
							.ok_or_else(unavailable)?,
					)?,
				)
			}
		}
		Ok(records)
	}
	fn read(&self, id: &str) -> Reply<Value> {
		let path = self.root.join(format!("{}.json", uuid(id)?));
		let r = journal::read(&path).map_err(|e| {
			if e.kind() == std::io::ErrorKind::NotFound {
				missing()
			} else {
				unavailable()
			}
		})?;
		if r["operation_id"] != id {
			return Err(unavailable());
		}
		Ok(r)
	}
	fn write(&self, r: &Value) -> Reply<()> {
		journal::save(
			&self.root.join(format!(
				"{}.json",
				uuid(r["operation_id"].as_str().ok_or_else(bad)?)?
			)),
			r,
		)
		.map_err(unwritten)
	}
	async fn accept(&self, mut request: JobRequest, admitted: bool) -> Reply<JobResponse> {
		let config = &self.config["external_agent_jobs"];
		validate(&request, config)?;
		let id = request.operation_id.to_string();
		// The headers are a credential, so they never reach the journal.
		let gateway = request.job.gateway.take();
		let mut identity = json!(request);
		identity["requires_gateway"] = json!(gateway.is_some());
		let identity = digest(&identity);
		let mount = self.choose_mount(&request).await?;
		let _guard = self.lock.lock().await;
		match self.read(&id) {
			Ok(r) => {
				if !r["digest"].is_null() && r["digest"] != identity {
					return Err(mismatch());
				}
				if let Some(g) = gateway
					&& matches!(r["status"].as_str(), Some("accepted" | "awaiting_files"))
				{
					self.state.gateways.lock().await.entry(id).or_insert(g);
				}
				return public(&r);
			}
			Err(e) if *e.code() == Code::OperationNotFound => {}
			Err(e) => return Err(e),
		}
		if !admitted {
			return Err(unavailable());
		}
		let profile = profile_of(&request);
		let files = request.files.filter(|files| !files.files().is_empty());
		let mut r = json!({
			"operation_id": id,
			"profile": profile,
			"digest": identity,
			"job": request.job,
			"image": config["image"],
			"cancel": false,
			"accepted_at": now(),
			"status": if files.is_some() { "awaiting_files" } else { "accepted" },
		});
		if let Some(files) = &files {
			r["files"] = json!(files);
		}
		if gateway.is_some() {
			r["requires_gateway"] = json!(true);
		}
		if let Some(generation) = request.credential_generation {
			r["credential_generation"] = json!(generation)
		}
		r["profile_mount"] = json!(mount);
		r["effective_profile_mode"] = json!(mount.mode());
		self.write(&r)?;
		if let Some(g) = gateway {
			self.state.gateways.lock().await.insert(id, g);
		}
		if files.is_none() {
			self.launch(&r, true).await?;
		}
		public(&r)
	}
	/// A cancel can overtake its job, so it also settles one never seen. `unknown`
	/// says so: only the server knows whether an earlier record was lost.
	async fn cancel(&self, id: &str) -> Reply<JobResponse> {
		let _guard = self.lock.lock().await;
		let mut r = match self.read(id) {
			Err(e) if *e.code() == Code::OperationNotFound => {
				let r = json!({"operation_id":id,"digest":null,"status":"cancelled","cancel":true,"unknown":true,"finished_at":now()});
				self.write(&r)?;
				return public(&r);
			}
			other => other?,
		};
		if terminal(&r) {
			return public(&r);
		}
		r["cancel"] = json!(true);
		if matches!(r["status"].as_str(), Some("awaiting_files" | "accepted")) {
			r["status"] = json!("cancelled");
			r["finished_at"] = json!(now());
			r.as_object_mut().ok_or_else(unavailable)?.remove("job");
			self.state.gateways.lock().await.remove(id);
		}
		self.write(&r)?;
		if r["status"] == "dispatching" {
			let (jobs, r) = (self.clone(), r.clone());
			tokio::spawn(async move {
				let _ = jobs.retire(&r).await;
			});
		}
		public(&r)
	}
	async fn acknowledge(&self, id: &str) -> Reply<()> {
		let _guard = self.lock.lock().await;
		let mut r = self.read(id)?;
		if !terminal(&r) {
			return Err(mismatch());
		}
		let record = r.as_object_mut().ok_or_else(unavailable)?;
		for k in ["reply", "files", "artifacts"] {
			record.remove(k);
		}
		self.write(&r)?;
		for dir in ["inputs", "artifacts"] {
			let path = self.root.join(format!("{id}.{dir}"));
			if path.try_exists().map_err(io)? {
				fs::remove_dir_all(path).map_err(io)?
			}
		}
		self.remove_history(id)
	}
	/// Run a job once all its input files are staged.
	async fn start(&self, id: &str, admitted: bool) -> Reply<JobResponse> {
		let _guard = self.lock.lock().await;
		let mut r = self.read(id)?;
		if r["status"] == "awaiting_files" {
			if !admitted {
				return Err(unavailable());
			}
			for m in manifest(&r, "files")? {
				verified(&self.root.join(format!("{id}.inputs/{}", m.id)), &m)?;
			}
			r["status"] = json!("accepted");
			self.write(&r)?;
			self.launch(&r, true).await?;
		}
		public(&r)
	}
	async fn answer(&self, id: &str, permission: &str, answer: &str) -> Reply<JobResponse> {
		let _guard = self.lock.lock().await;
		let mut r = self.read(id)?;
		let entry = r
			.get_mut("permissions")
			.and_then(Value::as_array_mut)
			.and_then(|entries| {
				entries
					.iter_mut()
					.find(|e| e["id"] == permission && e["state"] == "pending")
			})
			.ok_or_else(mismatch)?;
		let sender = self.state.permission_senders.lock().await.get(id).cloned();
		let mut line = canonical_json(
			&json!({"permission_answer": {"id": permission, "answer": answer}}),
			false,
		)
		.into_bytes();
		line.push(b'\n');
		if sender.is_none_or(|tx| tx.send(line).is_err()) {
			entry["state"] = json!("closed");
			self.write(&r)?;
			return Err(mismatch());
		}
		entry["state"] = json!("answered");
		entry["answer"] = json!(answer);
		self.write(&r)?;
		public(&r)
	}
	/// The manifest entry of a transfer, and where the job keeps its bytes.
	fn material(
		&self,
		r: &Value,
		kind: &str,
		file: Uuid,
		offset: u64,
	) -> Reply<(Material, PathBuf)> {
		let list = if kind == "inputs" { "files" } else { kind };
		let entry = manifest(r, list)?
			.into_iter()
			.find(|entry| entry.id == file)
			.ok_or_else(|| conflict("the External Agent job has no such file"))?;
		if offset > entry.size {
			return Err(bad());
		}
		let id = r["operation_id"].as_str().ok_or_else(unavailable)?;
		Ok((entry, self.root.join(format!("{id}.{kind}"))))
	}
	/// Keep one chunk of an input file. A repeated chunk must hold the bytes
	/// already staged there.
	fn stage(&self, r: &Value, file: Uuid, offset: u64, data: &[u8]) -> Reply<Received> {
		if r["status"] != "awaiting_files" {
			return Err(mismatch());
		}
		let (entry, dir) = self.material(r, "inputs", file, offset)?;
		let size = data.len() as u64;
		if size > CHUNK_BYTES {
			return Err(crate::too_large(&format!(
				"an External Agent chunk exceeds {CHUNK_BYTES} bytes"
			)));
		}
		if size > entry.size - offset {
			return Err(bad());
		}
		journal::mkdir(&dir).map_err(unwritten)?;
		let mut f = File::options()
			.mode(0o600)
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(dir.join(file.to_string()))
			.map_err(unwritten)?;
		let staged = f.metadata().map_err(io)?.len();
		if offset > staged {
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::OperationConflict,
				"missing preceding External Agent chunk",
			));
		}
		// A write that broke off leaves the head of its chunk.
		let (head, rest) = data.split_at((staged - offset).min(size) as usize);
		let mut held = vec![0; head.len()];
		f.seek(SeekFrom::Start(offset))
			.and_then(|_| f.read_exact(&mut held))
			.map_err(io)?;
		if held != head {
			return Err(changed());
		}
		f.write_all(rest)
			.and_then(|_| f.sync_all())
			.map_err(unwritten)?;
		File::open(dir)
			.and_then(|d| d.sync_all())
			.map_err(unwritten)?;
		Ok(Received {
			received: offset + size,
		})
	}
	fn artifact(&self, r: &Value, file: Uuid, offset: u64) -> Reply<Chunk> {
		if r["status"] != "completed" {
			return Err(mismatch());
		}
		let (entry, dir) = self.material(r, "artifacts", file, offset)?;
		let mut data = vec![0; (entry.size - offset).min(CHUNK_BYTES) as usize];
		File::open(dir.join(file.to_string()))
			.and_then(|mut f| {
				f.seek(SeekFrom::Start(offset))?;
				f.read_exact(&mut data)
			})
			.map_err(io)?;
		Ok(Chunk {
			data: STANDARD.encode(data),
			offset,
			size: entry.size,
			digest: entry.digest,
		})
	}
	async fn launch(&self, r: &Value, allowed: bool) -> Reply<()> {
		let key = r["profile"]
			.as_str()
			.filter(|s| valid_digest(s))
			.ok_or_else(unavailable)?;
		let id = r["operation_id"]
			.as_str()
			.ok_or_else(unavailable)?
			.to_owned();
		let mut profiles = self.state.profiles.lock().await;
		profiles.retain(|_, sender| !sender.is_closed());
		let sender = profiles.entry(key.to_owned()).or_insert_with(|| {
			let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, bool)>();
			let jobs = self.clone();
			let key = key.to_owned();
			tokio::spawn(async move {
				loop {
					let next = match rx.try_recv() {
						Ok(next) => next,
						Err(_) => {
							let mut profiles = jobs.state.profiles.lock().await;
							match rx.try_recv() {
								Ok(next) => next,
								Err(_) => {
									profiles.remove(&key);
									break;
								}
							}
						}
					};
					// A job on the master profile holds the queue until it settles.
					// A job on a copy releases it as soon as the copy exists.
					let (hold, released) = tokio::sync::oneshot::channel();
					let jobs = jobs.clone();
					tokio::spawn(async move {
						let mut barrier = Some(hold);
						while jobs.run(&next.0, next.1, &mut barrier).await.is_err() {
							tokio::time::sleep(Duration::from_secs(5)).await;
						}
					});
					let _ = released.await;
				}
			});
			tx
		});
		sender.send((id, allowed)).map_err(io)
	}
	async fn run(&self, id: &str, allowed: bool, barrier: &mut Barrier) -> Reply<()> {
		let mut r = {
			let mut guard = self.lock.lock().await;
			let mut r = self.read(id)?;
			if terminal(&r) {
				return Ok(());
			}
			if r["status"] == "accepted" && allowed && r["cancel"] == false {
				r["status"] = json!("starting");
				self.write(&r)?;
				drop(guard);
				let result = self.dispatch(&r, barrier).await;
				let _guard = self.lock.lock().await;
				r = self.read(id)?;
				r["outcome"] = match result {
					Ok(v) => v,
					Err(_) if r["status"] == "dispatching" => {
						self.uncertain(id, "ACP dispatch interrupted")
					}
					Err(_) if r["cancel"] == true => json!({"status":"cancelled"}),
					Err(_) => json!({"status":"failed","error":"ACP sandbox unavailable"}),
				};
				r["status"] = json!("retiring");
				self.write(&r)?;
			} else if r["status"] != "retiring" {
				r["outcome"] = if r["status"] == "dispatching" {
					// The Pod may have outlived the Runner that watched it.
					drop(guard);
					let mut outcome = self.uncertain(id, "ACP job interrupted before settlement");
					if r["job"]["request"]["operation"] == "prompt" {
						outcome["artifacts_state"] = json!(self.artifacts_state(&r).await);
					}
					guard = self.lock.lock().await;
					r = self.read(id)?;
					outcome
				} else if r["cancel"] == true {
					json!({"status":"cancelled"})
				} else {
					json!({"status":"failed","error":"ACP sandbox unavailable"})
				};
				r["status"] = json!("retiring");
				self.write(&r)?;
				drop(guard);
			}
			r
		};
		self.state.gateways.lock().await.remove(id);
		self.retire(&r).await?;
		let _guard = self.lock.lock().await;
		let outcome = r["outcome"].take();
		let obj = r.as_object_mut().ok_or_else(unavailable)?;
		for k in ["job", "outcome", "permissions"] {
			obj.remove(k);
		}
		obj.extend(outcome.as_object().ok_or_else(unavailable)?.clone());
		r["finished_at"] = json!(now());
		self.write(&r)?;
		if self.remove_history(id).is_err() {
			tracing::warn!(
				"a settled External Agent job keeps its history until it is acknowledged"
			);
		}
		Ok(())
	}
	async fn owned(&self, r: &Value, name: &str) -> Reply<Option<Pod>> {
		let pod = self.kube.get(name).await.map_err(io)?;
		if let Some(p) = &pod
			&& p.metadata
				.annotations
				.as_ref()
				.and_then(|a| a.get("aidash/digest"))
				.map(String::as_str)
				!= r["digest"].as_str()
		{
			return Err(unavailable());
		}
		Ok(pod)
	}
	async fn retire_pod(&self, r: &Value, name: &str) -> Reply<()> {
		if let Some(p) = self.owned(r, name).await? {
			self.kube
				.delete(
					name,
					p.metadata.uid.as_deref().ok_or_else(unavailable)?,
					Duration::from_secs(20),
				)
				.await
				.map_err(io)?;
		}
		Ok(())
	}
	/// The record of a job that waits for its account sign-in.
	async fn signing_in(&self, id: &str) -> Reply<Value> {
		let r = {
			let _guard = self.lock.lock().await;
			self.read(id)?
		};
		if r["status"] != "dispatching"
			|| r["cancel"] != false
			|| r["job"]["request"]["operation"] != "authenticate"
			|| self.owned(&r, &name(&r)?).await?.is_none()
		{
			return Err(no_challenge());
		}
		Ok(r)
	}
	async fn sign_in(&self, r: &Value, action: &str, input: Vec<u8>) -> Reply<Vec<u8>> {
		let mut args = sign_in();
		args.push(action.into());
		let result = self.kube.exec(exec(r, args, input, 16384, 15)?).await;
		if matches!(&result.outcome, Outcome::Remote(s) if s.status.as_deref() != Some("Success")) {
			return Err(match exit_code(&result) {
				Some(2) => mismatch(),
				Some(3) => bad(),
				_ => no_challenge(),
			});
		}
		success(result)
	}
	async fn challenge(&self, id: &str) -> Reply<AuthChallenge> {
		let r = self.signing_in(id).await?;
		let challenge = self.sign_in(&r, "--read-challenge", vec![]).await?;
		let _guard = self.lock.lock().await;
		let current = self.read(id)?;
		if current["status"] != "dispatching" || current["cancel"] != false {
			return Err(no_challenge());
		}
		serde_json::from_slice(&challenge).map_err(|_| no_challenge())
	}
	async fn prepare(&self, r: &Value, barrier: &mut Barrier) -> Reply<()> {
		let c = &self.config["external_agent_jobs"];
		let image = r["image"].as_str().ok_or_else(unavailable)?;
		if !image.rsplit_once("@sha256:").is_some_and(|(base, d)| {
			!base.is_empty() && !base.contains(char::is_whitespace) && valid_digest(d)
		}) {
			return Err(unavailable());
		}
		let proxy = endpoint(&c["proxy_ip"], &c["proxy_port"])?;
		let mut rules = vec![rule(proxy)];
		if c.get("gateway_ip").is_some() || c.get("gateway_port").is_some() {
			rules.push(rule(endpoint(&c["gateway_ip"], &c["gateway_port"])?));
		}
		for entry in c["extra_gateways"].as_array().into_iter().flatten() {
			rules.push(rule(endpoint(&entry["ip"], &entry["port"])?))
		}
		let policy = json!({"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy","metadata":{"name":"aidash-external-agent-egress"},"spec":{"podSelector":{"matchLabels":{"aidash-external-agent":"true"}},"policyTypes":["Ingress","Egress"],"ingress":[],"egress":rules}});
		self.kube
			.apply_policy(&serde_json::from_value(policy).map_err(io)?)
			.await
			.map_err(io)?;
		let mount = Mount::of(r)?;
		let volume = if mount == Mount::Empty {
			drop(barrier.take());
			json!({"name":"profile","emptyDir":{"sizeLimit":"256Mi"}})
		} else {
			let master = self.master_claim(r).await?;
			if mount == Mount::Master {
				json!({"name":"profile","persistentVolumeClaim":{"claimName":master}})
			} else {
				self.snapshot(r, mount, &master, barrier).await?
			}
		};
		let deadline = r["job"]["timeout_seconds"]
			.as_u64()
			.filter(|n| (1..=3600).contains(n))
			.ok_or_else(unavailable)?
			+ 180;
		let pod_name = name(r)?;
		let pod = self.pod(
			r,
			&pod_name,
			deadline,
			json!({"name":"acp","command":["/bin/sleep",deadline.to_string()],
				"env":[{"name":"AIDASH_ACP_HTTPS_PROXY","value":format!("http://{proxy}")},{"name":"AIDASH_ACP_STREAM_HISTORY","value":"1"}],
				"resources":{"requests":{"cpu":"250m","memory":"256Mi"},"limits":{"cpu":"2","memory":"2Gi","ephemeral-storage":"2Gi"}},
				"volumeMounts":[{"name":"profile","mountPath":"/profile"},{"name":"work","mountPath":"/work"},{"name":"temp","mountPath":"/tmp"}]}),
			json!([volume,{"name":"work","emptyDir":{"sizeLimit":"1Gi"}},{"name":"temp","emptyDir":{"sizeLimit":"256Mi"}}]),
		)?;
		let created = self.kube.create(&pod).await.map_err(io)?;
		let uid = created.metadata.uid.ok_or_else(unavailable)?;
		// A clone is provisioned only now, so its time comes on top.
		let mut limit = Duration::from_secs(150);
		if mount == Mount::Clone {
			limit += Settings::parse(c)?.wait();
		}
		tokio::time::timeout(limit, async {
			loop {
				self.release_bound_clone(r, barrier).await?;
				let current = self.owned(r, &pod_name).await?.ok_or_else(unavailable)?;
				if current.metadata.uid.as_ref() != Some(&uid) {
					return Err(unavailable());
				}
				if current
					.status
					.and_then(|s| s.conditions)
					.is_some_and(|l| l.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
				{
					return Ok(());
				}
				tokio::time::sleep(Duration::from_millis(500)).await;
			}
		})
		.await
		.map_err(io)??;
		if mount == Mount::Clone {
			// A ready Pod has mounted the clone.
			drop(barrier.take());
		}
		Ok(())
	}
	/// The claim that holds the person's credentials for this harness.
	async fn master_claim(&self, r: &Value) -> Reply<String> {
		let profile = r["profile"]
			.as_str()
			.filter(|s| valid_digest(s))
			.ok_or_else(unavailable)?;
		let claim = master_name(profile);
		let storage = self.config["external_agent_jobs"]["storage_class"]
			.as_str()
			.filter(|s| !s.is_empty())
			.ok_or_else(unavailable)?;
		let pvc = json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":claim,"labels":{"aidash-external-agent":"true"},"annotations":{"aidash/profile":profile}},"spec":{"accessModes":["ReadWriteOncePod"],"storageClassName":storage,"resources":{"requests":{"storage":"1Gi"}}}});
		if self.kube.get_claim(&claim).await.map_err(io)?.is_none() {
			let _ = self
				.kube
				.create_claim(&serde_json::from_value(pvc).map_err(io)?)
				.await;
		}
		let observed = self
			.kube
			.get_claim(&claim)
			.await
			.map_err(io)?
			.ok_or_else(unavailable)?;
		let observed = serde_json::to_value(observed).map_err(io)?;
		if observed["metadata"]["annotations"]["aidash/profile"] != profile
			|| observed["spec"]["accessModes"] != json!(["ReadWriteOncePod"])
			|| observed["spec"]["storageClassName"] != storage
		{
			return Err(unavailable());
		}
		Ok(claim)
	}
	/// A locked-down Pod of this job. The caller supplies what differs.
	fn pod(
		&self,
		r: &Value,
		name: &str,
		deadline: u64,
		mut container: Value,
		volumes: Value,
	) -> Reply<Pod> {
		container["image"] = r["image"].clone();
		container["imagePullPolicy"] = json!("IfNotPresent");
		container["securityContext"] = json!({"runAsNonRoot":true,"runAsUser":10000,"runAsGroup":10000,"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]},"seccompProfile":{"type":"RuntimeDefault"}});
		let pod = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":name,"labels":{"aidash-sandbox":"true","aidash-external-agent":"true"},"annotations":{"aidash/digest":r["digest"]}},
 "spec":{"runtimeClassName":self.config["runtime_class"].as_str().filter(|s|!s.is_empty()).ok_or_else(unavailable)?,
 "restartPolicy":"Never","activeDeadlineSeconds":deadline,"terminationGracePeriodSeconds":5,"automountServiceAccountToken":false,"enableServiceLinks":false,"shareProcessNamespace":false,"hostNetwork":false,"hostPID":false,"hostIPC":false,"dnsPolicy":"None","dnsConfig":{"nameservers":["127.0.0.1"]},
 "nodeSelector":self.config["node_selector"],"tolerations":self.config["tolerations"],"securityContext":{"fsGroup":10000,"fsGroupChangePolicy":"OnRootMismatch"},
 "containers":[container],"volumes":volumes}});
		serde_json::from_value(pod).map_err(io)
	}
	async fn dispatch(&self, r: &Value, barrier: &mut Barrier) -> Reply<Value> {
		let id = r["operation_id"].as_str().ok_or_else(bad)?;
		let mut job = r["job"].clone();
		if r["requires_gateway"] == true {
			job["gateway"] = self
				.state
				.gateways
				.lock()
				.await
				.remove(id)
				.map(|gateway| json!(gateway))
				.ok_or_else(unavailable)?
		}
		self.prepare(r, barrier).await?;
		// A queued job keeps the image it was accepted with, so check that image.
		let probe = self
			.kube
			.exec(exec(
				r,
				vec![ACP.into(), "--capabilities".into()],
				vec![],
				16384,
				5,
			)?)
			.await;
		compatible_peer(probe)?;
		for m in manifest(r, "files")? {
			let path = self.root.join(format!("{id}.inputs/{}", m.id));
			let file = tokio::fs::File::from_std(verified(&path, &m)?);
			success(
				self.kube
					.exec_stream(
						exec(r, file_command("stage", Some(&m)), vec![], 4096, 90)?,
						Box::new(file),
					)
					.await,
			)?;
		}
		let timeout = job["timeout_seconds"].as_u64().ok_or_else(bad)? + 15;
		let is_prompt = job["request"]["operation"] == "prompt";
		let streams = is_prompt || job["request"]["operation"] == "recover_history";
		let (command, payload) = if job["request"]["operation"] == "authenticate" {
			(sign_in(), json!({"job":job}))
		} else {
			(
				vec![
					ACP.into(),
					"/opt/aidash/adapters/node_modules/.bin".into(),
					"/profile".into(),
					"/work".into(),
				],
				job,
			)
		};
		let history = streams.then(|| self.stream_history(id)).transpose()?;
		let mut stdin_bytes = serde_json::to_vec(&payload).map_err(io)?;
		if is_prompt {
			stdin_bytes.push(b'\n');
		}
		let req = exec(r, command, stdin_bytes, 8 << 20, timeout)?;
		{
			let _guard = self.lock.lock().await;
			let mut current = self.read(id)?;
			if current["cancel"] == true {
				return Ok(json!({"status":"cancelled"}));
			}
			current["status"] = json!("dispatching");
			self.write(&current)?;
		}
		let execution = if let Some(history) = history {
			let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
			if is_prompt {
				self.state
					.permission_senders
					.lock()
					.await
					.insert(id.to_owned(), tx);
			} else {
				// Without a sender the transport ends the job's input at once.
				drop(tx);
			}
			let jobs_ref = self.clone();
			let op_id = id.to_owned();
			let handle = tokio::runtime::Handle::current();
			let on_line: Arc<dyn Fn(Vec<u8>) -> bool + Send + Sync> =
				Arc::new(move |line: Vec<u8>| {
					// The final reply repeats the history, so only it counts as output.
					if history.keep(&line) {
						return false;
					}
					if let Some(mut frame) = permission_frame(&line) {
						let jobs = jobs_ref.clone();
						let op = op_id.clone();
						handle.spawn(async move {
							let _guard = jobs.lock.lock().await;
							let Ok(mut current) = jobs.read(&op) else {
								return;
							};
							let entries = current.as_object_mut().and_then(|o| {
								o.entry("permissions")
									.or_insert_with(|| Value::Array(vec![]))
									.as_array_mut()
							});
							let Some(entries) = entries else {
								return;
							};
							if entries.len() >= 256
								|| entries.iter().any(|e| e["id"] == frame["id"])
							{
								return;
							}
							frame["state"] = json!("pending");
							frame["raised_at"] = json!(now());
							entries.push(frame);
							let _ = jobs.write(&current);
						});
					}
					true
				});
			let exec_res = self.kube.exec_interactive(req, on_line, rx).await;
			self.state.permission_senders.lock().await.remove(id);
			{
				let _guard = self.lock.lock().await;
				if let Ok(mut current) = self.read(id)
					&& let Some(entries) =
						current.get_mut("permissions").and_then(Value::as_array_mut)
				{
					let mut changed = false;
					for entry in entries.iter_mut() {
						if entry["state"] == "pending" {
							entry["state"] = json!("closed");
							changed = true;
						}
					}
					if changed {
						let _ = self.write(&current);
					}
				}
			}
			exec_res
		} else {
			self.kube.exec(req).await
		};
		let exit = exit_code(&execution);
		let reply = success(execution)
			.ok()
			.and_then(|raw| parse_final_reply(&raw));
		let answered = reply
			.as_ref()
			.is_some_and(|reply| reply["status"] == "stopped" && reply["reason"] != "cancelled");
		let mut outcome = match reply {
			Some(reply) => json!({"status":"completed","reply":reply}),
			None => self.uncertain(id, "ACP dispatch interrupted"),
		};
		if let Some(exit) = exit {
			outcome["exit_code"] = json!(exit);
		}
		if answered {
			outcome["artifacts_state"] = match self.collect(r, id).await {
				Ok(v) if !v.is_empty() => {
					outcome["artifacts"] = json!(v);
					json!("collected")
				}
				Ok(_) => json!("absent"),
				Err(_) => {
					outcome["artifacts_error"] = json!("External Agent artifact collection failed");
					json!("not_collected")
				}
			};
		} else if is_prompt {
			outcome["artifacts_state"] = json!(self.artifacts_state(r).await);
		}
		Ok(outcome)
	}
	/// What a turn that did not end normally left in `/work`. Its files are not
	/// taken, but a person who settles the turn learns whether there were any.
	async fn artifacts_state(&self, r: &Value) -> &'static str {
		match self.changed_files(r).await {
			Ok(files) if files.is_empty() => "absent",
			_ => "not_collected",
		}
	}
	/// The files the job made or changed.
	async fn changed_files(&self, r: &Value) -> Reply<Vec<Material>> {
		let bytes = success(
			self.kube
				.exec(exec(
					r,
					file_command("manifest", None),
					vec![],
					2 << 20,
					90,
				)?)
				.await,
		)?;
		let observed: Manifest = serde_json::from_slice(&bytes).map_err(io)?;
		let inputs = manifest(r, "files")?;
		Ok(observed
			.files()
			.iter()
			.filter(|m| {
				!inputs
					.iter()
					.any(|i| i.path == m.path && i.digest == m.digest)
			})
			.cloned()
			.collect())
	}
	async fn collect(&self, r: &Value, id: &str) -> Reply<Vec<Material>> {
		let dir = self.root.join(format!("{id}.artifacts"));
		let mut artifacts = vec![];
		for m in self.changed_files(r).await? {
			journal::mkdir(&dir).map_err(unwritten)?;
			let bytes = success(
				self.kube
					.exec(exec(
						r,
						file_command("fetch", Some(&m)),
						vec![],
						m.size as usize,
						90,
					)?)
					.await,
			)?;
			if bytes.len() as u64 != m.size || hex::encode(Sha256::digest(&bytes)) != m.digest {
				return Err(unavailable());
			}
			let mut f = File::options()
				.mode(0o600)
				.create_new(true)
				.write(true)
				.open(dir.join(m.id.to_string()))
				.map_err(unwritten)?;
			f.write_all(&bytes)
				.and_then(|_| f.sync_all())
				.map_err(unwritten)?;
			File::open(&dir)
				.and_then(|d| d.sync_all())
				.map_err(unwritten)?;
			artifacts.push(m);
		}
		Ok(artifacts)
	}
}
fn compatible_peer(result: crate::kube_transport::Execution) -> Reply<()> {
	let peer: aidash_runner_protocol::version::AcpManifest =
		serde_json::from_slice(&success(result)?).map_err(io)?;
	if peer.protocol_version.0.major != 1
		|| !["account_sign_in", "job_files", "acp_process"]
			.iter()
			.all(|k| peer.capabilities.contains(*k))
	{
		return Err(unavailable());
	}
	Ok(())
}
fn sign_in() -> Vec<String> {
	vec![ACP.into(), "account-sign-in".into()]
}
fn file_command(action: &str, m: Option<&Material>) -> Vec<String> {
	let mut args = vec![ACP.into(), "files".into(), action.into()];
	if let Some(m) = m {
		args.extend([m.path.clone(), m.size.to_string(), m.digest.clone()])
	}
	args
}
fn endpoint(ip: &Value, port: &Value) -> Reply<std::net::SocketAddr> {
	let ip = ip
		.as_str()
		.ok_or_else(unavailable)?
		.parse::<std::net::IpAddr>()
		.map_err(io)?;
	let port = port
		.as_u64()
		.filter(|v| (1..=65535).contains(v))
		.ok_or_else(unavailable)?;
	if ip.is_loopback()
		|| ip.is_unspecified()
		|| ip.is_multicast()
		|| match ip {
			std::net::IpAddr::V4(a) => a.is_link_local(),
			std::net::IpAddr::V6(a) => a.is_unicast_link_local(),
		} {
		return Err(unavailable());
	}
	Ok(std::net::SocketAddr::new(ip, port as u16))
}
fn rule(addr: std::net::SocketAddr) -> Value {
	json!({"to":[{"ipBlock":{"cidr":format!("{}/{}",addr.ip(),if addr.is_ipv4(){32}else{128})}}],"ports":[{"protocol":"TCP","port":addr.port()}]})
}
fn name(r: &Value) -> Reply<String> {
	Ok(format!(
		"acp-job-{}",
		uuid(r["operation_id"].as_str().ok_or_else(bad)?)?
	))
}
fn exec(r: &Value, command: Vec<String>, input: Vec<u8>, cap: usize, secs: u64) -> Reply<Exec> {
	Ok(Exec {
		pod: name(r)?,
		container: "acp".into(),
		command,
		input,
		cap,
		deadline: Duration::from_secs(secs),
	})
}
/// The exit code of a process whose end was observed.
fn exit_code(result: &crate::kube_transport::Execution) -> Option<i64> {
	let Outcome::Remote(status) = &result.outcome else {
		return None;
	};
	if status.status.as_deref() == Some("Success") {
		return Some(0);
	}
	status
		.details
		.as_ref()?
		.causes
		.as_ref()?
		.iter()
		.find(|cause| cause.reason.as_deref() == Some("ExitCode"))?
		.message
		.as_deref()?
		.parse()
		.ok()
}
/// One person's credentials for one harness.
fn profile_of(request: &JobRequest) -> String {
	digest(&json!([request.profile_id, request.job.harness]))
}
fn master_name(profile: &str) -> String {
	format!("acp-profile-{}", &profile[..48])
}
fn success(result: crate::kube_transport::Execution) -> Reply<Vec<u8>> {
	if !result.stdout.truncated
		&& matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
	{
		Ok(result.stdout.data)
	} else {
		Err(unavailable())
	}
}
