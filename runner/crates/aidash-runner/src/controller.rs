use super::*;
use kube_transport::KubeTransport;
use serde_json::Value;
use std::{collections::HashSet, path::PathBuf, sync::OnceLock};
use tokio::sync::Mutex;

type Lock = Arc<Mutex<()>>;
#[derive(Clone)]
pub struct Controller {
	pub(crate) kube: Arc<dyn KubeTransport>,
	pub(crate) root: PathBuf,
	pub(crate) global_root: PathBuf,
	pub(crate) config: Value,
	pub(crate) probe: Arc<OnceLock<Probe>>,
	pub(crate) index: Arc<OnceLock<allocation::Index>>,
	pub(crate) external_state: Arc<external_agent::State>,
	pub(crate) external_lock: Lock,
	pub(crate) disposable_profiles: bool,
	pub(crate) task_lock: Lock,
	pub(crate) execution_lock: Lock,
	pub(crate) allocation_lock: Lock,
	pub(crate) isolated_lock: Lock,
	pub(crate) resolved_image_source: Arc<OnceLock<String>>,
	pub(crate) storage_samples: Arc<std::sync::Mutex<HashMap<(String, u64), Value>>>,
	pub(crate) observations: Arc<std::sync::Mutex<task_pods::ObservationState>>,
	/// Names of the reader Pods that a request in this process still uses.
	pub(crate) layer_readers: Arc<std::sync::Mutex<HashSet<String>>>,
	/// Layer reads in progress. A new owner ends the reads of the old one.
	pub(crate) layer_reads: task_pods::LayerReads,
	/// When the Pod fallback of a Python session began to wait for the result of
	/// a cell, by session.
	pub(crate) cell_waits: Arc<std::sync::Mutex<HashMap<String, tokio::time::Instant>>>,
	sessions: Arc<std::sync::Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>>,
	verified: Arc<tokio::sync::OnceCell<bool>>,
}

