//! Trusted ACP Pod lifecycle management (ADR 0279).
//!
//! The Runner creates, watches, force-stops, and records billing finalizer
//! receipts for gVisor-isolated ACP Pods. Every ACP Pod mounts five bounded
//! Pod-local `emptyDir` volumes (`/profile`, `/session`, `/work`, `/context`,
//! `/tmp`) and runs `aidash-acp control` directly against Aidash's internal ACP
//! control API using a short-lived, single-Operation bearer token. No PVCs, CSI
//! VolumeSnapshots, snapshotter Pods, or `kubectl exec` control streams are
//! used.

use crate::{
	Controller, ExternalAgentControl, Reply, absent, allocation, bad, conflict, journal, now,
	refusal, refusal::unwritten, unavailable,
};
use aidash_runner_protocol::{
	ExecutionPodErrorCode as Code,
	canonical::canonical_json,
	job::{
		Acknowledged, AcpControl, AuthCallback, AuthChallenge, Call, Chunk, Delivered, Gateway,
		InputData, JobCapabilities, JobHealth, JobRequest, JobResponse, PermissionAnswer,
		ProfileMode, Received, SnapshotStrategy,
	},
};
use axum::http::StatusCode;
use k8s_openapi::api::core::v1::Pod;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;

mod snapshot;
use snapshot::{Barrier, LABEL, OPERATION, Settings};

type ProfileQueue = tokio::sync::mpsc::UnboundedSender<(String, bool)>;

#[derive(Default)]
pub(crate) struct State {
	profiles: Mutex<HashMap<String, ProfileQueue>>,
	gateways: Mutex<HashMap<String, Gateway>>,
	controls: Mutex<HashMap<String, AcpControl>>,
}

#[derive(Clone)]
struct Jobs {
	controller: Controller,
	root: PathBuf,
	lock: Arc<Mutex<()>>,
	state: Arc<State>,
}

const ACP: &str = "/usr/local/bin/aidash-acp";
/// How long a Pod that is told to stop may take to end its turn, send its last
/// records and save `/session` and `/work`.
const TERMINATION_GRACE_SECONDS: u64 = 60;
fn missing() -> crate::Failure {
	absent("unknown External Agent job")
}

fn mismatch() -> crate::Failure {
	conflict("The External Agent job does not match this request")
}

fn direct_control_only() -> crate::Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::OperationConflict,
		"ACP control flows run directly between aidash-acp and Aidash's internal control API (ADR 0279)",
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
		"awaiting_control",
	] {
		if let Some(x) = r.get(k) {
			v[k] = x.clone();
		}
	}
	serde_json::from_value(v).map_err(io)
}

fn digest(v: &Value) -> String {
	hex::encode(Sha256::digest(canonical_json(v, true)))
}

