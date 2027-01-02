//! Startup proof and lifecycle shared by the ephemeral sandbox profiles.
use crate::{
	Controller,
	allocation::Origin,
	kube_transport::{DEADLINE, Exec, KubeTransport, Outcome},
	script,
};
use aidash_runner_protocol::control::{Probe, Resources};
use aidash_runner_protocol::version::{Manifest, NodeGuardManifest, SandboxManifest};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use k8s_openapi::{api::core::v1::Pod, apimachinery::pkg::apis::meta::v1::Status};
use serde_json::{Value as V, json};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) enum Profile {
	Admission,
	Query {
		code: String,
		input_path: std::path::PathBuf,
		seconds: u64,
	},
	Document {
		input_path: std::path::PathBuf,
		input_size: u64,
		args: Vec<String>,
		outputs: Vec<String>,
		output_bytes: u64,
		disk_bytes: u64,
		seconds: u64,
	},
	/// An example test of a Script tool (#1657).
	Script {
		operation: Uuid,
		payload: crate::script::Payload,
		/// The operator's image a version asked for, instead of the Runner's own.
		image: Option<String>,
		seconds: u64,
	},
}

/// Where a script's dependency files and its own file go. They are too many for
/// the memory of `/work`.
const SCRIPT_DIR: &str = "/script";
/// 128 MiB unpacked in at most 20,000 files, the 16 MiB they came in, and what
/// the script writes.
const SCRIPT_DIR_BYTES: u64 = 512 << 20;

/// The image the Pod was created with.
pub(crate) fn image(pod: &Pod) -> Option<&str> {
	pod.spec
		.as_ref()?
		.containers
		.iter()
		.find(|c| c.name == "execution")?
		.image
		.as_deref()
}

/// Life of the admission Pod, which runs only the fixed isolation proof.
const ADMISSION_POD_SECONDS: u64 = 720;
/// Time a Pod outlives its operation. The server waits the same 240 s beyond the
/// operation's time for start-up and output (#2198).
const POD_MARGIN_SECONDS: u64 = 240;

/// How long the Pod's containers run. A Pod that ended before its operation
/// would fail work the server still allows.
fn pod_seconds(profile: &Profile) -> u64 {
	match profile {
		Profile::Admission => ADMISSION_POD_SECONDS,
		Profile::Query { seconds, .. }
		| Profile::Document { seconds, .. }
		| Profile::Script { seconds, .. } => seconds.saturating_add(POD_MARGIN_SECONDS),
	}
}

