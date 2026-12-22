//! Session ownership stays in the command journal. Only the guest runs Python.
use crate::{
	Controller, Reply, bad,
	execution_pod::{allocation, pod_name},
	journal::{read, save},
	kube_transport::{Exec, Outcome},
	refusal, unavailable,
};
use aidash_runner_proof::request_identity;
use aidash_runner_protocol::ExecutionPodErrorCode as Code;
use axum::{body::Bytes, http::StatusCode};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const PYTHON: &str = include_str!("../../../python_session.py");
const HELPER: &str = "/.aidash-helpers/aidash-pod-helper";
fn string<'a>(b: &'a V, k: &str) -> Reply<&'a str> {
	b[k].as_str().filter(|s| !s.contains('\0')).ok_or_else(bad)
}
fn id(b: &V, k: &str) -> Reply<String> {
	let s = string(b, k)?;
	if !Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s) {
		return Err(bad());
	}
	Ok(s.into())
}
fn browser_run(b: &V) -> Reply<&str> {
	let run = string(b, "run_id")?;
	if !(1..=64).contains(&run.len())
		|| !run
			.bytes()
			.all(|x| x.is_ascii_alphanumeric() || b"_-".contains(&x))
	{
		return Err(bad());
	}
	Ok(run)
}
fn quote(s: &str) -> String {
	format!("'{}'", s.replace('\'', "'\"'\"'"))
}
fn failure(code: Code) -> crate::Failure {
	refusal(
		StatusCode::CONFLICT,
		code,
		"Guest operation could not be confirmed",
	)
}
fn load(path: &Path) -> Reply<Option<V>> {
	match read(path) {
		Ok(v) => Ok(Some(v)),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
		_ => Err(unavailable()),
	}
}
fn store(path: &Path, v: &V) -> Reply<()> {
	save(path, v).map_err(|_| unavailable())
}
fn seconds(b: &V, default: u64, max: u64) -> Reply<u64> {
	b.get("timeout_seconds")
		.map_or(Some(default), V::as_u64)
		.filter(|s| (1..=max).contains(s))
		.ok_or_else(bad)
}
struct Target<'a> {
	controller: &'a Controller,
	pod: String,
	uid: String,
	ip: String,
	docker: bool,
}
impl Target<'_> {
	async fn exec(&self, args: &[&str], input: Vec<u8>, deadline: u64) -> Reply<V> {
		let pod = self
			.controller
			.kube
			.get(&self.pod)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(unavailable)?;
		if pod.metadata.uid.as_ref() != Some(&self.uid) || pod.metadata.deletion_timestamp.is_some()
		{
			return Err(failure(Code::PodInterrupted));
		}
		let result = self
			.controller
			.kube
			.exec(Exec {
				pod: self.pod.clone(),
				container: "execution".into(),
				command: self.controller.fence_exec(
					std::iter::once(HELPER)
						.chain(args.iter().copied())
						.map(String::from)
						.collect(),
				)?,
				input,
				cap: 16 << 20,
				deadline: Duration::from_secs(deadline),
			})
			.await;
		if result.stdout.truncated
			|| !matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
		{
			return Err(unavailable());
		}
		if result.stdout.data.is_empty() {
			return Ok(V::Null);
		}
		serde_json::from_slice(&result.stdout.data).map_err(|_| unavailable())
	}
	async fn client(&self, args: &[&str], input: V, deadline: u64) -> Reply<V> {
		let mut cmd = vec![
			"guest-exec",
			if self.docker { "docker" } else { "normal" },
			"/scratch-system/image-root/rootfs",
			".",
		];
		cmd.extend_from_slice(args);
		let mut data = vec![];
		if !input.is_null() {
			data = input.to_string().into_bytes();
			if data.len() > 4 << 20 {
				return Err(bad());
			}
			data.push(b'\n')
		}
		self.exec(&cmd, data, deadline).await
	}
	async fn browser(&self, run: &str, action: &str, timeout: Option<u64>, input: V) -> Reply<V> {
		let mut cmd = vec![crate::SANDBOX_TOOLS, "browser", "ctl", action, run];
		let t = timeout.unwrap_or(75).to_string();
		if timeout.is_some() {
			cmd.push(&t)
		}
		self.client(&cmd, input, timeout.unwrap_or(75) + 15).await
	}
	async fn port(&self, port: &str, host: &str) -> Reply<bool> {
		let r = self
			.exec(&["port-check", &self.uid, port, host], vec![], 5)
			.await?;
		r["ready"].as_bool().ok_or_else(unavailable)
	}
}