fn valid_digest(s: &str) -> bool {
	s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Advertise ADR 0279 capabilities: externalized profile/session storage,
/// direct internal ACP control API, and unrestricted concurrency for Gateway
/// and verified snapshot harnesses.
fn capabilities(
	snapshot_strategy: SnapshotStrategy,
	snapshot_harnesses: Vec<String>,
) -> JobCapabilities {
	JobCapabilities {
		profile_modes: vec![
			ProfileMode::MasterSerialized,
			ProfileMode::EphemeralSnapshot,
		],
		snapshot_strategy,
		structured_failures: true,
		credential_generation: true,
		gateway_ephemeral_profile: true,
		direct_control: true,
		snapshot_harnesses,
	}
}

fn validate_control(control: &AcpControl) -> Reply<()> {
	let uri = control.url.parse::<axum::http::Uri>().map_err(|_| bad())?;
	if !matches!(uri.scheme_str(), Some("https" | "http"))
		|| uri.host().is_none()
		|| uri.authority().is_none_or(|a| a.as_str().contains('@'))
		|| uri.port_u16() == Some(0)
		|| control.url.len() > 2048
		|| control.url.contains('#')
		|| control.token.is_empty()
		|| control.token.len() > 4096
		|| control.token.chars().any(char::is_control)
	{
		return Err(bad());
	}
	if let Some(port) = control.egress_port
		&& port == 0
	{
		return Err(bad());
	}
	if let Some(ip) = &control.egress_ip {
		let _ = ip.parse::<std::net::IpAddr>().map_err(|_| bad())?;
	}
	Ok(())
}

fn needs_control(r: &Value, config: &Value) -> bool {
	if !r["control_url"].is_null() {
		return true;
	}
	Settings::parse(config)
		.ok()
		.is_some_and(|settings| settings.control_endpoint().is_some())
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
		|| (matches!(job.request, Call::Authenticate {})
			&& request.profile_mode == Some(ProfileMode::EphemeralSnapshot))
	{
		return Err(bad());
	}
	if let Some(tenant) = &request.tenant
		&& (tenant.is_empty() || tenant.len() > 255 || tenant.chars().any(char::is_control))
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
	if let Some(control) = &request.control {
		validate_control(control)?;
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
	if !matches!(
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
			controller: self.clone(),
			root: self.root.join("external-agent-jobs"),
			lock: self.external_lock.clone(),
			state: self.external_state.clone(),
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
			tracing::error!("orphaned External Agent Pods may remain");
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
		for mut r in records {
			if !terminal(&r) {
				if r["status"] == "accepted"
					&& r["cancel"] == false
					&& needs_control(&r, &self.config["external_agent_jobs"])
					&& let Some(id) = r["operation_id"].as_str()
					&& !self.external_state.controls.lock().await.contains_key(id)
				{
					r["awaiting_control"] = json!(true);
					jobs.write(&r)?;
					continue;
				}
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
		let settings = Settings::parse(&jobs.controller.config["external_agent_jobs"])?;
		Ok(JobHealth {
			protocol: "aidash-external-agent-jobs/1".into(),
			verified: self.admitted(),
			sign_in: true,
			capabilities: Some(capabilities(
				settings.strategy(),
				settings.snapshot_harnesses(),
			)),
		})
	}

	async fn submit_job(&self, request: JobRequest) -> Reply<JobResponse> {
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
		let _guard = jobs.lock.lock().await;
		public(&jobs.read(&job.to_string())?)
	}

	async fn attach_control(&self, job: Uuid, control: AcpControl) -> Reply<JobResponse> {
		self.served_jobs()?
			.attach_control(&job.to_string(), control)
			.await
	}

	async fn auth_challenge(&self, _job: Uuid) -> Reply<AuthChallenge> {
		let _ = self.served_jobs()?;
		Err(direct_control_only())
	}

	async fn deliver_callback(&self, _job: Uuid, callback: AuthCallback) -> Reply<Delivered> {
		if !(1..=8192).contains(&callback.callback_url.len()) {
			return Err(bad());
		}
		let _ = self.served_jobs()?;
		Err(direct_control_only())
	}

	async fn answer_permission(
		&self,
		_job: Uuid,
		permission: &str,
		answer: PermissionAnswer,
	) -> Reply<JobResponse> {
		if !valid_permission_id(permission)
			|| !matches!(answer.answer.as_str(), "allow_once" | "reject_once")
		{
			return Err(bad());
		}
		let _ = self.served_jobs()?;
		Err(direct_control_only())
	}

	async fn stage_input(
		&self,
		_job: Uuid,
		_file: Uuid,
		_offset: u64,
		_input: InputData,
	) -> Reply<Received> {
		let _ = self.served_jobs()?;
		Err(direct_control_only())
	}

	async fn artifact(&self, _job: Uuid, _file: Uuid, _offset: u64) -> Reply<Chunk> {
		let _ = self.served_jobs()?;
		Err(direct_control_only())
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
		let config = &self.controller.config["external_agent_jobs"];
		validate(&request, config)?;
		let id = request.operation_id.to_string();
		let mode = self.choose_mode(&request)?;
		// Transient credentials (gateway headers and single-Operation control
		// bearer tokens) never reach the durable Runner journal.
		let gateway = request.job.gateway.take();
		let control = request.control.take();
		let mut identity = json!(request);
		identity["requires_gateway"] = json!(gateway.is_some());
		identity["has_control"] = json!(control.is_some());
		if let Some(ctrl) = &control {
			identity["control_url"] = json!(ctrl.url);
		}
		let identity = digest(&identity);
		let _guard = self.lock.lock().await;
		match self.read(&id) {
			Ok(r) => {
				if !r["digest"].is_null() && r["digest"] != identity {
					return Err(mismatch());
				}
				if matches!(r["status"].as_str(), Some("accepted" | "starting")) {
					if let Some(g) = gateway {
						self.state
							.gateways
							.lock()
							.await
							.entry(id.clone())
							.or_insert(g);
					}
					if let Some(c) = control {
						self.state.controls.lock().await.entry(id).or_insert(c);
					}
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
		let mut r = json!({
			"operation_id": id,
			"profile": profile,
			"digest": identity,
			"job": request.job,
			"image": config["image"],
			"cancel": false,
			"accepted_at": now(),
			"status": "accepted",
			"effective_profile_mode": mode,
		});
		if let Some(tenant) = &request.tenant {
			r["tenant"] = json!(tenant);
		}
		if gateway.is_some() {
			r["requires_gateway"] = json!(true);
		}
		if let Some(ctrl) = &control {
			r["control_url"] = json!(ctrl.url);
		}
		if let Some(generation) = request.credential_generation {
			r["credential_generation"] = json!(generation);
		}
		self.write(&r)?;
		if let Some(g) = gateway {
			self.state.gateways.lock().await.insert(id.clone(), g);
		}
		if let Some(c) = control {
			self.state.controls.lock().await.insert(id, c);
		}
		self.launch(&r, true).await?;
		public(&r)
	}

	async fn attach_control(&self, id: &str, control: AcpControl) -> Reply<JobResponse> {
		validate_control(&control)?;
		let _guard = self.lock.lock().await;
		let mut r = self.read(id)?;
		if r["status"] != "accepted" || r["cancel"] == true {
			return public(&r);
		}
		if !self.controller.admitted() {
			return Err(unavailable());
		}
		if let Some(expected_url) = r["control_url"].as_str()
			&& expected_url != control.url
		{
			return Err(mismatch());
		}
		r["control_url"] = json!(control.url);
		if let Some(obj) = r.as_object_mut() {
			obj.remove("awaiting_control");
		}
		self.write(&r)?;
		self.state
			.controls
			.lock()
			.await
			.insert(id.to_owned(), control);
		self.launch(&r, true).await?;
		public(&r)
	}

	async fn cancel(&self, id: &str) -> Reply<JobResponse> {
		let _guard = self.lock.lock().await;
		let mut r = match self.read(id) {
			Err(e) if *e.code() == Code::OperationNotFound => {
				let r = json!({
					"operation_id": id,
					"digest": null,
					"status": "cancelled",
					"cancel": true,
					"unknown": true,
					"finished_at": now(),
				});
				self.write(&r)?;
				return public(&r);
			}
			other => other?,
		};
		if terminal(&r) {
			return public(&r);
		}
		r["cancel"] = json!(true);
		if r["status"] == "accepted" {
			r["status"] = json!("cancelled");
			r["finished_at"] = json!(now());
			r.as_object_mut().ok_or_else(unavailable)?.remove("job");
			self.state.gateways.lock().await.remove(id);
			self.state.controls.lock().await.remove(id);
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
		self.write(&r)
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
					// `MasterSerialized` jobs hold the barrier until they settle;
					// `EphemeralSnapshot` jobs drop it immediately and run in parallel.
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
			let guard = self.lock.lock().await;
			let mut r = self.read(id)?;
			if terminal(&r) {
				drop(barrier.take());
				return Ok(());
			}
			if r["effective_profile_mode"] == json!(ProfileMode::EphemeralSnapshot) {
				drop(barrier.take());
			}
			if r["status"] == "accepted" && allowed && r["cancel"] == false {
				if needs_control(&r, &self.controller.config["external_agent_jobs"])
					&& !self.state.controls.lock().await.contains_key(id)
				{
					r["awaiting_control"] = json!(true);
					self.write(&r)?;
					drop(guard);
					drop(barrier.take());
					return Ok(());
				}
				r["status"] = json!("starting");
				self.write(&r)?;
				drop(guard);
				let result = self.dispatch(&r).await;
				let _guard = self.lock.lock().await;
				r = self.read(id)?;
				r["outcome"] = match result {
					Ok(v) => v,
					Err(_) if r["cancel"] == true => json!({"status": "cancelled"}),
					Err(_) if r["status"] == "dispatching" => {
						json!({"status": "uncertain", "error": "ACP Pod watch interrupted"})
					}
					Err(_) => json!({"status": "failed", "error": "ACP sandbox unavailable"}),
				};
				r["status"] = json!("retiring");
				self.write(&r)?;
			} else if r["status"] != "retiring" {
				r["outcome"] = if r["status"] == "dispatching" {
					json!({"status": "uncertain", "error": "ACP Pod interrupted before settlement"})
				} else if r["cancel"] == true {
					json!({"status": "cancelled"})
				} else {
					json!({"status": "failed", "error": "ACP sandbox unavailable"})
				};
				r["status"] = json!("retiring");
				self.write(&r)?;
				drop(guard);
			}
			r
		};
		self.state.gateways.lock().await.remove(id);
		self.state.controls.lock().await.remove(id);
		self.retire(&r).await?;
		let _guard = self.lock.lock().await;
		let outcome = r["outcome"].take();
		let obj = r.as_object_mut().ok_or_else(unavailable)?;
		for k in ["job", "outcome"] {
			obj.remove(k);
		}
		obj.extend(outcome.as_object().ok_or_else(unavailable)?.clone());
		r["finished_at"] = json!(now());
		self.write(&r)?;
		drop(barrier.take());
		Ok(())
	}

	async fn owned(&self, r: &Value, pod_name: &str) -> Reply<Option<Pod>> {
		let pod = self.controller.kube.get(pod_name).await.map_err(io)?;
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

	async fn apply_network_policy(&self, control: Option<&AcpControl>) -> Reply<()> {
		let c = &self.controller.config["external_agent_jobs"];
		let proxy = endpoint(&c["proxy_ip"], &c["proxy_port"])?;
		let mut rules = vec![rule(proxy)];
		if c.get("gateway_ip").is_some() || c.get("gateway_port").is_some() {
			rules.push(rule(endpoint(&c["gateway_ip"], &c["gateway_port"])?));
		}
		for entry in c["extra_gateways"].as_array().into_iter().flatten() {
			rules.push(rule(endpoint(&entry["ip"], &entry["port"])?));
		}
		if let Some(addr) = control_egress_addr(control, c)? {
			rules.push(rule(addr));
		} else {
			rules.extend(control_service_egress_rules(
				control,
				c,
				self.controller.config["namespace"].as_str(),
			)?);
		}
		let policy = json!({
			"apiVersion": "networking.k8s.io/v1",
			"kind": "NetworkPolicy",
			"metadata": {"name": "aidash-external-agent-egress"},
			"spec": {
				"podSelector": {"matchLabels": {"aidash-external-agent": "true"}},
				"policyTypes": ["Ingress", "Egress"],
				"ingress": [],
				"egress": rules,
			}
		});
		self.controller
			.kube
			.apply_policy(&serde_json::from_value(policy).map_err(io)?)
			.await
			.map_err(io)
	}

	/// Shared startup/staging (300 s) + finish grace (120 s) + Kubernetes
	/// termination slack (30 s) added to `timeout_seconds` for Pod
	/// `activeDeadlineSeconds` and Runner dispatch waits (ADR 0279).
	const POD_DEADLINE_MARGIN_SECONDS: u64 = 450;

	fn build_pod(&self, r: &Value, control: Option<&AcpControl>) -> Reply<Pod> {
		let c = &self.controller.config["external_agent_jobs"];
		let image = r["image"].as_str().ok_or_else(unavailable)?;
		if !image.rsplit_once("@sha256:").is_some_and(|(base, d)| {
			!base.is_empty() && !base.contains(char::is_whitespace) && valid_digest(d)
		}) {
			return Err(unavailable());
		}
		let proxy = endpoint(&c["proxy_ip"], &c["proxy_port"])?;
		let timeout = r["job"]["timeout_seconds"]
			.as_u64()
			.filter(|n| (1..=3600).contains(n))
			.ok_or_else(unavailable)?;
		let deadline = timeout + Self::POD_DEADLINE_MARGIN_SECONDS;
		let pod_name = name(r)?;
		let op_id = Uuid::parse_str(r["operation_id"].as_str().ok_or_else(bad)?).map_err(io)?;
		let settings = Settings::parse(c)?;
		let control_url = control
			.map(|ctrl| ctrl.url.clone())
			.or_else(|| r["control_url"].as_str().map(str::to_owned))
			.or_else(|| {
				settings.control_endpoint().map(|base| {
					format!(
						"{}/internal/acp/v1/jobs/{op_id}",
						base.trim_end_matches('/')
					)
				})
			});

		let mut env = vec![
			json!({"name": "AIDASH_ACP_HTTPS_PROXY", "value": format!("http://{proxy}")}),
			json!({"name": "AIDASH_ACP_SESSION_DIR", "value": "/session"}),
		];
		if let Some(url) = control_url {
			env.push(json!({"name": "AIDASH_ACP_CONTROL_URL", "value": url}));
		}
		if let Some(ctrl) = control {
			env.push(json!({"name": "AIDASH_ACP_CONTROL_TOKEN", "value": ctrl.token}));
		}

		// Five bounded Pod-local emptyDir mounts only; zero PVCs (ADR 0279).
		// `/profile` holds up to 128 MiB of profile files plus up to 256 MiB
		// of restored HOME-based session trees and runtime writes. `/context`
		// holds up to 512 MiB of imported files plus the staged Skills and
		// Agent Plugins (ADR 0291).
		let volumes = json!([
			{"name": "profile", "emptyDir": {"sizeLimit": "512Mi"}},
			{"name": "session", "emptyDir": {"sizeLimit": "512Mi"}},
			{"name": "work", "emptyDir": {"sizeLimit": "1Gi"}},
			{"name": "context", "emptyDir": {"sizeLimit": "640Mi"}},
			{"name": "temp", "emptyDir": {"sizeLimit": "256Mi"}},
		]);
		let container = json!({
			"name": "acp",
			"image": image,
			"imagePullPolicy": "IfNotPresent",
			"command": [ACP, "control"],
			"env": env,
			"resources": {
				"requests": {"cpu": "250m", "memory": "256Mi"},
				"limits": {"cpu": "2", "memory": "2Gi", "ephemeral-storage": "2944Mi"},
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
				{"name": "profile", "mountPath": "/profile"},
				{"name": "session", "mountPath": "/session"},
				{"name": "work", "mountPath": "/work"},
				{"name": "context", "mountPath": "/context"},
				{"name": "temp", "mountPath": "/tmp"},
			],
		});
		let runtime_class = self.controller.config["runtime_class"]
			.as_str()
			.filter(|s| !s.is_empty())
			.ok_or_else(unavailable)?;
		let pod_json = json!({
			"apiVersion": "v1",
			"kind": "Pod",
			"metadata": {
				"name": pod_name,
				"labels": {
					"aidash-sandbox": "true",
					"aidash-external-agent": "true",
					LABEL: "true",
				},
				"annotations": {
					OPERATION: op_id.to_string(),
				},
			},
			"spec": {
				"runtimeClassName": runtime_class,
				"restartPolicy": "Never",
				"activeDeadlineSeconds": deadline,
				"terminationGracePeriodSeconds": TERMINATION_GRACE_SECONDS,
				"automountServiceAccountToken": false,
				"enableServiceLinks": false,
				"shareProcessNamespace": false,
				"hostNetwork": false,
				"hostPID": false,
				"hostIPC": false,
				"dnsPolicy": "ClusterFirst",
				"nodeSelector": self.controller.config["node_selector"],
				"tolerations": self.controller.config["tolerations"],
				"securityContext": {
					"fsGroup": 10000,
					"fsGroupChangePolicy": "OnRootMismatch",
				},
				"containers": [container],
				"volumes": volumes,
			}
		});
		let mut pod: Pod = serde_json::from_value(pod_json).map_err(io)?;
		// Attach the `aidash.dev/allocation-receipt` finalizer and billing origin
		// annotations from creation so billing receipts survive DB outages (ADR 0278/0279).
		let billing_tenant = r["tenant"]
			.as_str()
			.filter(|s| !s.is_empty())
			.ok_or_else(bad)?
			.to_owned();
		allocation::Origin {
			tenant: billing_tenant,
			digest: r["digest"].as_str().ok_or_else(unavailable)?.to_owned(),
		}
		.mark(op_id, &mut pod);
		Ok(pod)
	}

	async fn dispatch(&self, r: &Value) -> Reply<Value> {
		let id = r["operation_id"].as_str().ok_or_else(bad)?;
		let control = self.state.controls.lock().await.remove(id);
		let _gateway = self.state.gateways.lock().await.remove(id);
		self.apply_network_policy(control.as_ref()).await?;

		let pod = self.build_pod(r, control.as_ref())?;
		let pod_name = name(r)?;
		{
			let _guard = self.lock.lock().await;
			let mut current = self.read(id)?;
			if current["cancel"] == true {
				return Ok(json!({"status": "cancelled"}));
			}
			current["status"] = json!("dispatching");
			self.write(&current)?;
		}
		let created = self.controller.kube.create(&pod).await.map_err(io)?;
		let uid = created.metadata.uid.clone().ok_or_else(unavailable)?;
		let _ = self.controller.register_allocation(&created).await;

		let timeout =
			r["job"]["timeout_seconds"].as_u64().unwrap_or(60) + Self::POD_DEADLINE_MARGIN_SECONDS;
		let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
		loop {
			{
				let _guard = self.lock.lock().await;
				if self.read(id).is_ok_and(|cur| cur["cancel"] == true) {
					return Ok(json!({"status": "cancelled"}));
				}
			}
			let current = self.owned(r, &pod_name).await?;
			match current {
				None => {
					return Ok(json!({
						"status": "uncertain",
						"error": "ACP Pod disappeared before completion",
					}));
				}
				Some(p) if p.metadata.uid.as_deref() != Some(uid.as_str()) => {
					return Err(unavailable());
				}
				Some(p) => {
					let phase = p.status.as_ref().and_then(|s| s.phase.as_deref());
					let exit = terminated_exit_code(&p);
					match phase {
						Some("Succeeded") => {
							return Ok(json!({
								"status": "completed",
								"exit_code": exit.unwrap_or(0),
							}));
						}
						Some("Failed") => {
							let mut out = json!({
								"status": "uncertain",
								"error": "ACP Pod exited with failure",
							});
							if let Some(code) = exit {
								out["exit_code"] = json!(code);
							}
							return Ok(out);
						}
						_ => {}
					}
				}
			}
			if tokio::time::Instant::now() >= deadline {
				return Ok(json!({
					"status": "uncertain",
					"error": "ACP Pod exceeded deadline",
				}));
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	}
}

fn terminated_exit_code(pod: &Pod) -> Option<i64> {
	pod.status
		.as_ref()?
		.container_statuses
		.as_ref()?
		.iter()
		.find(|c| c.name == "acp")
		.and_then(|c| c.state.as_ref())
		.and_then(|s| s.terminated.as_ref())
		.map(|t| i64::from(t.exit_code))
}

fn control_egress_addr(
	control: Option<&AcpControl>,
	config: &Value,
) -> Reply<Option<std::net::SocketAddr>> {
	if let Some(ctrl) = control {
		if let (Some(ip), Some(port)) = (&ctrl.egress_ip, ctrl.egress_port) {
			return Ok(Some(endpoint(&json!(ip), &json!(port))?));
		}
		if let Ok(uri) = ctrl.url.parse::<axum::http::Uri>()
			&& let Some(host) = uri.host()
			&& let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
		{
			let port = uri.port_u16().unwrap_or_else(|| {
				if uri.scheme_str() == Some("https") {
					443
				} else {
					80
				}
			});
			if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() {
				return Ok(Some(std::net::SocketAddr::new(ip, port)));
			}
		}
	}
	if config.get("control_ip").is_some() || config.get("control_port").is_some() {
		return Ok(Some(endpoint(
			&config["control_ip"],
			&config["control_port"],
		)?));
	}
	if let Some(url) = config["control_endpoint"].as_str()
		&& let Ok(uri) = url.parse::<axum::http::Uri>()
		&& let Some(host) = uri.host()
		&& let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
	{
		let port = uri.port_u16().unwrap_or_else(|| {
			if uri.scheme_str() == Some("https") {
				443
			} else {
				80
			}
		});
		if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() {
			return Ok(Some(std::net::SocketAddr::new(ip, port)));
		}
	}
	Ok(None)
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
	json!({
		"to": [{"ipBlock": {"cidr": format!("{}/{}", addr.ip(), if addr.is_ipv4() { 32 } else { 128 })}}],
		"ports": [{"protocol": "TCP", "port": addr.port()}],
	})
}

/// When the control endpoint is a Kubernetes Service hostname instead of a
/// literal IP, permit scoped DNS resolution plus TCP egress to the configured
/// backend Service Pods (ADR 0279). Fails closed if the backend selector cannot
/// be determined.
fn control_service_egress_rules(
	control: Option<&AcpControl>,
	config: &Value,
	fallback_namespace: Option<&str>,
) -> Reply<Vec<Value>> {
	let raw_url = control
		.map(|ctrl| ctrl.url.as_str())
		.or_else(|| config["control_endpoint"].as_str())
		.filter(|s| !s.trim().is_empty());
	let Some(raw_url) = raw_url else {
		return Ok(Vec::new());
	};
	let uri = raw_url.parse::<axum::http::Uri>().map_err(io)?;
	let Some(host) = uri.host() else {
		return Err(unavailable());
	};
	let port = uri.port_u16().unwrap_or_else(|| {
		if uri.scheme_str() == Some("https") {
			443
		} else {
			80
		}
	});
	let host_trimmed = host.trim_matches(['[', ']']);
	if host_trimmed.is_empty() || host_trimmed.eq_ignore_ascii_case("localhost") || port == 0 {
		return Err(unavailable());
	}
	let namespace = config["control_namespace"]
		.as_str()
		.filter(|ns| !ns.trim().is_empty())
		.or_else(|| {
			// Parse `<service>.<namespace>.svc...` Kubernetes DNS names.
			let mut parts = host_trimmed.split('.');
			let _svc = parts.next()?;
			let ns = parts.next()?;
			let svc_kw = parts.next()?;
			(svc_kw == "svc" && !ns.is_empty()).then_some(ns)
		})
		.or_else(|| fallback_namespace.filter(|ns| !ns.trim().is_empty()))
		.ok_or_else(unavailable)?;
	let Some(selector) = config["control_selector"]
		.as_object()
		.filter(|m| !m.is_empty())
	else {
		tracing::error!(
			host = host_trimmed,
			"ACP control Service DNS egress requires external_agent_jobs.control_selector"
		);
		return Err(unavailable());
	};
	Ok(vec![
		json!({
			"to": [{
				"namespaceSelector": {
					"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}
				},
				"podSelector": {
					"matchLabels": {"k8s-app": "kube-dns"}
				},
			}],
			"ports": [
				{"protocol": "UDP", "port": 53},
				{"protocol": "TCP", "port": 53},
			],
		}),
		json!({
			"to": [{
				"namespaceSelector": {
					"matchLabels": {"kubernetes.io/metadata.name": namespace}
				},
				"podSelector": {
					"matchLabels": selector
				},
			}],
			"ports": [{"protocol": "TCP", "port": port}],
		}),
	])
}

fn name(r: &Value) -> Reply<String> {
	Ok(format!(
		"acp-job-{}",
		uuid(r["operation_id"].as_str().ok_or_else(bad)?)?
	))
}

/// One person's credentials for one harness.
fn profile_of(request: &JobRequest) -> String {
	digest(&json!([request.profile_id, request.job.harness]))
}