fn ready(p: &Pod) -> bool {
	p.metadata.deletion_timestamp.is_none()
		&& p.status
			.as_ref()
			.and_then(|s| s.conditions.as_ref())
			.is_some_and(|v| v.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
}

fn manifest(config: &V, id: Uuid, profile: &Profile) -> Result<Pod> {
	let runtime = crate::runtime::configured(config).map_err(anyhow::Error::msg)?;
	let class = runtime.class(false).map_err(anyhow::Error::msg)?;
	let journal = matches!(profile, Profile::Query { .. });
	let security = json!({"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,
    "runAsNonRoot":true,"runAsUser":10000,"runAsGroup":10000,
    "capabilities":{"drop":["ALL"]},"seccompProfile":{"type":"RuntimeDefault"}});
	let limits =
		json!({"cpu":config["cpu"].to_string(),"memory":config["memory_bytes"].to_string()});
	let mut labels =
		json!({"aidash-sandbox":"true","aidash-area":id.to_string(),"aidash-isolated":"true"});
	match profile {
		Profile::Query { .. } => {
			labels["aidash-journal"] = json!("true");
			labels["aidash-profile"] = json!("journal_eval");
		}
		Profile::Document { .. } => {
			labels["aidash-journal"] = json!("true");
			labels["aidash-profile"] = json!("document");
		}
		Profile::Script { .. } => {
			labels["aidash-profile"] = json!("script_example");
		}
		Profile::Admission => {}
	}
	let image = match profile {
		Profile::Script {
			image: Some(image), ..
		} => json!(image),
		_ => config["image"].clone(),
	};
	let mut volumes = vec![];
	let mut mounts = vec![];
	let doc_disk = match profile {
		Profile::Document { disk_bytes, .. } => Some(*disk_bytes),
		_ => None,
	};
	for (name, path, key) in [
		("work", "/work", "working_bytes"),
		("temp", "/tmp", "temporary_bytes"),
	] {
		let size = if name == "work" {
			doc_disk
				.map(|d| d.to_string())
				.unwrap_or_else(|| config[key].to_string())
		} else {
			config[key].to_string()
		};
		volumes.push(json!({"name":name,"emptyDir":{"medium":"Memory","sizeLimit":size}}));
		mounts.push(json!({"name":name,"mountPath":path,"readOnly":journal}));
	}
	if let Profile::Script { .. } = profile {
		volumes
			.push(json!({"name":"script","emptyDir":{"sizeLimit":SCRIPT_DIR_BYTES.to_string()}}));
		mounts.push(json!({"name":"script","mountPath":SCRIPT_DIR}));
	}
	let idle = json!(["sleep", pod_seconds(profile).to_string()]);
	let mut containers = vec![];
	if let Profile::Document { input_size, .. } = profile {
		let references_limit = input_size
			.saturating_add(*input_size / 64)
			.saturating_add(1 << 20);
		volumes.push(
			json!({"name":"references","emptyDir":{"sizeLimit":references_limit.to_string()}}),
		);
		mounts.push(json!({"name":"references","mountPath":"/references","readOnly":true}));
		containers.push(json!({"name":"stage","image":config["image"],"command":idle,
            "securityContext":security,"volumeMounts":[{"name":"references","mountPath":"/references"}],
            "resources":{"requests":{"cpu":"10m","memory":"8Mi"},"limits":{"cpu":"250m","memory":"64Mi"}}}));
	}
	containers.insert(
		0,
		json!({"name":"execution","image":image,"command":idle,
    "securityContext":security,"volumeMounts":mounts,"resources":{"requests":{"cpu":"100m","memory":"64Mi"},"limits":limits},
    "env":[{"name":"HOME","value":"/tmp/home"},{"name":"OPENBLAS_NUM_THREADS","value":"1"}]}),
	);
	let mut pod = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":format!("operation-{id}"),"labels":labels},
        "spec":{"runtimeClassName":class,"resources":{"limits":limits},
        "restartPolicy":"Never","automountServiceAccountToken":false,"enableServiceLinks":false,
        "hostNetwork":false,"hostPID":false,"hostIPC":false,"shareProcessNamespace":false,
        "dnsPolicy":"None","dnsConfig":{"nameservers":["127.0.0.1"]},"securityContext":{"fsGroup":10000},
        "terminationGracePeriodSeconds":1,"containers":containers,"volumes":volumes}});
	for (key, setting) in [
		("nodeSelector", "node_selector"),
		("tolerations", "tolerations"),
	] {
		if let Some(value) = config.get(setting) {
			pod["spec"][key] = value.clone();
		}
	}
	Ok(serde_json::from_value(pod)?)
}

async fn execute(
	kube: &dyn KubeTransport,
	pod: &str,
	container: &str,
	command: Vec<String>,
	input: Vec<u8>,
	cap: usize,
	seconds: u64,
) -> Result<Vec<u8>> {
	let result = kube
		.exec(Exec {
			pod: pod.into(),
			container: container.into(),
			command,
			input,
			cap,
			deadline: Duration::from_secs(seconds),
		})
		.await;
	ensure!(
		matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
			&& !result.stdout.truncated,
		"sandbox execution unconfirmed"
	);
	Ok(result.stdout.data)
}

/// How an exec's process ended, as Kubernetes reports it.
fn exit_code(status: &Status) -> Option<i64> {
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
		.as_ref()?
		.parse()
		.ok()
}

/// Why a document program left no result. The caller reads `code`, and the
/// message is a bounded tail of the program's own diagnostic (#1529).
#[derive(Debug)]
pub(crate) struct DocumentFailure {
	pub code: &'static str,
	pub message: String,
}
impl std::fmt::Display for DocumentFailure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}: {}", self.code, self.message)
	}
}
impl std::error::Error for DocumentFailure {}
impl DocumentFailure {
	/// The most diagnostic bytes one receipt carries.
	const TAIL: usize = 2048;