impl Controller {
	async fn target(&self, b: &V) -> Reply<Target<'_>> {
		let name = pod_name(b)?;
		let p = self
			.kube
			.get(&name)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(unavailable)?;
		let uid = p.metadata.uid.ok_or_else(unavailable)?;
		let status = p.status.ok_or_else(unavailable)?;
		if status.phase.as_deref() != Some("Running") {
			return Err(unavailable());
		}
		let record = read(
			&self
				.root
				.join("execution-v2-spaces")
				.join(format!("{name}.json")),
		)
		.map_err(|_| unavailable())?;
		if record["pod_uid"] != uid
			|| record["admitted"] != true
			|| record["unconfirmed_stop"] == true
		{
			return Err(failure(Code::AdmissionUnverified));
		}
		Ok(Target {
			controller: self,
			pod: name,
			uid,
			ip: status.pod_ip.unwrap_or_default(),
			docker: record["docker_enabled"] == true,
		})
	}
	async fn session_command(&self, b: &V, kind: &str, code: String, operation: &str) -> Reply<V> {
		let mut body = json!({"operation_id":operation,"run_id":b["run_id"],"scratch_space_id":b["scratch_space_id"],"background":true,"code":code,"cwd":b.get("cwd").cloned().unwrap_or(json!("."))});
		for k in ["proxy_credential", "placement", "lease_expires_at"] {
			if let Some(v) = b.get(k) {
				body[k] = v.clone()
			}
		}
		let _guard = self.execution_lock.lock().await;
		self.submit_internal(body, kind, None).await
	}
	async fn end_session(&self, op: &str, kind: &str) -> Reply<V> {
		let _guard = self.execution_lock.lock().await;
		self.stop_internal(op, kind).await
	}
	async fn stop_preview(&self, op: &str, expected_space: Option<&str>) -> Reply<V> {
		let _guard = self.execution_lock.lock().await;
		let path = self.root.join("execution-v2").join(format!("{op}.json"));
		let record = match read(&path) {
			Ok(r) => r,
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
				let now = std::time::SystemTime::now()
					.duration_since(std::time::UNIX_EPOCH)
					.map_err(|_| unavailable())?
					.as_secs_f64();
				let mut refused = json!({
					"operation_id": op,
					"kind": "preview",
					"status": "refused",
					"terminal_at": now,
				});
				if let Some(space) = expected_space {
					refused["scratch_space_id"] = json!(space);
				}
				store(&path, &refused)?;
				return Ok(json!({
					"operation_id": op,
					"status": "cancelled",
					"outcome": "not_started",
				}));
			}
			Err(_) => return Err(unavailable()),
		};
		if record["kind"] != "preview" {
			return Err(failure(Code::CommandConflict));
		}
		if let Some(space) = expected_space
			&& !record["scratch_space_id"].is_null()
			&& record["scratch_space_id"] != space
		{
			return Err(failure(Code::CommandConflict));
		}
		if record["status"] == "refused" {
			return Ok(json!({
				"operation_id": op,
				"status": "cancelled",
				"outcome": "not_started",
			}));
		}
		self.stop_internal(op, "preview").await
	}
	fn session_record(&self, op: &str, kind: &str, target: &Target<'_>) -> Reply<V> {
		let r = read(&self.root.join("execution-v2").join(format!("{op}.json")))
			.map_err(|_| unavailable())?;
		if r["pod_uid"] != target.uid
			|| r["kind"] != kind
			|| r["interpreter_stopping"] == true
			|| !matches!(r["status"].as_str(), Some("queued" | "running"))
		{
			return Err(failure(Code::SessionInterrupted));
		}
		Ok(r)
	}
	pub(crate) async fn guest(&self, task: Option<&str>, route: &str, body: Bytes) -> Reply<V> {
		let mut b: V = serde_json::from_slice(&body).map_err(|_| bad())?;
		if !b.is_object() {
			return Err(bad());
		}
		if let Some(t) = task {
			self.bind_task(&b, t, route).await?;
		} else {
			if !b["placement"].is_null() {
				return Err(bad());
			}
			if b["scratch_space_id"].is_null() {
				match route {
					"mcp/call" | "mcp/stop" => {
						let op = id(&b, "operation_id")?;
						let r = read(&self.root.join("execution-v2").join(format!("{op}.json")))
							.map_err(|_| failure(Code::CommandNotFound))?;
						b["scratch_space_id"] = r["scratch_space_id"].clone();
					}
					"previews/stop" => {
						let op = id(&b, "operation_id")?;
						let path = self.root.join("execution-v2").join(format!("{op}.json"));
						match read(&path) {
							Ok(r) if !r["scratch_space_id"].is_null() => {
								b["scratch_space_id"] = r["scratch_space_id"].clone();
							}
							Ok(_) => return self.stop_preview(&op, None).await,
							Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
								return self.stop_preview(&op, None).await;
							}
							Err(_) => return Err(unavailable()),
						}
					}
					"files/clear-thread" => {
						b["scratch_space_id"] = b["settings"]["scratch_space_id"].clone()
					}
					_ if route.starts_with("browser/") => {
						let run = browser_run(&b)?;
						let link =
							load(&self.root.join("browser-runs").join(format!("{run}.json")))?;
						if link.is_none() && route == "browser/stop" {
							return Ok(json!({"storage_state":null}));
						}
						b["scratch_space_id"] = link
							.ok_or_else(|| failure(Code::BrowserUnavailable))?["scratch_space_id"]
							.clone();
					}
					_ => return Err(bad()),
				}
			}
		}
		self.execution_scope(&b)?.guest_request(route, b).await
	}
	async fn guest_request(&self, route: &str, b: V) -> Reply<V> {
		let space = allocation(&b)?;
		let logical = b["placement"]
			.get("scratch_space_id")
			.unwrap_or(&b["scratch_space_id"]);
		if route == "mcp/stop" {
			let op = id(&b, "operation_id")?;
			let r = read(&self.root.join("execution-v2").join(format!("{op}.json")))
				.map_err(|_| failure(Code::CommandNotFound))?;
			if r["scratch_space_id"] != space {
				return Err(failure(Code::CommandConflict));
			}
		}
		let stopping = route.ends_with("/stop") || route.ends_with("/stop_run");
		if !self.admitted()
			&& !stopping
			&& !matches!(
				route,
				"files/clear-status" | "browser/state" | "browser/address"
			) {
			return Err(failure(Code::AdmissionUnverified));
		}
		let key = match route.split('/').next() {
			Some("files") => return self.guest_files(route, &b).await,
			Some("mcp") if route != "mcp/stop_run" => id(&b, "operation_id")?,
			Some("previews") => space.clone(),
			Some("mcp" | "browser" | "python") => format!("{space}:{}", string(&b, "run_id")?),
			_ => return Err(bad()),
		};
		let lock = self.session_lock(key)?;
		let _serial = if route.ends_with("/call") {
			lock.try_lock().map_err(|_| {
				failure(if route.starts_with("mcp") {
					Code::McpBusy
				} else {
					Code::BrowserBusy
				})
			})?
		} else {
			lock.lock().await
		};
		let mut answer = match route {
			"python/stop" | "mcp/stop_run" => {
				let _guard = self.execution_lock.lock().await;
				self.stop_kind(
					&space,
					string(&b, "run_id")?,
					if route == "python/stop" {
						"python_session"
					} else {
						"mcp_session"
					},
				)
				.await?
			}
			"mcp/stop" => {
				self.end_session(&id(&b, "operation_id")?, "mcp_session")
					.await?
			}
			"previews/stop" => {
				self.stop_preview(&id(&b, "operation_id")?, Some(&space))
					.await?
			}
			"python/start" | "python/cell" => self.python(route, &b, &space).await?,
			"browser/start" | "browser/call" | "browser/state" | "browser/stop"
			| "browser/address" => self.browser_session(route, &b, &space).await?,
			"previews/start" | "mcp/start" | "mcp/call" => self.service(route, &b).await?,
			_ => return Err(bad()),
		};
		if answer["scratch_space_id"] == space {
			answer["scratch_space_id"] = logical.clone()
		}
		Ok(answer)
	}
	async fn guest_files(&self, route: &str, b: &V) -> Reply<V> {
		let op = match route.strip_prefix("files/") {
			Some("clear-thread") => "clear_thread",
			Some(
				op
				@ ("write" | "read" | "patch" | "manifest" | "usage" | "search" | "clear-status"),
			) => op,
			_ => return Err(bad()),
		};
		let mut marker = None;
		if matches!(op, "clear_thread" | "clear-status") && b.get("wipe_ticket").is_some() {
			let ticket = string(b, "wipe_ticket")?;
			if ticket.is_empty() || !ticket.bytes().all(|z| z.is_ascii_digit()) {
				return Err(bad());
			}
			let dir = if !b["placement"].is_null() {
				self.global_root
					.join("task-pods")
					.join(id(&b["placement"], "pod_id")?)
			} else {
				self.root.join(pod_name(b)?)
			};
			let path = dir.join("thread-clears").join(id(b, "thread_id")?);
			if op == "clear-status" {
				return Ok(json!(load(&path)?.is_some_and(|v| v == ticket)));
			}
			marker = Some(path)
		} else if op == "clear-status" {
			return Err(bad());
		}
		let guard = self.execution_lock.lock().await;
		let mut req = b.clone();
		if op == "clear_thread" {
			let settings = &b["settings"];
			let logical = b["placement"]
				.get("scratch_space_id")
				.unwrap_or(&b["scratch_space_id"]);
			if &settings["scratch_space_id"] != logical {
				return Err(bad());
			}
			let claim = if b["placement"].is_null() {
				pod_name(b)?
			} else {
				format!("task-layer-{}", id(&b["placement"], "layer_id")?)
			};
			let Some(volume) = self
				.kube
				.get_claim(&claim)
				.await
				.map_err(|_| unavailable())?
			else {
				if let Some(path) = marker {
					store(&path, &b["wipe_ticket"])?
				}
				return Ok(json!({"cleared":true}));
			};
			self.record_clear(&volume.metadata.uid.ok_or_else(unavailable)?)?;
			if b["placement"].is_null() {
				self.ensure_pod(settings).await?;
			}
			req = json!({"thread_id":id(b,"thread_id")?});
		}
		let target = self.target(b).await?;
		if matches!(op, "read" | "write" | "patch" | "search") {
			let path = self
				.root
				.join("execution-v2-spaces")
				.join(format!("{}.json", target.pod));
			let mut state = read(&path).map_err(|_| unavailable())?;
			// A patch names the volume its claim was first sent to. Another
			// volume holds no receipt of it, and a wiped one has lost files the
			// receipt answers for, so nothing is applied or replayed there.
			if op == "patch"
				&& (state["claim_uid"] != b["claim_uid"]
					|| b["clears"].as_u64().unwrap_or(0)
						!= self.volume_clears(&state["claim_uid"])?)
			{
				return Err(failure(Code::LayerGone));
			}
			state["last_command_at"] = json!(
				std::time::SystemTime::now()
					.duration_since(std::time::UNIX_EPOCH)
					.map_err(|_| unavailable())?
					.as_secs_f64()
			);
			store(&path, &state)?;
		}
		drop(guard);
		for k in ["placement", "lease_expires_at", "proxy_credential"] {
			req.as_object_mut().ok_or_else(bad)?.remove(k);
		}
		req["scratch_space_id"] = json!(allocation(b)?);
		let response = target
			.exec(
				&["files", op, &target.uid],
				req.to_string().into_bytes(),
				45,
			)
			.await
			.map_err(|_| failure(Code::FileHelperFailed))?;
		if let Some(code) = response["error"]["code"].as_str() {
			return Err(failure(code.into()));
		}
		let result = response
			.get("result")
			.ok_or_else(|| failure(Code::FileHelperFailed))?
			.clone();
		if result["cleared"] == true
			&& let Some(path) = marker
		{
			store(&path, &b["wipe_ticket"])?
		}
		Ok(result)
	}
	async fn python(&self, route: &str, b: &V, space: &str) -> Reply<V> {
		let run = string(b, "run_id")?;
		if run.is_empty() || run.len() > 256 {
			return Err(bad());
		}
		let target = self.target(b).await?;
		let key = hex::encode(Sha256::digest(format!(
			"[{}, {}]",
			json!(space),
			json!(run)
		)));
		let path = self
			.root
			.join("execution-v2-python")
			.join(format!("{key}.json"));
		if path
			.with_extension("stopped")
			.try_exists()
			.map_err(|_| unavailable())?
		{
			return Err(failure(Code::CommandRefused));
		}
		let cell = route == "python/cell";
		let mut req = b.clone();
		req["scratch_space_id"] = json!(space);
		for k in ["placement", "lease_expires_at"] {
			req.as_object_mut().ok_or_else(bad)?.remove(k);
		}
		let digest = request_identity(&req);
		if cell {
			let op = id(b, "operation_id")?;
			if let Some(old) = load(&self.root.join("execution-v2").join(format!("{op}.json")))? {
				if old["client_digest"] != digest || old["kind"] != "python_cell" {
					return Err(failure(Code::CommandConflict));
				}
				return Ok(crate::execution_pod::public(&old));
			}
			if string(b, "code")?.len() > 65536 || b.get("env").is_some_and(|v| v != &json!({})) {
				return Err(bad());
			}
			seconds(b, 600, 86400)?;
		}
		let mut prior = load(&path)?;
		if let Some(record) = &prior {
			let op = id(record, "operation_id")?;
			if self.session_record(&op, "python_session", &target).is_err() {
				let command = read(&self.root.join("execution-v2").join(format!("{op}.json")))
					.map_err(|_| unavailable())?;
				if command["pod_uid"] == target.uid && command["status"] == "interrupted" {
					return Err(failure(Code::SessionInterrupted));
				}
				prior = None;
			}
		}
		if let Some(expected) = b.get("expected_session_id").filter(|v| !v.is_null())
			&& prior
				.as_ref()
				.is_none_or(|v| v["operation_id"] != *expected)
		{
			return Err(failure(Code::SessionReset));
		}
		let script = format!("python3 -I -c {}", quote(PYTHON));
		let session = if let Some(v) = prior {
			v
		} else {
			let op = Uuid::new_v4().to_string();
			let socket = format!("/run/aidash/{op}.sock");
			self.session_command(
				b,
				"python_session",
				format!("exec {script} serve {socket}"),
				&op,
			)
			.await?;
			let v = json!({"operation_id":op,"scratch_space_id":space,"run_id":run,"socket_path":socket});
			store(&path, &v)?;
			v
		};
		if !cell {
			return Ok(session);
		}
		let timeout = seconds(b, 600, 86400)?;
		let cap = self.config["output_bytes"].as_u64().unwrap_or(8388608);
		let limit = (cap.saturating_sub(4096) / 6).clamp(1, 8388608);
		let cwd = b["cwd"].as_str().unwrap_or(".");
		req["code"] = json!(format!(
			"{script} cell {} {timeout} {limit} {} {}",
			quote(string(&session, "socket_path")?),
			quote(&STANDARD.encode(string(b, "code")?)),
			quote(&STANDARD.encode(cwd))
		));
		req["session_operation_id"] = session["operation_id"].clone();
		req["background"] = json!(false);
		req.as_object_mut()
			.ok_or_else(bad)?
			.remove("proxy_credential");
		let _guard = self.execution_lock.lock().await;
		self.submit_internal(req, "python_cell", Some(digest)).await
	}
	async fn service(&self, route: &str, b: &V) -> Reply<V> {
		let op = id(b, "operation_id")?;
		let target = self.target(b).await?;
		let socket = format!("/run/aidash/mcp-{op}.sock");
		if route == "mcp/call" {
			self.session_record(&op, "mcp_session", &target)?;
			let t = seconds(b, 60, 3600)?;
			if !b["message"].is_object() {
				return Err(bad());
			}
			let r = target
				.client(
					&[HELPER, "mcp", "call", &socket, &t.to_string()],
					b["message"].clone(),
					t + 10,
				)
				.await
				.map_err(|_| failure(Code::McpCallFailed))?;
			if !r["message"].is_object() {
				return Err(failure(Code::McpCallFailed));
			}
			return Ok(r);
		}
		let preview = route == "previews/start";
		let port = b["port"].to_string();
		let (kind, code, limit) = if preview {
			if b["port"] != self.config["preview_port"]
				|| !b["port"].as_u64().is_some_and(|v| (1..=65535).contains(&v))
				|| target.ip.parse::<std::net::IpAddr>().is_err()
			{
				return Err(bad());
			}
			if target.port(&port, "127.0.0.1").await? || target.port(&port, &target.ip).await? {
				return Err(failure(Code::PreviewStartFailed));
			}
			("preview", string(b, "code")?.to_owned(), 60)
		} else {
			let dir = string(b, "plugin_data")?;
			if dir.split('/').any(|p| p == "..")
				|| (dir.starts_with('/') && dir != "/scratch" && !dir.starts_with("/scratch/"))
				|| !b["command"].as_array().is_some_and(|a| {
					!a.is_empty()
						&& a.iter().all(|v| {
							v.as_str()
								.is_some_and(|s| !s.is_empty() && !s.contains('\0'))
						})
				}) || !b["env"].as_object().is_some_and(|e| {
				e.iter().all(|(k, v)| {
					!k.is_empty()
						&& !k.contains(['=', '\0'])
						&& v.as_str().is_some_and(|s| !s.contains('\0'))
				})
			}) {
				return Err(bad());
			}
			let cfg = json!({"install":string(b,"install")?,"command":b["command"],"env":b["env"],"plugin_data":dir});
			(
				"mcp_session",
				format!(
					"exec {HELPER} mcp serve {socket} {}",
					quote(&cfg.to_string())
				),
				300,
			)
		};
		self.session_command(b, kind, code, &op).await?;
		let deadline = Instant::now() + Duration::from_secs(limit);
		while Instant::now() < deadline && self.session_record(&op, kind, &target).is_ok() {
			if preview {
				if target.port(&port, &target.ip).await.unwrap_or(false) {
					let address = std::net::SocketAddr::new(
						target.ip.parse().map_err(|_| bad())?,
						port.parse().map_err(|_| bad())?,
					);
					return Ok(json!({"operation_id":op,"address":address}));
				}
			} else if target
				.client(&[HELPER, "mcp", "ping", &socket], V::Null, 5)
				.await
				.is_ok_and(|v| v["ready"] == true)
			{
				return Ok(json!({"operation_id":op}));
			}
			sleep(Duration::from_millis(500)).await;
		}
		self.end_session(&op, kind).await?;
		Err(failure(if preview {
			Code::PreviewStartFailed
		} else {
			Code::McpStartFailed
		}))
	}
	async fn browser_session(&self, route: &str, b: &V, space: &str) -> Reply<V> {
		let run = browser_run(b)?;
		let path = self.root.join("browser-runs").join(format!("{run}.json"));
		let old = load(&path)?;
		if let Some(link) = old {
			if link["scratch_space_id"] != space {
				return Err(failure(Code::BrowserUnavailable));
			}
			let op = id(&link, "operation_id")?;
			if route == "browser/stop" {
				let state = match self.target(b).await {
					Ok(t) if self.session_record(&op, "mcp_session", &t).is_ok() => t
						.browser(run, "state", None, V::Null)
						.await
						.unwrap_or_default(),
					_ => V::Null,
				};
				self.end_session(&op, "mcp_session").await?;
				std::fs::remove_file(path).map_err(|_| unavailable())?;
				return Ok(json!({"storage_state":state["storage_state"]}));
			}
			let target = self.target(b).await?;
			self.session_record(&op, "mcp_session", &target)?;
			return match route {
				"browser/start" if !link["handover_token"].is_null() => Ok(
					json!({"handover_port":link["handover_port"],"handover_token":link["handover_token"],"display":link["display"]}),
				),
				"browser/address" if !target.ip.is_empty() => Ok(json!({"address":target.ip})),
				"browser/state" => {
					let r = target.browser(run, "state", None, V::Null).await?;
					if !r["storage_state"].is_object() {
						return Err(failure(Code::BrowserStateFailed));
					}
					Ok(json!({"storage_state":r["storage_state"]}))
				}
				"browser/call" => {
					let tool = string(b, "tool")?;
					if !tool.strip_prefix("browser_").is_some_and(|s| {
						(1..=64).contains(&s.len())
							&& s.bytes().all(|x| x.is_ascii_lowercase() || x == b'_')
					}) || !b["arguments"].is_object()
					{
						return Err(bad());
					}
					let r = target
						.browser(
							run,
							"call",
							Some(seconds(b, 120, 600)?),
							json!({"tool":tool,"arguments":b["arguments"]}),
						)
						.await?;
					if !r["content"].is_array() || !r["is_error"].is_boolean() {
						return Err(failure(Code::BrowserCallFailed));
					}
					Ok(json!({"content":r["content"],"is_error":r["is_error"]}))
				}
				_ => Err(failure(Code::BrowserUnavailable)),
			};
		}
		if route == "browser/stop" {
			return Ok(json!({"storage_state":null}));
		}
		if route != "browser/start" {
			return Err(failure(Code::BrowserUnavailable));
		}
		let target = self.target(b).await?;
		let op = id(b, "operation_id")?;
		let port = self.config["handover_port"].as_u64().unwrap_or(6080);
		let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
		self.session_command(
			b,
			"mcp_session",
			format!("exec {} browser session {run}", crate::SANDBOX_TOOLS),
			&op,
		)
		.await?;
		let mut link = json!({"operation_id":op,"scratch_space_id":space});
		store(&path, &link)?;
		if target
			.browser(
				run,
				"prepare",
				None,
				json!({"token":token,"handover_port":port,"storage_state":b["storage_state"]}),
			)
			.await
			.is_ok()
		{
			let deadline = Instant::now() + Duration::from_secs(180);
			while Instant::now() < deadline
				&& self.session_record(&op, "mcp_session", &target).is_ok()
			{
				if let Ok(status) = target.browser(run, "status", None, V::Null).await {
					if status["state"] == "failed" {
						break;
					}
					if status["state"] == "ready" {
						let answer = json!({"handover_port":port,"handover_token":token,"display":status["display"]});
						link.as_object_mut()
							.ok_or_else(bad)?
							.extend(answer.as_object().ok_or_else(bad)?.clone());
						store(&path, &link)?;
						return Ok(answer);
					}
				}
				sleep(Duration::from_millis(500)).await;
			}
		}
		self.end_session(&op, "mcp_session").await?;
		std::fs::remove_file(path).map_err(|_| unavailable())?;
		Err(failure(Code::BrowserStartFailed))
	}
}