impl Controller {
	pub fn new(kube: Arc<dyn KubeTransport>, root: PathBuf, config: Value) -> Self {
		let resolved_image_source = Arc::new(OnceLock::new());
		if let Some(src) = config["resolved_image_source"]
			.as_str()
			.filter(|s| matches!(*s, "imageVolume" | "nodeCache"))
		{
			let _ = resolved_image_source.set(src.to_owned());
		}
		Self {
			kube,
			global_root: root.clone(),
			root,
			config,
			probe: Default::default(),
			index: Default::default(),
			external_state: Default::default(),
			external_lock: Default::default(),
			disposable_profiles: false,
			task_lock: Default::default(),
			execution_lock: Default::default(),
			allocation_lock: Default::default(),
			isolated_lock: Default::default(),
			resolved_image_source,
			storage_samples: Default::default(),
			observations: Arc::new(std::sync::Mutex::new(task_pods::ObservationState::new())),
			layer_readers: Default::default(),
			layer_reads: Default::default(),
			cell_waits: Default::default(),
			sessions: Default::default(),
			verified: Default::default(),
		}
	}
	/// Let External Agent jobs run on copies of a profile, which lose the sessions
	/// made on them. Only the tests of the copy mechanism call this: no setting
	/// reaches it, so a deployment keeps every session (ADR 0252).
	#[doc(hidden)]
	pub fn with_disposable_profiles(mut self) -> Self {
		self.disposable_profiles = true;
		self
	}
	pub(crate) fn image_source(&self) -> Reply<&str> {
		self.resolved_image_source
			.get()
			.map(String::as_str)
			.ok_or_else(|| {
				crate::refusal(
					StatusCode::CONFLICT,
					aidash_runner_protocol::ExecutionPodErrorCode::AdmissionUnverified,
					"Execution Pod image source is not resolved",
				)
			})
	}
	pub(crate) async fn resolve_image_source(&self) -> anyhow::Result<String> {
		if let Some(existing) = self.resolved_image_source.get() {
			return Ok(existing.clone());
		}
		let requested = self.config["image_source"].as_str().unwrap_or("auto");
		let resolved = if requested == "nodeCache" {
			"nodeCache".to_owned()
		} else if matches!(requested, "auto" | "imageVolume") {
			let image = self.config["helper_image"]
				.as_str()
				.or_else(|| self.config["pod_image"].as_str())
				.or_else(|| self.config["image"].as_str())
				.ok_or_else(|| {
					anyhow::anyhow!("missing Execution Pod image for imageSource probe")
				})?;
			let runtime = self.config["runtime_class"].as_str().unwrap_or("runsc");
			let name = format!(
				"aidash-image-probe-{}",
				&Uuid::new_v4().simple().to_string()[..16]
			);
			let probe: k8s_openapi::api::core::v1::Pod = serde_json::from_value(
				serde_json::json!({
					"apiVersion": "v1",
					"kind": "Pod",
					"metadata": {"name": name, "labels": {"aidash-sandbox": "true"}},
					"spec": {
						"runtimeClassName": runtime,
						"restartPolicy": "Never",
						"automountServiceAccountToken": false,
						"nodeSelector": self.config.get("node_selector").cloned().unwrap_or_else(|| serde_json::json!({})),
						"tolerations": self.config.get("tolerations").cloned().unwrap_or_else(|| serde_json::json!([])),
						"volumes": [{"name": "image", "image": {"reference": image, "pullPolicy": "IfNotPresent"}}],
						"containers": [{
							"name": "probe",
							"image": image,
							"command": [
								"/opt/aidash/aidash-pod-helper",
								"probe-image-mount",
								"/image"
							],
							"resources": {"limits": {"memory": "128Mi", "cpu": "100m"}},
							"securityContext": {
								"readOnlyRootFilesystem": true,
								"allowPrivilegeEscalation": false,
								"capabilities": {"drop": ["ALL"]}
							},
							"volumeMounts": [{"name": "image", "mountPath": "/image", "readOnly": true}]
						}]
					}
				}),
			)?;
			let mut succeeded = false;
			if let Ok(created) = self.kube.create(&probe).await {
				let uid = created.metadata.uid.unwrap_or_default();
				let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
				while tokio::time::Instant::now() < deadline {
					match self.kube.get(&name).await {
						Ok(Some(pod)) => match pod.status.and_then(|s| s.phase).as_deref() {
							Some("Succeeded") => {
								succeeded = true;
								break;
							}
							Some("Failed") => break,
							_ => {}
						},
						_ => break,
					}
					tokio::time::sleep(std::time::Duration::from_millis(200)).await;
				}
				let _ = self
					.kube
					.delete(&name, &uid, std::time::Duration::from_secs(30))
					.await;
			}
			if succeeded {
				"imageVolume".to_owned()
			} else if requested == "imageVolume" {
				anyhow::bail!("Kubernetes ImageVolume probe failed");
			} else {
				"nodeCache".to_owned()
			}
		} else {
			anyhow::bail!("unknown execution.pods.imageSource: {requested}");
		};
		let _ = self.resolved_image_source.set(resolved.clone());
		Ok(resolved)
	}
	pub(crate) fn session_lock(&self, key: String) -> Reply<Lock> {
		Ok({
			let mut locks = self.sessions.lock().map_err(|_| unavailable())?;
			locks.retain(|_, v| v.strong_count() > 0);
			let weak = locks.entry(key).or_default();
			weak.upgrade().unwrap_or_else(|| {
				let l = Arc::default();
				*weak = Arc::downgrade(&l);
				l
			})
		})
	}
	pub(crate) fn admitted(&self) -> bool {
		self.verified.get() == Some(&true)
	}
	pub async fn initialize(&self) -> anyhow::Result<()> {
		self.index()
			.map_err(|_| anyhow::anyhow!("cannot acquire Runner journal"))?;
		self.verified
			.get_or_init(|| async {
				let supervised = self.recover_commands().is_ok();
				let image_source = self.resolve_image_source().await.is_ok();
				let proven = image_source && self.prove_admission().await.is_ok();
				let recovered = self.recover_external(proven).await.is_ok();
				if !supervised || !recovered || !proven {
					tracing::error!(
						image_source,
						recovered,
						proven,
						"Admission closed, continuing supervision"
					);
				}
				supervised && recovered && proven
			})
			.await;
		Ok(())
	}
	pub async fn monitor(&self) {
		let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
		interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
		loop {
			interval.tick().await;
			tokio::join!(
				self.monitor_tasks(),
				self.observe_allocations(),
				self.sample_storage()
			);
		}
	}
}