	fn of(outcome: &Outcome, stderr: &[u8]) -> Self {
		match outcome {
			Outcome::Unknown(reason) if reason == DEADLINE => Self {
				code: "DEADLINE_EXPIRED",
				message: "The document program reached its time limit".into(),
			},
			Outcome::Unknown(_) => Self {
				code: "SESSION_LOST",
				message: "The connection to the document sandbox was lost".into(),
			},
			Outcome::Remote(status) => {
				let tail = &stderr[stderr.len().saturating_sub(Self::TAIL)..];
				let mut message = String::from_utf8_lossy(tail).trim().to_owned();
				if message.is_empty() {
					message = status
						.message
						.clone()
						.unwrap_or_else(|| "The document program failed".into());
				}
				Self {
					code: "COMMAND_FAILED",
					message,
				}
			}
		}
	}
}

struct Guard<'a> {
	kube: &'a dyn KubeTransport,
	name: String,
	container: &'a str,
	binding: V,
}
impl Guard<'_> {
	async fn call(&self, action: &str, extra: V) -> Result<V> {
		let mut body = self.binding.clone();
		body["action"] = json!(action);
		body.as_object_mut()
			.unwrap()
			.extend(extra.as_object().unwrap().clone());
		let raw = execute(
			self.kube,
			&self.name,
			self.container,
			vec!["/opt/aidash/aidash-node-guard".into()],
			serde_json::to_vec(&body)?,
			6 << 20,
			45,
		)
		.await?;
		Ok(serde_json::from_slice(&raw)?)
	}
	async fn freeze(&self) -> Result<()> {
		let proof = self.call("freeze", json!({"idle_seconds":60})).await?;
		ensure!(
			proof["writer_frozen"] == true
				&& proof["pod_uid"] == self.binding["pod_uid"]
				&& proof["container_id"] == self.binding["container_id"],
			"freeze unconfirmed"
		);
		Ok(())
	}
	async fn read(&self, path: &str, limit: usize) -> Result<Vec<u8>> {
		let mut bytes = Vec::new();
		loop {
			let part = self
				.call("read", json!({"path":path,"offset":bytes.len()}))
				.await?;
			let chunk = STANDARD.decode(part["data"].as_str().context("missing file")?)?;
			ensure!(bytes.len() + chunk.len() <= limit, "file exceeds budget");
			bytes.extend_from_slice(&chunk);
			if chunk.len() < 4 << 20 {
				return Ok(bytes);
			}
		}
	}
}

/// The protocol of a refused peer and the required capabilities it lacks.
fn shortfall<P: serde::Serialize>(peer: &Manifest<P>, required: &[&str]) -> String {
	let missing: Vec<_> = required
		.iter()
		.filter(|name| !peer.capabilities.contains(**name))
		.collect();
	format!(
		"protocol {}, missing capabilities {missing:?}",
		json!(peer.protocol_version)
	)
}

fn verify_isolation(config: &V, report: &V, e: &Resources) -> Result<()> {
	ensure!(
		report["protocol"] == "aidash-admission-probe/2"
			&& crate::runtime::configured(config)
				.map_err(anyhow::Error::msg)?
				.verify_kernel(report)
			&& report["uid"] == 10000
			&& report["process_limit"] == e.processes
			&& report["guest_capacity_verified"] == e.processes.saturating_sub(16).max(1)
			&& report["physical_page_size"].as_u64().is_some_and(|n| n > 0)
			&& [
				"root_read_only",
				"service_account_absent",
				"host_sockets_absent",
				"fork_denied"
			]
			.iter()
			.all(|k| report[*k] == true)
			&& report["egress_denied"] == json!({"1.1.1.1":true,"169.254.169.254":true})
			&& report["disk_enforced"] == json!({"/work":true,"/tmp":true}),
		"isolation evidence mismatch"
	);
	Ok(())
}

