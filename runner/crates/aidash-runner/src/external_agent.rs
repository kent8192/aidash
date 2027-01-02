//! Short-lived sign-in and renewal Pods. Turns use the Run’s Execution Pod.

use crate::{
	Controller, ExternalAgentControl, Reply, absent, allocation, bad, conflict, journal, now,
	refusal, refusal::unwritten, unavailable,
};
use aidash_runner_protocol::{
	ExecutionPodErrorCode as Code,
	canonical::canonical_json,
	job::{
		Acknowledged, AcpControl, AuthCallback, AuthChallenge, Call, Chunk, Delivered, Gateway,
		InputData, Job, JobCapabilities, JobHealth, JobRequest, JobResponse, PermissionAnswer,
		Received,
	},
};
use axum::http::StatusCode;
use k8s_openapi::api::core::v1::Pod;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;

mod retirement;
use retirement::{LABEL, OPERATION};

type ProfileQueue = tokio::sync::mpsc::UnboundedSender<(String, bool)>;

#[derive(Default)]
pub(crate) struct State {
	profiles: Mutex<HashMap<String, ProfileQueue>>,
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

pub(crate) fn validate_control(control: &AcpControl) -> Reply<()> {
	let uri = control.url.parse::<axum::http::Uri>().map_err(|_| bad())?;
	if !matches!(uri.scheme_str(), Some("https" | "http"))
		|| uri.host().is_none()
		|| uri.authority().is_none_or(|a| a.as_str().contains('@'))
		|| uri.port_u16() == Some(0)
		|| control.url.len() > 2048
		|| control.url.contains('#')
		|| control.token.is_empty()
		|| !control.token.is_ascii()
		|| control.token.contains(char::is_whitespace)
		|| control.token.len() > 4096
		|| control.token.chars().any(char::is_control)
	{
		return Err(bad());
	}
	if control.egress_port == Some(0)
		|| control.egress_ip.is_some() != control.egress_port.is_some()
	{
		return Err(bad());
	}
	if let Some(ip) = &control.egress_ip {
		let _ = ip.parse::<std::net::IpAddr>().map_err(|_| bad())?;
	}
	Ok(())
}

fn validate_auth_job(job: &Job) -> Reply<()> {
	if !matches!(
		job.harness.as_str(),
		"claude_code" | "codex" | "antigravity"
	) || !(1..=3600).contains(&job.timeout_seconds)
		|| job.permission_wait_seconds.is_some()
		|| job.gateway.is_some()
		|| match job.request {
			Call::Prompt { .. } | Call::RecoverHistory { .. } => true,
			Call::Authenticate {} | Call::Renew {} => job.harness != "claude_code",
			Call::InspectAuthentication {} => false,
		} {
		return Err(bad());
	}
	Ok(())
}

fn validate(request: &JobRequest) -> Reply<()> {
	validate_auth_job(&request.job)?;
	if !valid_digest(&request.profile_id)
		|| request
			.files
			.as_ref()
			.is_some_and(|files| !files.files().is_empty())
	{
		return Err(bad());
	}
	if let Some(tenant) = &request.tenant
		&& (tenant.is_empty() || tenant.len() > 255 || tenant.chars().any(char::is_control))
	{
		return Err(bad());
	}
	if let Some(control) = &request.control {
		validate_control(control)?;
	}
	Ok(())
}

pub(crate) fn validate_gateway(gateway: &Gateway, config: &Value) -> Reply<()> {
	let url = gateway.base_url.as_str();
	let uri = url.parse::<axum::http::Uri>().map_err(|_| bad())?;
	let extra = config["extra_gateways"].as_array().into_iter().flatten();
	let origins = config["gateway_origin"]
		.as_str()
		.into_iter()
		.chain(extra.filter_map(|entry| entry["origin"].as_str()))
		.collect::<Vec<_>>();
	let known = |origin: &&str| url.starts_with(&format!("{}/", origin.trim_end_matches('/')));
	if !matches!(uri.scheme_str(), Some("https" | "http"))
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
		self.served_jobs()?;
		Ok(JobHealth {
			protocol: "aidash-external-agent-jobs/1".into(),
			verified: self.admitted(),
			sign_in: true,
			capabilities: Some(JobCapabilities {
				structured_failures: true,
				direct_control: true,
			}),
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
		validate(&request)?;
		let id = request.operation_id.to_string();
		let control = request.control.take();
		let mut identity = json!(request);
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
				if matches!(r["status"].as_str(), Some("accepted" | "starting"))
					&& let Some(c) = control
				{
					self.state.controls.lock().await.entry(id).or_insert(c);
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
		});
		if let Some(tenant) = &request.tenant {
			r["tenant"] = json!(tenant);
		}
		if let Some(ctrl) = &control {
			r["control_url"] = json!(ctrl.url);
		}
		self.write(&r)?;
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
					while jobs.run(&next.0, next.1).await.is_err() {
						tokio::time::sleep(Duration::from_secs(5)).await;
					}
				}
			});
			tx
		});
		sender.send((id, allowed)).map_err(io)
	}

	async fn run(&self, id: &str, allowed: bool) -> Reply<()> {
		let mut r = {
			let guard = self.lock.lock().await;
			let mut r = self.read(id)?;
			if terminal(&r) {
				return Ok(());
			}
			if r["status"] == "accepted" && allowed && r["cancel"] == false {
				if !self.state.controls.lock().await.contains_key(id) {
					r["awaiting_control"] = json!(true);
					self.write(&r)?;
					drop(guard);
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
		rules.extend(control_rules(
			control,
			c,
			self.controller.config["namespace"].as_str(),
		)?);
		let policy = json!({
			"apiVersion": "networking.k8s.io/v1",
			"kind": "NetworkPolicy",
			"metadata": {"name": "aidash-external-agent-egress"},
			"spec": {
				"podSelector": {"matchLabels": {LABEL: "sign-in"}},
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
		let control = control.ok_or_else(unavailable)?;
		let env = vec![
			json!({"name": "AIDASH_ACP_HTTPS_PROXY", "value": format!("http://{proxy}")}),
			json!({"name":"AIDASH_ACP_AUTH_JOB","value":"1"}),
			json!({"name":"AIDASH_ACP_HARNESS","value":r["job"]["harness"]}),
			json!({"name":"AIDASH_ACP_CONTROL_URL","value":control.url}),
			json!({"name":"AIDASH_ACP_CONTROL_TOKEN_STDIN","value":"1"}),
		];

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
			// The token crosses the exec stdin stream once, through a FIFO.
			"command": ["/bin/sh", "-ec", "mkfifo -m 600 /tmp/control && exec \"$0\" control </tmp/control", ACP],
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
		let sandbox = crate::runtime::configured(&self.controller.config)?;
		let runtime_class = sandbox.class(false)?;
		let pod_json = json!({
			"apiVersion": "v1",
			"kind": "Pod",
			"metadata": {
				"name": pod_name,
				"labels": {
					"aidash-sandbox": "true",
					"aidash-external-agent": "true",
					LABEL: "sign-in",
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
		// A restart can recover accepted jobs journaled by an older Runner.
		validate_auth_job(&serde_json::from_value(r["job"].clone()).map_err(|_| bad())?)?;
		let id = r["operation_id"].as_str().ok_or_else(bad)?;
		let control = self.state.controls.lock().await.remove(id);
		let mut pending = control.as_ref().map(|c| &c.token);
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
						Some("Running") if pending.is_some() => {
							let token = pending.take().ok_or_else(unavailable)?;
							let sent = self
								.controller
								.kube
								.exec(crate::kube_transport::Exec {
									pod: pod_name.clone(),
									container: "acp".into(),
									command: [
										"/bin/sh",
										"-ec",
										"while ! test -p /tmp/control; do sleep 0.1; done; exec head -n 1 >/tmp/control",
									]
									.map(str::to_owned)
									.into(),
									input: format!("{token}\n").into_bytes(),
									cap: 0,
									deadline: Duration::from_secs(15),
								})
								.await;
							if !matches!(sent.outcome, crate::kube_transport::Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
							{
								return Err(unavailable());
							}
						}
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

pub(crate) fn control_rules(
	control: Option<&AcpControl>,
	config: &Value,
	namespace: Option<&str>,
) -> Reply<Vec<Value>> {
	if let Some(address) = control_egress_addr(control, config)? {
		Ok(vec![rule(address)])
	} else {
		control_service_egress_rules(control, config, namespace)
	}
}

pub(crate) fn turn_egress(config: &Value, namespace: Option<&str>) -> Reply<Vec<Value>> {
	let mut rules = control_rules(None, config, namespace)?;
	if config.get("gateway_ip").is_some() || config.get("gateway_port").is_some() {
		rules.push(rule(endpoint(
			&config["gateway_ip"],
			&config["gateway_port"],
		)?));
	}
	for entry in config["extra_gateways"].as_array().into_iter().flatten() {
		rules.push(rule(endpoint(&entry["ip"], &entry["port"])?));
	}
	Ok(rules)
}

/// Resolve the configured vendor CONNECT proxy URL (`external_agent_jobs.proxy_url`,
/// falling back to `http://<proxy_ip>:<proxy_port>` when configured) for 2-container
/// `delegated_auth` Pods (ADR 0298).
pub(crate) fn vendor_proxy_url(config: &Value) -> Reply<Option<String>> {
	if let Some(raw) = config["proxy_url"].as_str().filter(|s| !s.is_empty()) {
		let uri = raw.parse::<axum::http::Uri>().map_err(io)?;
		if !matches!(uri.scheme_str(), Some("https" | "http"))
			|| uri.host().is_none()
			|| uri.port_u16() == Some(0)
			|| raw.len() > 2048
			|| raw.contains('#')
			|| raw.chars().any(|c| c.is_control() || c.is_whitespace())
		{
			return Err(unavailable());
		}
		if let Some(host) = uri.host()
			&& let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
		{
			let port = uri.port_u16().unwrap_or_else(|| {
				if uri.scheme_str() == Some("https") {
					443
				} else {
					80
				}
			});
			let _ = endpoint(&json!(ip.to_string()), &json!(port))?;
		}
		return Ok(Some(raw.to_owned()));
	}
	if config.get("proxy_ip").is_some() || config.get("proxy_port").is_some() {
		let addr = endpoint(&config["proxy_ip"], &config["proxy_port"])?;
		return Ok(Some(format!("http://{addr}")));
	}
	Ok(None)
}

/// NetworkPolicy egress rules permitting the `acp-auth` container of a 2-container
/// `delegated_auth` Pod to reach the configured vendor CONNECT proxy (ADR 0298).
pub(crate) fn vendor_proxy_rules(config: &Value, namespace: Option<&str>) -> Reply<Vec<Value>> {
	if let Some(raw) = config["proxy_url"].as_str().filter(|s| !s.is_empty()) {
		let _ = vendor_proxy_url(config)?;
		let uri = raw.parse::<axum::http::Uri>().map_err(io)?;
		let host = uri.host().ok_or_else(unavailable)?.trim_matches(['[', ']']);
		let port = uri.port_u16().unwrap_or_else(|| {
			if uri.scheme_str() == Some("https") {
				443
			} else {
				80
			}
		});
		if let Ok(ip) = host.parse::<std::net::IpAddr>() {
			let addr = endpoint(&json!(ip.to_string()), &json!(port))?;
			return Ok(vec![rule(addr)]);
		}
		if config.get("proxy_ip").is_some() || config.get("proxy_port").is_some() {
			return Ok(vec![rule(endpoint(
				&config["proxy_ip"],
				&config["proxy_port"],
			)?)]);
		}
		if let Some(selector) = config["proxy_selector"]
			.as_object()
			.filter(|m| !m.is_empty())
		{
			let proxy_ns = config["proxy_namespace"]
				.as_str()
				.filter(|ns| !ns.trim().is_empty())
				.or_else(|| {
					let mut parts = host.split('.');
					let _svc = parts.next()?;
					let ns = parts.next()?;
					let svc_kw = parts.next()?;
					(svc_kw == "svc" && !ns.is_empty()).then_some(ns)
				})
				.or_else(|| namespace.filter(|ns| !ns.trim().is_empty()))
				.ok_or_else(unavailable)?;
			return Ok(vec![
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
							"matchLabels": {"kubernetes.io/metadata.name": proxy_ns}
						},
						"podSelector": {
							"matchLabels": selector
						},
					}],
					"ports": [{"protocol": "TCP", "port": port}],
				}),
			]);
		}
		return Err(unavailable());
	}
	if config.get("proxy_ip").is_some() || config.get("proxy_port").is_some() {
		return Ok(vec![rule(endpoint(
			&config["proxy_ip"],
			&config["proxy_port"],
		)?)]);
	}
	Ok(Vec::new())
}

/// Egress rules for a 2-container `delegated_auth` Execution Pod: internal
/// `control.url` plus the vendor CONNECT proxy (`proxy_url` / `proxy_ip:proxy_port`).
pub(crate) fn delegated_turn_egress(
	control: Option<&AcpControl>,
	config: &Value,
	namespace: Option<&str>,
) -> Reply<Vec<Value>> {
	let mut rules = control_rules(control, config, namespace)?;
	rules.extend(vendor_proxy_rules(config, namespace)?);
	Ok(rules)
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
	if config.get("egress_ip").is_some() || config.get("egress_port").is_some() {
		return Ok(Some(endpoint(
			&config["egress_ip"],
			&config["egress_port"],
		)?));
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