pub fn runner_manifest() -> RunnerManifest {
	RunnerManifest {
		protocol_version: WireProtocolVersion(SemVer {
			major: 1,
			minor: 0,
			patch: 0,
		}),
		capabilities: [
			"activity",
			"allocation_receipts",
			"task_pods",
			"external_agent_jobs",
			"journal_eval",
			"document_jobs",
		]
		.map(String::from)
		.into(),
	}
}
#[async_trait::async_trait]
impl ControlPlane for Controller {
	async fn health(&self) -> Reply<RunnerHealth> {
		Ok(RunnerHealth {
			protocol: "aidash-runner/1".into(),
			runtime_class: self.config["runtime_class"]
				.as_str()
				.unwrap_or("runsc")
				.into(),
			image: self.config["image"].as_str().unwrap_or_default().into(),
			maximum_seconds: self.config["maximum_seconds"].as_u64().unwrap_or(60),
			instance: self.index()?.instance,
			verified: self.admitted(),
			probe: self.probe.get().cloned(),
			python_verified: self.admitted(),
		})
	}
	async fn handshake(&self) -> Reply<Handshake> {
		let v = SemVer {
			major: 1,
			minor: 0,
			patch: 0,
		};
		Ok(Handshake {
			admission: PodHealth {
				protocol: "aidash-runner/3".into(),
				verified: self.admitted(),
				error: (!self.admitted()).then(|| "Admission proof unavailable".into()),
			},
			runner: runner_manifest(),
			helper: HelperManifest {
				protocol_version: HelperProtocolVersion(SemVer {
					major: 2,
					minor: 1,
					patch: 0,
				}),
				capabilities: [
					"manifest",
					"guest-exec",
					"files",
					"supervise",
					"stop",
					"checkpoint",
					"mcp_session",
					"probe",
				]
				.map(String::from)
				.into(),
			},
			node_guard: NodeGuardManifest {
				protocol_version: NodeGuardProtocolVersion(v),
				capabilities: [
					"freeze",
					"status",
					"node-cache",
					"v2_limits",
					"v2_ready",
					"read",
					"terminate",
					"limits",
				]
				.map(String::from)
				.into(),
			},
			sandbox: SandboxManifest {
				protocol_version: SandboxProtocolVersion(v),
				capabilities: ["browser", "render", "overlay"].map(String::from).into(),
			},
			acp: AcpManifest {
				protocol_version: AcpProtocolVersion(v),
				capabilities: ["account_sign_in", "job_files", "acp_process"]
					.map(String::from)
					.into(),
			},
		})
	}
	async fn activity(&self) -> Reply<Activity> {
		self.get_activity().await
	}
	async fn receipts(&self, q: ReceiptQuery) -> Reply<ReceiptPage> {
		self.get_receipts(q).await
	}
	async fn acknowledge(&self, id: Uuid, a: AllocationAck) -> Reply<AllocationAcknowledgement> {
		self.ack_receipt(id, a).await
	}
	async fn dispatch(&self, p: Parts, b: Bytes) -> Reply<Response> {
		let path = p.uri.path();
		let family =
			|s: &str| path == s || path.strip_prefix(s).is_some_and(|t| t.starts_with('/'));
		if family("/v3/external-agent-jobs") {
			return self.external(&p, b).await;
		}
		if family("/v2/journal-eval/sessions") || family("/v2/document-jobs") {
			return self.isolated(&p, b).await;
		}
		if path == "/v2/allocations" && p.method == "GET" {
			return self.allocations().await;
		}
		if path == "/v2/storage-capacity" && p.method == "GET" {
			return self.storage_capacity().await;
		}
		if family("/v3/task-pods")
			|| family("/v3/spaces")
			|| matches!(
				path,
				"/v3/task-pool/reconcile" | "/v3/legacy-spaces/purge" | "/v2/capacity-metrics"
			) {
			return self.task(&p, b).await;
		}
		let (task, route) = if let Some(t) = path.strip_prefix("/v3/tasks/") {
			let (id, r) = t.split_once('/').ok_or_else(bad)?;
			if Uuid::parse_str(id).is_err() {
				return Err(bad());
			}
			(Some(id), r)
		} else if let Some(r) = path.strip_prefix("/v2/") {
			(None, r)
		} else {
			return Ok(StatusCode::NOT_FOUND.into_response());
		};
		if p.method != "POST" {
			return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
		}
		match route.split('/').next().unwrap_or_default() {
			"base" | "layer" => self.task(&p, b).await,
			"files" | "mcp" | "python" | "browser" | "previews" => self
				.guest(task, route, b)
				.await
				.map(|v| Json(v).into_response()),
			"pods" | "commands" | "runs" | "background" | "changes" | "viewers" => {
				self.execution(&p, b).await
			}
			_ => Ok(StatusCode::NOT_FOUND.into_response()),
		}
	}
}