impl Controller {
	pub(crate) async fn prove_admission(&self) -> Result<()> {
		// Reuse a successful process-lifetime admission proof when leadership
		// returns to this Runner (matching `resolve_image_source`).
		if self.probe.get().is_some() {
			return Ok(());
		}
		let policy = serde_json::from_value(json!({
			"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy",
			"metadata":{"name":"aidash-isolated-deny-all"},
			"spec":{"podSelector":{"matchLabels":{"aidash-isolated":"true"}},"policyTypes":["Ingress","Egress"],"ingress":[],"egress":[]}
		}))?;
		self.kube.apply_policy(&policy).await?;
		let resources = serde_json::from_value(
			self.ephemeral(Uuid::new_v4(), Profile::Admission, None, None, None)
				.await?,
		)?;
		let _ = self.probe.set(Probe { resources });
		Ok(())
	}
	/// Run one profile in a Pod of its own. `origin` names whom its time is
	/// charged to; the admission proof is nobody's.
	pub(crate) async fn ephemeral(
		&self,
		id: Uuid,
		profile: Profile,
		origin: Option<Origin>,
		active: Option<&crate::isolated::ActiveIsolatedRecord>,
		mut attempt_slot: Option<&mut crate::isolated::CreatedAttempt>,
	) -> Result<V> {
		let mut pod = manifest(&self.config, id, &profile)?;
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing instance"))?
			.instance;
		pod.metadata
			.labels
			.get_or_insert_default()
			.insert("aidash-instance".into(), instance.to_string());
		let has_origin = origin.is_some();
		if let Some(origin) = origin {
			origin.mark(id, &mut pod);
		}
		if let Some(sub) = active.and_then(|a| a.submission_id.as_deref()) {
			pod.metadata
				.annotations
				.get_or_insert_default()
				.insert("aidash/submission".into(), sub.to_owned());
		}
		let name = format!("operation-{id}");
		#[cfg(test)]
		if active.is_some() {
			crate::isolated::pause_before_create_fence(id).await;
		}
		let (attempt_id, created) = {
			let starting = self
				.isolated_start(id)
				.map_err(|_| anyhow::anyhow!("sandbox start unavailable"))?;
			let _starting = starting.lock().await;
			// A stop that found no Pod has already answered that none runs.
			ensure!(!self.isolated_cancelled(id), "cancelled before its start");
			if let Some(active) = active
				&& !self.isolated_record_still_active(active).await
			{
				return Err(anyhow::Error::new(crate::isolated::IsolatedRecordInactive));
			}
			let attempt_id = if has_origin {
				let attempt = self.record_isolated_create_intent(id).await?;
				if let Some(slot) = attempt_slot.as_deref_mut() {
					slot.attempt_id = Some(attempt);
				}
				pod.metadata
					.annotations
					.get_or_insert_default()
					.insert("aidash/attempt".into(), attempt.to_string());
				Some(attempt)
			} else {
				None
			};
			let created = match self.kube.create(&pod).await {
				Ok(created) => created,
				Err(error) => {
					if let Some(attempt_id) = attempt_id {
						if let Some((code, reason)) =
							crate::allocation::definitive_pod_create_refusal(&error)
						{
							self.record_isolated_create_refusal(id, attempt_id, code, &reason)
								.await?;
						} else if matches!(
							error.downcast_ref::<kube::Error>(),
							Some(kube::Error::Api(status)) if status.code == 409
						) {
							let want_attempt = attempt_id.to_string();
							if let Ok(Some(existing)) = self.kube.get(&name).await {
								let existing_attempt = existing
									.metadata
									.annotations
									.as_ref()
									.and_then(|notes| notes.get("aidash/attempt"))
									.map(String::as_str);
								if existing_attempt != Some(want_attempt.as_str()) {
									self.clear_isolated_create_intent_for_attempt(
										id,
										Some(attempt_id),
									)?;
								}
							}
						}
					}
					return Err(error);
				}
			};
			if let Some(slot) = attempt_slot {
				slot.pod_uid = created.metadata.uid.clone();
			}
			self.register_allocation(&created).await?;
			(attempt_id, created)
		};
		let uid = created.metadata.uid.clone().context("pod uid")?;
		let result = async {
			let live = timeout(Duration::from_secs(90), async {
				loop {
					let current = self.kube.get(&name).await?.context("missing sandbox")?;
					ensure!(current.metadata.uid.as_ref() == Some(&uid), "pod replaced");
					if ready(&current) {
						return Ok::<_, anyhow::Error>(current);
					}
					sleep(Duration::from_millis(200)).await;
				}
			})
			.await??;
			#[cfg(test)]
			if active.is_some() {
				crate::isolated::pause_in_sandbox(id).await;
			}
			self.run_profile(id, &live, &name, profile).await
		}
		.await;
		match &result {
			// `run_profile` succeeds only with the guard's stop proof.
			Ok(_) => self.dispose(&created, true).await?,
			Err(cause) => match self
				.retire_isolated_for(
					id,
					crate::isolated::RetireTarget {
						active,
						attempt_id,
						pod_uid: Some(uid.as_str()),
					},
				)
				.await
			{
				Ok(()) => {}
				Err(err)
					if matches!(
						err.code(),
						aidash_runner_protocol::ExecutionPodErrorCode::OperationConflict
							| aidash_runner_protocol::ExecutionPodErrorCode::OperationNotFound
					) =>
				{
					return Err(anyhow::Error::new(crate::isolated::IsolatedRecordInactive));
				}
				// The cause goes along as text only: no caller may take it for the
				// outcome of a Pod that may still run.
				Err(stop) => {
					return Err(anyhow::anyhow!(
						"sandbox stop unconfirmed ({stop}) after: {cause:#}"
					));
				}
			},
		}
		result
	}
	async fn run_profile(&self, id: Uuid, pod: &Pod, name: &str, profile: Profile) -> Result<V> {
		let cfg = &self.config;
		let gc = &cfg["node_guard"];
		let node = pod
			.spec
			.as_ref()
			.and_then(|p| p.node_name.as_ref())
			.context("node")?;
		let cid = pod
			.status
			.as_ref()
			.and_then(|s| s.container_statuses.as_ref())
			.and_then(|s| s.iter().find(|c| c.name == "execution"))
			.and_then(|c| c.container_id.as_deref())
			.and_then(|s| s.strip_prefix("containerd://"))
			.context("container")?;
		let guards = self
			.kube
			.namespace(gc["namespace"].as_str().context("guard namespace")?)
			.unwrap_or_else(|| self.kube.clone());
		let mut found = guards
			.list(gc["selector"].as_str().context("guard selector")?)
			.await?
			.into_iter()
			.filter(|p| {
				ready(p) && p.spec.as_ref().and_then(|s| s.node_name.as_ref()) == Some(node)
			});
		let guard = Guard {
			kube: guards.as_ref(),
			name: found
				.next()
				.and_then(|p| p.metadata.name)
				.with_context(|| format!("no ready node guard on node {node}"))?,
			container: gc["container"].as_str().unwrap_or("guard"),
			binding: json!({"area_id":id.to_string(),"pod_uid":pod.metadata.uid,"epoch":1,"image":image(pod),"container_id":cid}),
		};
		ensure!(found.next().is_none(), "ambiguous guard");
		if matches!(profile, Profile::Admission) {
			let guard_manifest: NodeGuardManifest = serde_json::from_slice(
				&execute(
					guard.kube,
					&guard.name,
					guard.container,
					vec![
						"/opt/aidash/aidash-node-guard".into(),
						"--capabilities".into(),
					],
					vec![],
					16384,
					10,
				)
				.await?,
			)?;
			let sandbox: SandboxManifest = serde_json::from_slice(
				&execute(
					self.kube.as_ref(),
					name,
					"execution",
					vec![crate::SANDBOX_TOOLS.into(), "--capabilities".into()],
					vec![],
					16384,
					10,
				)
				.await?,
			)?;
			let local = crate::ControlPlane::handshake(self)
				.await
				.map_err(|_| anyhow::anyhow!("missing protocol requirements"))?;
			let required = [
				"limits",
				"freeze",
				"read",
				"terminate",
				"v2_limits",
				"v2_ready",
				"node-cache",
				"space-stream",
			];
			ensure!(
				local.node_guard.accepts(&guard_manifest, &required),
				"incompatible node guard: {}",
				shortfall(&guard_manifest, &required)
			);
			let required = ["render", "overlay", "browser"];
			ensure!(
				local.sandbox.accepts(&sandbox, &required),
				"incompatible sandbox image: {}",
				shortfall(&sandbox, &required)
			);
		}
		let result = self.evaluate(&guard, pod, name, profile).await;
		ensure!(
			guard.call("terminate", json!({})).await?["termination_confirmed"] == true,
			"unconfirmed termination"
		);
		result
	}

	async fn evaluate(
		&self,
		guard: &Guard<'_>,
		pod: &Pod,
		name: &str,
		profile: Profile,
	) -> Result<V> {
		let cfg = &self.config;
		let tasks = cfg["host_tasks"].as_u64().unwrap_or(512);
		let processes = cfg["processes"].as_u64().unwrap_or(128);
		// The size `manifest` gave `/work`: the guard wants exactly that capacity.
		let working = match &profile {
			Profile::Document { disk_bytes, .. } => *disk_bytes,
			Profile::Admission | Profile::Query { .. } | Profile::Script { .. } => {
				cfg["working_bytes"].as_u64().context("work limit")?
			}
		};
		let limits=guard.call("limits",json!({"cpu":cfg["cpu"],"memory_bytes":cfg["memory_bytes"],"processes":processes,"host_tasks":tasks,"working_bytes":working,"temporary_bytes":cfg["temporary_bytes"]})).await?;
		let resources: Resources = serde_json::from_value(limits.clone())?;
		ensure!(
			resources.host_tasks == tasks
				&& resources.processes == processes
				&& resources.swap_bytes == 0
				&& Some(resources.cpu) == cfg["cpu"].as_f64()
				&& resources.memory_bytes == cfg["memory_bytes"]
				&& resources.working_bytes >= working
				&& resources.temporary_bytes
					>= cfg["temporary_bytes"].as_u64().context("tmp limit")?,
			"resource evidence mismatch"
		);
		let kube = self.kube.as_ref();
		let mut command = vec![
			"python3".into(),
			"-I".into(),
			"-B".into(),
			"-c".into(),
			"import os,sys,resource; n=int(sys.argv[1]); resource.setrlimit(resource.RLIMIT_NPROC,(n,n)); os.execv(sys.executable,[sys.executable,'-I','-B']+sys.argv[2:])".into(),
			processes.to_string(),
		];
		match profile {
			Profile::Admission => {
				command.extend([
					"/opt/aidash/probe.py".into(),
					cfg["working_bytes"].to_string(),
					cfg["temporary_bytes"].to_string(),
				]);
				let report = execute(kube, name, "execution", command, vec![], 1 << 20, 60).await?;
				verify_isolation(cfg, &serde_json::from_slice(&report)?, &resources)?;
				verify_freeze(kube, name, guard).await?;
				Ok(limits)
			}
			Profile::Query {
				code,
				input_path,
				seconds,
			} => {
				let output_cap = cfg["output_bytes"].as_u64().unwrap_or(1 << 20) as usize;
				command.extend([
					"-c".into(),
					"import json,sys; lines=[json.loads(l) for l in sys.stdin if l.strip()]; exec(sys.argv[1],{'journal':lambda: lines})".into(),
					code,
				]);
				let file = tokio::fs::File::open(&input_path).await?;
				let exec_res = kube
					.exec_stream(
						Exec {
							pod: name.into(),
							container: "execution".into(),
							command,
							input: vec![],
							cap: output_cap,
							deadline: Duration::from_secs(seconds.clamp(1, 600)),
						},
						Box::new(file),
					)
					.await;
				ensure!(
					matches!(exec_res.outcome, Outcome::Remote(s) if s.status.as_deref() == Some("Success")),
					"journal evaluation execution unconfirmed"
				);
				guard.freeze().await?;
				Ok(json!({
					"status": "completed",
					"stdout": STANDARD.encode(&exec_res.stdout.data),
					"truncated": exec_res.stdout.truncated,
					"writer_frozen": true,
					"termination_confirmed": true,
					"files": [],
				}))
			}
			Profile::Script {
				operation,
				payload,
				seconds,
				..
			} => {
				let image =
					script::image_digest(pod, "execution").context("image digest not reported")?;
				command.extend([
					script::LAUNCHER.into(),
					SCRIPT_DIR.into(),
					payload.digest,
					"stdin".into(),
				]);
				let limit = Duration::from_secs(seconds);
				let began = tokio::time::Instant::now();
				let run = kube
					.exec(Exec {
						pod: name.into(),
						container: "execution".into(),
						command,
						input: payload.bytes,
						cap: script::OUTPUT_BYTES,
						deadline: limit,
					})
					.await;
				let end = match run.outcome {
					Outcome::Remote(status) => script::conclude(
						Some(exit_code(&status).context("script exit not reported")?),
						&run.stdout.data,
						&run.stderr.data,
						!run.stdout.truncated,
					),
					// The caller ends the Pod, and with it the script.
					Outcome::Unknown(_) if began.elapsed() >= limit => script::timed_out(),
					Outcome::Unknown(error) => anyhow::bail!("script exec lost: {error}"),
				};
				// Nothing has confirmed the end of its processes yet.
				let mut receipt = script::ended(operation, end, &image);
				receipt.termination_confirmed = false;
				Ok(serde_json::to_value(receipt)?)
			}
			Profile::Document {
				input_path,
				args,
				outputs,
				output_bytes,
				seconds,
				..
			} => {
				let file = tokio::fs::File::open(&input_path).await?;
				let staged = kube
					.exec_stream(
						Exec {
							pod: name.into(),
							container: "stage".into(),
							command: vec![
								"sh".into(),
								"-c".into(),
								"cat > /references/original".into(),
							],
							input: vec![],
							cap: 1024,
							deadline: Duration::from_secs(120),
						},
						Box::new(file),
					)
					.await;
				ensure!(
					matches!(staged.outcome, Outcome::Remote(s) if s.status.as_deref() == Some("Success")),
					"document input staging unconfirmed"
				);
				let mut doc_cmd = vec![
					"python3".into(),
					"-I".into(),
					"-B".into(),
					"-c".into(),
					"import os,sys,resource; n=int(sys.argv[1]); resource.setrlimit(resource.RLIMIT_NPROC,(n,n)); os.execvp(sys.argv[2],sys.argv[2:])".into(),
					processes.to_string(),
				];
				doc_cmd.extend(args);
				let ran = kube
					.exec(Exec {
						pod: name.into(),
						container: "execution".into(),
						command: doc_cmd,
						input: vec![],
						cap: usize::try_from(output_bytes)?.min(8 << 20),
						// The job names its own time, which grows with the document.
						deadline: Duration::from_secs(seconds),
					})
					.await;
				if !matches!(&ran.outcome, Outcome::Remote(s) if s.status.as_deref() == Some("Success"))
				{
					return Err(DocumentFailure::of(&ran.outcome, &ran.stderr.data).into());
				}
				ensure!(!ran.stdout.truncated, "sandbox execution unconfirmed");
				let stdout = ran.stdout.data;
				guard.freeze().await?;
				let mut budget =
					usize::try_from(output_bytes)?.min(usize::try_from(resources.working_bytes)?);
				let mut saved = serde_json::Map::new();
				let mut saved_files = Vec::new();
				let mut candidates: Vec<String> = Vec::new();
				if let Ok(summary) = serde_json::from_slice::<V>(&stdout) {
					for key in ["output", "outline"] {
						if let Some(p) = summary[key].as_str()
							&& outputs.iter().any(|o| o == p)
							&& !candidates.iter().any(|c| c == p)
						{
							candidates.push(p.to_owned());
						}
					}
				}
				if candidates.is_empty() {
					candidates = outputs;
				}
				use sha2::{Digest, Sha256};
				for rel in candidates {
					let Ok(data) = guard.read(&rel, budget).await else {
						continue;
					};
					budget = budget.saturating_sub(data.len());
					let object_id = Uuid::new_v4().to_string();
					let file_digest = hex::encode(Sha256::digest(&data));
					saved.insert(object_id.clone(), STANDARD.encode(&data).into());
					saved_files.push(json!({
						"path": rel,
						"size": data.len(),
						"digest": file_digest,
						"object_id": object_id,
					}));
				}
				Ok(json!({
					"status": "completed",
					"stdout": STANDARD.encode(&stdout),
					"truncated": false,
					"writer_frozen": true,
					"termination_confirmed": true,
					"files": saved_files,
					"outputs": saved,
				}))
			}
		}
	}
}

async fn verify_freeze(kube: &dyn KubeTransport, name: &str, guard: &Guard<'_>) -> Result<()> {
	// The writer survives the launching exec. Its stdio must not hold the websocket open.
	execute(kube,name,"execution",vec!["sh".into(),"-c".into(),
    "python3 -I -c 'import time,os\nwhile True:\n with open(\"/work/new\",\"w\") as f: f.write(str(time.monotonic_ns()))\n os.replace(\"/work/new\",\"/work/tick\"); time.sleep(0.01)' </dev/null >/dev/null 2>&1 & while ! test -s /work/tick; do sleep 0.05; done; first=$(cat /work/tick); sleep 0.1; test \"$first\" != \"$(cat /work/tick)\"".into()],vec![],1024,10).await?;
	guard.freeze().await?;
	let first = guard.read("tick", 64).await?;
	sleep(Duration::from_millis(300)).await;
	ensure!(
		std::str::from_utf8(&first)?.parse::<f64>()? > 0.0
			&& first == guard.read("tick", 64).await?,
		"writer still active"
	);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn admission_requires_both_egress_checks_and_guest_capacity() {
		let resources = Resources {
			cpu: 1.,
			memory_bytes: 1 << 30,
			working_bytes: 4096,
			temporary_bytes: 4096,
			host_tasks: 512,
			processes: 128,
			swap_bytes: 0,
		};
		let report = json!({"protocol":"aidash-admission-probe/2","kernel":"gVisor","uid":10000,
            "process_limit":128,"guest_capacity_verified":112,"physical_page_size":4096,
            "root_read_only":true,"service_account_absent":true,"host_sockets_absent":true,"fork_denied":true,
            "egress_denied":{"1.1.1.1":true,"169.254.169.254":true},
            "disk_enforced":{"/work":true,"/tmp":true}});
		assert!(verify_isolation(&json!({}), &report, &resources).is_ok());
		for (key, value) in [
			("egress_denied", json!({})),
			("egress_denied", json!({"1.1.1.1":true})),
			("guest_capacity_verified", json!(111)),
			("protocol", json!("aidash-admission-probe/1")),
			("physical_page_size", json!(0)),
		] {
			let mut invalid = report.clone();
			invalid[key] = value;
			assert!(
				verify_isolation(&json!({}), &invalid, &resources).is_err(),
				"{key}"
			);
		}
	}

	#[test]
	fn journal_pod_has_no_writable_mount_or_host_authority() -> Result<()> {
		let cfg = json!({"image":"runner","runtime_class":"runsc","cpu":1,"memory_bytes":1073741824,"working_bytes":4096,"temporary_bytes":4096});
		let pod = manifest(
			&cfg,
			Uuid::new_v4(),
			&Profile::Query {
				code: String::new(),
				input_path: std::path::PathBuf::new(),
				seconds: 10,
			},
		)?;
		let pod = serde_json::to_value(pod)?;
		assert_eq!(pod["metadata"]["labels"]["aidash-journal"], "true");
		let spec = &pod["spec"];
		assert_eq!(spec["automountServiceAccountToken"], false);
		assert_eq!(spec["hostNetwork"], false);
		assert_eq!(spec["containers"].as_array().unwrap().len(), 1);
		let worker = &spec["containers"][0];
		assert_eq!(worker["securityContext"]["runAsUser"], 10000);
		assert_eq!(worker["securityContext"]["readOnlyRootFilesystem"], true);
		assert!(
			worker["volumeMounts"]
				.as_array()
				.unwrap()
				.iter()
				.all(|m| m["readOnly"] == true)
		);
		Ok(())
	}

	#[test]
	fn a_pod_outlives_the_operation_it_runs() -> Result<()> {
		let cfg = json!({"image":"runner","runtime_class":"runsc","cpu":1,"memory_bytes":1073741824,"working_bytes":4096,"temporary_bytes":4096});
		// A 630-page book: 120 s and 30 s for each page.
		let book = Profile::Document {
			input_path: std::path::PathBuf::new(),
			input_size: 1,
			args: vec![],
			outputs: vec![],
			output_bytes: 1,
			disk_bytes: 4096,
			seconds: 19_020,
		};
		let query = Profile::Query {
			code: String::new(),
			input_path: std::path::PathBuf::new(),
			seconds: 600,
		};
		let example = Profile::Script {
			operation: Uuid::nil(),
			payload: script::Payload {
				bytes: vec![],
				digest: String::new(),
			},
			image: None,
			seconds: 600,
		};
		for (profile, containers, seconds) in [
			(book, 2, "19260"),
			(query, 1, "840"),
			(example, 1, "840"),
			(Profile::Admission, 1, "720"),
		] {
			let pod = serde_json::to_value(manifest(&cfg, Uuid::new_v4(), &profile)?)?;
			let commands: Vec<_> = pod["spec"]["containers"]
				.as_array()
				.unwrap()
				.iter()
				.map(|container| container["command"].clone())
				.collect();
			assert_eq!(commands, vec![json!(["sleep", seconds]); containers]);
		}
		Ok(())
	}
}
